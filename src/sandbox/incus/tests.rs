//! Tests for the Incus backend, with the client and the host facts injected.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

use tempfile::TempDir;

use super::{
    BROKER_SOCKET, IncusSandbox, MAX_UNIX_SOCKET_PATH, Owner, broker_dir, broker_socket_path,
    cpu_allowance, env_file, exec_args, guest_env, idmap, in_sweep_guest, incus_size,
    instance_name, owner_gaps, socket_path_len, stop_timeout,
};
use crate::config::schema::defaults;
use crate::config::schema::{
    EgressConfig, EgressMode, IncusConfig, NetworkMode, SandboxBackend, SandboxConfig,
};
use crate::log::{LogFields, Logger};
use crate::sandbox::backend::{Denials, Orphan, SandboxLaunch, disk_tmp_dir};
use crate::sandbox::broker::{BrokerTemplate, DIAL_TIMEOUT};
use crate::sandbox::kage_providers::INSTALLED_JSON;
use crate::sandbox::{IncusStop, Run, RunResult};
use crate::session::ids::TOKEN_LENGTH;
use crate::storage::testing::{FakeProbe, pair, stat};
use crate::storage::{Pair, Plan};

/// What a scripted command answered.
type Answer = (i32, String);

/// The argument lists a fake runner was handed, in order.
type Calls = Arc<Mutex<Vec<Vec<String>>>>;

fn silent() -> Logger {
    Logger::new(LogFields::new(), Arc::new(|_level, _line| {}))
}

fn config() -> SandboxConfig {
    SandboxConfig {
        backend: SandboxBackend::Incus,
        require_full_enforcement: defaults::REQUIRE_FULL_ENFORCEMENT,
        network: NetworkMode::Restricted,
        egress_ports: vec![443],
        egress: EgressConfig {
            mode: EgressMode::Proxy,
            allow: vec!["*".to_owned()],
            allow_internal: defaults::EGRESS_ALLOW_INTERNAL,
        },
        hide_host_address: defaults::HIDE_HOST_ADDRESS,
        image: defaults::IMAGE.to_owned(),
        incus: IncusConfig::default(),
        memory: defaults::MEMORY.to_owned(),
        cpus: defaults::CPUS,
        pids: defaults::PIDS,
        file_max: defaults::FILE_MAX.to_owned(),
        tmp_size: defaults::TMP_SIZE.to_owned(),
        shm_size: defaults::SHM_SIZE.to_owned(),
        disk_tmp: defaults::DISK_TMP,
        disk: defaults::DISK.to_owned(),
        disk_check_ms: defaults::DISK_CHECK_MS,
        grace_period_ms: defaults::GRACE_PERIOD_MS,
        policy_extra: None,
        path_extra: None,
        env: None,
    }
}

fn launch() -> SandboxLaunch {
    SandboxLaunch {
        session_id: "s-1".to_owned(),
        project_path: "/projects/demo".to_owned(),
        state_dir: "/state/s-1".to_owned(),
        deployment: String::new(),
        env: BTreeMap::from([("ZAI_API_KEY".to_owned(), "provider-secret".to_owned())]),
        system_prompt_path: None,
        provider: "zai-coding-cn".to_owned(),
        model: Some("glm-5.3".to_owned()),
        subagent_model: None,
        providers: serde_json::Map::new(),
        credential_names: BTreeMap::from([("zai-coding-cn".to_owned(), "ZAI_API_KEY".to_owned())]),
        plugins: Vec::new(),
        denied: Denials::default(),
        max_provider_retries: defaults::MAX_PROVIDER_RETRIES,
        resume: false,
        grants: None,
    }
}

fn fake_run(answer: impl Fn(&str) -> Answer + Send + Sync + 'static) -> (Run, Calls) {
    let calls: Calls = Arc::new(Mutex::new(Vec::new()));
    let log = Arc::clone(&calls);
    let answer = Arc::new(answer);
    let run = move |args: Vec<String>, _cwd: Option<String>, _stdin: Option<String>| {
        let answer = Arc::clone(&answer);
        let calls = Arc::clone(&log);
        Box::pin(async move {
            calls.lock().unwrap().push(args.clone());
            let joined = args.join(" ");
            let (code, stdout) = answer(&joined);
            Ok(RunResult {
                code,
                stdout,
                stderr: String::new(),
            })
        }) as crate::sandbox::RunFuture<RunResult>
    };
    (Arc::new(run), calls)
}

fn contract(guest_uid: u32, docker_gid: u32) -> String {
    serde_json::json!({
        "version": 1,
        "guestUid": guest_uid,
        "dockerGid": docker_gid,
        "kageProviders": serde_json::from_str::<serde_json::Value>(INSTALLED_JSON)
            .expect("the captured provider list reads"),
    })
    .to_string()
}

fn project_json(restricted: bool, roots: &str) -> String {
    serde_json::json!({
        "config": {
            "restricted": if restricted { "true" } else { "false" },
            "restricted.containers.nesting": "allow",
            "restricted.containers.lowlevel": "allow",
            "restricted.containers.privilege": "unprivileged",
            "restricted.devices.disk": "allow",
            "restricted.devices.disk.paths": roots,
            "restricted.devices.proxy": "block",
            "restricted.idmap.uid": "*",
            "restricted.idmap.gid": "*",
        }
    })
    .to_string()
}

fn image_json(contract: &str) -> String {
    serde_json::json!([{
        "aliases": [{ "name": "errand-agent" }],
        "type": "container",
        "properties": { "user.errand.contract": contract },
    }])
    .to_string()
}

fn host_facts(owner: Owner) -> super::HostFacts {
    super::HostFacts {
        subuid: format!("root:{}:1\n", owner.uid),
        subgid: format!("root:{}:1\n", owner.gid),
        cgroup_controllers: Some("cpuset cpu io memory pids".to_owned()),
    }
}

fn probe_for(root: &TempDir) -> FakeProbe {
    FakeProbe::new()
        .with("/", stat(1, 1_000_000_000))
        .with(
            &root.path().join("projects").display().to_string(),
            stat(2, 1_000_000_000),
        )
        .with(
            &root.path().join("state").display().to_string(),
            stat(2, 1_000_000_000),
        )
}

fn plan_with_probe(root: &TempDir, extra: Vec<Pair>, probe: FakeProbe) -> Arc<Plan> {
    let primary = pair(
        &root.path().join("projects").display().to_string(),
        &root.path().join("state").display().to_string(),
        true,
    );
    Arc::new(Plan::from_pairs(primary, extra, Arc::new(probe)))
}

