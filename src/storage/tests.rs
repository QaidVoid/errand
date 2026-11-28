//! Tests for the root plan and the containment rules a path is judged by.

use std::collections::BTreeMap;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use tempfile::TempDir;

use super::{
    PAIR_RESERVE_BYTES, Pair, Plan, RootProbe, RootStat, SHARED_STATE_RESERVE_BYTES, SystemProbe,
};
use crate::config::schema::Config;
use crate::config::validate::validate_config;
use crate::session::registry::ThreadRecord;

const PRIMARY_PROJECT: &str = "/srv/primary/projects";
const PRIMARY_STATE: &str = "/srv/primary/state";
const EXTRA_PROJECT: &str = "/srv/extra/projects";
const EXTRA_STATE: &str = "/srv/extra/state";
const OTHER_PROJECT: &str = "/srv/other/projects";
const OTHER_STATE: &str = "/srv/other/state";
const STATE_DEVICE_PROJECT: &str = "/srv/state-device/projects";
const STATE_DEVICE_STATE: &str = "/srv/state-device/state";
const ROOT_DEVICE: u64 = 1;

/// A probe that answers from values a test configures by path.
#[derive(Debug, Default)]
struct FakeProbe {
    stats: BTreeMap<String, RootStat>,
    calls: Arc<Mutex<Vec<String>>>,
}

impl FakeProbe {
    fn new() -> Self {
        Self::default()
    }

    fn with(mut self, path: &str, stat: RootStat) -> Self {
        self.stats.insert(path.to_owned(), stat);
        self
    }

    fn calls(&self) -> Vec<String> {
        self.calls.lock().expect("the call log lock").clone()
    }
}

impl RootProbe for FakeProbe {
    fn stat(&self, path: &str) -> std::io::Result<RootStat> {
        self.calls
            .lock()
            .expect("the call log lock")
            .push(path.to_owned());
        self.stats.get(path).copied().ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::NotFound, format!("no stat for {path}"))
        })
    }
}

fn configuration(project_root: &str, state_dir: &str, extra: &[(&str, &str)]) -> Config {
    let extra: Vec<(&str, &str, bool)> = extra
        .iter()
        .map(|(project_root, state_dir)| (*project_root, *state_dir, false))
        .collect();
    configuration_with(project_root, state_dir, false, &extra)
}

fn configuration_with(
    project_root: &str,
    state_dir: &str,
    primary_draining: bool,
    extra: &[(&str, &str, bool)],
) -> Config {
    let roots: Vec<Value> = extra
        .iter()
        .map(|(project_root, state_dir, draining)| {
            json!({
                "projectRoot": project_root,
                "stateDir": state_dir,
                "draining": draining,
            })
        })
        .collect();
    let mut raw = json!({
        "chat": {
            "token": "a.token.value",
            "channelId": "111222333444555666",
            "allowedUserIds": ["777888999000111222"],
        },
        "agent": {
            "provider": "anthropic",
            "providers": {
                "anthropic": {
                    "credentialName": "ANTHROPIC_API_KEY",
                    "credential": "secret-value",
                },
            },
        },
        "projectRoot": project_root,
        "stateDir": state_dir,
    });
    if !extra.is_empty() || primary_draining {
        raw["storage"] = json!({
            "primaryDraining": primary_draining,
            "roots": roots,
        });
    }
    validate_config(&raw).expect("a valid configuration")
}

fn plan_of(config: &Config) -> Plan {
    plan_with(config, &[])
}

fn plan_with(config: &Config, stats: &[(&str, RootStat)]) -> Plan {
    let probe = stats.iter().fold(FakeProbe::new(), |probe, (path, stat)| {
        probe.with(path, *stat)
    });
    Plan::new(config, Arc::new(probe))
}

fn plan_logged(config: &Config, stats: &[(&str, RootStat)]) -> (Plan, Arc<FakeProbe>) {
    let probe = stats.iter().fold(FakeProbe::new(), |probe, (path, stat)| {
        probe.with(path, *stat)
    });
    let probe = Arc::new(probe);
    let root_probe: Arc<dyn RootProbe> = probe.clone();
    (Plan::new(config, root_probe), probe)
}

fn stat(dev: u64, free: u64) -> RootStat {
    RootStat {
        dev,
        free,
        is_dir: true,
    }
}

fn not_a_directory(dev: u64, free: u64) -> RootStat {
    RootStat {
        dev,
        free,
        is_dir: false,
    }
}

fn text(path: &Path) -> String {
    path.to_str().expect("a UTF-8 path").to_owned()
}

fn make(path: &Path) {
    std::fs::create_dir_all(path).expect("a directory");
}

fn record(
    session_id: &str,
    state_dir: &str,
    project_name: &str,
    project_path: &str,
) -> ThreadRecord {
    ThreadRecord {
        thread_id: format!("thread-{session_id}"),
        session_id: session_id.to_owned(),
        state_dir: state_dir.to_owned(),
        project_name: project_name.to_owned(),
        project_path: project_path.to_owned(),
        owner_id: String::new(),
        guests: Vec::new(),
        provider: None,
        model: None,
        subagent: None,
        stopped: false,
        updated_at: 0,
    }
}

fn temp_on_device(dev: u64) -> Option<TempDir> {
    let mut candidates = Vec::new();
    if let Some(parent) = std::env::current_exe()
        .ok()
        .and_then(|path| path.parent().map(Path::to_path_buf))
    {
        candidates.push(parent);
    }
    candidates.push(std::env::temp_dir());
    candidates.push(std::path::PathBuf::from("/var/tmp"));
    for candidate in candidates {
        let Ok(dir) = tempfile::Builder::new()
            .prefix("storage-system-probe")
            .tempdir_in(&candidate)
        else {
            continue;
        };
        let Ok(metadata) = std::fs::metadata(dir.path()) else {
            continue;
        };
        if metadata.dev() == dev {
            return Some(dir);
        }
    }
    None
}

fn expected_free(path: &Path) -> u64 {
    let statvfs = nix::sys::statvfs::statvfs(path).expect("a statvfs result");
    let free = u128::from(statvfs.fragment_size()) * u128::from(statvfs.blocks_available());
    u64::try_from(free).unwrap_or(u64::MAX)
}

// Other tests create and remove temporary directories on the same filesystem
// while this samples, so allow some drift and retry until the samples agree.
fn matching_stat(path: &Path) -> RootStat {
    const SLACK: u64 = 1024 * 1024;
    for _ in 0..100 {
        let stat = SystemProbe.stat(&text(path)).expect("a system probe stat");
        if stat.free.abs_diff(expected_free(path)) <= SLACK {
            return stat;
        }
    }
    panic!(
        "the probe free space did not agree with statvfs at {}",
        path.display()
    );
}

#[test]
fn the_plan_reads_the_primary_pair_and_the_extras() {
    let config = configuration(
        "/srv/primary/projects",
        "/srv/primary/state",
        &[("/srv/extra/projects", "/srv/extra/state")],
    );
    let plan = plan_of(&config);
    let pairs: Vec<&Pair> = plan.pairs().collect();

    assert!(plan.has_storage());
    assert_eq!(pairs.len(), 2);
    assert!(pairs[0].primary);
    assert_eq!(pairs[0].project_root, "/srv/primary/projects");
    assert_eq!(pairs[0].state_dir, "/srv/primary/state");
    assert!(!pairs[1].primary);
    assert_eq!(pairs[1].project_root, "/srv/extra/projects");
    assert_eq!(pairs[1].state_dir, "/srv/extra/state");
    assert_eq!(plan.primary(), pairs[0]);

    let single = configuration("/srv/primary/projects", "/srv/primary/state", &[]);
    let single = plan_of(&single);
    assert!(!single.has_storage());
    assert_eq!(single.pairs().count(), 1);
}

#[test]
fn a_sibling_prefix_is_not_inside_a_project_root() {
    let dir = TempDir::new().expect("a temp directory");
    let root = dir.path().join("projects");
    let sibling = dir.path().join("projects-old");
    let state = dir.path().join("state");
    make(&root);
    make(&sibling);
    make(&state);

    let plan = plan_of(&configuration(&text(&root), &text(&state), &[]));
    let inside = text(&sibling.join("session"));

    assert!(!plan.contains_project(&inside));
    assert_eq!(plan.pair_for_project(&inside), None);
}

#[test]
fn a_parent_escape_is_refused() {
    let dir = TempDir::new().expect("a temp directory");
    let root = dir.path().join("projects");
    let state = dir.path().join("state");
    let outside = dir.path().join("outside");
    make(&root);
    make(&state);
    make(&outside);

    let plan = plan_of(&configuration(&text(&root), &text(&state), &[]));
    let escape = text(&root.join("../outside/session"));

    assert!(!plan.contains_project(&escape));
    assert_eq!(plan.pair_for_project(&escape), None);
}

