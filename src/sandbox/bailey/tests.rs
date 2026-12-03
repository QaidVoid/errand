//! Tests for the bailey backend, ported from `bailey_test.ts`.

use crate::config::route::RoutePolicy;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use super::{
    BaileyOptions, BaileySandbox, bailey_args, egress_proxy_endpoint, parse_doctor,
    session_environment,
};
use crate::config::schema::NetworkMode;
use crate::config::schema::PolicyExtraConfig;
use crate::config::schema::{
    EgressConfig, EgressMode, IncusConfig, SandboxBackend, SandboxConfig, defaults,
};
use crate::log::{LogFields, Logger};
use crate::sandbox::Run;
use crate::sandbox::backend::{Denials, LaunchSettings, SandboxLaunch};
use crate::sandbox::broker::{Broker, BrokerTemplate, ProviderUpstream, SessionBroker};
use crate::sandbox::egress::{brokered_env, egress_proxy_url, session_env};
use crate::sandbox::kage_providers::INSTALLED_JSON;
use tempfile::TempDir;

fn config() -> SandboxConfig {
    SandboxConfig {
        policy_extra: None,
        path_extra: None,
        env: None,
        egress_ports: vec![443],
        ..defaults_only()
    }
}

fn defaults_only() -> SandboxConfig {
    SandboxConfig {
        backend: SandboxBackend::Bailey,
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
        tmp_size: "2g".to_owned(),
        shm_size: "1g".to_owned(),
        disk_tmp: false,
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
        env: BTreeMap::new(),
        system_prompt_path: None,
        subagent_model: None,
        provider: "zai-coding-cn".to_owned(),
        model: Some("glm-5.3".to_owned()),
        providers: serde_json::Map::new(),
        credential_names: BTreeMap::new(),
        plugins: Vec::new(),
        denied: Denials::default(),
        max_provider_retries: defaults::MAX_PROVIDER_RETRIES,
        resume: false,
        grants: None,
    }
}

const HEALTHY: &str = "landlock: ABI 5\nuser namespaces: yes\ncgroup delegation: yes\nseccomp: yes";

/// What a scripted command answers: its exit code, its stdout, its stderr.
type Answer = (Option<i32>, Option<String>, Option<String>);

/// The argument lists a fake runner was handed, in order.
type Calls = Arc<Mutex<Vec<Vec<String>>>>;

/// Answers the tool's commands from a script, and records what was asked.
fn fake_run(answers: BTreeMap<String, Answer>) -> (Run, Calls) {
    let calls: Calls = Arc::new(Mutex::new(Vec::new()));
    let call_log = Arc::clone(&calls);
    let run = move |args: Vec<String>, _cwd: Option<String>, _stdin: Option<String>| {
        let answers = answers.clone();
        let calls = Arc::clone(&call_log);
        Box::pin(async move {
            calls.lock().unwrap().push(args.clone());
            let key = args.first().map_or("", String::as_str);
            let (code, stdout, stderr) = answers.get(key).cloned().unwrap_or((None, None, None));
            Ok(super::super::RunResult {
                code: code.unwrap_or(0),
                stdout: stdout.unwrap_or_else(|| {
                    if key == "doctor" {
                        HEALTHY.to_owned()
                    } else {
                        String::new()
                    }
                }),
                stderr: stderr.unwrap_or_default(),
            })
        }) as super::super::RunFuture<super::super::RunResult>
    };
    (Arc::new(run), calls)
}

fn silent() -> Logger {
    Logger::new(LogFields::new(), Arc::new(|_level, _line| {}))
}

fn bailey_with(
    config: &SandboxConfig,
    root: &str,
    run: Run,
    options: BaileyOptions,
) -> BaileySandbox {
    BaileySandbox::new(config.clone(), silent(), root.to_owned(), run, options)
}

/// Bailey sandboxes die with their launcher, so there is nothing to sweep and
/// this backend reports no orphans at all.
#[test]
fn bailey_reports_no_orphans() {
    let (run, _calls) = fake_run(BTreeMap::new());
    let sandbox = bailey_with(&config(), "/tmp/bailey-test", run, BaileyOptions::default());
    assert!(sandbox.list_orphans().is_empty());
    assert_eq!(sandbox.remove_orphans(&["errand-old".to_owned()]), 0);
}

#[tokio::test]
async fn a_host_missing_landlock_cannot_run_this_backend_at_all() {
    let mut answers = BTreeMap::new();
    answers.insert(
        "doctor".to_owned(),
        (
            Some(0),
            Some("landlock: unavailable\nuser namespaces: yes".to_owned()),
            None,
        ),
    );
    let (run, _calls) = fake_run(answers);
    let sandbox = bailey_with(&config(), "/state", run, BaileyOptions::default());

    let error = sandbox.probe().await.expect_err("refused");
    assert!(error.to_string().contains("does not provide Landlock"));
}

#[tokio::test]
async fn a_host_without_user_namespaces_cannot_run_this_backend_either() {
    let (_, unavailable) = parse_doctor("landlock: ABI 4\nuser namespaces: no");
    assert_eq!(unavailable.len(), 1);
    assert!(unavailable[0].contains("user namespaces"));
}

/// The one report the tool makes when the kernel has no Landlock at all. A
/// check that matches a line the tool never prints is how a Landlock-less
/// host would come to be described as fully confined.
#[test]
fn a_host_reporting_landlock_unavailable_is_refused() {
    let (_, unavailable) = parse_doctor("landlock: unavailable\nuser namespaces: yes");
    assert_eq!(unavailable.len(), 1);
    assert!(unavailable[0].contains("Landlock"));

    let (_, unavailable) = parse_doctor("user namespaces: yes");
    assert_eq!(unavailable.len(), 1);
    assert!(unavailable[0].contains("Landlock"));
}