fn plan_for(root: &TempDir, extra: Vec<Pair>) -> Arc<Plan> {
    let mut probe = probe_for(root);
    for extra_pair in &extra {
        probe = probe
            .with(&extra_pair.project_root, stat(2, 1_000_000_000))
            .with(&extra_pair.state_dir, stat(2, 1_000_000_000));
    }
    plan_with_probe(root, extra, probe)
}

fn with_storage(
    config: SandboxConfig,
    storage: Arc<Plan>,
    host: super::HostFacts,
    run: Run,
    broker: Option<BrokerTemplate>,
) -> IncusSandbox {
    IncusSandbox::new(
        config,
        silent(),
        storage,
        host,
        run,
        BTreeMap::new(),
        broker,
    )
}

fn probed(config: SandboxConfig, root: &TempDir, host: super::HostFacts, run: Run) -> IncusSandbox {
    with_storage(config, plan_for(root, Vec::new()), host, run, None)
}

fn existing_pair(root: &TempDir, name: &str) -> Pair {
    let project = root.path().join(format!("{name}-projects"));
    let state = root.path().join(format!("{name}-state"));
    std::fs::create_dir_all(&project).expect("an extra project root");
    std::fs::create_dir_all(&state).expect("an extra state root");
    pair(
        &project.display().to_string(),
        &state.display().to_string(),
        false,
    )
}

fn roots_of(plan: &Plan) -> String {
    plan.pairs()
        .flat_map(|pair| [pair.project_root.as_str(), pair.state_dir.as_str()])
        .collect::<Vec<_>>()
        .join(",")
}

fn broker() -> BrokerTemplate {
    BrokerTemplate {
        allow: vec!["*".to_owned()],
        ports: vec![443],
        allow_internal: false,
        log: silent(),
        providers: Vec::new(),
        credential_names: BTreeMap::new(),
        receipts: None,
        now: Arc::new(|| 0),
        connect_timeout: DIAL_TIMEOUT,
    }
}

fn padded_root(base: &Path, target: usize, tail: usize) -> String {
    let base = base.display().to_string();
    let padding = target
        .checked_sub(tail + base.len() + 1)
        .expect("the base leaves room for the padding");
    let path = format!("{base}/{}", "a".repeat(padding));
    std::fs::create_dir_all(&path).expect("a padded root");
    path
}

fn probe_tail() -> usize {
    1 + TOKEN_LENGTH + ".broker".len() + 1 + BROKER_SOCKET.len()
}

fn launch_tail() -> usize {
    ".broker".len() + 1 + BROKER_SOCKET.len()
}

fn probe_socket(state_root: &str) -> std::path::PathBuf {
    let session = Path::new(state_root).join("0".repeat(TOKEN_LENGTH));
    broker_socket_path(&session.to_string_lossy())
}

fn populated() -> TempDir {
    let root = tempfile::tempdir().expect("a temporary directory");
    std::fs::create_dir_all(root.path().join("projects")).expect("a project root");
    std::fs::create_dir_all(root.path().join("state")).expect("a state root");
    root
}

fn project_roots(root: &TempDir) -> String {
    format!(
        "{},{}",
        root.path().join("projects").display(),
        root.path().join("state").display()
    )
}

fn probe_answers(
    project: String,
    image: String,
) -> impl Fn(&str) -> Answer + Send + Sync + 'static {
    move |joined| {
        if joined.contains("query /1.0/projects/") {
            (0, project.clone())
        } else if joined.contains("image list") {
            (0, image.clone())
        } else if joined.contains("query /1.0/profiles/default") {
            (
                0,
                serde_json::json!({"devices": {"root": {"pool": "default"}}}).to_string(),
            )
        } else if joined.contains("query /1.0/storage-pools/") {
            (0, serde_json::json!({"driver": "btrfs"}).to_string())
        } else if joined.contains("query /1.0") {
            (0, "{}".to_owned())
        } else {
            (0, String::new())
        }
    }
}

#[tokio::test]
async fn the_probe_accepts_a_configured_host() {
    let root = populated();
    let owner = super::owner_of(&root.path().join("projects").display().to_string());
    let (run, _) = fake_run(probe_answers(
        project_json(true, &project_roots(&root)),
        image_json(&contract(1000, 1000)),
    ));
    let mut config = config();
    config.egress.mode = EgressMode::Open;
    let sandbox = probed(config, &root, host_facts(owner), run);

    let report = sandbox.probe().await.expect("the host is configured");
    assert!(report.gaps.is_empty(), "{:?}", report.gaps);
    assert_eq!(report.backend, SandboxBackend::Incus);
    assert!(report.kage_providers.get("anthropic").is_some());
}

#[tokio::test]
async fn a_project_that_is_not_restricted_is_reported() {
    let root = populated();
    let owner = super::owner_of(&root.path().join("projects").display().to_string());
    let (run, _) = fake_run(probe_answers(
        project_json(false, &project_roots(&root)),
        image_json(&contract(1000, 1000)),
    ));
    let mut config = config();
    config.egress.mode = EgressMode::Open;
    let sandbox = probed(config, &root, host_facts(owner), run);

    let report = sandbox.probe().await.expect("the host is reachable");
    assert!(
        report.gaps.iter().any(|gap| gap.contains("not restricted")),
        "{:?}",
        report.gaps
    );
}

#[tokio::test]
async fn an_image_contract_with_another_uid_is_reported() {
    let root = populated();
    let owner = super::owner_of(&root.path().join("projects").display().to_string());
    let (run, _) = fake_run(probe_answers(
        project_json(true, &project_roots(&root)),
        image_json(&contract(999, 1000)),
    ));
    let mut config = config();
    config.egress.mode = EgressMode::Open;
    let sandbox = probed(config, &root, host_facts(owner), run);

    let report = sandbox.probe().await.expect("the host is reachable");
    assert!(
        report
            .gaps
            .iter()
            .any(|gap| gap.contains("runs the agent as uid 999")),
        "{:?}",
        report.gaps
    );
}

#[tokio::test]
async fn a_missing_subuid_allocation_is_reported() {
    let root = populated();
    let (run, _) = fake_run(probe_answers(
        project_json(true, &project_roots(&root)),
        image_json(&contract(1000, 1000)),
    ));
    let mut config = config();
    config.egress.mode = EgressMode::Open;
    let host = super::HostFacts {
        subuid: String::new(),
        subgid: String::new(),
        cgroup_controllers: Some("memory cpu pids".to_owned()),
    };
    let sandbox = probed(config, &root, host, run);

    let report = sandbox.probe().await.expect("the host is reachable");
    assert!(
        report
            .gaps
            .iter()
            .any(|gap| gap.contains("/etc/subuid has no allocation")),
        "{:?}",
        report.gaps
    );
}

