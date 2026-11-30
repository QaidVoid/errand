//! Live checks that a brokered bailey session can reach its broker and no
//! host service directly, run against the real tool.
//!
//! Every test here is ignored, since it needs bailey installed and a kernel
//! with Landlock and user namespaces. Run them by hand with
//! `cargo test sandbox::bailey::live_tests -- --ignored --test-threads=1`.
//!
//! The session is started as a launch starts one: with the arguments
//! [`bailey_args`] builds and a policy [`policy_contents`] writes, under the
//! default proxy mode. Only the command after `--` differs. It is this test
//! binary run again, told where to connect by an extra argument, rather than
//! a variable, since bailey builds the session's environment itself. The
//! test that is that command is `live_session_connect`, which does nothing
//! when run on its own.
//!
//! The probe check also needs two real bailey assets. Set
//! `ERRAND_BAILEY_BAD_ASSET` to a build that passes doctor but cannot run an
//! isolated command, and `ERRAND_BAILEY_GOOD_ASSET` to a working build. It
//! skips with a printed reason when either is absent, so no asset is needed
//! to run the rest of these checks.

use std::io::Read as _;
use std::net::TcpListener;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use super::{BaileyOptions, BaileySandbox, bailey_args, egress_proxy_endpoint, parse_doctor};
use crate::config::schema::{
    EgressConfig, EgressMode, IncusConfig, NetworkMode, PolicyExtraConfig, SandboxBackend,
    SandboxConfig, defaults,
};
use crate::log::{LogFields, Logger};
use crate::sandbox::RunResult;
use crate::sandbox::backend::SandboxLaunch;
use crate::sandbox::kage_providers::INSTALLED_JSON;
use crate::sandbox::policy::{PolicyOptions, policy_contents};
use crate::sandbox::runtime::AgentRuntime;
use crate::sandbox::runtime::Lookup;

/// The argument that tells this binary, run inside the sandbox, where to
/// connect. The test harness reads it as one more name filter, which matches
/// no test.
const CONNECT_TO: &str = "connect-to=";

/// How long the session waits for a connect before calling it dropped.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);

/// What a session reports for a connect its namespace drops: bailey's
/// firewall in the session's namespace lets out only the broker, and drops
/// the rest without an answer.
const DROPPED: &str = "timed-out";

/// The errno a session gets connecting to a port its policy does not admit,
/// `EACCES`: Landlock refuses it before a packet leaves. Measured on bailey
/// 0.2.3 under Linux 7.2 with Landlock ABI 10.
const NOT_ADMITTED_ERRNO: i32 = 13;

/// The session's side: connects where it is told and prints what came of
/// it. Does nothing when run without the argument, so on its own it passes
/// having checked nothing.
#[test]
#[ignore = "the session half of the live checks; run by them, not alone"]
fn live_session_connect() {
    let Some(target) =
        std::env::args().find_map(|arg| arg.strip_prefix(CONNECT_TO).map(str::to_owned))
    else {
        return;
    };
    let address = target.parse().expect("a socket address");
    let outcome = match std::net::TcpStream::connect_timeout(&address, CONNECT_TIMEOUT) {
        Ok(_) => "connected".to_owned(),
        Err(error) if error.kind() == std::io::ErrorKind::TimedOut => "timed-out".to_owned(),
        Err(error) => format!("errno={}", error.raw_os_error().unwrap_or(-1)),
    };
    println!("LIVE {outcome}");
}

/// Fails loudly, saying why, when this host cannot run bailey, so a missing
/// capability is never read as a passing check.
fn bailey_runs_here() {
    let doctor = std::process::Command::new("bailey")
        .arg("doctor")
        .output()
        .unwrap_or_else(|error| panic!("bailey could not be run here: {error}"));
    let text = format!(
        "{}\n{}",
        String::from_utf8_lossy(&doctor.stdout),
        String::from_utf8_lossy(&doctor.stderr)
    );
    let (_gaps, unavailable) = parse_doctor(&text);
    let namespaces = text
        .lines()
        .any(|line| line.trim() == "user namespaces: yes");
    assert!(
        doctor.status.success() && unavailable.is_empty() && namespaces,
        "this host cannot run bailey: {unavailable:?}\n{text}"
    );
}

/// A listener on `address`, counting the connections it takes.
fn listener(address: &str) -> (u16, Arc<AtomicUsize>) {
    let listener = TcpListener::bind(address).expect("a port to listen on");
    let port = listener.local_addr().unwrap().port();
    let taken = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&taken);
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            counted.fetch_add(1, Ordering::SeqCst);
            let mut stream = stream;
            let _ = stream.read(&mut [0; 1]);
        }
    });
    (port, taken)
}