/// A gap, not a refusal: the daemon still runs, and says what it cannot
/// enforce, rather than pretending the limits are applied.
#[tokio::test]
async fn no_cgroup_delegation_is_a_gap_that_is_reported_not_a_refusal() {
    let (gaps, unavailable) =
        parse_doctor("landlock: ABI 5\nuser namespaces: yes\ncgroup delegation: no");

    assert_eq!(unavailable.len(), 0);
    assert_eq!(gaps.len(), 1);
    assert!(gaps[0].contains("memory, cpu, and process limits are not applied"));
}

#[tokio::test]
async fn a_tool_that_is_not_installed_is_reported_as_unavailable() {
    let run = |_args: Vec<String>, _cwd: Option<String>, _stdin: Option<String>| {
        Box::pin(async move {
            Err::<super::super::RunResult, _>(std::io::Error::other("no such command"))
        }) as super::super::RunFuture<super::super::RunResult>
    };
    let sandbox = bailey_with(&config(), "/state", Arc::new(run), BaileyOptions::default());

    let error = sandbox.probe().await.expect_err("refused");
    assert!(error.to_string().contains("not installed"));
}

/// A version too old for the generated policy would otherwise fail every
/// launch, rather than once at startup where it can be acted on.
#[tokio::test]
async fn a_tool_that_refuses_the_generated_policy_is_caught_at_startup() {
    let root = TempDir::new().expect("a temporary directory");
    let mut answers = BTreeMap::new();
    answers.insert(
        "run".to_owned(),
        (
            Some(1),
            None,
            Some("unknown key: resources.file_max".to_owned()),
        ),
    );
    let (run, _calls) = fake_run(answers);
    let sandbox = bailey_with(
        &config(),
        &root.path().to_string_lossy(),
        run,
        BaileyOptions::default(),
    );

    let error = sandbox.probe().await.expect_err("refused");
    assert!(
        error
            .to_string()
            .contains("failed the --isolate policy probe"),
        "{error}"
    );
    assert!(
        error
            .to_string()
            .contains("unknown key: resources.file_max"),
        "{error}"
    );
}

/// A build that cannot run the isolated probe is refused once at startup,
/// through the error the daemon turns into a refusal, rather than failing
/// every session at launch.
#[tokio::test]
async fn startup_probe_refuses_bad_build() {
    let root = TempDir::new().expect("a temporary directory");
    let mut answers = BTreeMap::new();
    answers.insert(
        "run".to_owned(),
        (
            Some(1),
            None,
            Some("the isolated build cannot apply a policy".to_owned()),
        ),
    );
    let (run, calls) = fake_run(answers);
    let sandbox = bailey_with(
        &config(),
        &root.path().to_string_lossy(),
        run,
        BaileyOptions {
            lookup: Some(Arc::new(fake_agent)),
            kage: Some(fake_kage(0, INSTALLED_JSON).0),
            ..BaileyOptions::default()
        },
    );

    let error = sandbox
        .probe()
        .await
        .expect_err("a bad isolated build is refused at startup");
    assert!(
        error
            .to_string()
            .contains("failed the --isolate policy probe"),
        "{error}"
    );

    let policy = root
        .path()
        .join("probe/shape.toml")
        .to_string_lossy()
        .into_owned();
    let expected: Vec<String> = [
        "run",
        "--isolate",
        "--config",
        policy.as_str(),
        "--profile",
        "ai-agent",
        "--quiet",
        "--",
        "true",
    ]
    .iter()
    .map(|part| (*part).to_owned())
    .collect();
    assert!(
        calls.lock().unwrap().contains(&expected),
        "the failed call was not the isolated probe"
    );

    let backend = crate::sandbox::Backend::Bailey(Arc::new(sandbox));
    let daemon_config = crate::config::validate::validate_config(&serde_json::json!({
        "chat": {
            "token": "a.token.value",
            "channelId": "chan",
            "allowedUserIds": ["owner"],
        },
        "agent": {
            "provider": "anthropic",
            "providers": {
                "anthropic": {
                    "credentialName": "ANTHROPIC_API_KEY",
                    "credential": "secret",
                },
            },
        },
        "projectRoot": root.path().join("projects").to_string_lossy().into_owned(),
        "stateDir": root.path().join("state").to_string_lossy().into_owned(),
    }))
    .expect("a valid daemon configuration");
    let refused = crate::daemon::probe_sandbox(&backend, &daemon_config, &silent())
        .await
        .expect_err("the daemon refuses to start");
    assert!(
        matches!(refused, crate::daemon::StartError::Unavailable(_)),
        "{refused}"
    );
}

#[tokio::test]
async fn the_probe_writes_its_policy_under_the_daemons_state_not_the_project() {
    let root = TempDir::new().expect("a temporary directory");
    let (run, calls) = fake_run(BTreeMap::new());
    let sandbox = bailey_with(
        &config(),
        &root.path().to_string_lossy(),
        run,
        BaileyOptions::default(),
    );

    let _ = sandbox.probe().await;

    let taken = calls.lock().unwrap();
    let trusted = taken
        .iter()
        .find(|call| call[0] == "trust")
        .map(|call| call[1].clone())
        .unwrap_or_default();
    assert!(trusted.contains(&root.path().to_string_lossy().to_string()));
}

