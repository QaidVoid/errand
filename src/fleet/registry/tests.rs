//! Tests for the fleet registry, using a filesystem and a clock in memory.

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::config::schema::FleetConfig;
use crate::fleet::registry::{
    Clock, DEPLOYMENT_FILENAME, Filesystem, HeadCounters, NodeRegistry, NodeStatus,
    PLACEMENTS_FILENAME, Placement, REGISTRY_FILENAME,
};
use crate::issues::poll::{PollCounters, PollStatus};
use crate::log::{LogFields, LogLevel, Logger};
use crate::node::protocol::{FRAME_VERSION, Frame, Limits};

#[derive(Default)]
struct State {
    files: BTreeMap<PathBuf, Vec<u8>>,
    modes: BTreeMap<PathBuf, u32>,
    directories: Vec<PathBuf>,
    renames: Vec<(PathBuf, PathBuf)>,
    removals: BTreeSet<PathBuf>,
}

#[derive(Clone, Default)]
struct FakeFiles {
    state: Arc<Mutex<State>>,
}

impl Filesystem for FakeFiles {
    fn create_dir(&self, path: &Path) -> Result<(), io::Error> {
        let parent = path.parent().unwrap_or(Path::new("."));
        self.state
            .lock()
            .unwrap()
            .directories
            .push(parent.to_path_buf());
        Ok(())
    }

    fn read(&self, path: &Path) -> Result<String, io::Error> {
        let state = self.state.lock().unwrap();
        let body = state
            .files
            .get(path)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "the file is not present"))?;
        String::from_utf8(body.clone()).map_err(|error| io::Error::other(error.to_string()))
    }

    fn write(&self, path: &Path, body: &[u8]) -> Result<(), io::Error> {
        self.state
            .lock()
            .unwrap()
            .files
            .insert(path.to_path_buf(), body.to_vec());
        Ok(())
    }

    fn exists(&self, path: &Path) -> bool {
        self.state.lock().unwrap().files.contains_key(path)
    }

    fn rename(&self, from: &Path, to: &Path) -> Result<(), io::Error> {
        let mut state = self.state.lock().unwrap();
        let body = state.files.remove(from).ok_or_else(|| {
            io::Error::new(io::ErrorKind::NotFound, "the temporary file is not present")
        })?;
        let mode = state.modes.remove(from);
        state.files.insert(to.to_path_buf(), body);
        if let Some(mode) = mode {
            state.modes.insert(to.to_path_buf(), mode);
        }
        state.renames.push((from.to_path_buf(), to.to_path_buf()));
        Ok(())
    }

    fn remove(&self, path: &Path) -> Result<(), io::Error> {
        let mut state = self.state.lock().unwrap();
        state.files.remove(path);
        state.modes.remove(path);
        state.removals.insert(path.to_path_buf());
        Ok(())
    }

    fn restrict(&self, path: &Path) -> Result<(), io::Error> {
        self.state
            .lock()
            .unwrap()
            .modes
            .insert(path.to_path_buf(), 0o600);
        Ok(())
    }
}

#[derive(Clone)]
struct FakeClock {
    now: Arc<Mutex<i64>>,
}

impl FakeClock {
    fn at(now: i64) -> Self {
        Self {
            now: Arc::new(Mutex::new(now)),
        }
    }

    fn advance(&self, by: i64) {
        *self.now.lock().unwrap() += by;
    }
}

impl Clock for FakeClock {
    fn now_ms(&self) -> i64 {
        *self.now.lock().unwrap()
    }
}

type Lines = Arc<Mutex<Vec<(LogLevel, String)>>>;

fn head_logger(lines: &Lines) -> Logger {
    let sink = Arc::clone(lines);
    Logger::new(
        LogFields::new(),
        Arc::new(move |level: LogLevel, line: &str| {
            sink.lock().unwrap().push((level, line.to_owned()));
        }),
    )
}

fn open(
    files: FakeFiles,
    clock: FakeClock,
    fleet: Option<&FleetConfig>,
    lines: &Lines,
) -> NodeRegistry {
    NodeRegistry::new(
        "/state",
        fleet,
        Box::new(files),
        Arc::new(clock),
        head_logger(lines),
    )
}

