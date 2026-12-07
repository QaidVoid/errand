//! What a head knows about its nodes, kept on disk beside the thread index.
//!
//! A fleet report has to answer with every node down, so the head reads this
//! registry instead of asking the nodes. Each node's last heartbeat is kept
//! here with its work counters and the limits it advertises. The configured
//! epoch stays authoritative: a file written by a previous process cannot
//! make the head report a different version of the node list.
//!
//! The deployment id is generated here and kept in the same state directory,
//! so every process that reads this state knows which deployment its sandboxes
//! belong to. The node each thread runs on is kept here too, with the last
//! sequence the head showed for it, so a restarted head picks its threads up
//! where it left them. Every file uses the owner-only temp-and-rename write the thread
//! index uses, and both the filesystem and the clock are injected so the
//! registry's tests need neither a real disk nor a real clock.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::config::schema::FleetConfig;
use crate::issues::poll::PollCounters;
use crate::log::{LogValue, Logger, fields};
use crate::node::protocol::{Frame, Limits};

/// Filename of the fleet registry inside the daemon's state directory.
pub const REGISTRY_FILENAME: &str = "nodes.json";

/// Filename of the durable deployment id inside the state directory.
pub const DEPLOYMENT_FILENAME: &str = "deployment.json";

/// Filename of the head's thread placements inside the state directory.
pub const PLACEMENTS_FILENAME: &str = "placements.json";

/// Where one thread's session runs, and how far the head has shown it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Placement {
    /// The node the session runs on.
    pub node: String,
    /// The last event sequence the head showed in the thread.
    pub applied: u64,
}

/// Reads and writes bytes where the fleet state is kept.
///
/// Injected so tests need no filesystem. The production adapter in [`disk`]
/// restricts the temporary file before renaming it into place.
pub trait Filesystem: Send + Sync {
    /// Creates the parent directory of a path.
    ///
    /// # Errors
    ///
    /// Returns the filesystem error when the directory cannot be created.
    fn create_dir(&self, path: &Path) -> Result<(), std::io::Error>;
    /// Reads a path as text, or reports it does not exist.
    ///
    /// # Errors
    ///
    /// Returns the filesystem error when the path cannot be read.
    fn read(&self, path: &Path) -> Result<String, std::io::Error>;
    /// Writes bytes to a path, replacing what was there.
    ///
    /// # Errors
    ///
    /// Returns the filesystem error when the bytes cannot be written.
    fn write(&self, path: &Path, body: &[u8]) -> Result<(), std::io::Error>;
    /// Whether a path exists.
    fn exists(&self, path: &Path) -> bool;
    /// Renames one path over another.
    ///
    /// # Errors
    ///
    /// Returns the filesystem error when the rename cannot be made.
    fn rename(&self, from: &Path, to: &Path) -> Result<(), std::io::Error>;
    /// Removes a path.
    ///
    /// # Errors
    ///
    /// Returns the filesystem error when the path cannot be removed.
    fn remove(&self, path: &Path) -> Result<(), std::io::Error>;
    /// Restricts a path to its owner.
    ///
    /// # Errors
    ///
    /// Returns the filesystem error when the mode cannot be set.
    fn restrict(&self, path: &Path) -> Result<(), std::io::Error>;
}

/// Where current time comes from, for the age of a heartbeat.
pub trait Clock: Send + Sync + 'static {
    /// Milliseconds since the epoch.
    fn now_ms(&self) -> i64;
}

/// The clock the running daemon uses.
pub struct SystemClock;

impl Clock for SystemClock {
    fn now_ms(&self) -> i64 {
        crate::log::now_ms()
    }
}

/// The identity this deployment gives to its sandboxes.
///
/// The id is drawn once and kept on disk, so a restart does not relabel the
/// sandboxes it owns. It is a local identifier, not a universally unique
/// identifier: sixteen random bytes written as grouped lowercase hex, with no
/// version or variant bits and no meaning beyond this deployment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Deployment {
    /// The durable id, as grouped hex.
    pub id: String,
}

impl Deployment {
    /// Draws a new id from the system random source.
    pub fn fresh() -> Self {
        let mut bytes = [0_u8; 16];
        getrandom::fill(&mut bytes).expect("the system random source answers");
        let mut hex = String::with_capacity(bytes.len() * 2);
        for byte in bytes {
            use std::fmt::Write as _;
            let _ = write!(hex, "{byte:02x}");
        }
        let id = format!(
            "{}-{}-{}-{}-{}",
            &hex[0..8],
            &hex[8..12],
            &hex[12..16],
            &hex[16..20],
            &hex[20..32]
        );
        Self { id }
    }
}