/// The startup probe must answer for the same isolated build every launch
/// relies on, rather than a looser run that a broken build could pass.
#[tokio::test]
async fn the_startup_probe_uses_the_isolated_launch_argv() {
    let root = TempDir::new().expect("a temporary directory");
    let mut config = config();
    config.egress_ports = vec![8443];
    let (run, calls) = fake_run(BTreeMap::new());
    let sandbox = bailey_with(
        &config,
        &root.path().to_string_lossy(),
        run,
        BaileyOptions::default(),
    );

    let _ = sandbox.probe().await;

    let policy = root
        .path()
        .join("probe")
        .join("shape.toml")
        .to_string_lossy()
        .into_owned();
    let expected = vec![
        "run".to_owned(),
        "--isolate".to_owned(),
        "--config".to_owned(),
        policy.clone(),
        "--profile".to_owned(),
        "ai-agent".to_owned(),
        "--quiet".to_owned(),
        "--".to_owned(),
        "true".to_owned(),
    ];
    let taken = calls.lock().unwrap();
    assert!(
        taken.contains(&expected),
        "the isolated probe argv was not run: {taken:?}"
    );

    let written = std::fs::read_to_string(&policy).expect("the probe policy");
    assert!(
        written.contains("egress_allow = [{ host = \"*\", port = 8443 }]"),
        "{written}"
    );
    assert!(
        !written.contains("egress_allow = [{ host = \"*\", port = 443 }]"),
        "{written}"
    );
    assert!(
        written.contains(&format!("file_max = \"{}\"", defaults::FILE_MAX)),
        "{written}"
    );
    assert!(written.contains("tmp_size = \"2g\""), "{written}");
    assert!(written.contains("shm_size = \"1g\""), "{written}");
}

/// An offline session reaches no provider, so the probe cannot use the agent
/// profile that opens egress. A looser probe would accept a build the session
/// cannot actually run.
#[tokio::test]
async fn the_startup_probe_uses_the_offline_profile_when_the_network_is_off() {
    let root = TempDir::new().expect("a temporary directory");
    let mut config = config();
    config.network = NetworkMode::None;
    let (run, calls) = fake_run(BTreeMap::new());
    let sandbox = bailey_with(
        &config,
        &root.path().to_string_lossy(),
        run,
        BaileyOptions::default(),
    );

    let _ = sandbox.probe().await;

    let policy = root
        .path()
        .join("probe")
        .join("shape.toml")
        .to_string_lossy()
        .into_owned();
    let expected = vec![
        "run".to_owned(),
        "--isolate".to_owned(),
        "--config".to_owned(),
        policy.clone(),
        "--profile".to_owned(),
        "untrusted".to_owned(),
        "--quiet".to_owned(),
        "--".to_owned(),
        "true".to_owned(),
    ];
    let taken = calls.lock().unwrap();
    assert!(
        taken.contains(&expected),
        "the offline probe argv was not run: {taken:?}"
    );

    let written = std::fs::read_to_string(&policy).expect("the probe policy");
    assert!(!written.contains("egress_allow"), "{written}");
}

/// A failed isolated probe names the program on its own, the path PATH
/// resolved it to, the first version line and the first error line. Doctor
/// passed, so the refusal must not call the tool missing or blame doctor,
/// and a libc hint must wait for the version output to name one.
#[tokio::test]
async fn refusal_names_binary_and_error() {
    let root = TempDir::new().expect("a temporary directory");
    let mut answers = BTreeMap::new();
    answers.insert(
        "--version".to_owned(),
        (
            Some(0),
            Some(
                "bailey 0.2.3, built for x86_64-unknown-linux-gnu\n\
                 a trailing line from the build metadata"
                    .to_owned(),
            ),
            None,
        ),
    );
    answers.insert(
        "run".to_owned(),
        (
            Some(3),
            None,
            Some("error: isolation unavailable\nsecond line".to_owned()),
        ),
    );
    let (run, calls) = fake_run(answers);
    let lookup: crate::sandbox::runtime::Lookup =
        Arc::new(|name| (name == "bailey").then(|| "/usr/local/bin/bailey".to_owned()));
    let sandbox = bailey_with(
        &config(),
        &root.path().to_string_lossy(),
        run,
        BaileyOptions {
            lookup: Some(lookup),
            ..BaileyOptions::default()
        },
    );

    let error = sandbox
        .probe()
        .await
        .expect_err("a bad isolated build is refused at startup")
        .to_string();

    let probe_line = error
        .lines()
        .find(|line| line.contains("--isolate"))
        .expect("the isolated probe refusal");
    assert!(
        probe_line.split_whitespace().any(|word| word == "bailey"),
        "the refusal does not name bailey on its own: {error}"
    );
    assert!(probe_line.contains("/usr/local/bin/bailey"), "{error}");
    assert!(
        error.contains(
            "bailey --version answered: bailey 0.2.3, built for x86_64-unknown-linux-gnu"
        ),
        "{error}"
    );
    assert!(
        !error.contains("a trailing line from the build metadata"),
        "{error}"
    );
    assert!(error.contains("error: isolation unavailable"), "{error}");
    assert!(!error.contains("second line"), "{error}");
    assert!(error.contains("--isolate"), "{error}");
    assert!(!error.contains("not installed"), "{error}");
    assert!(!error.contains("doctor failed"), "{error}");
    assert!(!error.contains("use a glibc build"), "{error}");
    assert!(!error.contains("musl"), "{error}");
    assert_eq!(
        calls
            .lock()
            .unwrap()
            .iter()
            .filter(|call| call[0] == "--version")
            .count(),
        1
    );
}

/// When the version output names musl itself, the refusal points at a glibc
/// asset. A version string that only looks old must not trigger that hint.
#[tokio::test]
async fn a_libc_hint_waits_for_the_version_output_to_name_it() {
    let root = TempDir::new().expect("a temporary directory");
    for (version, named) in [
        ("bailey 0.2.3 (x86_64-unknown-linux-musl)", true),
        ("bailey 0.2.3 (x86_64-unknown-linux-gnu)", false),
    ] {
        let mut answers = BTreeMap::new();
        answers.insert(
            "--version".to_owned(),
            (Some(0), Some(version.to_owned()), None),
        );
        answers.insert(
            "run".to_owned(),
            (Some(1), None, Some("bad build".to_owned())),
        );
        let (run, _calls) = fake_run(answers);
        let sandbox = bailey_with(
            &config(),
            &root.path().to_string_lossy(),
            run,
            BaileyOptions::default(),
        );

        let error = sandbox
            .probe()
            .await
            .expect_err("a bad isolated build is refused at startup")
            .to_string();

        assert_eq!(error.contains("glibc"), named, "{error}");
    }
}