fn registry(fleet: Option<&FleetConfig>) -> (NodeRegistry, FakeFiles, FakeClock, Lines) {
    let clock = FakeClock::at(1_700_000_000_000);
    let files = FakeFiles::default();
    let lines: Lines = Arc::new(Mutex::new(Vec::new()));
    let head = open(files.clone(), clock.clone(), fleet, &lines);
    (head, files, clock, lines)
}

fn fleet(epoch: u64) -> FleetConfig {
    FleetConfig {
        nodes: Vec::new(),
        epoch,
    }
}

fn status() -> NodeStatus {
    NodeStatus {
        name: "node-a".to_owned(),
        heartbeat_at: None,
        sessions: 3,
        queue: 4,
        events_behind: 5,
        unshown: 8,
        provider429: 7,
        limits: Limits {
            max_concurrent_turns: 12,
            max_live_sessions: 13,
            max_queue_length: 14,
        },
        lost: false,
    }
}

/// A heartbeat carries every admission field from its named producer, and
/// the registry writes each one under the node that reported it.
#[test]
fn a_heartbeat_writes_every_field_from_its_producer() {
    let (mut head, _files, clock, _lines) = registry(None);
    head.load();
    let now = clock.now_ms();
    let frame = Frame::Heartbeat {
        version: FRAME_VERSION,
        node: "node-b".to_owned(),
        sessions: 21,
        queue: 22,
        events_behind: crate::node::protocol::events_behind(100, 3),
        provider_429: 24,
        limits: frame_limits(),
        models: Vec::new(),
        aliases: BTreeMap::new(),
        usage: Vec::new(),
        refresh: None,
    };
    head.record_heartbeat(&frame, 5);

    let written = head
        .nodes()
        .into_iter()
        .find(|status| status.name == "node-b")
        .expect("the node was recorded");
    assert_eq!(written.heartbeat_at, Some(now));
    assert_eq!(written.sessions, 21);
    assert_eq!(written.queue, 22);
    assert_eq!(written.events_behind, 97);
    assert_eq!(written.unshown, 5, "the head's count, not the node's");
    assert_eq!(written.provider429, 24);
    assert_eq!(written.limits, frame_limits());
}

fn frame_limits() -> Limits {
    Limits {
        max_concurrent_turns: 28,
        max_live_sessions: 29,
        max_queue_length: 30,
    }
}

/// The log's last sequence minus the applied sequence is the events behind,
/// and a head that has applied everything reports zero.
#[test]
fn events_behind_come_from_the_log_sequence() {
    assert_eq!(crate::node::protocol::events_behind(120, 20), 100);
    assert_eq!(crate::node::protocol::events_behind(20, 120), 0);
    assert_eq!(crate::node::protocol::events_behind(0, 0), 0);
}

/// Both files are written under a temporary name, restricted, then renamed.
#[test]
fn writes_are_restricted_before_the_rename_and_leave_no_temporary_file() {
    let (mut head, files, _clock, _lines) = registry(None);
    head.load();
    head.update(status());

    let state = files.state.lock().unwrap();
    let state_dir = Path::new("/state");
    let nodes = state_dir.join(REGISTRY_FILENAME);
    let deployment = state_dir.join(DEPLOYMENT_FILENAME);
    assert!(state.files.contains_key(&nodes));
    assert!(state.files.contains_key(&deployment));
    for path in [&nodes, &deployment] {
        let temporary = PathBuf::from(format!("{}.tmp", path.to_string_lossy()));
        assert!(!state.files.contains_key(&temporary));
        assert_eq!(state.modes.get(path), Some(&0o600));
        assert!(
            state
                .renames
                .iter()
                .any(|(from, to)| from == &temporary && to == path)
        );
        assert!(state.directories.iter().any(|dir| dir == state_dir));
    }
}