/// This host's own address on its route out, which a session sharing the
/// host's namespace could reach a service on.
fn host_address() -> String {
    let probe = std::net::UdpSocket::bind("0.0.0.0:0").expect("a UDP socket");
    probe
        .connect("192.0.2.1:9")
        .expect("this host has a route out, whose address is the one to aim at");
    probe.local_addr().unwrap().ip().to_string()
}

/// How many connections `taken` counted, given a moment for the listener
/// thread to count one that has just been made.
fn counted(taken: &AtomicUsize, expected: usize) -> usize {
    for _ in 0..50 {
        if taken.load(Ordering::SeqCst) >= expected {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    taken.load(Ordering::SeqCst)
}

/// The configuration a daemon launches with by default, with `also` admitted
/// as an outbound port beside 443.
fn default_config(also: u16, directory: &str) -> SandboxConfig {
    SandboxConfig {
        backend: SandboxBackend::Bailey,
        require_full_enforcement: defaults::REQUIRE_FULL_ENFORCEMENT,
        network: NetworkMode::Restricted,
        egress_ports: vec![443, also],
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
        tmp_size: "64m".to_owned(),
        shm_size: "64m".to_owned(),
        disk_tmp: false,
        disk: defaults::DISK.to_owned(),
        disk_check_ms: defaults::DISK_CHECK_MS,
        grace_period_ms: defaults::GRACE_PERIOD_MS,
        policy_extra: Some(PolicyExtraConfig {
            read: vec![directory.to_owned()],
            write: Vec::new(),
            execute: vec![directory.to_owned()],
        }),
        path_extra: None,
        env: None,
    }
}

/// Runs this binary as a session launched with the default configuration,
/// its broker on `broker_port` and `also` admitted outbound, has it connect
/// to `target`, and returns what it reported.
fn session_connects(broker_port: u16, also: u16, target: &str) -> String {
    let exe = std::env::current_exe().expect("this test binary");
    let directory = exe.parent().expect("its directory").display().to_string();
    let root = tempfile::tempdir().expect("a session's directories");
    let project = root.path().join("project");
    let state = root.path().join("state");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::create_dir_all(state.join("home")).unwrap();
    let resolv = root.path().join("resolv.conf");
    std::fs::write(&resolv, "nameserver 127.0.0.1\n").unwrap();
    let config = default_config(also, &directory);
    let launch = SandboxLaunch {
        session_id: "live".to_owned(),
        project_path: project.display().to_string(),
        state_dir: state.display().to_string(),
        provider: "live".to_owned(),
        ..SandboxLaunch::default()
    };
    let policy = state.join("policy.toml");
    std::fs::write(
        &policy,
        policy_contents(&PolicyOptions {
            launch: &launch,
            network: config.network,
            egress_ports: Some(&config.egress_ports),
            runtime: &AgentRuntime::default(),
            file_max: &config.file_max,
            tmp_size: &config.tmp_size,
            shm_size: &config.shm_size,
            disk_tmp: config.disk_tmp,
            resolv_conf: &resolv.display().to_string(),
            extra: config.policy_extra.as_ref(),
            env: None,
            path_extra: None,
        }),
    )
    .unwrap();

    let mut args = bailey_args(
        &config,
        &launch,
        &policy.display().to_string(),
        Some(broker_port),
    );
    let command = args
        .iter()
        .position(|arg| arg == "--")
        .expect("the command follows --");
    args.truncate(command + 1);
    args.push(exe.display().to_string());
    args.extend([
        "sandbox::bailey::live_tests::live_session_connect".to_owned(),
        format!("{CONNECT_TO}{target}"),
        "--ignored".to_owned(),
        "--nocapture".to_owned(),
        "--test-threads=1".to_owned(),
    ]);
    let output = std::process::Command::new("bailey")
        .current_dir(&project)
        .args(&args)
        .output()
        .expect("bailey runs");
    let stdout = String::from_utf8_lossy(&output.stdout);
    stdout
        .lines()
        .find_map(|line| line.split_once("LIVE ").map(|(_, outcome)| outcome.trim()))
        .unwrap_or_else(|| {
            panic!(
                "the session reported nothing: {stdout}\n{}",
                String::from_utf8_lossy(&output.stderr)
            )
        })
        .to_owned()
}

#[test]
#[ignore = "needs bailey and user namespaces; run with --ignored"]
fn this_host_can_run_bailey() {
    bailey_runs_here();
}

/// The control: a session reaches its broker, so a refusal below is the
/// sandbox and not a session that cannot connect at all.
#[test]
#[ignore = "needs bailey and user namespaces; run with --ignored"]
fn a_brokered_session_reaches_its_broker() {
    bailey_runs_here();
    let (broker, taken) = listener("127.0.0.1:0");

    let reported = session_connects(broker, 9, &egress_proxy_endpoint(broker));

    assert_eq!(reported, "connected");
    assert_eq!(counted(&taken, 1), 1);
}

/// A port the policy admits is still not a way out: a host service on that
/// port is never reached, at the host's loopback, at its own address, or at
/// the address the session reaches its broker at, which maps to the host's
/// loopback. Landlock admits the port, so the drop is the namespace and its
/// firewall, which let out only the broker's port.
#[test]
#[ignore = "needs bailey and user namespaces; run with --ignored"]
fn an_admitted_port_reaches_no_host_service_directly() {
    bailey_runs_here();
    let (broker, _) = listener("127.0.0.1:0");
    let (service, taken) = listener("0.0.0.0:0");

    for target in [
        format!("127.0.0.1:{service}"),
        format!("{}:{service}", host_address()),
        egress_proxy_endpoint(service),
    ] {
        let reported = session_connects(broker, service, &target);
        assert_eq!(reported, DROPPED, "{target}");
    }
    assert_eq!(counted(&taken, 0), 0);
}

/// A port the policy does not admit is refused at once by Landlock, with one
/// errno.
#[test]
#[ignore = "needs bailey and user namespaces; run with --ignored"]
fn a_port_not_admitted_is_refused_at_once() {
    bailey_runs_here();
    let (broker, _) = listener("127.0.0.1:0");

    let reported = session_connects(broker, 9, "1.1.1.1:8443");

    assert_eq!(reported, format!("errno={NOT_ADMITTED_ERRNO}"));
}

/// The broker's own port, aimed at the host directly rather than at the
/// broker's address, reaches nothing.
#[test]
#[ignore = "needs bailey and user namespaces; run with --ignored"]
fn the_broker_port_reaches_nothing_but_the_broker() {
    bailey_runs_here();
    let (broker, taken) = listener("127.0.0.1:0");

    let reported = session_connects(broker, 9, &format!("127.0.0.1:{broker}"));

    assert_eq!(reported, DROPPED);
    assert_eq!(taken.load(Ordering::SeqCst), 0);
}

/// Runs the named asset with the arguments a backend would hand to bailey.
fn asset_run(asset: &str) -> crate::sandbox::Run {
    let program = asset.to_owned();
    Arc::new(move |args, cwd, stdin| {
        let program = program.clone();
        Box::pin(async move {
            let mut command = std::process::Command::new(&program);
            command.args(&args);
            if let Some(cwd) = cwd {
                command.current_dir(cwd);
            }
            if stdin.is_some() {
                use std::process::Stdio;
                command.stdin(Stdio::null());
            }
            let output = command.output().map_err(std::io::Error::other)?;
            Ok(RunResult {
                code: output.status.code().unwrap_or(-1),
                stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
                stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
            })
        })
    })
}

/// Resolves bailey to the named asset and kage to the host's agent, which a
/// probe policy grants and which the daemon also needs at startup.
fn asset_lookup(asset: &str) -> Lookup {
    let program = asset.to_owned();
    Arc::new(move |name| {
        if name == "bailey" {
            Some(program.clone())
        } else {
            crate::sandbox::runtime::which(name)
        }
    })
}

/// A probe over one real asset, with the host's kage answered from a fixture
/// so the check needs no provider list from an installed agent.
fn probe_with(asset: &str, state_root: &str, run: crate::sandbox::Run) -> BaileySandbox {
    let kage: crate::sandbox::Run = Arc::new(|_args, _cwd, _stdin| {
        Box::pin(async {
            Ok(RunResult {
                code: 0,
                stdout: INSTALLED_JSON.to_owned(),
                stderr: String::new(),
            })
        })
    });
    let log = Logger::new(LogFields::new(), Arc::new(|_level, _line| {}));
    BaileySandbox::new(
        default_config(443, state_root),
        log,
        state_root.to_owned(),
        run,
        BaileyOptions {
            lookup: Some(asset_lookup(asset)),
            kage: Some(kage),
            ..BaileyOptions::default()
        },
    )
}

/// The isolated command the daemon runs when it probes the generated policy.
/// Used to read the error a real asset gives, so the refusal can be checked
/// against what the asset actually said.
fn probe_argv(policy: &str) -> Vec<String> {
    vec![
        "run".to_owned(),
        "--isolate".to_owned(),
        "--config".to_owned(),
        policy.to_owned(),
        "--profile".to_owned(),
        "ai-agent".to_owned(),
        "--quiet".to_owned(),
        "--".to_owned(),
        "true".to_owned(),
    ]
}

/// Reads a named asset, or prints why the check is skipped and returns none.
fn asset_from_env(name: &str) -> Option<String> {
    match std::env::var(name) {
        Ok(path) if !path.trim().is_empty() => {
            let path = path.trim().to_owned();
            if std::path::Path::new(&path).is_file() {
                Some(path)
            } else {
                println!("SKIP {name} names no file: {path}");
                None
            }
        }
        Ok(_) => {
            println!("SKIP {name} is empty");
            None
        }
        Err(_) => {
            println!("SKIP {name} is not set; no real bailey asset to probe");
            None
        }
    }
}

/// Checks that a real asset passes doctor on this host, or prints why the
/// check is skipped. Doctor is the first gate the daemon applies, so both
/// assets must pass it for a startup refusal to mean an isolation failure.
fn asset_doctors_here(asset: &str) -> bool {
    let doctor = match std::process::Command::new(asset).arg("doctor").output() {
        Ok(output) => output,
        Err(error) => {
            println!("SKIP {asset} could not be run here: {error}");
            return false;
        }
    };
    let text = format!(
        "{}\n{}",
        String::from_utf8_lossy(&doctor.stdout),
        String::from_utf8_lossy(&doctor.stderr)
    );
    let (_gaps, unavailable) = parse_doctor(&text);
    let namespaces = text
        .lines()
        .any(|line| line.trim() == "user namespaces: yes");
    if !doctor.status.success() || !unavailable.is_empty() || !namespaces {
        println!("SKIP {asset} cannot pass doctor here: {text}");
        return false;
    }
    true
}

/// A real asset that passes doctor but cannot isolate is refused at startup,
/// naming the binary, the failing flag and the error. A working asset starts
/// and still passes the per-launch check. Neither asset is needed in CI.
#[tokio::test]
#[ignore = "needs two real bailey assets named in the environment; run with --ignored"]
async fn real_bailey_assets_are_probed_at_startup_and_launch() {
    let Some(bad) = asset_from_env("ERRAND_BAILEY_BAD_ASSET") else {
        return;
    };
    let Some(good) = asset_from_env("ERRAND_BAILEY_GOOD_ASSET") else {
        return;
    };
    let root = tempfile::tempdir().expect("a probe's state directory");
    let state = root.path().to_string_lossy().into_owned();

    if !asset_doctors_here(&bad) {
        return;
    }
    let bad_probe = probe_with(&bad, &state, asset_run(&bad));
    let refused = bad_probe.probe().await.expect_err("a bad asset is refused");
    let message = refused.to_string();

    let bad_policy = std::path::Path::new(&state).join("probe/shape.toml");
    let observed = asset_run(&bad)(
        probe_argv(&bad_policy.display().to_string()),
        Some(state.clone()),
        None,
    )
    .await
    .expect("the bad asset runs the isolated command");
    assert_ne!(observed.code, 0, "the bad asset passed an isolated command");
    let first_error = observed
        .stderr
        .lines()
        .chain(observed.stdout.lines())
        .map(str::trim)
        .find(|line| !line.is_empty())
        .expect("the bad asset names what went wrong");

    assert!(message.contains("bailey"), "{message}");
    assert!(message.contains(&bad), "{message}");
    assert!(message.contains("--isolate"), "{message}");
    assert!(
        message.contains("failed the --isolate policy probe"),
        "{message}"
    );
    assert!(message.contains(first_error), "{message}");

    if !asset_doctors_here(&good) {
        return;
    }
    let good_probe = probe_with(&good, &state, asset_run(&good));
    good_probe.probe().await.expect("a working asset starts");
    let policy = std::path::Path::new(&state).join("probe/shape.toml");
    good_probe
        .verify_policy_applies(
            crate::config::schema::NetworkMode::Restricted,
            &policy.display().to_string(),
        )
        .await
        .expect("a working asset passes the per-launch check");
}