/// The probe grants the installed agent, not an empty runtime. A build that
/// cannot grant it would otherwise pass startup and fail every launch.
#[tokio::test]
async fn the_probe_policy_grants_the_real_agent_runtime() {
    let root = TempDir::new().expect("a temporary directory");
    let (run, _calls) = fake_run(BTreeMap::new());
    let sandbox = bailey_with(
        &config(),
        &root.path().to_string_lossy(),
        run,
        BaileyOptions {
            lookup: Some(Arc::new(fake_agent)),
            ..BaileyOptions::default()
        },
    );

    let _ = sandbox.probe().await;

    let written =
        std::fs::read_to_string(root.path().join("probe/shape.toml")).expect("the probe policy");
    let read = written
        .lines()
        .find(|line| line.starts_with("read = ["))
        .expect("a read grant");
    assert!(
        read.contains("\"/usr/local/bin\""),
        "the resolved agent directory is not granted: {read}"
    );
    let execute = written
        .lines()
        .find(|line| line.starts_with("execute = ["))
        .expect("an execute grant");
    assert!(
        execute.contains("\"/usr/local/bin\""),
        "the resolved agent directory cannot be executed: {execute}"
    );
}

/// The per-launch check runs the same isolated command as the startup probe.
#[tokio::test]
async fn the_per_launch_check_uses_the_same_isolated_argv() {
    let (run, calls) = fake_run(BTreeMap::new());
    let sandbox = bailey_with(&config(), "/state", run, BaileyOptions::default());

    sandbox
        .verify_policy_applies(NetworkMode::Restricted, "/state/s-1/policy.toml")
        .await
        .expect("an applying policy");

    let expected = vec![
        "run".to_owned(),
        "--isolate".to_owned(),
        "--config".to_owned(),
        "/state/s-1/policy.toml".to_owned(),
        "--profile".to_owned(),
        "ai-agent".to_owned(),
        "--quiet".to_owned(),
        "--".to_owned(),
        "true".to_owned(),
    ];
    assert_eq!(*calls.lock().unwrap(), [expected]);
}

#[test]
fn the_agent_args_lead_with_the_run_and_the_config() {
    let args = bailey_args(&config(), &launch(), "/state/s-1/policy.toml", None);

    assert_eq!(
        args[..6],
        [
            "run",
            "--isolate",
            "--config",
            "/state/s-1/policy.toml",
            "--profile",
            "ai-agent"
        ]
    );
    let said = args.join(" ");
    assert!(said.contains("kage rpc"));
    assert!(said.contains("-m zai-coding-cn/glm-5.3"));
    assert!(!args.contains(&"--continue".to_owned()));
}

#[test]
fn hiding_the_host_address_asks_the_backend_for_a_private_namespace() {
    let plain = bailey_args(&config(), &launch(), "/p.toml", None);
    assert!(!plain.contains(&"--proxy-net".to_owned()));

    let mut hidden = config();
    hidden.hide_host_address = true;
    let hidden = bailey_args(&hidden, &launch(), "/p.toml", None);
    assert!(hidden.join(" ").contains("--isolate --proxy-net --config"));
}

#[test]
fn a_session_with_no_network_runs_under_the_offline_profile() {
    let mut offline = config();
    offline.network = NetworkMode::None;
    let args = bailey_args(&offline, &launch(), "/p.toml", None);
    assert!(args.join(" ").contains("--profile untrusted"));
}

#[test]
fn a_resumed_session_takes_no_flag_history_continues_over_the_protocol() {
    let resumed = SandboxLaunch {
        resume: true,
        ..launch()
    };
    let fresh = bailey_args(&config(), &launch(), "/p.toml", None);
    let resumed = bailey_args(&config(), &resumed, "/p.toml", None);
    assert_eq!(fresh, resumed);
}

/// The agent is told where its memory is, not what is in it. The block is
/// the session's own state, and a command line is readable by every user on
/// the host; naming the file also keeps a host path out of the agent's view.
#[test]
fn the_memory_is_named_where_no_host_path_leaks() {
    let root = tempfile::tempdir().expect("a state directory");
    let memory = root.path().join("memory.md");
    std::fs::write(&memory, "remember this").expect("written");
    let with_prompt = SandboxLaunch {
        system_prompt_path: Some(memory.display().to_string()),
        ..launch()
    };
    let args = bailey_args(&config(), &with_prompt, "/p.toml", None);

    let said = args.join(" ");
    assert!(said.contains("--system-file /state/memory.md"), "{said}");
    assert!(!said.contains("remember this"), "{said}");
    assert!(!said.contains(&root.path().display().to_string()), "{said}");
}

/// The daemon's own environment holds the chat token.
#[test]
fn the_environment_is_rebuilt_from_a_named_list_not_inherited() {
    let source = BTreeMap::from([
        ("PATH".to_owned(), "/usr/bin".to_owned()),
        ("LANG".to_owned(), "en_GB.UTF-8".to_owned()),
        ("CHAT_TOKEN".to_owned(), "the-bot-token".to_owned()),
        ("HOME".to_owned(), "/home/operator".to_owned()),
    ]);
    let launch_env = BTreeMap::from([("ZAI_API_KEY".to_owned(), "provider-secret".to_owned())]);
    let env = session_environment(&launch_env, &source, "/state/s-1/home");

    assert_eq!(
        env.get("ZAI_API_KEY").map(String::as_str),
        Some("provider-secret")
    );
    assert_eq!(env.get("PATH").map(String::as_str), Some("/usr/bin"));
    assert_eq!(env.get("LANG").map(String::as_str), Some("en_GB.UTF-8"));
    assert_eq!(env.get("CHAT_TOKEN"), None);
    assert_eq!(env.get("HOME").map(String::as_str), Some("/state/s-1/home"));

    // The session's own, which the agent writes, do not replace them for
    // the tool. The policy sets them for the target alone.
    let launch_env = BTreeMap::from([
        ("XDG_CONFIG_HOME".to_owned(), "/state/kage".to_owned()),
        ("XDG_CACHE_HOME".to_owned(), "/state/kage".to_owned()),
    ]);
    let env = session_environment(&launch_env, &source, "/state/s-1/home");
    assert_eq!(
        env.get("XDG_CONFIG_HOME").map(String::as_str),
        Some("/home/operator/.config")
    );
    assert_eq!(env.get("XDG_CACHE_HOME"), None);
}