/// The clock is injected, so the age follows it rather than the host.
#[test]
fn heartbeat_age_follows_the_injected_clock() {
    let (mut head, _files, clock, _lines) = registry(None);
    head.load();
    head.update(status());

    assert_eq!(head.heartbeat_age_ms("node-a"), Some(0));
    clock.advance(7_500);
    assert_eq!(head.heartbeat_age_ms("node-a"), Some(7_500));
    assert_eq!(head.nodes()[0].heartbeat_age_ms(&clock), Some(7_500));
    assert_eq!(head.heartbeat_age_ms("missing"), None);
}

/// A newer clock cannot turn an age negative when a heartbeat is in the
/// future, which a clock adjustment can make it appear to be.
#[test]
fn heartbeat_age_is_saturating() {
    let (mut head, _files, clock, _lines) = registry(None);
    let mut future = status();
    future.heartbeat_at = Some(1_700_000_010_000);
    head.update(future);
    clock.advance(-20_000);

    assert_eq!(head.heartbeat_age_ms("node-a"), Some(0));
}

/// Every admission field survives a write and a reload.
#[test]
fn all_admission_fields_round_trip() {
    let (mut head, files, clock, lines) = registry(None);
    head.load();
    let mut expected = status();
    expected.heartbeat_at = Some(1_700_000_000_000);
    head.update(expected.clone());

    let mut reopened = open(files, clock, None, &lines);
    reopened.load();

    assert_eq!(reopened.nodes(), vec![expected]);
}

/// The head's own counters survive a reload, are left alone by a node's
/// heartbeat, and are written only when they change.
#[test]
fn the_heads_counters_round_trip_and_are_not_a_nodes() {
    let (mut head, files, clock, lines) = registry(None);
    head.load();
    let counters = HeadCounters {
        chat429: 6,
        identifies: 8,
        poll: PollCounters {
            last_poll_at: Some(9),
            last_status: Some(PollStatus::NotModified),
            poll_count: 10,
            not_modified_count: 11,
        },
    };
    head.record_head(counters);
    let writes = files.state.lock().unwrap().renames.len();
    head.record_head(counters);
    assert_eq!(files.state.lock().unwrap().renames.len(), writes);
    head.update(status());

    let mut reopened = open(files, clock, None, &lines);
    reopened.load();

    assert_eq!(reopened.head(), counters);
}

/// The deployment id is drawn once and read back after a restart.
#[test]
fn deployment_id_is_stable_across_a_reload() {
    let (mut head, files, clock, lines) = registry(None);
    head.load();
    let first = head.deployment_id().expect("an id was drawn").to_owned();
    assert_eq!(first.split('-').count(), 5);
    assert!(first.chars().all(|c| c.is_ascii_hexdigit() || c == '-'));

    let mut reopened = open(files.clone(), clock, None, &lines);
    reopened.load();
    assert_eq!(reopened.deployment_id(), Ok(first.as_str()));

    let stored = files
        .state
        .lock()
        .unwrap()
        .files
        .get(&Path::new("/state").join(DEPLOYMENT_FILENAME))
        .expect("the id was written")
        .clone();
    drop(files);
    let corrupt = FakeFiles::default();
    corrupt
        .state
        .lock()
        .unwrap()
        .files
        .insert(Path::new("/state").join(DEPLOYMENT_FILENAME), stored);
    let mut again = NodeRegistry::new(
        "/state",
        None,
        Box::new(corrupt),
        Arc::new(FakeClock::at(0)),
        Logger::new(LogFields::new(), Arc::new(|_, _| {})),
    );
    again.load();
    assert_eq!(again.deployment_id(), Ok(first.as_str()));
}

/// A corrupt deployment file is kept, and does not get a replacement id.
#[test]
fn corrupt_deployment_file_is_refused_without_replacing_the_id() {
    let (mut head, files, clock, lines) = registry(None);
    head.load();
    let path = Path::new("/state").join(DEPLOYMENT_FILENAME);
    files
        .state
        .lock()
        .unwrap()
        .files
        .insert(path.clone(), b"{ this is not json".to_vec());

    let mut reopened = open(files.clone(), clock, None, &lines);
    reopened.load();

    assert_eq!(
        files.state.lock().unwrap().files[&path],
        b"{ this is not json".to_vec()
    );
    assert!(lines.lock().unwrap().iter().any(|(level, line)| {
        *level == LogLevel::Error && line.contains("could not be parsed")
    }));
    assert!(reopened.deployment_id().is_err(), "no id stands in for it");

    reopened.save();
    assert_eq!(
        files.state.lock().unwrap().files[&path],
        b"{ this is not json".to_vec(),
        "a save does not replace the unreadable file"
    );
}