#[test]
fn a_symlink_into_another_root_is_resolved_to_that_root() {
    let dir = TempDir::new().expect("a temp directory");
    let primary_project = dir.path().join("primary");
    let primary_state = dir.path().join("primary-state");
    let extra_project = dir.path().join("extra");
    let extra_state = dir.path().join("extra-state");
    make(&primary_project);
    make(&primary_state);
    make(&extra_project);
    make(&extra_state);
    make(&extra_project.join("session"));
    std::os::unix::fs::symlink(&extra_project, primary_project.join("link")).expect("a symlink");

    let plan = plan_of(&configuration(
        &text(&primary_project),
        &text(&primary_state),
        &[(&text(&extra_project), &text(&extra_state))],
    ));
    let through_link = text(&primary_project.join("link/session"));

    assert!(plan.contains_project(&through_link));
    let pair = plan
        .pair_for_project(&through_link)
        .expect("the extra pair contains the resolved path");
    assert!(!pair.primary);
    assert_eq!(pair.project_root, text(&extra_project));

    let missing_through_link = text(&primary_project.join("link/missing"));
    let pair = plan
        .pair_for_project(&missing_through_link)
        .expect("the existing part of the path resolves through the link");
    assert!(!pair.primary);
    assert_eq!(pair.project_root, text(&extra_project));
}

#[test]
fn a_missing_path_is_resolved_lexically() {
    let dir = TempDir::new().expect("a temp directory");
    let root = dir.path().join("projects");
    let state = dir.path().join("state");
    make(&root);
    make(&state);

    let plan = plan_of(&configuration(&text(&root), &text(&state), &[]));

    assert!(plan.contains_project(&text(&root.join("missing/deeper"))));
    assert!(plan.contains_project(&text(&root.join("missing/../session"))));
    assert!(!plan.contains_project(&text(&root.join("missing/../../outside"))));
    assert_eq!(
        plan.pair_for_project(&text(&root.join("missing"))),
        Some(plan.primary())
    );
    assert!(plan.contains_state(&text(&state.join("missing"))));
}

#[test]
fn a_dangling_symlink_outside_a_root_is_refused() {
    let dir = TempDir::new().expect("a temp directory");
    let root = dir.path().join("projects");
    let state = dir.path().join("state");
    let elsewhere = dir.path().join("elsewhere");
    make(&root);
    make(&state);
    std::os::unix::fs::symlink(&elsewhere, root.join("dangling")).expect("a symlink");

    let plan = plan_of(&configuration(&text(&root), &text(&state), &[]));
    let through = text(&root.join("dangling/session"));

    assert!(!plan.contains_project(&through));
    assert_eq!(plan.pair_for_project(&through), None);
    assert!(!plan.contains_project(&text(&root.join("dangling"))));
    assert_eq!(plan.pair_for_project(&text(&root.join("dangling"))), None);
}

#[test]
fn a_dangling_symlink_inside_a_root_is_accepted() {
    let dir = TempDir::new().expect("a temp directory");
    let root = dir.path().join("projects");
    let state = dir.path().join("state");
    make(&root);
    make(&state);
    std::os::unix::fs::symlink(root.join("target"), root.join("inward")).expect("a symlink");

    let plan = plan_of(&configuration(&text(&root), &text(&state), &[]));
    let through = text(&root.join("inward/session"));

    assert!(plan.contains_project(&through));
    assert_eq!(plan.pair_for_project(&through), Some(plan.primary()));
}

#[test]
fn pair_for_project_finds_the_pair_that_contains_a_path() {
    let dir = TempDir::new().expect("a temp directory");
    let primary_project = dir.path().join("primary");
    let primary_state = dir.path().join("primary-state");
    let extra_project = dir.path().join("extra");
    let extra_state = dir.path().join("extra-state");
    let elsewhere = dir.path().join("elsewhere");
    make(&primary_project);
    make(&primary_state);
    make(&extra_project);
    make(&extra_state);
    make(&elsewhere);

    let plan = plan_of(&configuration(
        &text(&primary_project),
        &text(&primary_state),
        &[(&text(&extra_project), &text(&extra_state))],
    ));
    let project_path = text(&extra_project.join("session"));
    let state_path = text(&extra_state.join("session"));

    let pair = plan
        .pair_for_project(&project_path)
        .expect("the extra project root contains the path");
    assert_eq!(pair.project_root, text(&extra_project));
    assert_eq!(plan.pair_for_paths(&state_path, &project_path), Some(pair));
    assert!(plan.contains_state(&state_path));
    assert!(!plan.contains_state(&project_path));
    assert_eq!(
        plan.pair_for_project(&text(&elsewhere.join("session"))),
        None
    );
    assert_eq!(
        plan.pair_for_paths(&state_path, &text(&elsewhere.join("session"))),
        None
    );
}

#[test]
fn the_fake_probe_reports_configured_stats() {
    let probe = FakeProbe::new().with(
        "/srv/extra",
        RootStat {
            dev: 7,
            free: 42,
            is_dir: true,
        },
    );

    assert_eq!(
        probe.stat("/srv/extra").expect("a configured root"),
        RootStat {
            dev: 7,
            free: 42,
            is_dir: true,
        }
    );
    assert!(probe.stat("/srv/missing").is_err());
}

#[test]
fn the_reserves_are_256_mib() {
    assert_eq!(PAIR_RESERVE_BYTES, 256 * 1024 * 1024);
    assert_eq!(SHARED_STATE_RESERVE_BYTES, 256 * 1024 * 1024);
}

#[test]
fn each_root_is_probed_once_per_placement() {
    let config = configuration_with(
        PRIMARY_PROJECT,
        PRIMARY_STATE,
        false,
        &[
            (EXTRA_PROJECT, EXTRA_STATE, true),
            (OTHER_PROJECT, OTHER_STATE, false),
        ],
    );
    let (plan, probe) = plan_logged(
        &config,
        &[
            ("/", stat(ROOT_DEVICE, 0)),
            (PRIMARY_PROJECT, stat(10, PAIR_RESERVE_BYTES + 10)),
            (PRIMARY_STATE, stat(10, SHARED_STATE_RESERVE_BYTES + 10)),
            (EXTRA_PROJECT, stat(2, PAIR_RESERVE_BYTES + 10)),
            (EXTRA_STATE, stat(2, PAIR_RESERVE_BYTES + 10)),
            (OTHER_PROJECT, stat(3, PAIR_RESERVE_BYTES + 10)),
            (OTHER_STATE, stat(3, PAIR_RESERVE_BYTES + 10)),
        ],
    );

    plan.place(&config, 0).expect("a pair has room");
    let calls = probe.calls();

    assert_eq!(calls.len(), 7);
    for path in [
        "/",
        PRIMARY_PROJECT,
        PRIMARY_STATE,
        EXTRA_PROJECT,
        EXTRA_STATE,
        OTHER_PROJECT,
        OTHER_STATE,
    ] {
        assert_eq!(
            calls.iter().filter(|call| call.as_str() == path).count(),
            1,
            "expected one probe of {path}"
        );
    }
}

#[test]
fn placement_without_storage_returns_the_primary_without_probing() {
    let config = configuration(PRIMARY_PROJECT, PRIMARY_STATE, &[]);
    let plan = plan_with(&config, &[]);

    let placed = plan
        .place(&config, 0)
        .expect("the primary pair is returned without a probe");
    assert_eq!(placed, plan.primary());
}

#[test]
fn a_plan_without_storage_ignores_live_storage_and_probes_nothing() {
    let config = configuration(PRIMARY_PROJECT, PRIMARY_STATE, &[]);
    let live = configuration_with(
        PRIMARY_PROJECT,
        PRIMARY_STATE,
        false,
        &[(EXTRA_PROJECT, EXTRA_STATE, false)],
    );
    let (plan, probe) = plan_logged(&config, &[]);

    let placed = plan
        .place(&live, 0)
        .expect("the primary pair is returned without a probe");
    assert_eq!(placed, plan.primary());
    assert!(probe.calls().is_empty());
}

#[test]
fn placement_picks_the_extra_with_the_most_free_space() {
    let config = configuration_with(
        PRIMARY_PROJECT,
        PRIMARY_STATE,
        false,
        &[
            (EXTRA_PROJECT, EXTRA_STATE, false),
            (OTHER_PROJECT, OTHER_STATE, false),
        ],
    );
    let plan = plan_with(
        &config,
        &[
            ("/", stat(ROOT_DEVICE, 0)),
            (PRIMARY_PROJECT, stat(10, 100)),
            (PRIMARY_STATE, stat(10, SHARED_STATE_RESERVE_BYTES + 1)),
            (EXTRA_PROJECT, stat(2, PAIR_RESERVE_BYTES + 10)),
            (EXTRA_STATE, stat(2, PAIR_RESERVE_BYTES + 10)),
            (OTHER_PROJECT, stat(3, PAIR_RESERVE_BYTES + 20)),
            (OTHER_STATE, stat(3, PAIR_RESERVE_BYTES + 20)),
        ],
    );

    let placed = plan.place(&config, 0).expect("an extra pair has room");
    assert_eq!(placed.project_root, OTHER_PROJECT);
}