#[tokio::test]
async fn the_probe_covers_every_root_of_two_pairs() {
    let root = populated();
    let storage = plan_for(&root, vec![existing_pair(&root, "extra")]);
    let allow = roots_of(&storage);
    let owner = super::owner_of(&root.path().join("projects").display().to_string());
    let (run, _) = fake_run(probe_answers(
        project_json(true, &allow),
        image_json(&contract(1000, 1000)),
    ));
    let mut config = config();
    config.egress.mode = EgressMode::Open;
    let sandbox = with_storage(config, storage, host_facts(owner), run, None);

    let report = sandbox.probe().await.expect("the host is configured");
    assert!(report.gaps.is_empty(), "{:?}", report.gaps);
}

#[tokio::test]
async fn the_probe_reports_an_extra_root_missing_from_the_allowlist() {
    let root = populated();
    let extra = existing_pair(&root, "extra");
    let storage = plan_for(&root, vec![extra.clone()]);
    let owner = super::owner_of(&root.path().join("projects").display().to_string());
    let (run, _) = fake_run(probe_answers(
        project_json(true, &project_roots(&root)),
        image_json(&contract(1000, 1000)),
    ));
    let mut config = config();
    config.egress.mode = EgressMode::Open;
    let sandbox = with_storage(config, storage, host_facts(owner), run, None);

    let report = sandbox.probe().await.expect("the host is reachable");
    assert!(
        report
            .gaps
            .iter()
            .any(|gap| gap.contains(&extra.project_root)),
        "{:?}",
        report.gaps
    );
    assert!(
        report.gaps.iter().any(|gap| gap.contains(&extra.state_dir)),
        "{:?}",
        report.gaps
    );
}

#[test]
fn a_root_with_another_owner_is_a_gap() {
    let roots = [
        (
            "/srv/first",
            Owner {
                uid: 1000,
                gid: 1000,
            },
        ),
        (
            "/srv/second",
            Owner {
                uid: 1001,
                gid: 1001,
            },
        ),
        (
            "/srv/third",
            Owner {
                uid: 1000,
                gid: 1000,
            },
        ),
        (
            "/srv/fourth",
            Owner {
                uid: 1002,
                gid: 1002,
            },
        ),
    ];

    let gaps = owner_gaps(&roots);

    assert_eq!(gaps.len(), 2);
    assert!(gaps[0].contains("/srv/second"), "{gaps:?}");
    assert!(gaps[0].contains("1001:1001"), "{gaps:?}");
    assert!(gaps[0].contains("/srv/first"), "{gaps:?}");
    assert!(gaps[0].contains("1000:1000"), "{gaps:?}");
    assert!(gaps[1].contains("/srv/fourth"), "{gaps:?}");
    assert!(gaps[1].contains("1002:1002"), "{gaps:?}");
}

#[test]
fn a_project_and_state_root_across_pairs_with_different_owners_is_a_gap() {
    let roots = [
        (
            "/srv/one/projects",
            Owner {
                uid: 1000,
                gid: 1000,
            },
        ),
        (
            "/srv/one/state",
            Owner {
                uid: 1001,
                gid: 1001,
            },
        ),
        (
            "/srv/two/projects",
            Owner {
                uid: 1000,
                gid: 1000,
            },
        ),
        (
            "/srv/two/state",
            Owner {
                uid: 1001,
                gid: 1001,
            },
        ),
    ];

    let gaps = owner_gaps(&roots);

    assert_eq!(gaps.len(), 2, "{gaps:?}");
    assert!(
        gaps.iter().any(|gap| gap.contains("/srv/one/state")),
        "{gaps:?}"
    );
    assert!(
        gaps.iter().any(|gap| gap.contains("/srv/two/state")),
        "{gaps:?}"
    );
}

#[test]
fn a_root_that_is_not_mounted_has_no_owner() {
    assert!(super::owner_of_existing("/nonexistent/errand/root").is_none());
    assert!(super::owner_of_existing("/").is_some());
}

async fn probe_gaps_with_extra_state(root: &TempDir, state_root: &str) -> Vec<String> {
    let project = root.path().join("extra-projects");
    std::fs::create_dir_all(&project).expect("an extra project root");
    let extra = pair(&project.display().to_string(), state_root, false);
    let storage = plan_for(root, vec![extra]);
    let allow = roots_of(&storage);
    let owner = super::owner_of(&root.path().join("projects").display().to_string());
    let (run, _) = fake_run(probe_answers(
        project_json(true, &allow),
        image_json(&contract(1000, 1000)),
    ));
    let sandbox = with_storage(config(), storage, host_facts(owner), run, Some(broker()));
    sandbox.probe().await.expect("the host is configured").gaps
}

#[tokio::test]
async fn a_probe_accepts_a_broker_socket_path_at_the_limit() {
    let root = populated();
    let state = padded_root(root.path(), MAX_UNIX_SOCKET_PATH, probe_tail());
    assert_eq!(
        socket_path_len(&probe_socket(&state)),
        MAX_UNIX_SOCKET_PATH,
        "the padded state root builds the boundary path"
    );

    let gaps = probe_gaps_with_extra_state(&root, &state).await;
    assert!(gaps.is_empty(), "{gaps:?}");
}

#[tokio::test]
async fn a_probe_refuses_a_broker_socket_path_over_the_limit() {
    let root = populated();
    let state = padded_root(root.path(), MAX_UNIX_SOCKET_PATH + 1, probe_tail());
    let socket = probe_socket(&state);
    assert_eq!(socket_path_len(&socket), MAX_UNIX_SOCKET_PATH + 1);

    let gaps = probe_gaps_with_extra_state(&root, &state).await;
    let gap = gaps
        .iter()
        .find(|gap| gap.contains(&state))
        .expect("the over-long state root is named");
    assert!(
        gap.contains(&format!("{} bytes", MAX_UNIX_SOCKET_PATH + 1)),
        "{gap}"
    );
    assert!(
        gap.contains(&format!("{TOKEN_LENGTH}-byte session id")),
        "{gap}"
    );
    assert!(gap.contains(&socket.display().to_string()), "{gap}");
}