/// Cleanup after a failed write goes through the injected filesystem.
#[test]
fn failed_write_cleanup_uses_the_filesystem_seam() {
    struct FailWrite(FakeFiles);

    impl Filesystem for FailWrite {
        fn create_dir(&self, path: &Path) -> Result<(), io::Error> {
            self.0.create_dir(path)
        }

        fn read(&self, path: &Path) -> Result<String, io::Error> {
            self.0.read(path)
        }

        fn write(&self, _path: &Path, _body: &[u8]) -> Result<(), io::Error> {
            Err(io::Error::other("the write was refused"))
        }

        fn exists(&self, path: &Path) -> bool {
            self.0.exists(path)
        }

        fn rename(&self, from: &Path, to: &Path) -> Result<(), io::Error> {
            self.0.rename(from, to)
        }

        fn remove(&self, path: &Path) -> Result<(), io::Error> {
            self.0.remove(path)
        }

        fn restrict(&self, path: &Path) -> Result<(), io::Error> {
            self.0.restrict(path)
        }
    }

    let files = FakeFiles::default();
    let temporary = Path::new("/state").join(format!("{REGISTRY_FILENAME}.tmp"));
    files
        .state
        .lock()
        .unwrap()
        .files
        .insert(temporary.clone(), b"left behind".to_vec());
    let lines: Lines = Arc::new(Mutex::new(Vec::new()));
    let mut head = NodeRegistry::new(
        "/state",
        None,
        Box::new(FailWrite(files.clone())),
        Arc::new(FakeClock::at(0)),
        head_logger(&lines),
    );

    head.update(status());

    assert!(files.state.lock().unwrap().removals.contains(&temporary));
    assert!(!files.state.lock().unwrap().files.contains_key(&temporary));
    assert!(lines.lock().unwrap().iter().any(|(level, line)| {
        *level == LogLevel::Warn && line.contains("fleet state could not be written")
    }));
}

/// The configured epoch wins, even over one written in an older file.
#[test]
fn epoch_from_the_fleet_section_is_reported_unchanged() {
    let (mut head, files, clock, lines) = registry(Some(&fleet(42)));
    head.load();
    head.update(status());

    let path = NodeRegistry::path_for("/state");
    let mut stored: serde_json::Value =
        serde_json::from_slice(&files.state.lock().unwrap().files[&path]).expect("valid JSON");
    stored["epoch"] = serde_json::json!(999);
    files
        .state
        .lock()
        .unwrap()
        .files
        .insert(path, stored.to_string().into_bytes());

    let mut reopened = open(files, clock, Some(&fleet(42)), &lines);
    reopened.load();
    assert_eq!(reopened.epoch(), 42);
    assert_eq!(reopened.nodes().len(), 1);

    let (mut none, _files, _clock, _lines) = registry(None);
    none.load();
    assert_eq!(none.epoch(), crate::config::schema::defaults::FLEET_EPOCH);
}

/// An unreadable state leaves an empty registry and says so.
#[test]
fn malformed_state_is_reported_and_does_not_stop_the_head() {
    let (_head, files, clock, lines) = registry(None);
    files.state.lock().unwrap().files.insert(
        NodeRegistry::path_for("/state"),
        b"{ this is not json".to_vec(),
    );

    let mut reopened = open(files, clock, None, &lines);
    reopened.load();

    assert!(reopened.nodes().is_empty());
    assert!(lines.lock().unwrap().iter().any(|(level, line)| {
        *level == LogLevel::Warn && line.contains("fleet registry could not be parsed")
    }));
}