/// The deployment file's contents.
fn deployment_body(deployment: &Deployment) -> Vec<u8> {
    format!(
        "{}\n",
        serde_json::to_string_pretty(deployment).expect("a deployment id serializes")
    )
    .into_bytes()
}

/// What one node last reported, and when it reported it.
///
/// Every field here is read by a later producer or by fleet status. Keeping
/// them together in one record means a heartbeat can replace a node's state
/// in a single write, without leaving an old counter beside a new limit.
#[allow(
    dead_code,
    reason = "the producers and the fleet status reader arrive in later work"
)]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NodeStatus {
    /// The node's configured name, which keys the registry.
    pub name: String,
    /// When the last heartbeat arrived, in milliseconds since the epoch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub heartbeat_at: Option<i64>,
    /// Sessions running on the node.
    #[serde(default)]
    pub sessions: u32,
    /// Prompts waiting on the node.
    #[serde(default)]
    pub queue: u32,
    /// Logged events the node has not yet sent the head.
    #[serde(default)]
    pub events_behind: u64,
    /// Events the head received from this node and has not yet delivered to
    /// their threads. It keeps climbing while a thread is stuck.
    #[serde(default)]
    pub unshown: u64,
    /// Provider rate-limit responses counted on the node.
    #[serde(default)]
    pub provider429: u64,
    /// The admission bounds the node advertises.
    pub limits: Limits,
    /// Whether the head's link to the node dropped and has not come back.
    #[serde(default)]
    pub lost: bool,
}

/// What the head itself has counted: chat 429s, gateway identifies, and the
/// forge poll. These belong to the head, not to any node, so they are kept
/// once beside the nodes rather than in each node's report.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HeadCounters {
    /// Chat 429 responses the head's budget observed.
    #[serde(default)]
    pub chat429: u64,
    /// Gateway identifies the head made.
    #[serde(default)]
    pub identifies: u64,
    /// What the forge poll has done.
    #[serde(default = "poll_counts::empty", with = "poll_counts")]
    pub poll: PollCounters,
}

impl NodeStatus {
    /// A configured node before its first report, with the limits it was
    /// configured with.
    #[must_use]
    pub fn unheard(name: &str, limits: &crate::config::schema::LimitsConfig) -> Self {
        Self {
            name: name.to_owned(),
            heartbeat_at: None,
            sessions: 0,
            queue: 0,
            events_behind: 0,
            unshown: 0,
            provider429: 0,
            limits: Limits {
                max_concurrent_turns: limits.max_concurrent_turns,
                max_live_sessions: limits.max_live_sessions,
                max_queue_length: limits.max_queue_length,
            },
            lost: false,
        }
    }

    /// How long ago the node's last heartbeat arrived, or none if it has
    /// never sent one.
    #[must_use]
    pub fn heartbeat_age_ms(&self, clock: &dyn Clock) -> Option<u64> {
        self.heartbeat_at
            .map(|at| clock.now_ms().saturating_sub(at).max(0).cast_unsigned())
    }
}

/// The forge poll counters as a JSON object, with a plain status name.
mod poll_counts {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    use crate::issues::poll::{PollCounters, PollStatus};

    #[derive(Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Stored {
        last_poll_at: Option<i64>,
        last_status: Option<StoredStatus>,
        poll_count: u64,
        not_modified_count: u64,
    }

    #[derive(Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    enum StoredStatus {
        Changed,
        NotModified,
    }

    /// Counters for a node that has never reported a poll.
    pub(super) fn empty() -> PollCounters {
        PollCounters {
            last_poll_at: None,
            last_status: None,
            poll_count: 0,
            not_modified_count: 0,
        }
    }

    /// Writes the poll counters into their stored shape.
    pub(super) fn serialize<S: Serializer>(
        counters: &PollCounters,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        Stored {
            last_poll_at: counters.last_poll_at,
            last_status: counters.last_status.map(|status| match status {
                PollStatus::Changed => StoredStatus::Changed,
                PollStatus::NotModified => StoredStatus::NotModified,
            }),
            poll_count: counters.poll_count,
            not_modified_count: counters.not_modified_count,
        }
        .serialize(serializer)
    }

    /// Reads the poll counters from their stored shape.
    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<PollCounters, D::Error> {
        let stored = Stored::deserialize(deserializer)?;
        Ok(PollCounters {
            last_poll_at: stored.last_poll_at,
            last_status: stored.last_status.map(|status| match status {
                StoredStatus::Changed => PollStatus::Changed,
                StoredStatus::NotModified => PollStatus::NotModified,
            }),
            poll_count: stored.poll_count,
            not_modified_count: stored.not_modified_count,
        })
    }
}

