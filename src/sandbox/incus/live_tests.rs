//! Live checks that a session is created, configured, entered and stopped on a
//! real Incus host.
//!
//! Ignored, since it needs an Incus host, the `errand` project with the
//! documented exceptions, and a guest image carrying the contract property.
//! Run them by hand with:
//!
//! `cargo test sandbox::incus::live_tests -- --ignored --test-threads=1`
//!
//! `ERRAND_INCUS_TEST_IMAGE` names the image alias, `ERRAND_INCUS_TEST_PROJECT`
//! the project, and `ERRAND_INCUS_TEST_PROJECT_ROOT` and
//! `ERRAND_INCUS_TEST_STATE_ROOT` the two host roots. They default to
//! `errand-agent`, `errand`, `/srv/errand/projects` and `/var/lib/errand`.
//!
//! The ownership check also needs `ERRAND_INCUS_TEST_FOREIGN_LABEL`, the
//! deployment label on a system container this deployment must leave alone.
//! Set it to the label carried by an instance already present in the project,
//! or create one with `user.errand.system=true` and that label. Set
//! `ERRAND_INCUS_TEST_OWNED_NAME` to the name of a stopped system container
//! with no deployment label, which the retire path removes as ours. Both skip
//! with a printed reason when unset, and so does the check when `incus`
//! cannot run here.
//!
//! The ownership check proves the real client's list and remove paths and the
//! deployment decision built over them: a foreign instance is refused by name
//! and left in place, while an owned one is removed after an explicit retire.
//! It uses stopped, labelled instances the operator set up, so it creates no
//! container and starts no agent. The startup refusal that follows a foreign
//! instance is proven by the injected-manager tests in `session::manager` and
//! `daemon`, which this check does not repeat here. It does not prove a live
//! session is adopted after a restart; reattachment is deferred.

use std::collections::BTreeMap;
use std::os::unix::fs::MetadataExt;
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use super::{HostFacts, IncusSandbox, instance_name, run_incus_arc};
use crate::cli::node::{Outcome, Retire};
use crate::config::schema::defaults;
use crate::config::schema::{
    EgressConfig, EgressMode, IncusConfig, NetworkMode, SandboxBackend, SandboxConfig,
};
use crate::fleet::registry::NodeRegistry;
use crate::log::{LogFields, Logger};
use crate::sandbox::backend::{Denials, SandboxLaunch};

fn config(project: String, image: String) -> SandboxConfig {
    SandboxConfig {
        backend: SandboxBackend::Incus,
        require_full_enforcement: true,
        network: NetworkMode::None,
        egress_ports: vec![443],
        egress: EgressConfig {
            mode: EgressMode::Open,
            allow: Vec::new(),
            allow_internal: false,
        },
        hide_host_address: false,
        image: defaults::IMAGE.to_owned(),
        incus: IncusConfig {
            project,
            image,
            golden: std::env::var("ERRAND_INCUS_TEST_GOLDEN")
                .ok()
                .filter(|golden| !golden.is_empty()),
            ..IncusConfig::default()
        },
        memory: "1g".to_owned(),
        cpus: 1.0,
        pids: 128,
        file_max: "64m".to_owned(),
        tmp_size: "64m".to_owned(),
        shm_size: "32m".to_owned(),
        disk_tmp: false,
        disk: defaults::DISK.to_owned(),
        disk_check_ms: defaults::DISK_CHECK_MS,
        grace_period_ms: 30_000,
        policy_extra: None,
        path_extra: None,
        env: None,
    }
}