/// Per-session limits are applied only when the tool has a cgroup it may
/// create children in, and it is told about one through this. Without it
/// crossing, an operator can set it on the service and watch it do nothing.
#[test]
fn the_cgroup_the_tool_may_use_is_passed_through() {
    let source = BTreeMap::from([
        (
            "BAILEY_CGROUP_ROOT".to_owned(),
            "/sys/fs/cgroup/system.slice/errand.service".to_owned(),
        ),
        ("CHAT_TOKEN".to_owned(), "secret".to_owned()),
    ]);
    let env = session_environment(&BTreeMap::new(), &source, "/state/s-1/home");

    assert_eq!(
        env.get("BAILEY_CGROUP_ROOT").map(String::as_str),
        Some("/sys/fs/cgroup/system.slice/errand.service")
    );
    assert_eq!(env.get("CHAT_TOKEN"), None);
}

/// bailey reads its global config, profiles, and trust store from the XDG
/// directories, falling back to HOME, which here is the session's private
/// home. A planted file there would run hooks as the daemon user, so the
/// tool is pointed at the operator's own directories instead.
#[test]
fn the_tool_reads_user_config_and_data_from_the_operator_dirs() {
    let source = BTreeMap::from([("HOME".to_owned(), "/home/operator".to_owned())]);
    let env = session_environment(&BTreeMap::new(), &source, "/state/s-1/home");

    assert_eq!(
        env.get("XDG_CONFIG_HOME").map(String::as_str),
        Some("/home/operator/.config")
    );
    assert_eq!(
        env.get("XDG_DATA_HOME").map(String::as_str),
        Some("/home/operator/.local/share")
    );
    assert_eq!(env.get("HOME").map(String::as_str), Some("/state/s-1/home"));
}

/// The daemon's own XDG directories win when they name absolute paths, so an
/// operator override keeps working.
#[test]
fn an_absolute_operator_xdg_directory_is_kept() {
    let source = BTreeMap::from([
        ("HOME".to_owned(), "/home/operator".to_owned()),
        (
            "XDG_CONFIG_HOME".to_owned(),
            "/etc/operator-config".to_owned(),
        ),
        (
            "XDG_DATA_HOME".to_owned(),
            "/var/lib/operator-data".to_owned(),
        ),
    ]);
    let env = session_environment(&BTreeMap::new(), &source, "/state/s-1/home");

    assert_eq!(
        env.get("XDG_CONFIG_HOME").map(String::as_str),
        Some("/etc/operator-config")
    );
    assert_eq!(
        env.get("XDG_DATA_HOME").map(String::as_str),
        Some("/var/lib/operator-data")
    );
}

/// A relative XDG directory would resolve against the tool's working
/// directory, which is the project the agent writes, so it falls back to the
/// operator's home like an unset one.
#[test]
fn a_relative_operator_xdg_directory_falls_back_to_the_home() {
    let source = BTreeMap::from([
        ("HOME".to_owned(), "/home/operator".to_owned()),
        ("XDG_CONFIG_HOME".to_owned(), "relative/config".to_owned()),
        ("XDG_DATA_HOME".to_owned(), String::new()),
    ]);
    let env = session_environment(&BTreeMap::new(), &source, "/state/s-1/home");

    assert_eq!(
        env.get("XDG_CONFIG_HOME").map(String::as_str),
        Some("/home/operator/.config")
    );
    assert_eq!(
        env.get("XDG_DATA_HOME").map(String::as_str),
        Some("/home/operator/.local/share")
    );
}

/// Stands in for an installed agent, so a probe does not depend on the host.
/// CI has no kage on PATH, and these tests are about what the report says.
fn fake_agent(name: &str) -> Option<String> {
    (name == "kage").then(|| "/usr/local/bin/kage".to_owned())
}

/// Stands in for the agent's own answer to being asked which providers it
/// knows, and records what it was run with.
fn fake_kage(code: i32, stdout: &'static str) -> (Run, Calls) {
    let calls: Calls = Arc::new(Mutex::new(Vec::new()));
    let call_log = Arc::clone(&calls);
    let run = move |args: Vec<String>, _cwd: Option<String>, _stdin: Option<String>| {
        call_log.lock().unwrap().push(args);
        Box::pin(async move {
            Ok(super::super::RunResult {
                code,
                stdout: stdout.to_owned(),
                stderr: "error: unrecognized subcommand 'providers'".to_owned(),
            })
        }) as super::super::RunFuture<super::super::RunResult>
    };
    (Arc::new(run), calls)
}

/// The kage asked is the one on PATH that sessions run, and the probe keeps
/// its answer for every launch.
#[tokio::test]
async fn the_hosts_own_kage_is_asked_which_providers_it_knows() {
    let root = TempDir::new().expect("a temporary directory");
    let (run, _calls) = fake_run(BTreeMap::new());
    let (kage, asked) = fake_kage(0, INSTALLED_JSON);
    let sandbox = bailey_with(
        &config(),
        &root.path().to_string_lossy(),
        run,
        BaileyOptions {
            lookup: Some(Arc::new(fake_agent)),
            kage: Some(kage),
            ..BaileyOptions::default()
        },
    );

    sandbox.probe().await.expect("a report");

    assert_eq!(
        *asked.lock().unwrap(),
        [["/usr/local/bin/kage", "providers", "--json"]]
    );
    assert!(
        sandbox
            .kage_providers
            .get()
            .expect("kept")
            .overrides("openai")
    );
}