#[test]
fn the_free_space_of_a_pair_is_the_smaller_of_its_two_roots() {
    let config = configuration_with(
        PRIMARY_PROJECT,
        PRIMARY_STATE,
        true,
        &[(EXTRA_PROJECT, EXTRA_STATE, false)],
    );
    let state_free = PAIR_RESERVE_BYTES - 1;
    let plan = plan_with(
        &config,
        &[
            ("/", stat(ROOT_DEVICE, 0)),
            (PRIMARY_PROJECT, stat(10, PAIR_RESERVE_BYTES + 1000)),
            (PRIMARY_STATE, stat(10, SHARED_STATE_RESERVE_BYTES + 1000)),
            (EXTRA_PROJECT, stat(2, PAIR_RESERVE_BYTES + 100)),
            (EXTRA_STATE, stat(2, state_free)),
        ],
    );

    let message = plan
        .place(&config, 0)
        .expect_err("the extra state root is below the reserve");
    assert!(message.contains(EXTRA_STATE));
    assert!(message.contains(&state_free.to_string()));
    assert!(message.contains("needs"));
}

#[test]
fn a_draining_extra_is_not_selected() {
    let config = configuration_with(
        PRIMARY_PROJECT,
        PRIMARY_STATE,
        false,
        &[
            (EXTRA_PROJECT, EXTRA_STATE, true),
            (OTHER_PROJECT, OTHER_STATE, false),
        ],
    );
    let plan = plan_with(
        &config,
        &[
            ("/", stat(ROOT_DEVICE, 0)),
            (PRIMARY_PROJECT, stat(10, PAIR_RESERVE_BYTES + 5)),
            (PRIMARY_STATE, stat(10, SHARED_STATE_RESERVE_BYTES + 5)),
            (EXTRA_PROJECT, stat(2, PAIR_RESERVE_BYTES + 100)),
            (EXTRA_STATE, stat(2, PAIR_RESERVE_BYTES + 100)),
            (OTHER_PROJECT, stat(3, PAIR_RESERVE_BYTES + 10)),
            (OTHER_STATE, stat(3, PAIR_RESERVE_BYTES + 10)),
        ],
    );

    let placed = plan.place(&config, 0).expect("the other extra has room");
    assert_eq!(placed.project_root, OTHER_PROJECT);
}

#[test]
fn a_draining_primary_is_not_selected() {
    let config = configuration_with(
        PRIMARY_PROJECT,
        PRIMARY_STATE,
        true,
        &[(EXTRA_PROJECT, EXTRA_STATE, false)],
    );
    let plan = plan_with(
        &config,
        &[
            ("/", stat(ROOT_DEVICE, 0)),
            (PRIMARY_PROJECT, stat(10, PAIR_RESERVE_BYTES + 1000)),
            (PRIMARY_STATE, stat(10, SHARED_STATE_RESERVE_BYTES + 1000)),
            (EXTRA_PROJECT, stat(2, PAIR_RESERVE_BYTES + 10)),
            (EXTRA_STATE, stat(2, PAIR_RESERVE_BYTES + 10)),
        ],
    );

    let placed = plan.place(&config, 0).expect("the extra has room");
    assert_eq!(placed.project_root, EXTRA_PROJECT);
}

#[test]
fn a_draining_primary_reserves_both_of_its_devices() {
    let config = configuration_with(
        PRIMARY_PROJECT,
        PRIMARY_STATE,
        true,
        &[
            (EXTRA_PROJECT, EXTRA_STATE, false),
            (STATE_DEVICE_PROJECT, STATE_DEVICE_STATE, false),
            (OTHER_PROJECT, OTHER_STATE, false),
        ],
    );
    let plan = plan_with(
        &config,
        &[
            ("/", stat(ROOT_DEVICE, 0)),
            (PRIMARY_PROJECT, stat(2, PAIR_RESERVE_BYTES + 5000)),
            (PRIMARY_STATE, stat(3, SHARED_STATE_RESERVE_BYTES + 1)),
            (EXTRA_PROJECT, stat(2, PAIR_RESERVE_BYTES + 1000)),
            (EXTRA_STATE, stat(2, PAIR_RESERVE_BYTES + 1000)),
            (STATE_DEVICE_PROJECT, stat(3, PAIR_RESERVE_BYTES + 100)),
            (STATE_DEVICE_STATE, stat(3, PAIR_RESERVE_BYTES + 100)),
            (OTHER_PROJECT, stat(4, PAIR_RESERVE_BYTES + 10)),
            (OTHER_STATE, stat(4, PAIR_RESERVE_BYTES + 10)),
        ],
    );

    let placed = plan.place(&config, 0).expect("the device-4 extra has room");
    assert_eq!(placed.project_root, OTHER_PROJECT);
    assert_eq!(placed.state_dir, OTHER_STATE);
}

#[test]
fn an_unavailable_root_is_skipped_and_named_in_the_refusal() {
    let config = configuration_with(
        PRIMARY_PROJECT,
        PRIMARY_STATE,
        true,
        &[(EXTRA_PROJECT, EXTRA_STATE, false)],
    );
    let plan = plan_with(
        &config,
        &[
            ("/", stat(ROOT_DEVICE, 0)),
            (PRIMARY_PROJECT, stat(10, 0)),
            (PRIMARY_STATE, stat(10, SHARED_STATE_RESERVE_BYTES + 1)),
            (EXTRA_PROJECT, stat(2, PAIR_RESERVE_BYTES + 10)),
        ],
    );

    let message = plan
        .place(&config, 0)
        .expect_err("the extra state root is unavailable");
    assert!(message.contains(EXTRA_PROJECT));
    assert!(message.contains(EXTRA_STATE));
    assert!(message.contains("unavailable"));
    assert!(message.contains("no stat for"));
    assert!(message.contains("free space unknown"));
}

#[test]
fn an_extra_root_on_the_root_filesystem_is_skipped() {
    let config = configuration_with(
        PRIMARY_PROJECT,
        PRIMARY_STATE,
        true,
        &[(EXTRA_PROJECT, EXTRA_STATE, false)],
    );
    let plan = plan_with(
        &config,
        &[
            ("/", stat(ROOT_DEVICE, 0)),
            (PRIMARY_PROJECT, stat(10, 0)),
            (PRIMARY_STATE, stat(10, SHARED_STATE_RESERVE_BYTES + 1)),
            (EXTRA_PROJECT, stat(ROOT_DEVICE, PAIR_RESERVE_BYTES + 10)),
            (EXTRA_STATE, stat(ROOT_DEVICE, PAIR_RESERVE_BYTES + 10)),
        ],
    );

    let message = plan
        .place(&config, 0)
        .expect_err("a root on the root filesystem is refused");
    assert!(message.contains(EXTRA_PROJECT));
    assert!(message.contains(EXTRA_STATE));
    assert!(message.contains("root filesystem"));
}

#[test]
fn an_extra_pair_split_across_devices_is_skipped() {
    let config = configuration_with(
        PRIMARY_PROJECT,
        PRIMARY_STATE,
        true,
        &[(EXTRA_PROJECT, EXTRA_STATE, false)],
    );
    let plan = plan_with(
        &config,
        &[
            ("/", stat(ROOT_DEVICE, 0)),
            (PRIMARY_PROJECT, stat(10, 0)),
            (PRIMARY_STATE, stat(10, SHARED_STATE_RESERVE_BYTES + 1)),
            (EXTRA_PROJECT, stat(2, PAIR_RESERVE_BYTES + 10)),
            (EXTRA_STATE, stat(3, PAIR_RESERVE_BYTES + 10)),
        ],
    );

    let message = plan
        .place(&config, 0)
        .expect_err("a split extra pair is refused");
    assert!(message.contains(EXTRA_PROJECT));
    assert!(message.contains(EXTRA_STATE));
    assert!(message.contains("different devices"));
}

#[test]
fn two_extras_on_one_device_leave_the_second_unselected() {
    let config = configuration_with(
        PRIMARY_PROJECT,
        PRIMARY_STATE,
        false,
        &[
            (EXTRA_PROJECT, EXTRA_STATE, false),
            (OTHER_PROJECT, OTHER_STATE, false),
        ],
    );
    let plan = plan_with(
        &config,
        &[
            ("/", stat(ROOT_DEVICE, 0)),
            (PRIMARY_PROJECT, stat(10, 100)),
            (PRIMARY_STATE, stat(10, SHARED_STATE_RESERVE_BYTES + 1)),
            (EXTRA_PROJECT, stat(2, PAIR_RESERVE_BYTES + 10)),
            (EXTRA_STATE, stat(2, PAIR_RESERVE_BYTES + 10)),
            (OTHER_PROJECT, stat(2, PAIR_RESERVE_BYTES + 20)),
            (OTHER_STATE, stat(2, PAIR_RESERVE_BYTES + 20)),
        ],
    );

    let placed = plan.place(&config, 0).expect("the first extra has room");
    assert_eq!(placed.project_root, EXTRA_PROJECT);
}