#[tokio::test]
async fn a_launch_accepts_a_broker_socket_path_at_the_limit() {
    let root = populated();
    let state = padded_root(root.path(), MAX_UNIX_SOCKET_PATH, launch_tail());
    assert_eq!(
        socket_path_len(&broker_socket_path(&state)),
        MAX_UNIX_SOCKET_PATH
    );
    let mut launch = launch();
    launch.state_dir = state;
    let (run, calls) = fake_run(|_| (1, String::new()));
    let sandbox = with_storage(
        config(),
        plan_for(&root, Vec::new()),
        host_facts(super::effective_ids()),
        run,
        Some(broker()),
    );
    sandbox
        .kage_providers
        .keep(crate::sandbox::kage_providers::as_installed());

    let error = sandbox
        .launch(&launch)
        .await
        .err()
        .expect("the create fails after the check");

    assert!(!error.to_string().contains("broker socket path"), "{error}");
    assert!(
        !calls.lock().unwrap().is_empty(),
        "the launch got past the check"
    );
}

#[tokio::test]
async fn a_launch_refuses_a_broker_socket_path_over_the_limit() {
    let root = populated();
    let state = padded_root(root.path(), MAX_UNIX_SOCKET_PATH + 1, launch_tail());
    let socket = broker_socket_path(&state);
    assert_eq!(socket_path_len(&socket), MAX_UNIX_SOCKET_PATH + 1);
    let mut launch = launch();
    launch.state_dir = state;
    let (run, calls) = fake_run(|_| (0, String::new()));
    let sandbox = with_storage(
        config(),
        plan_for(&root, Vec::new()),
        host_facts(super::effective_ids()),
        run,
        Some(broker()),
    );

    let error = sandbox
        .launch(&launch)
        .await
        .err()
        .expect("the path is refused");

    let message = error.to_string();
    assert!(message.contains(&socket.display().to_string()), "{message}");
    assert!(
        message.contains(&format!("{} bytes", MAX_UNIX_SOCKET_PATH + 1)),
        "{message}"
    );
    assert!(
        message.contains(&format!("{MAX_UNIX_SOCKET_PATH}-byte limit")),
        "{message}"
    );
    assert!(calls.lock().unwrap().is_empty(), "no command ran");
}

#[tokio::test]
async fn a_proxy_launch_without_a_broker_skips_the_socket_check() {
    let root = populated();
    let state = padded_root(root.path(), MAX_UNIX_SOCKET_PATH + 20, launch_tail());
    let mut launch = launch();
    launch.state_dir = state;
    let (run, calls) = fake_run(|_| (1, String::new()));
    let sandbox = with_storage(
        config(),
        plan_for(&root, Vec::new()),
        host_facts(super::effective_ids()),
        run,
        None,
    );
    sandbox
        .kage_providers
        .keep(crate::sandbox::kage_providers::as_installed());

    let error = sandbox
        .launch(&launch)
        .await
        .err()
        .expect("the create fails after the check");

    assert!(!error.to_string().contains("broker socket path"), "{error}");
    assert!(
        !calls.lock().unwrap().is_empty(),
        "the launch proceeded without the check"
    );
}

#[tokio::test]
async fn orphans_are_the_instances_carrying_the_system_label() {
    let root = populated();
    let (run, _) = fake_run(|joined| {
        if joined.contains(" list ") {
            (
                0,
                serde_json::json!([
                    {"name": "errand-a", "config": {"user.errand.system": "true", "user.errand.deployment": "deployment-under-test"}},
                    {"name": "errand-nolabel", "config": {"user.errand.system": "true"}},
                    {"name": "errand-golden", "config": {}},
                ])
                .to_string(),
            )
        } else {
            (0, String::new())
        }
    });
    let sandbox = probed(config(), &root, super::HostFacts::default(), run);
    assert_eq!(
        sandbox.list_orphans().await.expect("listed"),
        [
            Orphan {
                name: "errand-a".to_owned(),
                deployment: Some("deployment-under-test".to_owned()),
            },
            Orphan {
                name: "errand-nolabel".to_owned(),
                deployment: None,
            },
        ]
    );
}

#[tokio::test]
async fn a_listing_failure_is_an_error_not_an_empty_list() {
    let root = populated();
    let (run, _) = fake_run(|joined| {
        if joined.contains(" list ") {
            (1, String::new())
        } else {
            (0, String::new())
        }
    });
    let sandbox = probed(config(), &root, super::HostFacts::default(), run);
    assert!(sandbox.list_orphans().await.is_err());
}

#[tokio::test]
async fn removing_orphans_counts_what_it_removed() {
    let root = populated();
    let (run, calls) = fake_run(|_| (0, String::new()));
    let sandbox = probed(config(), &root, super::HostFacts::default(), run);
    assert_eq!(
        sandbox
            .remove_orphans(&["errand-a".to_owned(), "errand-b".to_owned()])
            .await,
        2
    );
    let calls = calls.lock().unwrap();
    assert!(
        calls
            .iter()
            .any(|call| call.join(" ").contains("delete --force"))
    );
}

fn stop_handle(run: Run, grace_ms: u64) -> crate::sandbox::SandboxHandle {
    let env = BTreeMap::from([("PATH".to_owned(), "/bin".to_owned())]);
    let spawned = crate::sandbox::spawn::spawn_agent("sleep", &["30".to_owned()], Some(&env), None)
        .expect("a stand-in for the launcher");
    crate::sandbox::SandboxHandle::Incus(Box::new(IncusStop {
        session_id: "s-1".to_owned(),
        name: "errand-s-1".to_owned(),
        project: "errand".to_owned(),
        project_path: "/projects/demo".to_owned(),
        broker_dir: None,
        spawned: Arc::new(spawned),
        run,
        grace_ms,
        disk_tmp: false,
        log: silent(),
        broker: Mutex::new(None),
        stopped: AtomicBool::new(false),
    }))
}

#[tokio::test]
async fn a_graceful_stop_deletes_the_instance() {
    let (run, calls) = fake_run(|_| (0, String::new()));
    let handle = stop_handle(run, 10_000);
    assert!(!handle.stop().await, "no kill was needed");

    let calls = calls.lock().unwrap();
    let joined: Vec<String> = calls.iter().map(|call| call.join(" ")).collect();
    assert!(
        joined
            .iter()
            .any(|call| call.contains("stop errand-s-1 --timeout 10")),
        "{joined:?}"
    );
    assert!(
        joined
            .iter()
            .any(|call| call.contains("delete errand-s-1") && !call.contains("delete --force")),
        "{joined:?}"
    );
}