/// The host clock is only read through the injected trait's production type;
/// a test never needs a real clock to measure a heartbeat age.
#[test]
fn system_clock_reads_the_host() {
    let before = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("the host clock is after the epoch")
        .as_millis();
    let now = crate::fleet::registry::SystemClock.now_ms();
    let after = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("the host clock is after the epoch")
        .as_millis();
    assert!(
        before <= u128::try_from(now).expect("a positive clock")
            && u128::try_from(now).expect("a positive clock") <= after
    );
}

/// A read that must not give the state an identity draws none: with no id
/// kept, it says so and writes nothing, while a startup read draws and keeps
/// one that the plain read then finds.
#[test]
fn only_a_startup_read_draws_a_deployment_id() {
    let state = tempfile::tempdir().expect("a temporary directory");
    let dir = state.path().display().to_string();
    let log = Logger::new(LogFields::new(), Arc::new(|_, _| {}));

    let missing = NodeRegistry::existing_deployment_id(&dir, &log);
    assert!(missing.is_err(), "{missing:?}");
    assert!(!state.path().join(DEPLOYMENT_FILENAME).exists());

    let drawn = NodeRegistry::deployment_id_for(&dir, &log).expect("an id is drawn");
    assert_eq!(NodeRegistry::existing_deployment_id(&dir, &log), Ok(drawn));
}

/// A dropped link marks the node lost without forgetting what it last
/// reported, and the node's next heartbeat clears the mark.
#[test]
fn a_lost_node_keeps_its_report_until_a_heartbeat_clears_it() {
    let (mut head, _files, _clock, _lines) = registry(None);
    head.load();
    head.update(status());
    head.mark_lost("node-a");
    head.mark_lost("node-unknown");

    let nodes = head.nodes();
    assert_eq!(nodes.len(), 1, "an unknown node is not invented");
    assert!(nodes[0].lost);
    assert_eq!(nodes[0].sessions, 3);

    head.record_heartbeat(
        &Frame::Heartbeat {
            version: FRAME_VERSION,
            node: "node-a".to_owned(),
            sessions: 1,
            queue: 0,
            events_behind: 0,
            provider_429: 0,
            limits: frame_limits(),
            models: Vec::new(),
            aliases: BTreeMap::new(),
            usage: Vec::new(),
            refresh: None,
        },
        0,
    );
    assert!(!head.nodes()[0].lost);
}

/// A head's placements survive a reload, are written owner-only, and are
/// not written again when nothing changed.
#[test]
fn placements_round_trip_and_are_written_only_on_change() {
    let (mut head, files, clock, lines) = registry(None);
    head.load();
    let kept = BTreeMap::from([(
        "thread-1".to_owned(),
        Placement {
            node: "build-1".to_owned(),
            applied: 7,
        },
    )]);
    head.keep_placements(kept.clone());
    let path = Path::new("/state").join(PLACEMENTS_FILENAME);
    let renames = |files: &FakeFiles| {
        files
            .state
            .lock()
            .unwrap()
            .renames
            .iter()
            .filter(|(_, to)| to == &path)
            .count()
    };
    assert_eq!(renames(&files), 1);
    assert_eq!(files.state.lock().unwrap().modes.get(&path), Some(&0o600));

    head.keep_placements(kept.clone());
    assert_eq!(renames(&files), 1, "an unchanged map is not written again");

    let mut again = open(files.clone(), clock, None, &lines);
    again.load();
    assert_eq!(again.placements(), &kept);
}

/// An unreadable placements file is reported and kept, not replaced.
#[test]
fn an_unparseable_placements_file_is_reported_and_left_alone() {
    let (mut head, files, _clock, lines) = registry(None);
    let path = Path::new("/state").join(PLACEMENTS_FILENAME);
    files
        .state
        .lock()
        .unwrap()
        .files
        .insert(path.clone(), b"not json".to_vec());

    head.load();

    assert!(head.placements().is_empty());
    assert!(
        lines
            .lock()
            .unwrap()
            .iter()
            .any(|(_, line)| line.contains("placements could not be parsed"))
    );
    assert_eq!(
        files.state.lock().unwrap().files.get(&path),
        Some(&b"not json".to_vec())
    );
}