/// The document written to `nodes.json`.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct StoredRegistry {
    #[serde(default)]
    epoch: u64,
    #[serde(default)]
    nodes: Vec<NodeStatus>,
    #[serde(default)]
    head: HeadCounters,
}

/// A head's local view of the fleet and its deployment identity.
pub struct NodeRegistry {
    path: PathBuf,
    deployment_path: PathBuf,
    placements_path: PathBuf,
    fs: Box<dyn Filesystem>,
    clock: Arc<dyn Clock>,
    log: Logger,
    epoch: u64,
    nodes: BTreeMap<String, NodeStatus>,
    /// Every configured node as it stands before it has reported, so a node
    /// never heard from is still listed.
    configured: Vec<NodeStatus>,
    head: HeadCounters,
    /// The id this deployment's sandboxes carry, or why it could not be
    /// read.
    deployment: Result<Deployment, String>,
    placements: BTreeMap<String, Placement>,
}

impl NodeRegistry {
    /// Opens the registry in a state directory.
    ///
    /// The epoch comes from the fleet section and is never taken from a file.
    /// Call [`load`](Self::load) before reading anything from the registry.
    pub fn new(
        state_dir: &str,
        fleet: Option<&FleetConfig>,
        fs: Box<dyn Filesystem>,
        clock: Arc<dyn Clock>,
        log: Logger,
    ) -> Self {
        Self {
            path: Path::new(state_dir).join(REGISTRY_FILENAME),
            deployment_path: Path::new(state_dir).join(DEPLOYMENT_FILENAME),
            placements_path: Path::new(state_dir).join(PLACEMENTS_FILENAME),
            fs,
            clock,
            log,
            epoch: fleet.map_or(crate::config::schema::defaults::FLEET_EPOCH, |fleet| {
                fleet.epoch
            }),
            nodes: BTreeMap::new(),
            configured: fleet.map_or_else(Vec::new, |fleet| {
                fleet
                    .nodes
                    .iter()
                    .map(|node| NodeStatus::unheard(&node.name, &node.limits))
                    .collect()
            }),
            head: HeadCounters::default(),
            deployment: Err("the deployment id has not been read yet".to_owned()),
            placements: BTreeMap::new(),
        }
    }