/// A disk-backed /tmp holds what the guest's root wrote, under ids the
/// daemon cannot delete, so the guest clears it before it stops.
#[tokio::test]
async fn a_disk_tmp_is_cleared_by_the_guest_before_it_stops() {
    let (run, calls) = fake_run(|_| (0, String::new()));
    let crate::sandbox::SandboxHandle::Incus(mut stop) = stop_handle(run, 10_000) else {
        unreachable!("an incus handle");
    };
    stop.disk_tmp = true;
    crate::sandbox::SandboxHandle::Incus(stop).stop().await;

    let joined: Vec<String> = calls
        .lock()
        .unwrap()
        .iter()
        .map(|call| call.join(" "))
        .collect();
    let cleared = joined
        .iter()
        .position(|call| call.contains("exec errand-s-1 -- find /tmp -mindepth 1"))
        .expect("the guest clears /tmp");
    let stopped = joined
        .iter()
        .position(|call| call.contains("stop errand-s-1"))
        .expect("the instance stops");
    assert!(cleared < stopped, "{joined:?}");
}

/// The cleanup guest mounts every available root, empties the paths below
/// them as guest root, and is deleted afterwards, however the emptying went.
#[tokio::test]
async fn deleting_as_the_guest_empties_each_path_under_its_root_mount() {
    let root = populated();
    let (run, calls) = fake_run(|joined| {
        if joined.contains(" find ") {
            (1, String::new())
        } else {
            (0, String::new())
        }
    });
    let incus = probed(config(), &root, host_facts(super::effective_ids()), run);
    let state = root.path().join("state");
    let projects = root.path().join("projects");

    let outcome = incus
        .remove_as_guest(&[state.join("s-1"), projects.join("s-1")])
        .await;

    assert!(outcome.unwrap_err().contains("could not be emptied"));
    let joined: Vec<String> = calls
        .lock()
        .unwrap()
        .iter()
        .map(|call| call.join(" "))
        .collect();
    assert!(
        joined
            .iter()
            .any(|call| call.contains(&format!("source={}", state.display()))
                && call.contains("path=/sweep/0/state")
                && call.contains("sweep-0-state")),
        "{joined:?}"
    );
    assert!(
        joined.iter().any(
            |call| call.contains(&format!("source={}", projects.display()))
                && call.contains("path=/sweep/0/projects")
                && call.contains("sweep-0-projects")
        ),
        "{joined:?}"
    );
    assert!(
        joined
            .iter()
            .any(|call| call.contains("find /sweep/0/state/s-1 /sweep/0/projects/s-1 -mindepth 1")),
        "{joined:?}"
    );
    assert!(
        joined
            .last()
            .unwrap()
            .contains("delete --force errand-sweep")
    );
}

#[tokio::test]
async fn deleting_as_the_guest_refuses_a_path_outside_the_roots() {
    let root = populated();
    let (run, calls) = fake_run(|_| (0, String::new()));
    let incus = probed(config(), &root, host_facts(super::effective_ids()), run);

    let outside = incus
        .remove_as_guest(&[root.path().join("state").join("..").join("elsewhere")])
        .await;
    let beside = incus
        .remove_as_guest(&[std::path::PathBuf::from("/etc")])
        .await;

    assert!(
        outside
            .unwrap_err()
            .contains("under no available configured root")
    );
    assert!(
        beside
            .unwrap_err()
            .contains("under no available configured root")
    );
    assert!(calls.lock().unwrap().is_empty(), "no guest is made for it");
}

#[test]
fn a_path_under_the_second_pair_maps_into_its_mount() {
    let pairs = [
        pair("/srv/one/projects", "/srv/one/state", true),
        pair("/srv/two/projects", "/srv/two/state", false),
    ];
    let available: Vec<&Pair> = pairs.iter().collect();

    let inside = in_sweep_guest(
        &[
            PathBuf::from("/srv/two/projects/demo"),
            PathBuf::from("/srv/two/state/s-1"),
        ],
        &available,
    )
    .expect("the paths map");

    assert_eq!(
        inside,
        vec![
            "/sweep/1/projects/demo".to_owned(),
            "/sweep/1/state/s-1".to_owned()
        ]
    );
}

#[test]
fn a_path_with_a_parent_component_is_refused() {
    let pairs = [pair("/srv/one/projects", "/srv/one/state", true)];
    let available: Vec<&Pair> = pairs.iter().collect();

    let error =
        in_sweep_guest(&[PathBuf::from("/srv/one/state/../elsewhere")], &available).unwrap_err();
    assert!(
        error.contains("under no available configured root"),
        "{error}"
    );

    let error = in_sweep_guest(
        &[PathBuf::from("/srv/one/state/inner/../../elsewhere")],
        &available,
    )
    .unwrap_err();
    assert!(
        error.contains("under no available configured root"),
        "{error}"
    );
}

#[test]
fn a_path_equal_to_a_root_is_refused() {
    let pairs = [pair("/srv/one/projects", "/srv/one/state", true)];
    let available: Vec<&Pair> = pairs.iter().collect();

    let error = in_sweep_guest(&[PathBuf::from("/srv/one/state")], &available).unwrap_err();

    assert!(
        error.contains("under no available configured root"),
        "{error}"
    );
}

#[test]
fn the_longest_matching_root_wins() {
    let pairs = [
        pair("/srv", "/srv-state", true),
        pair("/srv/one/projects", "/srv/one/state", false),
    ];
    let available: Vec<&Pair> = pairs.iter().collect();

    let inside = in_sweep_guest(&[PathBuf::from("/srv/one/projects/demo")], &available)
        .expect("the path maps");

    assert_eq!(inside, vec!["/sweep/1/projects/demo".to_owned()]);
}

#[tokio::test]
async fn the_cleanup_guest_mounts_every_available_pair() {
    let root = populated();
    let extra = existing_pair(&root, "extra");
    let storage = plan_for(&root, vec![extra.clone()]);
    let primary = storage.primary().clone();
    let (run, calls) = fake_run(|_| (0, String::new()));
    let incus = with_storage(
        config(),
        storage,
        host_facts(super::effective_ids()),
        run,
        None,
    );

    incus
        .remove_as_guest(&[
            PathBuf::from(&primary.project_root).join("s-1"),
            PathBuf::from(&extra.project_root).join("demo"),
            PathBuf::from(&extra.state_dir).join("s-2"),
        ])
        .await
        .expect("the guest empties every root");

    let joined: Vec<String> = calls
        .lock()
        .unwrap()
        .iter()
        .map(|call| call.join(" "))
        .collect();
    for (index, pair) in [&primary, &extra].into_iter().enumerate() {
        assert!(
            joined
                .iter()
                .any(|call| call.contains(&format!("sweep-{index}-projects"))
                    && call.contains(&format!("source={}", pair.project_root))
                    && call.contains(&format!("path=/sweep/{index}/projects"))),
            "{joined:?}"
        );
        assert!(
            joined
                .iter()
                .any(|call| call.contains(&format!("sweep-{index}-state"))
                    && call.contains(&format!("source={}", pair.state_dir))
                    && call.contains(&format!("path=/sweep/{index}/state"))),
            "{joined:?}"
        );
    }
    assert!(
        joined.iter().any(|call| call.contains(
            "find /sweep/0/projects/s-1 /sweep/1/projects/demo /sweep/1/state/s-2 -mindepth 1"
        )),
        "{joined:?}"
    );
}

