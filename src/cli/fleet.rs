//! Reporting the fleet from the head's local registry, without asking nodes.
//!
//! Every read comes from the registry the head keeps on disk, so the report
//! still answers when no node is reachable. A node that has never sent a
//! heartbeat is shown as down with an age of `never` rather than omitted:
//! the configured list is the fleet the operator expects to see.

use crate::fleet::registry::{Clock, NodeRegistry};
use crate::issues::poll::{PollCounters, PollStatus};

/// The last poll's outcome, or `never` before the first one.
fn poll_status(status: Option<PollStatus>) -> &'static str {
    match status {
        Some(PollStatus::Changed) => "changed",
        Some(PollStatus::NotModified) => "not-modified",
        None => "never",
    }
}

/// Formats the poll counters as the columns a status row carries.
fn poll_columns(counters: PollCounters, clock: &dyn Clock) -> String {
    let last_poll = counters
        .last_poll_at
        .map(|at| clock.now_ms().saturating_sub(at).max(0).cast_unsigned());
    format!(
        "{:>9}  {:<12}  {:>5}  {:>5}",
        age(last_poll),
        poll_status(counters.last_status),
        counters.poll_count,
        counters.not_modified_count,
    )
}

/// One node's age as a short duration, or `never` before its first heartbeat.
fn age(ms: Option<u64>) -> String {
    let Some(ms) = ms else {
        return "never".to_owned();
    };
    let seconds = ms / 1000;
    if seconds < 60 {
        return format!("{seconds}s");
    }
    if seconds < 3600 {
        return format!("{}m", seconds / 60);
    }
    if seconds < 86_400 {
        return format!("{}h", seconds / 3600);
    }
    format!("{}d", seconds / 86_400)
}