    /// The path of the node registry inside a state directory.
    #[allow(
        dead_code,
        reason = "reported by fleet status and read by this module's tests"
    )]
    #[must_use]
    pub fn path_for(state_dir: &str) -> PathBuf {
        Path::new(state_dir).join(REGISTRY_FILENAME)
    }

    /// The durable deployment id kept in a state directory, drawn and kept
    /// now when there is none.
    ///
    /// Used at launch so every sandbox carries the id its deployment owns.
    ///
    /// # Errors
    ///
    /// Says why when the kept id cannot be read or parsed, or a new one
    /// cannot be written. The file is left as it is: replacing it would give
    /// this deployment's sandboxes to another identity.
    pub fn deployment_id_for(state_dir: &str, log: &Logger) -> Result<String, String> {
        let mut registry = Self::on_disk(state_dir, log);
        registry.read_deployment(true);
        registry
            .deployment_id()
            .map(str::to_owned)
            .map_err(str::to_owned)
    }

    /// The deployment id already kept in a state directory, without drawing
    /// one, for a command that must not give the state a new identity.
    ///
    /// # Errors
    ///
    /// Says why when there is no kept id, or it cannot be read or parsed.
    pub fn existing_deployment_id(state_dir: &str, log: &Logger) -> Result<String, String> {
        let mut registry = Self::on_disk(state_dir, log);
        registry.read_deployment(false);
        registry
            .deployment_id()
            .map(str::to_owned)
            .map_err(str::to_owned)
    }

    fn on_disk(state_dir: &str, log: &Logger) -> Self {
        let clock: Arc<dyn Clock> = Arc::new(SystemClock);
        Self::new(state_dir, None, Box::new(disk::Disk), clock, log.clone())
    }

    /// Reads the registry and the deployment id from their files.
    ///
    /// A deployment id is drawn only when no file is present, and is written
    /// at once so a later process does not give the same state a different
    /// identity. A file that is present but cannot be read or parsed is kept
    /// and reported, and no id is used in its place: replacing it would
    /// silently relabel the sandboxes that belong to this deployment. An
    /// absent or unreadable registry leaves an empty node list.
    pub fn load(&mut self) {
        self.nodes.clear();
        self.head = HeadCounters::default();
        self.load_placements();
        self.read_deployment(true);

        let text = match self.fs.read(&self.path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
            Err(error) => {
                self.warn("the fleet registry could not be read", &error.to_string());
                return;
            }
        };
        match serde_json::from_str::<StoredRegistry>(&text) {
            Ok(stored) => {
                self.head = stored.head;
                for status in stored.nodes {
                    self.nodes.insert(status.name.clone(), status);
                }
            }
            Err(error) => self.warn("the fleet registry could not be parsed", &error.to_string()),
        }
    }

    /// Reads the deployment id, drawing and keeping one when `draw` is set
    /// and there is no file.
    fn read_deployment(&mut self, draw: bool) {
        let shown = self.deployment_path.display().to_string();
        self.deployment = match self.fs.read(&self.deployment_path) {
            Ok(text) => serde_json::from_str::<Deployment>(&text).map_err(|error| {
                format!("the deployment id in {shown} could not be parsed: {error}")
            }),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound && draw => {
                let fresh = Deployment::fresh();
                if self.write(&self.deployment_path, &deployment_body(&fresh)) {
                    Ok(fresh)
                } else {
                    Err(format!(
                        "a new deployment id could not be written to {shown}"
                    ))
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Err(format!(
                "no deployment id is kept at {shown}; start the daemon once so it draws one"
            )),
            Err(error) => Err(format!(
                "the deployment id in {shown} could not be read: {error}"
            )),
        };
        if let Err(why) = &self.deployment {
            self.error("the deployment id is not usable", why);
        }
    }

    /// The node each thread runs on, as last kept.
    #[must_use]
    pub fn placements(&self) -> &BTreeMap<String, Placement> {
        &self.placements
    }

    /// Keeps the head's placements, writing them only when they changed.
    pub fn keep_placements(&mut self, placements: BTreeMap<String, Placement>) {
        if placements == self.placements {
            return;
        }
        self.placements = placements;
        let body = format!(
            "{}\n",
            serde_json::to_string_pretty(&self.placements).unwrap_or_default()
        );
        self.write(&self.placements_path, body.as_bytes());
    }

    /// Reads the placements file, leaving none when it is absent.
    ///
    /// A file that cannot be read or parsed is reported and left in place,
    /// and the head starts with no threads: the sessions keep running on
    /// their nodes, but their threads are not answered until it is fixed.
    fn load_placements(&mut self) {
        self.placements.clear();
        let text = match self.fs.read(&self.placements_path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
            Err(error) => {
                self.error(
                    "the thread placements could not be read",
                    &error.to_string(),
                );
                return;
            }
        };
        match serde_json::from_str(&text) {
            Ok(placements) => self.placements = placements,
            Err(error) => {
                self.error(
                    "the thread placements could not be parsed",
                    &error.to_string(),
                );
            }
        }
    }

    /// Writes both files under temporary names and renames them into place.
    ///
    /// A deployment id that could not be read is not written, so the file
    /// that held it is left for the operator to repair.
    pub fn save(&self) {
        self.save_nodes();
        if let Ok(deployment) = &self.deployment {
            self.write(&self.deployment_path, &deployment_body(deployment));
        }
    }

    /// What the head last recorded of its own counters.
    #[must_use]
    pub fn head(&self) -> HeadCounters {
        self.head
    }

    /// Keeps the head's own counters, writing them only when they changed.
    pub fn record_head(&mut self, counters: HeadCounters) {
        if counters == self.head {
            return;
        }
        self.head = counters;
        self.save_nodes();
    }

    /// Records the status a node reported in a heartbeat.
    ///
    /// Every field has a named producer: the node counts sessions and queue,
    /// the sequenced log gives the events behind, the provider counter gives
    /// the provider 429s, and the head counts what it has not yet shown and
    /// passes that in. The head's other counters are not part of a node's
    /// report; see [`record_head`](Self::record_head). The heartbeat time comes from the injected clock,
    /// because the frame carries no time of its own. A frame from a node the
    /// registry does not know is recorded under its reported name.
    pub fn record_heartbeat(&mut self, frame: &Frame, unshown: u64) {
        let Frame::Heartbeat {
            node,
            sessions,
            queue,
            events_behind,
            provider_429,
            limits,
            ..
        } = frame
        else {
            self.warn("a non-heartbeat frame was offered as a heartbeat", "");
            return;
        };
        let status = NodeStatus {
            name: node.clone(),
            heartbeat_at: Some(self.clock.now_ms()),
            sessions: *sessions,
            queue: *queue,
            events_behind: *events_behind,
            unshown,
            provider429: *provider_429,
            limits: *limits,
            lost: false,
        };
        self.update(status);
    }

    /// Records that the head's link to a node dropped.
    ///
    /// The node's last report is kept, so status still shows what it was
    /// carrying. The next heartbeat clears the mark.
    pub fn mark_lost(&mut self, name: &str) {
        let Some(status) = self.nodes.get_mut(name) else {
            return;
        };
        status.lost = true;
        self.save_nodes();
    }

    /// Records a node's latest status and writes the registry.
    ///
    /// A status with no heartbeat time is stamped with the injected clock, so
    /// a producer does not have to know what time it is.
    pub fn update(&mut self, mut status: NodeStatus) {
        if status.heartbeat_at.is_none() {
            status.heartbeat_at = Some(self.clock.now_ms());
        }
        self.nodes.insert(status.name.clone(), status);
        self.save_nodes();
    }

    /// Every node's last status, in name order. A configured node that has
    /// never reported is listed with no heartbeat and zero counters.
    #[must_use]
    pub fn nodes(&self) -> Vec<NodeStatus> {
        let mut all = self.nodes.clone();
        for node in &self.configured {
            all.entry(node.name.clone()).or_insert_with(|| node.clone());
        }
        all.into_values().collect()
    }

    /// The age of a node's last heartbeat in the injected clock, if it has
    /// sent one.
    #[allow(dead_code, reason = "read by this module's tests")]
    #[must_use]
    pub fn heartbeat_age_ms(&self, name: &str) -> Option<u64> {
        self.nodes
            .get(name)
            .and_then(|status| status.heartbeat_age_ms(self.clock.as_ref()))
    }

    /// The authoritative epoch from the fleet configuration.
    #[must_use]
    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    /// The id this deployment gives to its sandboxes.
    ///
    /// # Errors
    ///
    /// Says why the kept id could not be read.
    pub fn deployment_id(&self) -> Result<&str, &str> {
        self.deployment
            .as_ref()
            .map(|deployment| deployment.id.as_str())
            .map_err(String::as_str)
    }

    fn save_nodes(&self) {
        let stored = StoredRegistry {
            epoch: self.epoch,
            nodes: self.nodes.values().cloned().collect(),
            head: self.head,
        };
        let body = format!(
            "{}\n",
            serde_json::to_string_pretty(&stored).unwrap_or_default()
        );
        self.write(&self.path, body.as_bytes());
    }

    /// Writes a file under a temporary name and renames it into place, and
    /// says whether it was written.
    fn write(&self, path: &Path, body: &[u8]) -> bool {
        let temporary = PathBuf::from(format!("{}.tmp", path.to_string_lossy()));
        let written = self
            .fs
            .create_dir(path)
            .and_then(|()| self.fs.write(&temporary, body))
            .and_then(|()| self.fs.restrict(&temporary))
            .and_then(|()| self.fs.rename(&temporary, path));
        if let Err(error) = written {
            self.warn("the fleet state could not be written", &error.to_string());
            if self.fs.exists(&temporary) {
                let _ = self.fs.remove(&temporary);
            }
            return false;
        }
        true
    }

    fn warn(&self, message: &str, detail: &str) {
        self.log.warn(
            message,
            &fields([("detail", LogValue::from(detail.to_owned()))]),
        );
    }

    fn error(&self, message: &str, detail: &str) {
        self.log.error(
            message,
            &fields([("detail", LogValue::from(detail.to_owned()))]),
        );
    }
}

/// Fleet storage on the local filesystem.
pub mod disk {
    use super::Filesystem;
    use std::path::Path;

    /// The filesystem adapter used by the running daemon.
    pub struct Disk;

    impl Filesystem for Disk {
        fn create_dir(&self, path: &Path) -> Result<(), std::io::Error> {
            let parent = path.parent().unwrap_or(Path::new("."));
            std::fs::create_dir_all(parent)
        }

        fn read(&self, path: &Path) -> Result<String, std::io::Error> {
            std::fs::read_to_string(path)
        }

        fn write(&self, path: &Path, body: &[u8]) -> Result<(), std::io::Error> {
            std::fs::write(path, body)
        }

        fn exists(&self, path: &Path) -> bool {
            path.exists()
        }

        fn rename(&self, from: &Path, to: &Path) -> Result<(), std::io::Error> {
            std::fs::rename(from, to)
        }

        fn remove(&self, path: &Path) -> Result<(), std::io::Error> {
            std::fs::remove_file(path)
        }

        fn restrict(&self, path: &Path) -> Result<(), std::io::Error> {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            }
            #[cfg(not(unix))]
            {
                let _ = path;
                Ok(())
            }
        }
    }
}

#[cfg(test)]
mod tests;