#[tokio::test]
async fn a_path_under_an_unavailable_pair_is_refused() {
    let root = populated();
    let extra = pair("/srv/unavailable/projects", "/srv/unavailable/state", false);
    let storage = plan_with_probe(&root, vec![extra.clone()], probe_for(&root));
    let (run, calls) = fake_run(|_| (0, String::new()));
    let incus = with_storage(
        config(),
        storage,
        host_facts(super::effective_ids()),
        run,
        None,
    );

    let error = incus
        .remove_as_guest(&[PathBuf::from(&extra.project_root).join("demo")])
        .await
        .unwrap_err();

    assert!(
        error.contains("under no available configured root"),
        "{error}"
    );
    assert!(calls.lock().unwrap().is_empty(), "no guest is made for it");
}

#[tokio::test]
async fn an_unavailable_pair_gets_no_device() {
    let root = populated();
    let extra = pair("/srv/unavailable/projects", "/srv/unavailable/state", false);
    let storage = plan_with_probe(&root, vec![extra.clone()], probe_for(&root));
    let primary = storage.primary().clone();
    let (run, calls) = fake_run(|_| (0, String::new()));
    let incus = with_storage(
        config(),
        storage,
        host_facts(super::effective_ids()),
        run,
        None,
    );

    incus
        .remove_as_guest(&[PathBuf::from(&primary.project_root).join("s-1")])
        .await
        .expect("the available pair is cleaned");

    let joined: Vec<String> = calls
        .lock()
        .unwrap()
        .iter()
        .map(|call| call.join(" "))
        .collect();
    assert!(
        joined.iter().any(|call| call.contains("sweep-0-projects")),
        "{joined:?}"
    );
    assert!(
        !joined.iter().any(|call| call.contains("sweep-1")),
        "{joined:?}"
    );
    assert!(
        !joined.iter().any(|call| call.contains(&extra.project_root)),
        "{joined:?}"
    );
    assert!(
        !joined.iter().any(|call| call.contains(&extra.state_dir)),
        "{joined:?}"
    );
}

#[tokio::test]
async fn the_cleanup_guest_is_deleted_before_it_is_created() {
    let root = populated();
    let (run, calls) = fake_run(|_| (0, String::new()));
    let incus = probed(config(), &root, host_facts(super::effective_ids()), run);
    let state = root.path().join("state");

    incus
        .remove_as_guest(&[state.join("s-1")])
        .await
        .expect("the guest empties the root");

    let calls = calls.lock().unwrap();
    assert!(
        calls
            .first()
            .is_some_and(|call| call.join(" ").contains("delete --force errand-sweep")),
        "{calls:?}"
    );
    assert!(
        calls
            .iter()
            .any(|call| call.join(" ").contains("init errand-agent errand-sweep")),
        "{calls:?}"
    );
}

#[tokio::test]
async fn no_paths_makes_no_guest() {
    let root = populated();
    let (run, calls) = fake_run(|_| (0, String::new()));
    let incus = probed(config(), &root, host_facts(super::effective_ids()), run);

    incus.remove_as_guest(&[]).await.expect("nothing to clean");

    assert!(calls.lock().unwrap().is_empty(), "no guest is made");
}

#[tokio::test]
async fn the_idmap_comes_from_the_first_available_pair() {
    if super::effective_ids().uid == 0 {
        return;
    }
    let root = populated();
    let extra = pair("/etc", "/etc", false);
    let probe = FakeProbe::new()
        .with("/", stat(1, 1_000_000_000))
        .with("/etc", stat(2, 1_000_000_000));
    let storage = plan_with_probe(&root, vec![extra], probe);
    let (run, calls) = fake_run(|_| (0, String::new()));
    let incus = with_storage(
        config(),
        storage,
        host_facts(super::effective_ids()),
        run,
        None,
    );

    incus
        .remove_as_guest(&[PathBuf::from("/etc/hosts")])
        .await
        .expect("the available pair is cleaned");

    let owner = super::owner_of("/etc");
    let guest = config().incus.guest_uid;
    let expected = format!(
        "raw.idmap=uid {} {}\ngid {} {}",
        owner.uid, guest, owner.gid, guest
    );
    let joined: Vec<String> = calls
        .lock()
        .unwrap()
        .iter()
        .map(|call| call.join(" "))
        .collect();
    assert!(
        joined.iter().any(|call| call.contains(&expected)),
        "{joined:?}"
    );
}

#[tokio::test]
async fn a_cleanup_with_no_available_root_names_the_paths() {
    let root = populated();
    let storage = plan_with_probe(&root, Vec::new(), FakeProbe::new());
    let path = root.path().join("state").join("s-1");
    let (run, calls) = fake_run(|_| (0, String::new()));
    let incus = with_storage(
        config(),
        storage,
        host_facts(super::effective_ids()),
        run,
        None,
    );

    let error = incus
        .remove_as_guest(std::slice::from_ref(&path))
        .await
        .unwrap_err();

    assert!(error.contains(&path.display().to_string()), "{error}");
    assert!(error.contains("no configured root is available"), "{error}");
    assert!(calls.lock().unwrap().is_empty(), "no guest is made");
}

#[tokio::test]
async fn a_failed_stop_escalates_to_a_forced_delete() {
    let (run, calls) = fake_run(|joined| {
        if joined.contains(" stop ") {
            (1, String::new())
        } else {
            (0, String::new())
        }
    });
    let handle = stop_handle(run, 1_500);
    assert!(handle.stop().await, "the instance had to be forced");

    let calls = calls.lock().unwrap();
    let joined: Vec<String> = calls.iter().map(|call| call.join(" ")).collect();
    assert!(
        joined
            .iter()
            .any(|call| call.contains("stop errand-s-1 --timeout 2")),
        "{joined:?}"
    );
    assert!(
        joined
            .iter()
            .any(|call| call.contains("delete --force errand-s-1")),
        "{joined:?}"
    );
}