#[test]
fn a_pair_sharing_a_skipped_pairs_device_is_named_in_the_refusal() {
    let config = configuration_with(
        PRIMARY_PROJECT,
        PRIMARY_STATE,
        true,
        &[
            (EXTRA_PROJECT, EXTRA_STATE, false),
            (OTHER_PROJECT, OTHER_STATE, false),
        ],
    );
    let first_free = PAIR_RESERVE_BYTES - 10;
    let second_free = PAIR_RESERVE_BYTES + 20;
    let plan = plan_with(
        &config,
        &[
            ("/", stat(ROOT_DEVICE, 0)),
            (PRIMARY_PROJECT, stat(10, 0)),
            (PRIMARY_STATE, stat(10, SHARED_STATE_RESERVE_BYTES + 1)),
            (EXTRA_PROJECT, stat(2, first_free)),
            (EXTRA_STATE, stat(2, first_free)),
            (OTHER_PROJECT, stat(2, second_free)),
            (OTHER_STATE, stat(2, second_free)),
        ],
    );

    let message = plan
        .place(&config, 0)
        .expect_err("the second extra shares a device with the first");
    assert!(message.contains(OTHER_PROJECT));
    assert!(message.contains(OTHER_STATE));
    assert!(message.contains(&second_free.to_string()));
    assert!(message.contains("shares a device"));
}

#[test]
fn a_draining_pair_still_reserves_its_devices() {
    let config = configuration_with(
        PRIMARY_PROJECT,
        PRIMARY_STATE,
        true,
        &[
            (EXTRA_PROJECT, EXTRA_STATE, true),
            (OTHER_PROJECT, OTHER_STATE, false),
        ],
    );
    let plan = plan_with(
        &config,
        &[
            ("/", stat(ROOT_DEVICE, 0)),
            (PRIMARY_PROJECT, stat(10, 0)),
            (PRIMARY_STATE, stat(10, SHARED_STATE_RESERVE_BYTES + 1)),
            (EXTRA_PROJECT, stat(2, PAIR_RESERVE_BYTES + 100)),
            (EXTRA_STATE, stat(2, PAIR_RESERVE_BYTES + 100)),
            (OTHER_PROJECT, stat(2, PAIR_RESERVE_BYTES + 1000)),
            (OTHER_STATE, stat(2, PAIR_RESERVE_BYTES + 1000)),
        ],
    );

    let message = plan
        .place(&config, 0)
        .expect_err("the second extra shares the draining pair's device");
    assert!(message.contains(OTHER_PROJECT));
    assert!(message.contains("shares a device"));
}

#[test]
fn an_extra_sharing_a_device_with_the_split_primary_is_not_selected() {
    let config = configuration_with(
        PRIMARY_PROJECT,
        PRIMARY_STATE,
        false,
        &[
            (EXTRA_PROJECT, EXTRA_STATE, false),
            (STATE_DEVICE_PROJECT, STATE_DEVICE_STATE, false),
            (OTHER_PROJECT, OTHER_STATE, false),
        ],
    );
    let plan = plan_with(
        &config,
        &[
            ("/", stat(ROOT_DEVICE, 0)),
            (PRIMARY_PROJECT, stat(2, 100)),
            (PRIMARY_STATE, stat(3, SHARED_STATE_RESERVE_BYTES + 1)),
            (EXTRA_PROJECT, stat(2, PAIR_RESERVE_BYTES + 100)),
            (EXTRA_STATE, stat(2, PAIR_RESERVE_BYTES + 100)),
            (STATE_DEVICE_PROJECT, stat(3, PAIR_RESERVE_BYTES + 100)),
            (STATE_DEVICE_STATE, stat(3, PAIR_RESERVE_BYTES + 100)),
            (OTHER_PROJECT, stat(4, PAIR_RESERVE_BYTES + 10)),
            (OTHER_STATE, stat(4, PAIR_RESERVE_BYTES + 10)),
        ],
    );

    let placed = plan.place(&config, 0).expect("the other extra has room");
    assert_eq!(placed.project_root, OTHER_PROJECT);
}

#[test]
fn the_primary_is_exempt_from_the_device_checks_when_split() {
    let config = configuration_with(
        PRIMARY_PROJECT,
        PRIMARY_STATE,
        false,
        &[(EXTRA_PROJECT, EXTRA_STATE, false)],
    );
    let plan = plan_with(
        &config,
        &[
            ("/", stat(ROOT_DEVICE, 0)),
            (PRIMARY_PROJECT, stat(2, PAIR_RESERVE_BYTES + 100)),
            (PRIMARY_STATE, stat(3, PAIR_RESERVE_BYTES + 100)),
            (EXTRA_PROJECT, stat(4, PAIR_RESERVE_BYTES + 10)),
            (EXTRA_STATE, stat(4, PAIR_RESERVE_BYTES + 10)),
        ],
    );

    let placed = plan
        .place(&config, 0)
        .expect("the split primary pair is a candidate");
    assert_eq!(placed, plan.primary());
}

#[test]
fn the_primary_is_exempt_from_the_root_filesystem_check() {
    let config = configuration_with(
        PRIMARY_PROJECT,
        PRIMARY_STATE,
        false,
        &[(EXTRA_PROJECT, EXTRA_STATE, false)],
    );
    let plan = plan_with(
        &config,
        &[
            ("/", stat(ROOT_DEVICE, 0)),
            (PRIMARY_PROJECT, stat(ROOT_DEVICE, PAIR_RESERVE_BYTES + 100)),
            (PRIMARY_STATE, stat(ROOT_DEVICE, PAIR_RESERVE_BYTES + 100)),
            (EXTRA_PROJECT, stat(4, PAIR_RESERVE_BYTES + 10)),
            (EXTRA_STATE, stat(4, PAIR_RESERVE_BYTES + 10)),
        ],
    );

    let placed = plan
        .place(&config, 0)
        .expect("the primary pair is a candidate on the root filesystem");
    assert_eq!(placed, plan.primary());
}

#[test]
fn no_space_refuses_and_names_each_pair_and_its_free_space() {
    let config = configuration_with(
        PRIMARY_PROJECT,
        PRIMARY_STATE,
        false,
        &[(EXTRA_PROJECT, EXTRA_STATE, false)],
    );
    let primary_free = PAIR_RESERVE_BYTES - 10;
    let extra_free = PAIR_RESERVE_BYTES - 20;
    let plan = plan_with(
        &config,
        &[
            ("/", stat(ROOT_DEVICE, 0)),
            (PRIMARY_PROJECT, stat(10, primary_free)),
            (PRIMARY_STATE, stat(10, SHARED_STATE_RESERVE_BYTES + 1)),
            (EXTRA_PROJECT, stat(2, extra_free)),
            (EXTRA_STATE, stat(2, extra_free)),
        ],
    );

    let message = plan
        .place(&config, 0)
        .expect_err("neither pair has the reserve");
    assert!(message.contains(PRIMARY_PROJECT));
    assert!(message.contains(PRIMARY_STATE));
    assert!(message.contains(EXTRA_PROJECT));
    assert!(message.contains(EXTRA_STATE));
    assert!(message.contains(&primary_free.to_string()));
    assert!(message.contains(&extra_free.to_string()));
    assert!(message.contains("needs"));
    assert!(!message.contains("shared primary state"));
}

#[test]
fn the_shared_reserve_refuses_even_when_an_extra_has_room() {
    let config = configuration_with(
        PRIMARY_PROJECT,
        PRIMARY_STATE,
        false,
        &[(EXTRA_PROJECT, EXTRA_STATE, false)],
    );
    let primary_state_free = SHARED_STATE_RESERVE_BYTES - 1;
    let plan = plan_with(
        &config,
        &[
            ("/", stat(ROOT_DEVICE, 0)),
            (PRIMARY_PROJECT, stat(10, PAIR_RESERVE_BYTES + 100)),
            (PRIMARY_STATE, stat(10, primary_state_free)),
            (EXTRA_PROJECT, stat(2, PAIR_RESERVE_BYTES + 100)),
            (EXTRA_STATE, stat(2, PAIR_RESERVE_BYTES + 100)),
        ],
    );

    let message = plan
        .place(&config, 0)
        .expect_err("the shared reserve is not met");
    assert!(message.contains(PRIMARY_STATE));
    assert!(message.contains("shared primary state"));
    assert!(message.contains(&primary_state_free.to_string()));
}

#[test]
fn the_shared_reserve_accepts_exactly_the_reserve() {
    let config = configuration_with(
        PRIMARY_PROJECT,
        PRIMARY_STATE,
        true,
        &[(EXTRA_PROJECT, EXTRA_STATE, false)],
    );
    let plan = plan_with(
        &config,
        &[
            ("/", stat(ROOT_DEVICE, 0)),
            (PRIMARY_PROJECT, stat(10, 0)),
            (PRIMARY_STATE, stat(10, SHARED_STATE_RESERVE_BYTES)),
            (EXTRA_PROJECT, stat(2, PAIR_RESERVE_BYTES + 100)),
            (EXTRA_STATE, stat(2, PAIR_RESERVE_BYTES + 100)),
        ],
    );

    let placed = plan
        .place(&config, 0)
        .expect("the exact shared reserve is enough");
    assert_eq!(placed.project_root, EXTRA_PROJECT);
}

