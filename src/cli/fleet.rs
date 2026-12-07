//! Reporting the fleet from the head's local registry, without asking nodes.
//!
//! Every read comes from the registry the head keeps on disk, so the report
//! still answers when no node is reachable. A node that has never sent a
//! heartbeat is shown as down with an age of `never` rather than omitted:
//! the configured list is the fleet the operator expects to see.

use crate::fleet::registry::{Clock, HeadCounters, NodeRegistry};
use crate::issues::poll::{PollCounters, PollStatus};

/// The last poll's outcome, or `never` before the first one.
fn poll_status(status: Option<PollStatus>) -> &'static str {
    match status {
        Some(PollStatus::Changed) => "changed",
        Some(PollStatus::NotModified) => "not-modified",
        None => "never",
    }
}

/// Formats the head's own counters as the line that follows the nodes.
fn head_line(counters: HeadCounters, clock: &dyn Clock) -> String {
    let poll: PollCounters = counters.poll;
    let last_poll = poll
        .last_poll_at
        .map(|at| clock.now_ms().saturating_sub(at).max(0).cast_unsigned());
    format!(
        "head  chat429 {}  identifies {}  last poll {}  poll status {}  polls {}  304s {}",
        counters.chat429,
        counters.identifies,
        age(last_poll),
        poll_status(poll.last_status),
        poll.poll_count,
        poll.not_modified_count,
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
/// The result has one row per recorded node, then a line with the head's own
/// counters, then a line naming the authoritative epoch and this deployment's
/// id. It is pure: no node is
/// contacted, no clock other than the one given is read, and the registry is
/// not changed. A node with no heartbeat is reported as down with age
/// `never` and the counters it has recorded, which are zero until one is.
/// The head line counts chat 429s and gateway identifies, and says how long
/// ago the last forge poll finished, what it answered, and how many polls
/// and unchanged answers there have been.
#[must_use]
pub fn render_status(registry: &NodeRegistry, clock: &dyn Clock) -> String {
    let mut lines = vec![
        "node          state        age  sessions  queue   log behind      unshown  provider429"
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
            "{:<12}  {:<7}  {:>7}  {:>8}  {:>5}  {:>11}  {:>11}  {:>11}",
            status.name,
            state,
            age(heartbeat_age),
            status.sessions,
            status.queue,
            status.events_behind,
            status.unshown,
            status.provider429,
        ));
    }
    lines.push(head_line(registry.head(), clock));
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
        Clock, DEPLOYMENT_FILENAME, Filesystem, HeadCounters, NodeRegistry, NodeStatus,
        REGISTRY_FILENAME,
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
            events_behind: 0,
            unshown: 0,
            provider429: 0,
            limits: Limits {
                max_concurrent_turns: 0,
                max_live_sessions: 0,
                max_queue_length: 0,
            },
            lost: false,
        }
    }

    fn registry(epoch: u64, nodes: &[NodeStatus]) -> NodeRegistry {
        registry_with(epoch, nodes, HeadCounters::default())
    }

    fn registry_with(epoch: u64, nodes: &[NodeStatus], counters: HeadCounters) -> NodeRegistry {
        let document =
            serde_json::json!({ "epoch": epoch, "nodes": nodes, "head": counters }).to_string();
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
            .filter(|line| !line.starts_with("epoch ") && !line.starts_with("head "))
            .map(|line| line.split_whitespace().collect())
            .collect();

        assert_eq!(rows.len(), 3);
        for (row, name) in rows.iter().zip(["node-a", "node-b", "node-c"]) {
            assert_eq!(row, &vec![name, "down", "never", "0", "0", "0", "0", "0"]);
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
        active.events_behind = 512;
        active.unshown = 9;
        active.provider429 = 7;
        let head = registry(9, &[active]);
        let report = render_status(&head, &FixedClock(1_700_000_007_000));

        let row = report
            .lines()
            .find(|line| line.starts_with("node-a"))
            .expect("the node has a row");
        assert_eq!(
            row.split_whitespace().collect::<Vec<_>>(),
            vec!["node-a", "up", "7s", "3", "4", "512", "9", "7"]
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

    /// The head's own counters are shown once, on their own line, and are
    /// not repeated as zeros in every node's row.
    #[test]
    fn the_heads_counters_are_shown_once() {
        let mut active = idle("node-a");
        active.heartbeat_at = Some(1_699_999_995_000);
        active.provider429 = 4;
        let counters = HeadCounters {
            chat429: 13,
            identifies: 42,
            poll: PollCounters {
                last_poll_at: Some(1_699_999_990_000),
                last_status: Some(PollStatus::NotModified),
                poll_count: 42,
                not_modified_count: 17,
            },
        };
        let head = registry_with(3, &[active, idle("node-b")], counters);
        let report = render_status(&head, &FixedClock(1_700_000_000_005));

        let row = report
            .lines()
            .find(|line| line.starts_with("node-a"))
            .expect("the node has a row");
        assert_eq!(
            row.split_whitespace().collect::<Vec<_>>(),
            vec!["node-a", "up", "5s", "0", "0", "0", "0", "4"]
        );
        let heads: Vec<&str> = report
            .lines()
            .filter(|line| line.starts_with("head "))
            .collect();
        assert_eq!(
            heads,
            [
                "head  chat429 13  identifies 42  last poll 10s  poll status not-modified  polls 42  304s 17"
            ]
        );
    }
}