/// A kage too old to say which providers it knows would have its sessions
/// written by a guess, so the backend refuses to start instead.
#[tokio::test]
async fn a_kage_that_cannot_list_its_providers_is_refused_at_startup() {
    let root = TempDir::new().expect("a temporary directory");
    let (run, _calls) = fake_run(BTreeMap::new());
    let sandbox = bailey_with(
        &config(),
        &root.path().to_string_lossy(),
        run,
        BaileyOptions {
            lookup: Some(Arc::new(fake_agent)),
            kage: Some(fake_kage(2, "").0),
            ..BaileyOptions::default()
        },
    );

    let error = sandbox.probe().await.expect_err("refused").to_string();
    assert!(error.contains("unrecognized subcommand"), "{error}");
    assert!(error.contains("update kage"), "{error}");
    assert!(sandbox.kage_providers.get().is_err());
}

/// The report must never describe a tighter boundary than the one applied.
#[tokio::test]
async fn extra_grants_are_named_in_what_the_backend_reports() {
    let root = TempDir::new().expect("a temporary directory");
    let (run, _calls) = fake_run(BTreeMap::new());
    let mut config = config();
    config.policy_extra = Some(PolicyExtraConfig {
        read: vec!["/opt/toolchains".to_owned()],
        write: vec!["/srv/output".to_owned()],
        execute: Vec::new(),
    });
    let sandbox = bailey_with(
        &config,
        &root.path().to_string_lossy(),
        run,
        BaileyOptions {
            lookup: Some(Arc::new(fake_agent)),
            kage: Some(fake_kage(0, INSTALLED_JSON).0),
            ..BaileyOptions::default()
        },
    );

    let report = sandbox.probe().await.expect("a report");
    let said = report.notes.join("\n");

    assert!(said.contains("grants 2 path(s) beyond the generated policy"));
    assert!(said.contains("1 of them writable"));
    assert!(said.contains("/srv/output"));
}

/// Names only: a value is the operator's own and may be anything.
#[tokio::test]
async fn variables_set_by_configuration_are_named_in_what_the_backend_reports() {
    let root = TempDir::new().expect("a temporary directory");
    let (run, _calls) = fake_run(BTreeMap::new());
    let mut config = config();
    config.env = Some(BTreeMap::from([(
        "CARGO_HOME".to_owned(),
        "/var/cache/cargo".to_owned(),
    )]));
    let sandbox = bailey_with(
        &config,
        &root.path().to_string_lossy(),
        run,
        BaileyOptions {
            lookup: Some(Arc::new(fake_agent)),
            kage: Some(fake_kage(0, INSTALLED_JSON).0),
            ..BaileyOptions::default()
        },
    );

    let said = sandbox.probe().await.expect("a report").notes.join("\n");

    assert!(said.contains("sessions are given CARGO_HOME from configuration"));
    assert!(!said.contains("/var/cache/cargo"));
}

#[test]
fn proxy_egress_passes_the_proxy_flag_and_drops_the_plain_one() {
    let mut config = config();
    config.hide_host_address = true; // would add --proxy-net on its own
    config.egress = EgressConfig {
        mode: EgressMode::Proxy,
        allow: vec!["github.com".to_owned()],
        allow_internal: false,
    };
    let args = bailey_args(&config, &launch(), "/p.toml", Some(54_321));
    assert!(
        args.join(" ")
            .contains(&format!("--egress-proxy {}", egress_proxy_endpoint(54_321)))
    );
    // --egress-proxy implies --proxy-net, so the plain flag is not added on top.
    assert!(!args.contains(&"--proxy-net".to_owned()));
}

#[test]
fn proxy_egress_without_a_running_broker_adds_no_flag() {
    // The port is none when no broker was started; the run stays as it was
    // rather than naming a proxy that is not there.
    let mut config = config();
    config.egress = EgressConfig {
        mode: EgressMode::Proxy,
        allow: Vec::new(),
        allow_internal: false,
    };
    let args = bailey_args(&config, &launch(), "/p.toml", None);
    assert!(!args.contains(&"--egress-proxy".to_owned()));
}

#[test]
fn open_egress_never_names_the_proxy_even_given_a_port() {
    let mut open = config();
    open.egress = EgressConfig {
        mode: EgressMode::Open,
        allow: Vec::new(),
        allow_internal: false,
    };
    let args = bailey_args(&open, &launch(), "/p.toml", Some(54_321));
    assert!(!args.contains(&"--egress-proxy".to_owned()));
}

#[test]
fn the_proxy_endpoint_and_url_are_built_from_the_map_address_and_port() {
    assert_eq!(egress_proxy_endpoint(8443), "169.254.169.1:8443");
    let secret = "run-secret";
    assert_eq!(
        egress_proxy_url("169.254.169.1", 8443, secret),
        "http://session:run-secret@169.254.169.1:8443"
    );
    assert!(!egress_proxy_endpoint(8443).contains(secret));
}

#[test]
fn egress_env_carries_the_credential_in_all_four_proxy_variables() {
    let mut config = config();
    config.env = Some(BTreeMap::from([(
        "CARGO_HOME".to_owned(),
        "/cache".to_owned(),
    )]));
    let broker = session_broker(8443, "run-secret");
    let env = BaileySandbox::egress_env(&config, Some(&broker)).unwrap();
    for name in ["HTTPS_PROXY", "https_proxy", "HTTP_PROXY", "http_proxy"] {
        assert_eq!(env[name], "http://session:run-secret@169.254.169.1:8443");
    }
    for name in ["NO_PROXY", "no_proxy"] {
        assert_eq!(env[name], "169.254.169.1");
    }
    assert_eq!(env["NODE_USE_ENV_PROXY"], "1");
    assert_eq!(env["CARGO_HOME"], "/cache");

    let args = bailey_args(&config, &launch(), "/p.toml", Some(8443));
    let proxy_flag = args.iter().position(|arg| arg == "--egress-proxy").unwrap();
    assert_eq!(args[proxy_flag + 1], "169.254.169.1:8443");
    assert!(!args.iter().any(|arg| arg.contains("run-secret")));
}