#[test]
fn the_shared_reserve_refuses_when_the_primary_state_root_is_unusable() {
    let config = configuration_with(
        PRIMARY_PROJECT,
        PRIMARY_STATE,
        false,
        &[(EXTRA_PROJECT, EXTRA_STATE, false)],
    );

    let missing = plan_with(
        &config,
        &[
            ("/", stat(ROOT_DEVICE, 0)),
            (PRIMARY_PROJECT, stat(10, PAIR_RESERVE_BYTES + 100)),
            (EXTRA_PROJECT, stat(2, PAIR_RESERVE_BYTES + 100)),
            (EXTRA_STATE, stat(2, PAIR_RESERVE_BYTES + 100)),
        ],
    );
    let message = missing
        .place(&config, 0)
        .expect_err("the primary state root is unavailable");
    assert!(message.contains(PRIMARY_STATE));
    assert!(message.contains("no stat for"));
    assert!(message.contains("shared primary state"));

    let not_dir = plan_with(
        &config,
        &[
            ("/", stat(ROOT_DEVICE, 0)),
            (PRIMARY_PROJECT, stat(10, PAIR_RESERVE_BYTES + 100)),
            (
                PRIMARY_STATE,
                not_a_directory(10, SHARED_STATE_RESERVE_BYTES + 100),
            ),
            (EXTRA_PROJECT, stat(2, PAIR_RESERVE_BYTES + 100)),
            (EXTRA_STATE, stat(2, PAIR_RESERVE_BYTES + 100)),
        ],
    );
    let message = not_dir
        .place(&config, 0)
        .expect_err("the primary state root is not a directory");
    assert!(message.contains(PRIMARY_STATE));
    assert!(message.contains("not a directory"));
    assert!(message.contains("shared primary state"));
}

#[test]
fn a_draining_primary_still_needs_the_shared_state_reserve() {
    let config = configuration_with(
        PRIMARY_PROJECT,
        PRIMARY_STATE,
        true,
        &[(EXTRA_PROJECT, EXTRA_STATE, false)],
    );
    let primary_state_free = SHARED_STATE_RESERVE_BYTES - 1;
    let plan = plan_with(
        &config,
        &[
            ("/", stat(ROOT_DEVICE, 0)),
            (PRIMARY_PROJECT, stat(10, 0)),
            (PRIMARY_STATE, stat(10, primary_state_free)),
            (EXTRA_PROJECT, stat(2, PAIR_RESERVE_BYTES + 100)),
            (EXTRA_STATE, stat(2, PAIR_RESERVE_BYTES + 100)),
        ],
    );

    let message = plan
        .place(&config, 0)
        .expect_err("the shared reserve is not met while the primary drains");
    assert!(message.contains(PRIMARY_STATE));
    assert!(message.contains(&primary_state_free.to_string()));
    assert!(message.contains("shared primary state"));
}

#[test]
fn a_storage_section_without_extras_still_needs_the_shared_state_reserve() {
    let config = configuration_with(PRIMARY_PROJECT, PRIMARY_STATE, true, &[]);
    let primary_state_free = SHARED_STATE_RESERVE_BYTES - 1;
    let plan = plan_with(
        &config,
        &[
            (PRIMARY_PROJECT, stat(10, 0)),
            (PRIMARY_STATE, stat(10, primary_state_free)),
        ],
    );

    let message = plan
        .place(&config, 0)
        .expect_err("the shared reserve is not met without an extra root");
    assert!(message.contains(PRIMARY_STATE));
    assert!(message.contains("shared primary state"));
}

#[test]
fn a_zero_budget_needs_exactly_the_pair_reserve() {
    let config = configuration_with(
        PRIMARY_PROJECT,
        PRIMARY_STATE,
        true,
        &[(EXTRA_PROJECT, EXTRA_STATE, false)],
    );

    let at = plan_with(
        &config,
        &[
            ("/", stat(ROOT_DEVICE, 0)),
            (PRIMARY_PROJECT, stat(10, 0)),
            (PRIMARY_STATE, stat(10, SHARED_STATE_RESERVE_BYTES + 1)),
            (EXTRA_PROJECT, stat(2, PAIR_RESERVE_BYTES)),
            (EXTRA_STATE, stat(2, PAIR_RESERVE_BYTES)),
        ],
    );
    let placed = at.place(&config, 0).expect("exactly the reserve is enough");
    assert_eq!(placed.project_root, EXTRA_PROJECT);

    let below = plan_with(
        &config,
        &[
            ("/", stat(ROOT_DEVICE, 0)),
            (PRIMARY_PROJECT, stat(10, 0)),
            (PRIMARY_STATE, stat(10, SHARED_STATE_RESERVE_BYTES + 1)),
            (EXTRA_PROJECT, stat(2, PAIR_RESERVE_BYTES - 1)),
            (EXTRA_STATE, stat(2, PAIR_RESERVE_BYTES - 1)),
        ],
    );
    let message = below
        .place(&config, 0)
        .expect_err("one byte short is refused");
    assert!(message.contains(EXTRA_PROJECT));
    assert!(message.contains(&(PAIR_RESERVE_BYTES - 1).to_string()));
    assert!(message.contains("needs"));
}

#[test]
fn a_nonzero_budget_is_added_to_the_pair_reserve() {
    let config = configuration_with(
        PRIMARY_PROJECT,
        PRIMARY_STATE,
        true,
        &[(EXTRA_PROJECT, EXTRA_STATE, false)],
    );
    let budget = 4096;

    let at = plan_with(
        &config,
        &[
            ("/", stat(ROOT_DEVICE, 0)),
            (PRIMARY_PROJECT, stat(10, 0)),
            (PRIMARY_STATE, stat(10, SHARED_STATE_RESERVE_BYTES + 1)),
            (EXTRA_PROJECT, stat(2, PAIR_RESERVE_BYTES + budget)),
            (EXTRA_STATE, stat(2, PAIR_RESERVE_BYTES + budget)),
        ],
    );
    let placed = at
        .place(&config, budget)
        .expect("the reserve plus the budget is enough");
    assert_eq!(placed.project_root, EXTRA_PROJECT);

    let below = plan_with(
        &config,
        &[
            ("/", stat(ROOT_DEVICE, 0)),
            (PRIMARY_PROJECT, stat(10, 0)),
            (PRIMARY_STATE, stat(10, SHARED_STATE_RESERVE_BYTES + 1)),
            (EXTRA_PROJECT, stat(2, PAIR_RESERVE_BYTES + budget - 1)),
            (EXTRA_STATE, stat(2, PAIR_RESERVE_BYTES + budget - 1)),
        ],
    );
    let message = below
        .place(&config, budget)
        .expect_err("one byte short is refused");
    assert!(message.contains(EXTRA_PROJECT));
    assert!(message.contains(&(PAIR_RESERVE_BYTES + budget - 1).to_string()));
    assert!(message.contains("needs"));
}

#[test]
fn the_required_free_space_saturates_at_the_maximum_budget() {
    let config = configuration_with(
        PRIMARY_PROJECT,
        PRIMARY_STATE,
        true,
        &[(EXTRA_PROJECT, EXTRA_STATE, false)],
    );
    let plan = plan_with(
        &config,
        &[
            ("/", stat(ROOT_DEVICE, 0)),
            (PRIMARY_PROJECT, stat(10, 0)),
            (PRIMARY_STATE, stat(10, SHARED_STATE_RESERVE_BYTES + 1)),
            (EXTRA_PROJECT, stat(2, u64::MAX)),
            (EXTRA_STATE, stat(2, u64::MAX)),
        ],
    );

    let placed = plan
        .place(&config, u64::MAX)
        .expect("the saturated requirement fits the free space");
    assert_eq!(placed.project_root, EXTRA_PROJECT);
}

#[test]
fn a_tie_selects_the_primary_before_an_extra() {
    let config = configuration_with(
        PRIMARY_PROJECT,
        PRIMARY_STATE,
        false,
        &[(EXTRA_PROJECT, EXTRA_STATE, false)],
    );
    let free = PAIR_RESERVE_BYTES + 10;
    let plan = plan_with(
        &config,
        &[
            ("/", stat(ROOT_DEVICE, 0)),
            (PRIMARY_PROJECT, stat(10, free)),
            (PRIMARY_STATE, stat(10, free)),
            (EXTRA_PROJECT, stat(2, free)),
            (EXTRA_STATE, stat(2, free)),
        ],
    );

    let placed = plan.place(&config, 0).expect("both pairs have room");
    assert_eq!(placed, plan.primary());
}

#[test]
fn a_tie_between_extras_selects_the_earlier_one() {
    let config = configuration_with(
        PRIMARY_PROJECT,
        PRIMARY_STATE,
        true,
        &[
            (EXTRA_PROJECT, EXTRA_STATE, false),
            (OTHER_PROJECT, OTHER_STATE, false),
        ],
    );
    let free = PAIR_RESERVE_BYTES + 10;
    let plan = plan_with(
        &config,
        &[
            ("/", stat(ROOT_DEVICE, 0)),
            (PRIMARY_PROJECT, stat(10, 0)),
            (PRIMARY_STATE, stat(10, SHARED_STATE_RESERVE_BYTES + 1)),
            (EXTRA_PROJECT, stat(2, free)),
            (EXTRA_STATE, stat(2, free)),
            (OTHER_PROJECT, stat(3, free)),
            (OTHER_STATE, stat(3, free)),
        ],
    );

    let placed = plan.place(&config, 0).expect("both extras have room");
    assert_eq!(placed.project_root, EXTRA_PROJECT);
}