/// Renders the fleet status from the registry and an injected clock.
///
/// The result has one row per recorded node, followed by a line naming the
/// authoritative epoch and this deployment's id. It is pure: no node is
/// contacted, no clock other than the one given is read, and the registry is
/// not changed. A node with no heartbeat is reported as down with age
/// `never` and the counters it has recorded, which are zero until one is.
/// The poll columns show how long ago the last poll finished, what it
/// answered, and how many polls and unchanged answers there have been.
#[must_use]
pub fn render_status(registry: &NodeRegistry, clock: &dyn Clock) -> String {
    let mut lines = vec![
        "node         state    age     sessions  queue  log behind  chat429  provider429  identifies  last poll  poll status  polls  304s"
            .to_owned(),
    ];
    for status in registry.nodes() {
        let heartbeat_age = status.heartbeat_age_ms(clock);
        let state = if status.lost {
            "lost"
        } else if heartbeat_age.is_some() {
            "up"
        } else {
            "down"
        };
        lines.push(format!(
            "{:<12}  {:<7}  {:>7}  {:>8}  {:>5}  {:>11}  {:>7}  {:>11}  {:>10}  {}",
            status.name,
            state,
            age(heartbeat_age),
            status.sessions,
            status.queue,
            status.bytes_behind,
            status.chat429,
            status.provider429,
            status.identifies,
            poll_columns(status.poll, clock),
        ));
    }
    lines.push(format!(
        "epoch {}  deployment {}",
        registry.epoch(),
        registry.deployment_id().unwrap_or("unreadable")
    ));
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Mutex};

    use super::render_status;
    use crate::config::schema::FleetConfig;
    use crate::fleet::registry::{
        Clock, DEPLOYMENT_FILENAME, Filesystem, NodeRegistry, NodeStatus, REGISTRY_FILENAME,
    };
    use crate::issues::poll::{PollCounters, PollStatus};
    use crate::log::{LogFields, Logger};
    use crate::node::protocol::Limits;

    /// Serves a stored node list and a deployment id, and accepts writes.
    struct StoredFiles {
        nodes: Vec<u8>,
        deployment: Vec<u8>,
        writes: Mutex<Vec<(PathBuf, Vec<u8>)>>,
    }

    impl Filesystem for StoredFiles {
        fn create_dir(&self, _path: &Path) -> Result<(), io::Error> {
            Ok(())
        }
        fn read(&self, path: &Path) -> Result<String, io::Error> {
            let body = if path
                .file_name()
                .is_some_and(|name| name == REGISTRY_FILENAME)
            {
                &self.nodes
            } else if path
                .file_name()
                .is_some_and(|name| name == DEPLOYMENT_FILENAME)
            {
                &self.deployment
            } else {
                return Err(io::Error::new(io::ErrorKind::NotFound, "absent"));
            };
            String::from_utf8(body.clone()).map_err(|error| io::Error::other(error.to_string()))
        }
        fn write(&self, path: &Path, body: &[u8]) -> Result<(), io::Error> {
            self.writes
                .lock()
                .expect("the write log")
                .push((path.to_path_buf(), body.to_vec()));
            Ok(())
        }
        fn exists(&self, _path: &Path) -> bool {
            false
        }
        fn rename(&self, _from: &Path, _to: &Path) -> Result<(), io::Error> {
            Ok(())
        }
        fn remove(&self, _path: &Path) -> Result<(), io::Error> {
            Ok(())
        }
        fn restrict(&self, _path: &Path) -> Result<(), io::Error> {
            Ok(())
        }
    }

    struct FixedClock(i64);

    impl Clock for FixedClock {
        fn now_ms(&self) -> i64 {
            self.0
        }
    }

    fn idle(name: &str) -> NodeStatus {
        NodeStatus {
            name: name.to_owned(),
            heartbeat_at: None,
            sessions: 0,
            queue: 0,
            bytes_behind: 0,
            chat429: 0,
            provider429: 0,
            identifies: 0,
            poll: PollCounters::default(),
            limits: Limits {
                max_concurrent_turns: 0,
                max_live_sessions: 0,
                max_queue_length: 0,
            },
            lost: false,
        }
    }

    fn registry(epoch: u64, nodes: &[NodeStatus]) -> NodeRegistry {
        let document = serde_json::json!({ "epoch": epoch, "nodes": nodes }).to_string();
        let files = StoredFiles {
            nodes: document.into_bytes(),
            deployment: br#"{"id":"11111111-2222-3333-4444-555555555555"}"#.to_vec(),
            writes: Mutex::new(Vec::new()),
        };
        let mut head = NodeRegistry::new(
            "/state",
            Some(&FleetConfig {
                nodes: Vec::new(),
                epoch,
            }),
            Box::new(files),
            Arc::new(FixedClock(1_700_000_000_000)),
            Logger::new(LogFields::new(), Arc::new(|_, _| {})),
        );
        head.load();
        head
    }

    /// A configured node with no record at all is still listed, as down with
    /// age `never`, beside a node that has reported.
    #[test]
    fn a_configured_node_never_heard_from_is_listed() {
        let files = StoredFiles {
            nodes: serde_json::json!({ "epoch": 1, "nodes": [idle("node-a")] })
                .to_string()
                .into_bytes(),
            deployment: br#"{"id":"11111111-2222-3333-4444-555555555555"}"#.to_vec(),
            writes: Mutex::new(Vec::new()),
        };
        let fleet = FleetConfig {
            epoch: 1,
            nodes: vec![crate::config::schema::NodeConfig {
                name: "node-b".to_owned(),
                address: "ssh://node-b.example".to_owned(),
                identity_file: "/keys/node-b".to_owned(),
                limits: crate::config::schema::LimitsConfig {
                    max_concurrent_turns: 2,
                    max_live_sessions: 3,
                    max_queue_length: 4,
                    max_queue_wait_ms: 0,
                    allowed_attachment_hosts: Vec::new(),
                },
            }],
        };
        let mut head = NodeRegistry::new(
            "/state",
            Some(&fleet),
            Box::new(files),
            Arc::new(FixedClock(1_700_000_000_000)),
            Logger::new(LogFields::new(), Arc::new(|_, _| {})),
        );
        head.load();

        let report = render_status(&head, &FixedClock(1_700_000_000_000));

        let names: Vec<&str> = report
            .lines()
            .skip(1)
            .filter_map(|line| line.split_whitespace().next())
            .filter(|name| name.starts_with("node-"))
            .collect();
        assert_eq!(names, ["node-a", "node-b"]);
        let row = report
            .lines()
            .find(|line| line.starts_with("node-b"))
            .expect("the configured node has a row");
        assert_eq!(
            row.split_whitespace().take(3).collect::<Vec<_>>(),
            ["node-b", "down", "never"]
        );
    }

    /// A fleet with three nodes that have never answered still reports all
    /// three as down, with `never` for age and zero counters.
    #[test]
    fn never_seen_nodes_are_down_with_zero_counters() {
        let head = registry(7, &[idle("node-a"), idle("node-b"), idle("node-c")]);
        let report = render_status(&head, &FixedClock(1_700_000_000_000));
        let rows: Vec<Vec<&str>> = report
            .lines()
            .skip(1)
            .filter(|line| !line.starts_with("epoch "))
            .map(|line| line.split_whitespace().collect())
            .collect();

        assert_eq!(rows.len(), 3);
        for (row, name) in rows.iter().zip(["node-a", "node-b", "node-c"]) {
            assert_eq!(
                row,
                &vec![
                    name, "down", "never", "0", "0", "0", "0", "0", "0", "never", "never", "0", "0"
                ]
            );
        }
        assert!(report.contains("epoch 7  deployment 11111111-2222-3333-4444-555555555555"));
    }

    /// A node with a recent heartbeat reports its counters and its age.
    #[test]
    fn a_recent_heartbeat_shows_its_fields() {
        let mut active = idle("node-a");
        active.heartbeat_at = Some(1_700_000_000_000);
        active.sessions = 3;
        active.queue = 4;
        active.bytes_behind = 512;
        active.chat429 = 6;
        active.provider429 = 7;
        active.identifies = 8;
        let head = registry(9, &[active]);
        let report = render_status(&head, &FixedClock(1_700_000_007_000));

        let row = report
            .lines()
            .find(|line| line.starts_with("node-a"))
            .expect("the node has a row");
        assert_eq!(
            row.split_whitespace().collect::<Vec<_>>(),
            vec![
                "node-a", "up", "7s", "3", "4", "512", "6", "7", "8", "never", "never", "0", "0"
            ]
        );
        assert!(report.contains("epoch 9  deployment 11111111-2222-3333-4444-555555555555"));
    }

    /// A node whose link dropped shows as lost, with its last age kept.
    #[test]
    fn a_lost_node_is_shown_as_lost() {
        let mut gone = idle("node-a");
        gone.heartbeat_at = Some(1_700_000_000_000);
        gone.lost = true;
        let head = registry(1, &[gone]);
        let report = render_status(&head, &FixedClock(1_700_000_007_000));

        let row = report
            .lines()
            .find(|line| line.starts_with("node-a"))
            .expect("the node has a row");
        assert_eq!(
            row.split_whitespace().take(3).collect::<Vec<_>>(),
            ["node-a", "lost", "7s"]
        );
    }

    /// Chat and provider 429 counts occupy separate, distinct columns.
    #[test]
    fn chat_and_provider_429_counts_render_separately() {
        let mut active = idle("node-a");
        active.heartbeat_at = Some(1_700_000_000_000);
        active.chat429 = 13;
        active.provider429 = 4;
        let head = registry(5, &[active]);
        let report = render_status(&head, &FixedClock(1_700_000_000_000));

        let header = report.lines().next().expect("the report has a header");
        let fields: Vec<&str> = header.split_whitespace().collect();
        assert!(fields.contains(&"chat429"));
        assert!(fields.contains(&"provider429"));

        let row = report
            .lines()
            .find(|line| line.starts_with("node-a"))
            .expect("the node has a row");
        assert_eq!(
            row.split_whitespace().collect::<Vec<_>>(),
            vec![
                "node-a", "up", "0s", "0", "0", "0", "13", "4", "0", "never", "never", "0", "0"
            ]
        );
    }

    /// A node with a known identify count reports it in its fleet status row.
    #[test]
    fn identifies_count_is_shown_in_fleet_status() {
        let mut active = idle("node-a");
        active.heartbeat_at = Some(1_700_000_000_000);
        active.identifies = 42;
        let head = registry(3, &[active]);
        let report = render_status(&head, &FixedClock(1_700_000_000_000));

        let header = report.lines().next().expect("the report has a header");
        assert!(header.split_whitespace().any(|field| field == "identifies"));
        let row = report
            .lines()
            .find(|line| line.starts_with("node-a"))
            .expect("the node has a row");
        assert_eq!(
            row.split_whitespace().collect::<Vec<_>>(),
            vec![
                "node-a", "up", "0s", "0", "0", "0", "0", "0", "42", "never", "never", "0", "0"
            ]
        );
    }

    /// Poll counters from the registry render in a node's status row.
    #[test]
    fn poll_counters_are_shown_in_fleet_status() {
        let mut active = idle("node-a");
        active.heartbeat_at = Some(1_699_999_995_000);
        active.poll = PollCounters {
            last_poll_at: Some(1_699_999_990_000),
            last_status: Some(PollStatus::NotModified),
            poll_count: 42,
            not_modified_count: 17,
        };
        let head = registry(3, &[active]);
        let report = render_status(&head, &FixedClock(1_700_000_000_005));

        let header = report.lines().next().expect("the report has a header");
        let fields: Vec<&str> = header.split_whitespace().collect();
        assert!(fields.contains(&"last"));
        assert!(fields.contains(&"poll"));
        assert!(fields.contains(&"status"));
        assert!(fields.contains(&"polls"));
        assert!(fields.contains(&"304s"));

        let row = report
            .lines()
            .find(|line| line.starts_with("node-a"))
            .expect("the node has a row");
        assert_eq!(
            row.split_whitespace().collect::<Vec<_>>(),
            vec![
                "node-a",
                "up",
                "5s",
                "0",
                "0",
                "0",
                "0",
                "0",
                "0",
                "10s",
                "not-modified",
                "42",
                "17"
            ]
        );
    }
}