#[test]
fn egress_env_names_no_proxy_without_a_broker_or_outside_proxy_mode() {
    for broker in [None, Some(session_broker(8443, "run-secret"))] {
        for env in [
            None,
            Some(BTreeMap::from([
                ("CARGO_HOME".to_owned(), "/cache".to_owned()),
                ("HTTP_PROXY".to_owned(), "http://operator:8080".to_owned()),
                ("NO_PROXY".to_owned(), "operator.example".to_owned()),
            ])),
        ] {
            let mut config = config();
            config.env = env.clone();
            // A broker only matters under proxy mode, and none at all leaves
            // the operator env as it was in any mode.
            if broker.is_some() {
                config.egress.mode = EgressMode::Open;
            }
            assert_eq!(BaileySandbox::egress_env(&config, broker.as_ref()), env);
        }
    }
}

/// A session started on a provider other than the default still carries no
/// real key under a broker: its variable holds that provider's nonce, and a
/// provider the broker cannot route loses its variable.
#[test]
fn no_real_key_crosses_under_a_broker_whichever_provider_starts() {
    let credential_names = BTreeMap::from([
        ("default".to_owned(), "DEFAULT_KEY".to_owned()),
        ("other".to_owned(), "OTHER_KEY".to_owned()),
        ("unrouted".to_owned(), "UNROUTED_KEY".to_owned()),
    ]);
    let nonces = BTreeMap::from([
        ("default".to_owned(), "n-default".to_owned()),
        ("other".to_owned(), "n-other".to_owned()),
    ]);
    let env = BTreeMap::from([
        ("OTHER_KEY".to_owned(), "real-other".to_owned()),
        ("UNROUTED_KEY".to_owned(), "real-unrouted".to_owned()),
        ("GH_TOKEN".to_owned(), "gh".to_owned()),
    ]);

    assert_eq!(
        brokered_env(&env, &credential_names, &nonces),
        BTreeMap::from([
            ("DEFAULT_KEY".to_owned(), "n-default".to_owned()),
            ("OTHER_KEY".to_owned(), "n-other".to_owned()),
            ("GH_TOKEN".to_owned(), "gh".to_owned()),
        ])
    );
}

/// A session broker that never listened, for what a launch derives from one.
fn session_broker(port: u16, secret: &str) -> SessionBroker {
    SessionBroker {
        broker: Broker::new(
            Vec::new(),
            vec![443],
            silent(),
            Vec::new(),
            false,
            String::new(),
            None,
        ),
        port,
        proxy_secret: secret.to_owned(),
        nonces: BTreeMap::new(),
        credential_names: BTreeMap::new(),
    }
}

fn template() -> BrokerTemplate {
    BrokerTemplate {
        allow: vec!["api.example.com".to_owned()],
        ports: vec![443],
        allow_internal: false,
        log: silent(),
        providers: vec![ProviderUpstream {
            name: "zai-coding-cn".to_owned(),
            prefix: "/provider/zai-coding-cn".to_owned(),
            upstream: "https://api.example.com/v4".to_owned(),
            credential: "real-key".to_owned(),
            policy: RoutePolicy::default(),
        }],
        credential_names: BTreeMap::from([("zai-coding-cn".to_owned(), "ZAI_KEY".to_owned())]),
        receipts: None,
        now: Arc::new(|| 0),
        connect_timeout: crate::sandbox::broker::DIAL_TIMEOUT,
    }
}