#[test]
fn a_removed_pair_is_treated_as_draining() {
    let config = configuration_with(
        PRIMARY_PROJECT,
        PRIMARY_STATE,
        false,
        &[(EXTRA_PROJECT, EXTRA_STATE, false)],
    );
    let live = configuration_with(
        PRIMARY_PROJECT,
        PRIMARY_STATE,
        false,
        &[(OTHER_PROJECT, OTHER_STATE, false)],
    );
    let plan = plan_with(
        &config,
        &[
            ("/", stat(ROOT_DEVICE, 0)),
            (PRIMARY_PROJECT, stat(10, PAIR_RESERVE_BYTES + 10)),
            (PRIMARY_STATE, stat(10, SHARED_STATE_RESERVE_BYTES + 10)),
            (EXTRA_PROJECT, stat(2, PAIR_RESERVE_BYTES + 100)),
            (EXTRA_STATE, stat(2, PAIR_RESERVE_BYTES + 100)),
        ],
    );

    let placed = plan.place(&live, 0).expect("the primary has room");
    assert_eq!(placed, plan.primary());
}

#[test]
fn a_pair_added_on_reload_is_ignored() {
    let config = configuration_with(
        PRIMARY_PROJECT,
        PRIMARY_STATE,
        false,
        &[(EXTRA_PROJECT, EXTRA_STATE, false)],
    );
    let live = configuration_with(
        PRIMARY_PROJECT,
        PRIMARY_STATE,
        true,
        &[
            (EXTRA_PROJECT, EXTRA_STATE, false),
            (OTHER_PROJECT, OTHER_STATE, false),
        ],
    );
    let plan = plan_with(
        &config,
        &[
            ("/", stat(ROOT_DEVICE, 0)),
            (PRIMARY_PROJECT, stat(10, PAIR_RESERVE_BYTES + 10)),
            (PRIMARY_STATE, stat(10, SHARED_STATE_RESERVE_BYTES + 10)),
            (EXTRA_PROJECT, stat(2, PAIR_RESERVE_BYTES + 100)),
            (EXTRA_STATE, stat(2, PAIR_RESERVE_BYTES + 100)),
            (OTHER_PROJECT, stat(3, PAIR_RESERVE_BYTES + 100_000)),
            (OTHER_STATE, stat(3, PAIR_RESERVE_BYTES + 100_000)),
        ],
    );

    let placed = plan.place(&live, 0).expect("the startup extra has room");
    assert_eq!(placed.project_root, EXTRA_PROJECT);
}

#[test]
fn live_storage_absent_drains_the_primary_and_every_extra() {
    let config = configuration_with(
        PRIMARY_PROJECT,
        PRIMARY_STATE,
        false,
        &[(EXTRA_PROJECT, EXTRA_STATE, false)],
    );
    let live = configuration(PRIMARY_PROJECT, PRIMARY_STATE, &[]);
    let plan = plan_with(
        &config,
        &[
            ("/", stat(ROOT_DEVICE, 0)),
            (PRIMARY_PROJECT, stat(10, PAIR_RESERVE_BYTES + 10)),
            (PRIMARY_STATE, stat(10, SHARED_STATE_RESERVE_BYTES + 10)),
            (EXTRA_PROJECT, stat(2, PAIR_RESERVE_BYTES + 100)),
            (EXTRA_STATE, stat(2, PAIR_RESERVE_BYTES + 100)),
        ],
    );

    let message = plan
        .place(&live, 0)
        .expect_err("both pairs drain when live storage is absent");
    assert!(message.contains(PRIMARY_PROJECT));
    assert!(message.contains(PRIMARY_STATE));
    assert!(message.contains(EXTRA_PROJECT));
    assert!(message.contains(EXTRA_STATE));
    assert_eq!(message.matches("draining").count(), 2);
}

#[test]
fn a_changed_path_is_treated_as_draining() {
    let config = configuration_with(
        PRIMARY_PROJECT,
        PRIMARY_STATE,
        false,
        &[(EXTRA_PROJECT, EXTRA_STATE, false)],
    );
    let live = configuration_with(
        PRIMARY_PROJECT,
        PRIMARY_STATE,
        false,
        &[(EXTRA_PROJECT, "/srv/extra/state-moved", false)],
    );
    let plan = plan_with(
        &config,
        &[
            ("/", stat(ROOT_DEVICE, 0)),
            (PRIMARY_PROJECT, stat(10, PAIR_RESERVE_BYTES + 10)),
            (PRIMARY_STATE, stat(10, SHARED_STATE_RESERVE_BYTES + 10)),
            (EXTRA_PROJECT, stat(2, PAIR_RESERVE_BYTES + 100)),
            (EXTRA_STATE, stat(2, PAIR_RESERVE_BYTES + 100)),
        ],
    );

    let placed = plan.place(&live, 0).expect("the primary has room");
    assert_eq!(placed, plan.primary());
}

#[test]
fn a_live_extra_must_match_both_roots() {
    let config = configuration_with(
        PRIMARY_PROJECT,
        PRIMARY_STATE,
        false,
        &[(EXTRA_PROJECT, EXTRA_STATE, false)],
    );
    let live = configuration_with(
        PRIMARY_PROJECT,
        PRIMARY_STATE,
        false,
        &[(OTHER_PROJECT, EXTRA_STATE, false)],
    );
    let plan = plan_with(
        &config,
        &[
            ("/", stat(ROOT_DEVICE, 0)),
            (PRIMARY_PROJECT, stat(10, PAIR_RESERVE_BYTES + 10)),
            (PRIMARY_STATE, stat(10, SHARED_STATE_RESERVE_BYTES + 10)),
            (EXTRA_PROJECT, stat(2, PAIR_RESERVE_BYTES + 1000)),
            (EXTRA_STATE, stat(2, PAIR_RESERVE_BYTES + 1000)),
        ],
    );

    let placed = plan
        .place(&live, 0)
        .expect("the primary pair is the only live match");
    assert_eq!(placed, plan.primary());
}

#[test]
fn pair_available_accepts_a_split_primary_without_a_root_stat() {
    let config = configuration(PRIMARY_PROJECT, PRIMARY_STATE, &[]);
    let plan = plan_with(
        &config,
        &[(PRIMARY_PROJECT, stat(2, 10)), (PRIMARY_STATE, stat(3, 20))],
    );

    let available = plan
        .pair_available(plan.primary())
        .expect("the primary pair is exempt from the device checks");
    assert_eq!(available, stat(3, 20));
}

#[test]
fn pair_available_accepts_a_healthy_extra() {
    let config = configuration_with(
        PRIMARY_PROJECT,
        PRIMARY_STATE,
        false,
        &[(EXTRA_PROJECT, EXTRA_STATE, false)],
    );
    let plan = plan_with(
        &config,
        &[
            ("/", stat(ROOT_DEVICE, 0)),
            (EXTRA_PROJECT, stat(2, 10)),
            (EXTRA_STATE, stat(2, 20)),
        ],
    );
    let extra = plan.pairs().nth(1).expect("the extra pair");

    let available = plan
        .pair_available(extra)
        .expect("the extra pair is available");
    assert_eq!(available, stat(2, 20));
}

#[test]
fn pair_available_refuses_a_missing_root() {
    let config = configuration_with(
        PRIMARY_PROJECT,
        PRIMARY_STATE,
        false,
        &[(EXTRA_PROJECT, EXTRA_STATE, false)],
    );
    let plan = plan_with(
        &config,
        &[("/", stat(ROOT_DEVICE, 0)), (EXTRA_PROJECT, stat(2, 10))],
    );
    let extra = plan.pairs().nth(1).expect("the extra pair");

    let message = plan
        .pair_available(extra)
        .expect_err("the state root is missing");
    assert!(message.contains(EXTRA_STATE));
    assert!(message.contains("no stat for"));

    let plan = plan_with(
        &config,
        &[("/", stat(ROOT_DEVICE, 0)), (EXTRA_STATE, stat(2, 10))],
    );
    let extra = plan.pairs().nth(1).expect("the extra pair");

    let message = plan
        .pair_available(extra)
        .expect_err("the project root is missing");
    assert!(message.contains(EXTRA_PROJECT));
    assert!(message.contains("no stat for"));
}