fn launching(session: &str, project: &str, state: &str) -> SandboxLaunch {
    SandboxLaunch {
        session_id: session.to_owned(),
        project_path: format!("{project}/{session}"),
        state_dir: format!("{state}/{session}"),
        deployment: String::new(),
        env: BTreeMap::from([("ZAI_API_KEY".to_owned(), "test-secret".to_owned())]),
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

fn plan_for(project_root: &str, state_root: &str) -> Arc<crate::storage::Plan> {
    Arc::new(crate::storage::Plan::from_pairs(
        crate::storage::Pair {
            project_root: project_root.to_owned(),
            state_dir: state_root.to_owned(),
            primary: true,
        },
        Vec::new(),
        Arc::new(crate::storage::SystemProbe),
    ))
}

fn incus(project: &str, args: &[&str]) -> std::process::Output {
    Command::new("incus")
        .args(["--force-local", "--project", project])
        .args(args)
        .output()
        .expect("incus runs")
}

#[tokio::test]
#[ignore = "needs a live Incus host and a guest image carrying the contract"]
#[expect(
    clippy::too_many_lines,
    reason = "one live check walks a whole session launch in order"
)]
async fn a_session_is_created_configured_entered_and_stopped() {
    let project =
        std::env::var("ERRAND_INCUS_TEST_PROJECT").unwrap_or_else(|_| "errand".to_owned());
    if !incus_available(&project) {
        return;
    }
    let image =
        std::env::var("ERRAND_INCUS_TEST_IMAGE").unwrap_or_else(|_| "errand-agent".to_owned());
    let project_root = std::env::var("ERRAND_INCUS_TEST_PROJECT_ROOT")
        .unwrap_or_else(|_| "/srv/errand/projects".to_owned());
    let state_root = std::env::var("ERRAND_INCUS_TEST_STATE_ROOT")
        .unwrap_or_else(|_| "/var/lib/errand".to_owned());

    let session = format!("live-{}", std::process::id());
    let launch = launching(&session, &project_root, &state_root);
    std::fs::create_dir_all(&launch.project_path).expect("the project directory");
    std::fs::create_dir_all(std::path::Path::new(&launch.state_dir).join("home"))
        .expect("the state home");
    let name = instance_name(&session);

    let log = Logger::new(
        LogFields::new(),
        Arc::new(|level, line| eprintln!("[{level:?}] {line}")),
    );
    let storage = plan_for(&project_root, &state_root);
    let sandbox = IncusSandbox::new(
        config(project.clone(), image),
        log,
        storage,
        HostFacts::read(),
        run_incus_arc(),
        BTreeMap::new(),
        None,
    );

    let report = sandbox.probe().await.expect("the host and image are ready");
    assert!(report.gaps.is_empty(), "{:?}", report.gaps);

    let handle = sandbox.launch(&launch).await.expect("the session launches");
    tokio::time::sleep(Duration::from_secs(2)).await;

    let inspected = incus(
        &project,
        &[
            "exec",
            &name,
            "-T",
            "--",
            "sh",
            "-c",
            "cat /sys/fs/cgroup/memory.max; cat /sys/fs/cgroup/pids.max; \
             df -h /tmp /dev/shm | tail -2; test ! -e /run/errand/env && echo env-gone; \
             ip -brief addr | grep -c eth0 || true",
        ],
    );
    let seen = String::from_utf8_lossy(&inspected.stdout);
    assert!(
        inspected.status.success(),
        "{}",
        String::from_utf8_lossy(&inspected.stderr)
    );
    assert!(seen.contains("1073741824"), "memory limit: {seen}");
    assert!(seen.contains("128"), "pids limit: {seen}");
    assert!(seen.contains("64M"), "tmp size: {seen}");
    assert!(seen.contains("32M"), "shm size: {seen}");
    assert!(
        seen.contains("env-gone"),
        "the environment file stayed: {seen}"
    );
    assert!(seen.trim_end().ends_with('0'), "an eth0 appeared: {seen}");

    let written = incus(
        &project,
        &[
            "exec",
            &name,
            "--cwd",
            "/workspace",
            "--user",
            "1000",
            "--group",
            "1000",
            "-T",
            "--",
            "touch",
            "written-by-the-agent",
        ],
    );
    assert!(
        written.status.success(),
        "{}",
        String::from_utf8_lossy(&written.stderr)
    );
    let owner =
        std::fs::metadata(std::path::Path::new(&launch.project_path).join("written-by-the-agent"))
            .expect("the file the agent wrote")
            .uid();
    assert_eq!(
        owner,
        std::fs::metadata(&launch.project_path)
            .expect("the project")
            .uid()
    );

    assert!(!handle.stop().await, "the instance stopped without force");

    let listed = incus(&project, &["list", "--format", "csv"]);
    let names = String::from_utf8_lossy(&listed.stdout);
    assert!(!names.contains(&name), "{name} was left behind: {names}");

    let _ = std::fs::remove_dir_all(&launch.project_path);
    let _ = std::fs::remove_dir_all(&launch.state_dir);
}

/// A setting that must be present for the ownership check, or the whole check
/// is skipped with a printed reason.
fn required(name: &str) -> Option<String> {
    match std::env::var(name) {
        Ok(value) if !value.trim().is_empty() => Some(value.trim().to_owned()),
        Ok(_) => {
            println!("SKIP {name} is empty; no live ownership check is configured");
            None
        }
        Err(_) => {
            println!("SKIP {name} is not set; no live ownership check is configured");
            None
        }
    }
}