/// Whether nothing accepts on a loopback port any more. The accept loop
/// learns of a close on the runtime, so the port is given a moment to go.
async fn stops_listening(port: u16) -> bool {
    for _ in 0..100 {
        if tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .is_err()
        {
            return true;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    false
}

/// The proxy secret and broker port a launch wrote into its policy.
fn proxy_in_policy(state_dir: &std::path::Path) -> (String, u16) {
    let policy = std::fs::read_to_string(state_dir.join("policy.toml")).expect("a policy");
    let url = policy
        .split_once("HTTPS_PROXY = \"")
        .and_then(|(_, rest)| rest.split_once('"'))
        .map(|(url, _)| url)
        .expect("the proxy variable");
    let (secret, port) = url
        .strip_prefix("http://session:")
        .and_then(|rest| rest.split_once("@169.254.169.1:"))
        .expect("a proxy URL with a credential");
    (secret.to_owned(), port.parse().expect("a port"))
}

/// Each launch starts a broker of its own, and one that fails after starting
/// it leaves nothing listening: a session that never ran must not leave a
/// port behind that still honours what it was handed.
#[tokio::test]
async fn each_launch_has_its_own_broker_and_a_failed_one_leaves_none() {
    let root = TempDir::new().expect("a temporary directory");
    let mut answers = BTreeMap::new();
    answers.insert(
        "trust".to_owned(),
        (Some(1), None, Some("refused".to_owned())),
    );
    let (run, _calls) = fake_run(answers);
    let sandbox = Arc::new(bailey_with(
        &config(),
        &root.path().to_string_lossy(),
        run,
        BaileyOptions {
            broker: Some(template()),
            lookup: Some(Arc::new(fake_agent)),
            kage: Some(fake_kage(0, INSTALLED_JSON).0),
            ..BaileyOptions::default()
        },
    ));
    sandbox.probe().await.expect("a report");

    let mut seen = Vec::new();
    for session in ["s-1", "s-2"] {
        let state_dir = root.path().join(session);
        let launch = SandboxLaunch {
            session_id: session.to_owned(),
            state_dir: state_dir.to_string_lossy().into_owned(),
            project_path: root.path().to_string_lossy().into_owned(),
            ..launch()
        };
        let Err(error) = sandbox.launch(&launch).await else {
            panic!("the launch was meant to fail at trust");
        };
        assert!(error.0.contains("could not trust"), "{}", error.0);
        let (secret, port) = proxy_in_policy(&state_dir);
        assert!(
            stops_listening(port).await,
            "{session} left port {port} open"
        );
        seen.push((secret, port));
    }
    assert_ne!(seen[0].0, seen[1].0, "two sessions shared a proxy secret");
}

/// Stopping a session closes its broker, so nothing it was handed is
/// honoured once it is asked to stop.
#[tokio::test]
async fn stopping_a_session_closes_its_broker() {
    let started = template()
        .start("s-1", None, crate::sandbox::broker::BrokerListen::Tcp)
        .await
        .expect("a broker");
    let port = started.port;
    let env = BTreeMap::from([("PATH".to_owned(), std::env::var("PATH").unwrap_or_default())]);
    let spawned = crate::sandbox::spawn::spawn_agent("sleep", &["30".to_owned()], Some(&env), None)
        .expect("a stand-in for the launcher");
    let (run, _calls) = fake_run(BTreeMap::new());
    let handle = crate::sandbox::SandboxHandle::Bailey(Box::new(crate::sandbox::BaileyStop {
        session_id: "s-1".to_owned(),
        name: "errand-s-1".to_owned(),
        project_path: "/projects/demo".to_owned(),
        spawned: Arc::new(spawned),
        policy: "/state/s-1/policy.toml".to_owned(),
        run,
        grace_ms: 1_000,
        log: silent(),
        broker: Mutex::new(Some(started.broker)),
        stopped: std::sync::atomic::AtomicBool::new(false),
    }));
    assert!(
        tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .is_ok()
    );

    handle.stop().await;

    assert!(
        stops_listening(port).await,
        "the broker outlived its session"
    );
}

/// A brokered provider the configuration gained after the broker was built
/// has no route, so its key is taken out rather than crossing whole. One
/// whose key is meant to cross keeps it.
#[test]
fn a_provider_added_since_startup_does_not_cross_with_its_key() {
    let mut broker = session_broker(4100, "secret");
    broker.credential_names = BTreeMap::from([("zai".to_owned(), "ZAI_KEY".to_owned())]);
    broker.nonces = BTreeMap::from([("zai".to_owned(), "n-zai".to_owned())]);
    let mut launch = launch();
    launch.env = BTreeMap::from([
        ("ZAI_KEY".to_owned(), "real-zai".to_owned()),
        ("ADDED_KEY".to_owned(), "real-added".to_owned()),
        ("WHOLE_KEY".to_owned(), "real-whole".to_owned()),
    ]);
    launch.credential_names = BTreeMap::from([
        ("zai".to_owned(), "ZAI_KEY".to_owned()),
        ("added".to_owned(), "ADDED_KEY".to_owned()),
        ("whole".to_owned(), "WHOLE_KEY".to_owned()),
    ]);
    launch.providers = serde_json::from_value(serde_json::json!({
        "added": { "baseUrl": "https://added.example/v1" },
        "whole": { "broker": false },
    }))
    .unwrap();

    let env = session_env(&launch, Some(&broker));

    assert_eq!(env.get("ZAI_KEY").map(String::as_str), Some("n-zai"));
    assert_eq!(env.get("ADDED_KEY"), None);
    assert_eq!(env.get("WHOLE_KEY").map(String::as_str), Some("real-whole"));
}

/// A launch after the settings are replaced, as a reload does, is brokered by
/// the new routes, so a provider added to the file reaches the agent through
/// the broker rather than at the address the file names.
#[tokio::test]
async fn a_launch_after_a_reload_is_brokered_by_the_new_routes() {
    let root = TempDir::new().expect("a temporary directory");
    let mut answers = BTreeMap::new();
    answers.insert(
        "trust".to_owned(),
        (Some(1), None, Some("refused".to_owned())),
    );
    let (run, _calls) = fake_run(answers);
    let sandbox = Arc::new(bailey_with(
        &config(),
        &root.path().to_string_lossy(),
        run,
        BaileyOptions {
            broker: Some(template()),
            lookup: Some(Arc::new(fake_agent)),
            kage: Some(fake_kage(0, INSTALLED_JSON).0),
            ..BaileyOptions::default()
        },
    ));
    sandbox.probe().await.expect("a report");

    let mut reloaded = template();
    reloaded.providers[0].name = "zai-proxy".to_owned();
    reloaded.providers[0].prefix = "/provider/zai-proxy".to_owned();
    sandbox.settings().replace(LaunchSettings {
        sandbox: config(),
        broker: Some(reloaded),
        built_in: BTreeMap::new(),
    });

    let state_dir = root.path().join("s-1");
    let launch = SandboxLaunch {
        session_id: "s-1".to_owned(),
        state_dir: state_dir.to_string_lossy().into_owned(),
        project_path: root.path().to_string_lossy().into_owned(),
        providers: serde_json::from_value(serde_json::json!({
            "zai-proxy": {
                "baseUrl": "http://localhost:8080",
                "kind": "anthropic",
                "models": [{ "id": "glm-5.3-flash" }],
            },
        }))
        .unwrap(),
        ..launch()
    };
    let _ = sandbox.launch(&launch).await;

    let written = std::fs::read_to_string(state_dir.join("kage/kage/config.toml"))
        .expect("the agent's configuration");
    assert!(written.contains("/provider/zai-proxy\""), "{written}");
    assert!(!written.contains("localhost:8080"), "{written}");
    assert!(!written.contains("zai-coding-cn"), "{written}");
}