#[test]
fn pair_available_refuses_a_non_directory() {
    let config = configuration_with(
        PRIMARY_PROJECT,
        PRIMARY_STATE,
        false,
        &[(EXTRA_PROJECT, EXTRA_STATE, false)],
    );
    let plan = plan_with(
        &config,
        &[
            ("/", stat(ROOT_DEVICE, 0)),
            (EXTRA_PROJECT, not_a_directory(2, 10)),
            (EXTRA_STATE, stat(2, 10)),
        ],
    );
    let extra = plan.pairs().nth(1).expect("the extra pair");

    let message = plan
        .pair_available(extra)
        .expect_err("the project root is not a directory");
    assert!(message.contains(EXTRA_PROJECT));
    assert!(message.contains("not a directory"));

    let plan = plan_with(
        &config,
        &[
            ("/", stat(ROOT_DEVICE, 0)),
            (EXTRA_PROJECT, stat(2, 10)),
            (EXTRA_STATE, not_a_directory(2, 10)),
        ],
    );
    let extra = plan.pairs().nth(1).expect("the extra pair");

    let message = plan
        .pair_available(extra)
        .expect_err("the state root is not a directory");
    assert!(message.contains(EXTRA_STATE));
    assert!(message.contains("not a directory"));

    let config = configuration(PRIMARY_PROJECT, PRIMARY_STATE, &[]);
    let plan = plan_with(
        &config,
        &[
            (PRIMARY_PROJECT, not_a_directory(10, 10)),
            (PRIMARY_STATE, stat(10, 10)),
        ],
    );

    let message = plan
        .pair_available(plan.primary())
        .expect_err("the primary project root is not a directory");
    assert!(message.contains(PRIMARY_PROJECT));
    assert!(message.contains("not a directory"));

    let plan = plan_with(
        &config,
        &[
            (PRIMARY_PROJECT, stat(10, 10)),
            (PRIMARY_STATE, not_a_directory(10, 10)),
        ],
    );

    let message = plan
        .pair_available(plan.primary())
        .expect_err("the primary state root is not a directory");
    assert!(message.contains(PRIMARY_STATE));
    assert!(message.contains("not a directory"));
}

#[test]
fn pair_available_refuses_an_extra_on_the_root_filesystem() {
    let config = configuration_with(
        PRIMARY_PROJECT,
        PRIMARY_STATE,
        false,
        &[(EXTRA_PROJECT, EXTRA_STATE, false)],
    );
    let plan = plan_with(
        &config,
        &[
            ("/", stat(ROOT_DEVICE, 0)),
            (EXTRA_PROJECT, stat(ROOT_DEVICE, 10)),
            (EXTRA_STATE, stat(ROOT_DEVICE, 10)),
        ],
    );
    let extra = plan.pairs().nth(1).expect("the extra pair");

    let message = plan
        .pair_available(extra)
        .expect_err("an extra on the root filesystem is refused");
    assert!(message.contains(EXTRA_PROJECT));
    assert!(message.contains("root filesystem"));
}

#[test]
fn pair_available_refuses_a_split_extra() {
    let config = configuration_with(
        PRIMARY_PROJECT,
        PRIMARY_STATE,
        false,
        &[(EXTRA_PROJECT, EXTRA_STATE, false)],
    );
    let plan = plan_with(
        &config,
        &[
            ("/", stat(ROOT_DEVICE, 0)),
            (EXTRA_PROJECT, stat(2, 10)),
            (EXTRA_STATE, stat(3, 10)),
        ],
    );
    let extra = plan.pairs().nth(1).expect("the extra pair");

    let message = plan
        .pair_available(extra)
        .expect_err("a split extra pair is refused");
    assert!(message.contains(EXTRA_PROJECT));
    assert!(message.contains(EXTRA_STATE));
    assert!(message.contains("different devices"));
}

#[test]
fn the_system_probe_reports_a_temp_directory() {
    let dir = TempDir::new().expect("a temp directory");
    let stat = matching_stat(dir.path());
    let metadata = std::fs::metadata(dir.path()).expect("the temp directory metadata");

    assert!(stat.is_dir);
    assert_eq!(stat.dev, metadata.dev());
    assert!(stat.free > 0);
}

#[test]
fn the_system_probe_reports_a_file_as_not_a_directory() {
    let dir = TempDir::new().expect("a temp directory");
    let path = dir.path().join("file");
    std::fs::write(&path, b"contents").expect("a regular file");
    let stat = SystemProbe.stat(&text(&path)).expect("a regular file stat");

    assert!(!stat.is_dir);
}

#[test]
fn the_system_probe_reports_the_root_directory() {
    let stat = matching_stat(Path::new("/"));
    let metadata = std::fs::metadata("/").expect("the root directory metadata");

    assert!(stat.is_dir);
    assert_eq!(stat.dev, metadata.dev());
}

#[test]
fn the_system_probe_refuses_a_missing_path() {
    let dir = TempDir::new().expect("a temp directory");
    let missing = dir.path().join("missing");

    assert!(SystemProbe.stat(&text(&missing)).is_err());
}

#[test]
fn an_extra_root_on_the_root_device_is_refused_by_the_host_probe() {
    let root_device = std::fs::metadata("/")
        .expect("the root directory metadata")
        .dev();
    let Some(root_dir) = temp_on_device(root_device) else {
        println!(
            "skipping: no writable temp directory on the root filesystem device {root_device}"
        );
        return;
    };
    let primary = TempDir::new().expect("a temp directory");
    let primary_project = primary.path().join("projects");
    let primary_state = primary.path().join("state");
    let extra_project = root_dir.path().join("projects");
    let extra_state = root_dir.path().join("state");
    make(&primary_project);
    make(&primary_state);
    make(&extra_project);
    make(&extra_state);

    let config = configuration(
        &text(&primary_project),
        &text(&primary_state),
        &[(&text(&extra_project), &text(&extra_state))],
    );
    let plan = Plan::for_host(&config);
    let primary_stat = plan
        .pair_available(plan.primary())
        .expect("the primary pair is available");
    let primary_metadata = std::fs::metadata(&primary_state).expect("the primary state metadata");
    assert_eq!(primary_stat.dev, primary_metadata.dev());
    let extra = plan.pairs().nth(1).expect("the extra pair");

    let message = plan
        .pair_available(extra)
        .expect_err("an extra root on the root filesystem is refused");
    assert!(message.contains(&text(&extra_project)));
    assert!(message.contains("root filesystem"));
}

#[test]
fn an_unnamed_record_in_an_extra_pair_is_accepted() {
    let dir = TempDir::new().expect("a temp directory");
    let primary_project = dir.path().join("primary");
    let primary_state = dir.path().join("primary-state");
    let extra_project = dir.path().join("extra");
    let extra_state = dir.path().join("extra-state");
    let project = extra_project.join("s-1");
    let state = extra_state.join("s-1");
    make(&primary_project);
    make(&primary_state);
    make(&project);
    make(&state);

    let plan = plan_of(&configuration(
        &text(&primary_project),
        &text(&primary_state),
        &[(&text(&extra_project), &text(&extra_state))],
    ));
    let record = record("s-1", &text(&state), "s-1", &text(&project));

    let (pair, path) = plan
        .validate_record(&record)
        .expect("the extra pair holds the record");
    assert_eq!(pair.project_root, text(&extra_project));
    assert_eq!(path, Some(text(&project)));
}

#[test]
fn validate_record_does_not_probe_a_root() {
    let dir = TempDir::new().expect("a temp directory");
    let primary_project = dir.path().join("primary");
    let primary_state = dir.path().join("primary-state");
    let project = primary_project.join("s-1");
    let state = primary_state.join("s-1");
    make(&primary_project);
    make(&primary_state);
    make(&project);
    make(&state);

    let config = configuration(&text(&primary_project), &text(&primary_state), &[]);
    let (plan, probe) = plan_logged(&config, &[]);
    let record = record("s-1", &text(&state), "s-1", &text(&project));

    plan.validate_record(&record)
        .expect("the record is valid without a probe");
    assert!(probe.calls().is_empty());
}

#[test]
fn a_named_project_outside_the_roots_is_accepted() {
    let dir = TempDir::new().expect("a temp directory");
    let primary_project = dir.path().join("primary");
    let primary_state = dir.path().join("primary-state");
    let outside = dir.path().join("outside");
    let state = primary_state.join("s-1");
    let project = outside.join("named");
    make(&primary_project);
    make(&primary_state);
    make(&state);
    make(&project);

    let plan = plan_of(&configuration(
        &text(&primary_project),
        &text(&primary_state),
        &[],
    ));
    let record = record("s-1", &text(&state), "named", &text(&project));

    let (pair, path) = plan
        .validate_record(&record)
        .expect("an existing directory outside the roots is accepted");
    assert_eq!(pair, plan.primary());
    assert_eq!(path, None);
}

#[test]
fn a_named_project_outside_the_roots_that_is_a_file_is_refused() {
    let dir = TempDir::new().expect("a temp directory");
    let primary_project = dir.path().join("primary");
    let primary_state = dir.path().join("primary-state");
    let outside = dir.path().join("outside");
    let state = primary_state.join("s-1");
    let project = outside.join("file");
    make(&primary_project);
    make(&primary_state);
    make(&state);
    make(&outside);
    std::fs::write(&project, b"contents").expect("a regular file");

    let plan = plan_of(&configuration(
        &text(&primary_project),
        &text(&primary_state),
        &[],
    ));
    let record = record("s-1", &text(&state), "named", &text(&project));

    let message = plan
        .validate_record(&record)
        .expect_err("a file outside the roots is refused");
    assert!(message.contains(&text(&project)));
    assert!(message.contains("not a directory"));
}