/// Whether the installed `incus` client can reach a local daemon.
///
/// Even an ignored test must pass with a visible reason on a host with no
/// setup, so an answer that is not a success is a skip, not a failure.
fn incus_available(project: &str) -> bool {
    match Command::new("incus")
        .args([
            "--force-local",
            "--project",
            project,
            "list",
            "--format",
            "csv",
        ])
        .output()
    {
        Ok(output) if output.status.success() => true,
        Ok(output) => {
            println!(
                "SKIP the incus client could not list instances: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
            false
        }
        Err(error) => {
            println!("SKIP the incus client is not available: {error}");
            false
        }
    }
}

/// The backend under test, over the real installed client and the roots named
/// in the environment, with all decisions captured by an injected logger.
fn ownership_backend(project: &str, log: Logger) -> IncusSandbox {
    let state_root = std::env::var("ERRAND_INCUS_TEST_STATE_ROOT")
        .unwrap_or_else(|_| "/var/lib/errand".to_owned());
    let project_root = std::env::var("ERRAND_INCUS_TEST_PROJECT_ROOT")
        .unwrap_or_else(|_| "/srv/errand/projects".to_owned());
    let mut settings = config(project.to_owned(), state_root.clone());
    settings.incus = IncusConfig {
        project: project.to_owned(),
        image: std::env::var("ERRAND_INCUS_TEST_IMAGE")
            .unwrap_or_else(|_| "errand-agent".to_owned()),
        golden: std::env::var("ERRAND_INCUS_TEST_GOLDEN")
            .ok()
            .filter(|golden| !golden.is_empty()),
        ..IncusConfig::default()
    };
    let storage = plan_for(&project_root, &state_root);
    IncusSandbox::new(
        settings,
        log,
        storage,
        HostFacts::read(),
        run_incus_arc(),
        BTreeMap::new(),
        None,
    )
}

/// A foreign system container is never removed and is refused by name, while
/// an owned one is removed after an explicit retire.
///
/// Both instances are prepared by the operator as stopped containers in the
/// project, carrying `user.errand.system=true`. The foreign one carries
/// `ERRAND_INCUS_TEST_FOREIGN_LABEL` as its deployment label; the owned one is
/// named by `ERRAND_INCUS_TEST_OWNED_NAME` and carries no deployment label, so
/// it is ours. The name check is the one `errand node
/// retire` runs before removing anything.
#[tokio::test]
#[ignore = "needs a live Incus host with one foreign and one owned system container"]
async fn a_foreign_sandbox_is_left_alone_and_a_retired_one_is_removed() {
    let Some(foreign_label) = required("ERRAND_INCUS_TEST_FOREIGN_LABEL") else {
        return;
    };
    let Some(owned_name) = required("ERRAND_INCUS_TEST_OWNED_NAME") else {
        return;
    };
    let project =
        std::env::var("ERRAND_INCUS_TEST_PROJECT").unwrap_or_else(|_| "errand".to_owned());
    if !incus_available(&project) {
        return;
    }

    let lines = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let kept = Arc::clone(&lines);
    let log = Logger::new(
        LogFields::new(),
        Arc::new(move |_level, line| kept.lock().expect("the log lock").push(line.to_owned())),
    );
    let backend = Arc::new(ownership_backend(&project, log.clone()));

    let orphans = backend
        .list_orphans()
        .await
        .expect("the instances are listed");
    let foreign = orphans
        .iter()
        .find(|orphan| orphan.deployment.as_deref() == Some(foreign_label.as_str()))
        .expect("the labelled foreign instance is present")
        .name
        .clone();
    assert!(
        orphans
            .iter()
            .any(|orphan| orphan.name == owned_name && orphan.deployment.is_none()),
        "the owned instance is present and unlabelled"
    );
    assert_ne!(foreign, owned_name, "the two instances are different");

    let deployment = NodeRegistry::deployment_id_for(
        &std::env::var("ERRAND_INCUS_TEST_STATE_ROOT")
            .unwrap_or_else(|_| "/var/lib/errand".to_owned()),
        &log,
    )
    .expect("the deployment id is usable");
    assert!(
        !deployment.is_empty() && deployment != foreign_label,
        "this deployment is distinct from the foreign one"
    );

    let list = Arc::clone(&backend);
    let list_orphans: crate::cli::node::ListOrphans = Arc::new(move || {
        let list = Arc::clone(&list);
        Box::pin(async move { list.list_orphans().await })
    });
    let removal = Arc::clone(&backend);
    let remove_orphans: crate::cli::node::RemoveOrphans = Arc::new(move |names| {
        let removal = Arc::clone(&removal);
        Box::pin(async move { removal.remove_orphans(&names).await })
    });
    let no_live: crate::cli::node::LiveSessionOf = Arc::new(|_name| None);
    let confirm_yes: crate::cli::node::Confirm = Arc::new(|_prompt| true);

    let refused = crate::cli::node::retire(&Retire {
        name: foreign.clone(),
        deployment: deployment.clone(),
        list: Arc::clone(&list_orphans),
        remove: Arc::clone(&remove_orphans),
        confirm: Arc::clone(&confirm_yes),
        live_session: Arc::clone(&no_live),
    })
    .await;
    assert_eq!(refused, Outcome::Foreign, "the foreign instance is refused");

    let retired = crate::cli::node::retire(&Retire {
        name: owned_name.clone(),
        deployment,
        list: Arc::clone(&list_orphans),
        remove: remove_orphans,
        confirm: confirm_yes,
        live_session: no_live,
    })
    .await;
    assert_eq!(retired, Outcome::Removed, "the owned instance was retired");

    let after = backend
        .list_orphans()
        .await
        .expect("the instances are listed again");
    assert!(
        after.iter().any(|orphan| orphan.name == foreign),
        "{foreign} was removed"
    );
    assert!(
        !after.iter().any(|orphan| orphan.name == owned_name),
        "{owned_name} was left behind"
    );
    assert!(
        lines
            .lock()
            .expect("the log lock")
            .iter()
            .all(|line| !line.contains(&foreign)),
        "the foreign instance should not have been named as removed"
    );
}