#[tokio::test]
async fn a_zero_grace_still_waits_one_second() {
    let (run, calls) = fake_run(|_| (0, String::new()));
    let handle = stop_handle(run, 0);
    let _ = handle.stop().await;
    let calls = calls.lock().unwrap();
    assert!(
        calls
            .iter()
            .any(|call| call.join(" ").contains("--timeout 1")),
        "{calls:?}"
    );
}

#[test]
fn names_fit_the_incus_rules() {
    assert_eq!(instance_name("s-1"), "errand-s-1");
    assert_eq!(instance_name("s_1"), "errand-s1");
    assert_eq!(
        instance_name(&"a".repeat(80)),
        format!("errand-{}", "a".repeat(56))
    );
    assert!(!instance_name(&format!("{}-", "b".repeat(60))).ends_with('-'));
    assert_eq!(instance_name(""), "errand");
}

#[test]
fn sizes_use_the_units_incus_reads() {
    assert_eq!(incus_size(4 * 1024 * 1024 * 1024), "4GiB");
    assert_eq!(incus_size(512 * 1024 * 1024), "512MiB");
    assert_eq!(incus_size(1536 * 1024), "1536KiB");
    assert_eq!(incus_size(1), "1KiB");
}

#[test]
fn cpus_become_a_time_quota() {
    assert_eq!(cpu_allowance(2.0), "200ms/100ms");
    assert_eq!(cpu_allowance(1.5), "150ms/100ms");
    assert_eq!(cpu_allowance(0.5), "50ms/100ms");
}

#[test]
fn stop_time_is_whole_seconds_rounded_up() {
    assert_eq!(stop_timeout(10_000), 10);
    assert_eq!(stop_timeout(1_500), 2);
    assert_eq!(stop_timeout(0), 1);
}

#[test]
fn the_idmap_maps_the_workspace_owner_to_the_agent() {
    assert_eq!(idmap(999, 998, 1000), "uid 999 1000\ngid 998 1000");
}

#[test]
fn the_command_plan_puts_every_guarantee_before_start() {
    let plan = IncusSandbox::command_plan(&config(), &launch(), Owner { uid: 999, gid: 998 });

    assert_eq!(
        plan.create,
        [
            "--force-local",
            "--project",
            "errand",
            "init",
            "errand-agent",
            "errand-s-1",
        ]
    );
    assert_eq!(
        plan.start,
        [
            "--force-local",
            "--project",
            "errand",
            "start",
            "errand-s-1",
        ]
    );

    let keys: BTreeMap<&str, &str> = plan
        .config
        .iter()
        .map(|(key, value)| (key.as_str(), value.as_str()))
        .collect();
    assert_eq!(keys["security.privileged"], "false");
    assert_eq!(keys["security.nesting"], "true");
    assert_eq!(keys["security.guestapi"], "false");
    assert_eq!(keys["boot.autostart"], "false");
    assert_eq!(keys["boot.autorestart"], "false");
    assert_eq!(keys["limits.memory"], "4GiB");
    assert_eq!(keys["limits.memory.swap"], "false");
    assert_eq!(keys["limits.processes"], "512");
    assert_eq!(keys["limits.cpu.allowance"], "200ms/100ms");
    assert_eq!(keys["limits.kernel.fsize"], "1073741824");
    assert_eq!(keys["raw.idmap"], "uid 999 1000\ngid 998 1000");
    assert!(!keys.contains_key("limits.cpu"));

    assert_eq!(plan.root_size, "20GiB");
    let devices = plan
        .devices
        .iter()
        .map(|device| device.join(" "))
        .collect::<Vec<_>>()
        .join(" ");
    assert!(devices.contains("add errand-s-1 eth0 none"), "{devices}");
    assert!(
        devices.contains("source=/projects/demo path=/workspace"),
        "{devices}"
    );
    assert!(
        devices.contains("source=/state/s-1 path=/state"),
        "{devices}"
    );
    assert!(
        devices.contains("source=/state/s-1.broker path=/mnt/errand-broker"),
        "{devices}"
    );
}

#[test]
fn deployment_label() {
    let mut launched = launch();
    launched.deployment = "11111111-2222-3333-4444-555555555555".to_owned();
    let plan = IncusSandbox::command_plan(&config(), &launched, Owner { uid: 999, gid: 998 });

    let keys: BTreeMap<&str, &str> = plan
        .config
        .iter()
        .map(|(key, value)| (key.as_str(), value.as_str()))
        .collect();
    assert_eq!(keys["user.errand.system"], "true");
    assert_eq!(keys["user.errand.session"], "s-1");
    assert_eq!(
        keys["user.errand.deployment"],
        "11111111-2222-3333-4444-555555555555"
    );
}

#[test]
fn open_mode_keeps_the_profile_nic_and_drops_the_broker() {
    let mut config = config();
    config.egress.mode = EgressMode::Open;
    let plan = IncusSandbox::command_plan(
        &config,
        &launch(),
        Owner {
            uid: 1000,
            gid: 1000,
        },
    );
    let devices = plan
        .devices
        .iter()
        .map(|device| device.join(" "))
        .collect::<Vec<_>>()
        .join(" ");
    assert!(!devices.contains("eth0 none"), "{devices}");
    assert!(!devices.contains("errand-broker"), "{devices}");
}

#[test]
fn no_network_keeps_the_nic_disabled_and_drops_the_broker() {
    let mut config = config();
    config.network = NetworkMode::None;
    let plan = IncusSandbox::command_plan(
        &config,
        &launch(),
        Owner {
            uid: 1000,
            gid: 1000,
        },
    );
    let devices = plan
        .devices
        .iter()
        .map(|device| device.join(" "))
        .collect::<Vec<_>>()
        .join(" ");
    assert!(devices.contains("eth0 none"), "{devices}");
    assert!(!devices.contains("errand-broker"), "{devices}");
}

#[test]
fn a_golden_is_copied_instead_of_created_from_the_image() {
    let mut config = config();
    config.incus.golden = Some("errand-golden".to_owned());
    let plan = IncusSandbox::command_plan(
        &config,
        &launch(),
        Owner {
            uid: 1000,
            gid: 1000,
        },
    );
    assert_eq!(
        plan.create,
        [
            "--force-local",
            "--project",
            "errand",
            "copy",
            "errand-golden",
            "errand-s-1",
        ]
    );
}

#[test]
fn disk_tmp_mounts_a_disk_at_tmp() {
    let mut config = config();
    config.disk_tmp = true;
    let plan = IncusSandbox::command_plan(
        &config,
        &launch(),
        Owner {
            uid: 1000,
            gid: 1000,
        },
    );
    let devices = plan
        .devices
        .iter()
        .map(|device| device.join(" "))
        .collect::<Vec<_>>()
        .join(" ");
    assert!(
        devices.contains("source=/state/s-1/tmp path=/tmp"),
        "{devices}"
    );
}