#[test]
fn a_named_project_outside_the_roots_that_is_missing_is_refused() {
    let dir = TempDir::new().expect("a temp directory");
    let primary_project = dir.path().join("primary");
    let primary_state = dir.path().join("primary-state");
    let outside = dir.path().join("outside");
    let state = primary_state.join("s-1");
    let project = outside.join("missing");
    make(&primary_project);
    make(&primary_state);
    make(&state);
    make(&outside);

    let plan = plan_of(&configuration(
        &text(&primary_project),
        &text(&primary_state),
        &[],
    ));
    let record = record("s-1", &text(&state), "named", &text(&project));

    let message = plan
        .validate_record(&record)
        .expect_err("a missing project outside the roots is refused");
    assert!(message.contains(&text(&project)));
}

#[test]
fn a_named_project_inside_a_state_root_is_refused() {
    let dir = TempDir::new().expect("a temp directory");
    let primary_project = dir.path().join("primary");
    let primary_state = dir.path().join("primary-state");
    let state = primary_state.join("s-1");
    let project = state.join("named");
    make(&primary_project);
    make(&primary_state);
    make(&state);
    make(&project);

    let plan = plan_of(&configuration(
        &text(&primary_project),
        &text(&primary_state),
        &[],
    ));
    let record = record("s-1", &text(&state), "named", &text(&project));

    let message = plan
        .validate_record(&record)
        .expect_err("a project inside a state root is refused");
    assert!(message.contains(&text(&project)));
    assert!(message.contains("state root"));
}

#[test]
fn a_state_directory_outside_all_roots_is_refused() {
    let dir = TempDir::new().expect("a temp directory");
    let primary_project = dir.path().join("primary");
    let primary_state = dir.path().join("primary-state");
    let state = dir.path().join("elsewhere").join("s-1");
    make(&primary_project);
    make(&primary_state);
    make(&state);

    let plan = plan_of(&configuration(
        &text(&primary_project),
        &text(&primary_state),
        &[],
    ));
    let record = record("s-1", &text(&state), "named", &text(&state));

    let message = plan
        .validate_record(&record)
        .expect_err("a state directory outside the roots is refused");
    assert!(message.contains(&text(&state)));
    assert!(message.contains("state root"));
}

#[test]
fn a_state_symlink_outside_the_roots_is_refused() {
    let dir = TempDir::new().expect("a temp directory");
    let primary_project = dir.path().join("primary");
    let primary_state = dir.path().join("primary-state");
    let outside = dir.path().join("outside");
    let target = outside.join("s-1");
    let project = primary_project.join("s-1");
    make(&primary_project);
    make(&primary_state);
    make(&target);
    make(&project);
    let state = primary_state.join("s-1");
    std::os::unix::fs::symlink(&target, &state).expect("a symlink");

    let plan = plan_of(&configuration(
        &text(&primary_project),
        &text(&primary_state),
        &[],
    ));
    let record = record("s-1", &text(&state), "s-1", &text(&project));

    let message = plan
        .validate_record(&record)
        .expect_err("a state symlink out of the roots is refused");
    assert!(message.contains(&text(&state)));
    assert!(message.contains("state root"));
}

#[test]
fn a_state_symlink_whose_resolved_name_differs_is_refused() {
    let dir = TempDir::new().expect("a temp directory");
    let primary_project = dir.path().join("primary");
    let primary_state = dir.path().join("primary-state");
    let outside = dir.path().join("outside");
    let target = outside.join("other");
    let project = primary_project.join("s-1");
    make(&primary_project);
    make(&primary_state);
    make(&target);
    make(&project);
    let state = primary_state.join("s-1");
    std::os::unix::fs::symlink(&target, &state).expect("a symlink");

    let plan = plan_of(&configuration(
        &text(&primary_project),
        &text(&primary_state),
        &[],
    ));
    let record = record("s-1", &text(&state), "s-1", &text(&project));

    let message = plan
        .validate_record(&record)
        .expect_err("a state symlink with another name is refused");
    assert!(message.contains(&text(&state)));
    assert!(message.contains("session id"));
}

#[test]
fn a_missing_state_path_still_resolves_lexically() {
    let dir = TempDir::new().expect("a temp directory");
    let primary_project = dir.path().join("primary");
    let primary_state = dir.path().join("primary-state");
    let project = primary_project.join("s-1");
    let state = primary_state.join("s-1");
    make(&primary_project);
    make(&primary_state);

    let plan = plan_of(&configuration(
        &text(&primary_project),
        &text(&primary_state),
        &[],
    ));
    let record = record("s-1", &text(&state), "s-1", &text(&project));

    let (pair, path) = plan
        .validate_record(&record)
        .expect("a missing path resolves under the state root");
    assert_eq!(pair, plan.primary());
    assert_eq!(path, Some(text(&project)));
}

#[test]
fn an_unnamed_project_in_a_different_pair_is_refused() {
    let dir = TempDir::new().expect("a temp directory");
    let primary_project = dir.path().join("primary");
    let primary_state = dir.path().join("primary-state");
    let extra_project = dir.path().join("extra");
    let extra_state = dir.path().join("extra-state");
    let state = primary_state.join("s-1");
    let project = extra_project.join("s-1");
    make(&primary_project);
    make(&primary_state);
    make(&extra_project);
    make(&extra_state);
    make(&state);
    make(&project);

    let plan = plan_of(&configuration(
        &text(&primary_project),
        &text(&primary_state),
        &[(&text(&extra_project), &text(&extra_state))],
    ));
    let record = record("s-1", &text(&state), "s-1", &text(&project));

    let message = plan
        .validate_record(&record)
        .expect_err("an unnamed project in another pair is refused");
    assert!(message.contains(&text(&project)));
    assert!(message.contains("another pair"));
}

#[test]
fn an_unnamed_project_that_resolves_outside_the_roots_is_refused() {
    let dir = TempDir::new().expect("a temp directory");
    let primary_project = dir.path().join("primary");
    let primary_state = dir.path().join("primary-state");
    let outside = dir.path().join("outside");
    let target = outside.join("s-1");
    let state = primary_state.join("s-1");
    let project = primary_project.join("s-1");
    make(&primary_project);
    make(&primary_state);
    make(&state);
    make(&target);
    std::os::unix::fs::symlink(&target, &project).expect("a symlink");

    let plan = plan_of(&configuration(
        &text(&primary_project),
        &text(&primary_state),
        &[],
    ));
    let record = record("s-1", &text(&state), "s-1", &text(&project));

    let message = plan
        .validate_record(&record)
        .expect_err("an unnamed project symlink out of the roots is refused");
    assert!(message.contains(&text(&project)));
}

#[test]
fn an_unnamed_project_not_exactly_its_own_directory_is_refused() {
    let dir = TempDir::new().expect("a temp directory");
    let primary_project = dir.path().join("primary");
    let primary_state = dir.path().join("primary-state");
    let state = primary_state.join("s-1");
    let project = primary_project.join("s-1").join("nested");
    make(&primary_project);
    make(&primary_state);
    make(&state);
    make(&project);

    let plan = plan_of(&configuration(
        &text(&primary_project),
        &text(&primary_state),
        &[],
    ));
    let record = record("s-1", &text(&state), "s-1", &text(&project));

    let message = plan
        .validate_record(&record)
        .expect_err("a nested unnamed project is refused");
    assert!(message.contains(&text(&project)));
    assert!(message.contains("exactly"));
}

#[test]
fn a_state_directory_whose_last_component_is_not_the_session_id_is_refused() {
    let dir = TempDir::new().expect("a temp directory");
    let primary_project = dir.path().join("primary");
    let primary_state = dir.path().join("primary-state");
    let state = primary_state.join("other");
    let project = primary_project.join("s-1");
    make(&primary_project);
    make(&primary_state);
    make(&state);
    make(&project);

    let plan = plan_of(&configuration(
        &text(&primary_project),
        &text(&primary_state),
        &[],
    ));
    let record = record("s-1", &text(&state), "s-1", &text(&project));

    let message = plan
        .validate_record(&record)
        .expect_err("a state directory named another way is refused");
    assert!(message.contains(&text(&state)));
    assert!(message.contains("session id"));
}

#[test]
fn a_named_project_under_another_pairs_project_root_is_accepted() {
    let dir = TempDir::new().expect("a temp directory");
    let primary_project = dir.path().join("primary");
    let primary_state = dir.path().join("primary-state");
    let extra_project = dir.path().join("extra");
    let extra_state = dir.path().join("extra-state");
    let state = primary_state.join("s-1");
    let project = extra_project.join("named");
    make(&primary_project);
    make(&primary_state);
    make(&extra_project);
    make(&extra_state);
    make(&state);
    make(&project);

    let plan = plan_of(&configuration(
        &text(&primary_project),
        &text(&primary_state),
        &[(&text(&extra_project), &text(&extra_state))],
    ));
    let record = record("s-1", &text(&state), "named", &text(&project));

    let (pair, path) = plan
        .validate_record(&record)
        .expect("a named project under another pair's root is accepted");
    assert_eq!(pair, plan.primary());
    assert_eq!(path, None);

    let project_pair = plan
        .pair_for_project(&text(&project))
        .expect("the extra project root contains the path");
    assert_eq!(project_pair.project_root, text(&extra_project));
    assert!(!project_pair.primary);
}