#[test]
fn a_second_pair_launch_mounts_the_selected_pair_roots() {
    let root = populated();
    let storage = plan_for(&root, vec![existing_pair(&root, "extra")]);
    let primary = storage.primary().clone();
    let second = storage.pairs().nth(1).expect("a second pair").clone();
    let mut launch = launch();
    launch.project_path = format!("{}/demo", second.project_root);
    launch.state_dir = format!("{}/s-1", second.state_dir);
    let mut config = config();
    config.disk_tmp = true;

    let plan = IncusSandbox::command_plan(
        &config,
        &launch,
        Owner {
            uid: 1000,
            gid: 1000,
        },
    );
    let devices = plan
        .devices
        .iter()
        .map(|device| device.join(" "))
        .collect::<Vec<_>>()
        .join(" ");

    assert!(
        devices.contains(&format!("source={} path=/workspace", launch.project_path)),
        "{devices}"
    );
    assert!(
        devices.contains(&format!("source={} path=/state", launch.state_dir)),
        "{devices}"
    );
    assert!(
        devices.contains(&format!(
            "source={} path=/mnt/errand-broker",
            broker_dir(&launch.state_dir)
        )),
        "{devices}"
    );
    assert!(
        devices.contains(&format!(
            "source={} path=/tmp",
            disk_tmp_dir(&launch.state_dir)
        )),
        "{devices}"
    );
    assert!(!devices.contains(&primary.project_root), "{devices}");
    assert!(!devices.contains(&primary.state_dir), "{devices}");
}

#[tokio::test]
async fn a_second_pair_launch_passes_the_broker_socket_check() {
    let root = populated();
    let storage = plan_for(&root, vec![existing_pair(&root, "extra")]);
    let second = storage.pairs().nth(1).expect("a second pair").clone();
    let mut launch = launch();
    launch.project_path = format!("{}/demo", second.project_root);
    launch.state_dir = format!("{}/s-1", second.state_dir);
    assert!(
        socket_path_len(&broker_socket_path(&launch.state_dir)) <= MAX_UNIX_SOCKET_PATH,
        "the second state root builds a path the check accepts"
    );
    let (run, calls) = fake_run(|_| (1, String::new()));
    let sandbox = with_storage(
        config(),
        storage,
        host_facts(super::effective_ids()),
        run,
        Some(broker()),
    );
    sandbox
        .kage_providers
        .keep(crate::sandbox::kage_providers::as_installed());

    let error = sandbox
        .launch(&launch)
        .await
        .err()
        .expect("the create fails after the check");

    assert!(!error.to_string().contains("broker socket path"), "{error}");
    assert!(
        !calls.lock().unwrap().is_empty(),
        "the launch got past the socket check"
    );
}

#[test]
fn the_broker_device_needs_proxy_mode() {
    let plan = IncusSandbox::command_plan(
        &config(),
        &launch(),
        Owner {
            uid: 1000,
            gid: 1000,
        },
    );
    let devices = plan
        .devices
        .iter()
        .map(|device| device.join(" "))
        .collect::<Vec<_>>()
        .join(" ");
    assert!(
        devices.contains("source=/state/s-1.broker path=/mnt/errand-broker"),
        "{devices}"
    );

    let mut open = config();
    open.egress.mode = EgressMode::Open;
    let plan = IncusSandbox::command_plan(
        &open,
        &launch(),
        Owner {
            uid: 1000,
            gid: 1000,
        },
    );
    let devices = plan
        .devices
        .iter()
        .map(|device| device.join(" "))
        .collect::<Vec<_>>()
        .join(" ");
    assert!(!devices.contains("errand-broker"), "{devices}");
}

#[test]
fn the_exec_argv_names_the_wrapper_and_carries_no_environment() {
    let agent = vec!["kage".to_owned(), "rpc".to_owned(), "--yolo".to_owned()];
    let args = exec_args("errand", "errand-s-1", 1000, &agent);
    assert_eq!(
        args,
        [
            "--force-local",
            "--project",
            "errand",
            "exec",
            "errand-s-1",
            "--cwd",
            "/workspace",
            "--user",
            "1000",
            "--group",
            "1000",
            "-T",
            "--",
            "/usr/local/bin/errand-exec",
            "kage",
            "rpc",
            "--yolo",
        ]
    );
    assert!(!args.iter().any(|arg| arg.contains("provider-secret")));
}

/// The session's own commands, `recall` among them, are found ahead of the
/// guest's programs.
#[test]
fn the_guest_finds_the_session_commands_first() {
    let env = guest_env(&config(), &launch(), None);
    let path = env.get("PATH").expect("a PATH");
    assert!(path.starts_with("/state/home/bin:"), "{path}");
}

#[test]
fn the_environment_file_is_one_line_per_variable() {
    let env = BTreeMap::from([
        ("HOME".to_owned(), "/state/home".to_owned()),
        ("A".to_owned(), "a=b c".to_owned()),
    ]);
    let contents = env_file(&env).expect("written");
    assert_eq!(contents, "A=a=b c\nHOME=/state/home\n");

    let bad = BTreeMap::from([("A".to_owned(), "two\nlines".to_owned())]);
    assert!(env_file(&bad).is_err());
    let bad = BTreeMap::from([("not a name".to_owned(), "x".to_owned())]);
    assert!(env_file(&bad).is_err());
}

#[test]
fn tmpfs_mounts_are_fresh_and_sized() {
    let command = super::tmpfs_mounts(&config());
    assert!(command.starts_with("mkdir -p /tmp /dev/shm"), "{command}");
    assert!(
        command.contains("size=536870912,mode=1777,nosuid,nodev tmpfs /tmp"),
        "{command}"
    );
    assert!(
        command.contains("size=268435456,mode=1777,nosuid,nodev tmpfs /dev/shm"),
        "{command}"
    );

    let mut with_disk = config();
    with_disk.disk_tmp = true;
    let command = super::tmpfs_mounts(&with_disk);
    assert!(
        command.starts_with("find /tmp -mindepth 1 -ignore_readdir_race -delete"),
        "{command}"
    );
    assert!(!command.contains("tmpfs /tmp"), "{command}");
    assert!(command.contains("tmpfs /dev/shm"), "{command}");
}

#[test]
fn the_broker_directory_is_a_sibling_of_the_state() {
    assert_eq!(broker_dir("/state/s-1"), "/state/s-1.broker");
}
