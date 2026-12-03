//! errand runs a coding agent from a chat channel, in a sandbox it cannot
//! escape.
//!
//! The command line is what an operator runs: the daemon is one subcommand
//! among several rather than the only thing this program does, because
//! managing what it left on disk is an operator's job and belongs where an
//! operator already is.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use crate::cli::threads::Deps;
use crate::cli::threads::Project;
use crate::cli::threads::ProjectOf;
use crate::cli::threads::run_threads;
use crate::cli::verbosity::take_verbosity;
use crate::config::load::{config_path, file_exists, load_config_with_warnings};
use crate::config::schema::Config;
use crate::config::schema::ConfigError;
use crate::log::now_ms;
use crate::log::{LogLevel, Logger, logger};
use crate::log::{LogValue, fields};
use crate::sandbox::policy::POLICY_FILENAME;
use crate::serve::Exit;
use crate::serve::serve;
use crate::session::disk::tree_bytes;
use crate::session::record::record_dir;
use crate::session::registry::ThreadRegistry;
use crate::storage::Plan;

mod admission;
mod agent;
mod chat;
mod cli;
mod config;
mod daemon;
mod fleet;
mod forge;
mod issues;
mod lock;
mod log;
mod memory;
mod net;
mod node;
mod provider;
mod sandbox;
mod serve;
mod session;
mod storage;
mod web;

#[cfg(test)]
mod docs;
#[cfg(test)]
mod test_util;

/// The environment an operator's shell hands over.
type Vars = BTreeMap<String, String>;

fn usage(env: &Vars) -> String {
    [
        "usage: errand [-v | -vv | -vvv] <command>".to_owned(),
        String::new(),
        "  run                  run the daemon until it is told to stop".to_owned(),
        "  fleet status         report the fleet from the local registry".to_owned(),
        "  threads [command]    manage remembered threads and their data".to_owned(),
        "  node stdio           serve framed node messages over stdio".to_owned(),
        "  node retire <name>   remove one sandbox this deployment owns".to_owned(),
        "  version              the version and the commit it was built from".to_owned(),
        "  help                 this".to_owned(),
        String::new(),
        "  -v                   also log each decision and why".to_owned(),
        "  -vv                  also log each step between decisions".to_owned(),
        "  -vvv                 also log every line exchanged with the agent".to_owned(),
        String::new(),
        format!(
            "the configuration is read from {}",
            config_path(env, |candidate| std::path::Path::new(candidate).exists())
        ),
    ]
    .join("\n")
}

/// Reads the configuration the way every command does, and the file it came
/// from.
///
/// The environment goes to the reader as well as to the search, so the list a
/// missing file reports names the places actually looked in. Handing it a
/// blank one, as the TypeScript entry point did, produced a report that
/// ignored `ERRAND_CONFIG` and showed paths relative to a `HOME` that was
/// never read: a description of a search that did not happen.
///
/// The path comes back with the configuration, because the daemon watches
/// that file for the rest of its life and must not have to search for it
/// again to find the same place. The warnings come back because they are
/// said where the file was read, by whichever command is running.
fn load(env: &Vars) -> Result<(String, Config, Vec<String>), ConfigError> {
    let path = config_path(env, file_exists);
    let (config, warnings) = load_config_with_warnings(
        &path,
        |read| std::fs::read_to_string(read),
        env,
        file_exists,
    )?;
    Ok((path, config, warnings))
}

/// Says what a configuration should be told anyway, in the log.
fn say_warnings(warnings: &[String], log: &Logger) {
    for warning in warnings {
        log.warn(warning, &fields([]));
    }
}

/// Pulls a `name = "value"` pair off the front of a grant body, leaving the
/// rest of it. A body may start with the comma a previous pair left behind.
fn grant_pair<'a>(body: &'a str, name: &str) -> Option<(&'a str, String)> {
    let body = body.trim_start();
    let body = body.strip_prefix(',').unwrap_or(body).trim_start();
    let body = body.strip_prefix(name)?;
    let body = body.trim_start().strip_prefix('=')?.trim_start();
    let body = body.strip_prefix('"')?;
    let end = body.find('"')?;
    Some((&body[end + 1..], body[..end].to_owned()))
}

/// The host path of the grant placed at /workspace, which is how a policy
/// names the project it was written for.
fn workspace_grant(policy: &str) -> Option<String> {
    let mut rest = policy;
    while let Some(open) = rest.find('{') {
        let close = rest[open..].find('}')? + open;
        let body = &rest[open + 1..close];
        let (rest_of_grant, path) = grant_pair(body, "path")?;
        let (rest_of_grant, at) = grant_pair(rest_of_grant, "at")?;
        if at == "/workspace" && rest_of_grant.trim().is_empty() {
            return Some(path);
        }
        rest = &rest[close + 1..];
    }
    None
}

/// The project a session worked in, read back from the policy it was run
/// under.
///
/// The policy names the project as the grant placed at the workspace, which
/// is the one thing on disk that still says where the work was. Nothing is
/// guessed at: a policy that does not say returns nothing, and the caller
/// refuses.
///
/// The policy file sits in the state directory, which the session writes, so
/// what it names is untrusted input. A path that resolves into a state root is
/// refused, so a rewritten policy cannot point a project at session state.
/// Otherwise a path that exists and is a directory is accepted, whether it
/// sits under a configured project root or not, because an operator's own
/// checkout outside the roots can be resumed. The comparison goes through the
/// plan, which resolves each path by component. A missing path is refused and
/// nothing is created, because a project deleted since the session ran would
/// otherwise start the agent in an empty directory with no context. The file
/// is read without following links and without blocking, so a planted link or
/// pipe cannot point the read at a host file or hang the command.
fn project_of(state_dir: &str, plan: &Plan) -> Option<Project> {
    let policy = crate::sandbox::paths::read_beneath(
        state_dir,
        POLICY_FILENAME,
        crate::sandbox::paths::MAX_READ_BYTES,
    )
    .ok()?;
    let path = workspace_grant(&policy)?;
    let name = std::path::Path::new(&path)
        .file_name()?
        .to_string_lossy()
        .into_owned();
    if plan.contains_state(&path) {
        return None;
    }
    if !std::fs::metadata(&path).ok()?.is_dir() {
        return None;
    }
    Some(Project { name, path })
}

/// The `project_of` dependency the threads command hands to `run_threads`,
/// over the plan the command was started with.
fn project_reader(plan: Arc<Plan>) -> ProjectOf {
    Arc::new(move |state_dir: String| {
        let plan = Arc::clone(&plan);
        Box::pin(async move { project_of(&state_dir, &plan) })
    })
}

/// Deletes a thread's state directory with its record and broker, taking an
/// absent path as already deleted.
///
/// # Errors
///
/// Returns the error from the state directory or the broker when either
/// exists but cannot be deleted. A broker failure names the broker.
async fn remove_thread_data(state_dir: String) -> Result<(), String> {
    match tokio::fs::remove_dir_all(&state_dir).await {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.to_string()),
    }
    let _ = tokio::fs::remove_dir_all(record_dir(&state_dir)).await;
    let broker = crate::sandbox::incus::broker_dir(&state_dir);
    match tokio::fs::remove_dir_all(&broker).await {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(format!("the broker at {broker}: {error}")),
    }
    Ok(())
}

/// Reports the fleet from the registry the head keeps on disk.
fn fleet_status(env: &Vars, level: LogLevel) -> Result<i32, ConfigError> {
    let log = logger(level);
    let (_path, config, warnings) = load(env)?;
    say_warnings(&warnings, &log);
    let clock: Arc<dyn crate::fleet::registry::Clock> =
        Arc::new(crate::fleet::registry::SystemClock);
    let mut registry = crate::fleet::registry::NodeRegistry::new(
        &config.state_dir,
        config.fleet.as_ref(),
        Box::new(crate::fleet::registry::disk::Disk),
        Arc::clone(&clock),
        log,
    );
    registry.load();
    println!(
        "{}",
        crate::cli::fleet::render_status(&registry, clock.as_ref())
    );
    Ok(0)
}

async fn threads(args: &[String], env: &Vars, level: LogLevel) -> Result<i32, ConfigError> {
    let log = logger(level);
    let (_path, config, warnings) = load(env)?;
    say_warnings(&warnings, &log);
    let registry = Arc::new(Mutex::new(ThreadRegistry::new(
        ThreadRegistry::path_for(&config.state_dir),
        log,
    )));
    registry.lock().expect("the registry lock").load();
    let receipts =
        std::path::Path::new(&config.state_dir).join(crate::sandbox::broker::RECEIPTS_FILENAME);
    let forgotten = receipts.clone();
    let lock_dir = config.state_dir.clone();
    let older_than_ms = crate::config::duration::parse_duration(&config.retention.older_than)
        .expect("validated as a length of time");
    let storage = Arc::new(crate::storage::Plan::for_host(&config));
    let plan = Arc::clone(&storage);

    Ok(run_threads(
        args,
        &Deps {
            registry,
            size_of: Arc::new(|state_dir| Box::pin(async move { tree_bytes(&state_dir) })),
            remove: Arc::new(|state_dir| Box::pin(remove_thread_data(state_dir))),
            project_of: project_reader(Arc::clone(&storage)),
            write: Arc::new(|line| println!("{line}")),
            now: Arc::new(now_ms),
            receipts_of: Arc::new(move |session_id: String| {
                crate::sandbox::broker::receipts::receipts_for(
                    &receipts,
                    &session_id,
                    crate::cli::threads::RECEIPTS_SHOWN,
                )
                .map_err(|error| error.to_string())
            }),
            remove_project: Arc::new(move |path: String| {
                crate::session::collect::remove_path(&plan, std::path::Path::new(&path))
                    .map_err(|error| error.to_string())
            }),
            older_than_ms,
            hold_lock: Arc::new(move || {
                let pid = i32::try_from(std::process::id()).unwrap_or(i32::MAX);
                crate::lock::acquire_lock(&lock_dir, pid)
                    .map(|mut held| Box::new(move || held.release()) as Box<dyn FnOnce() + Send>)
                    .map_err(|error| error.to_string())
            }),
            forget_receipts: Arc::new(move |session_ids: Vec<String>| {
                crate::sandbox::broker::receipts::forget_sessions(&forgotten, &session_ids)
                    .map_err(|error| error.to_string())
            }),
            storage,
        },
    )
    .await)
}

/// Runs the startup steps with the process and configuration calls injected.
///
/// Clearing dumpable has to come before the configuration is read, because the
/// provider credential is in that file. Injection lets a test prove the order
/// without changing the permission of the test process.
async fn run_with<D, L>(env: &Vars, level: LogLevel, set_dumpable: D, load_config: L) -> i32
where
    D: Fn(bool) -> nix::Result<()>,
    L: Fn(&Vars) -> Result<(String, Config, Vec<String>), ConfigError>,
{
    let log = logger(level);
    if let Err(error) = set_dumpable(false) {
        log.error(
            "the daemon failed to start",
            &fields([(
                "detail",
                LogValue::from(format!("cannot clear dumpable: {error}")),
            )]),
        );
        return Exit::Refused.code();
    }
    let (path, config, warnings) = match load_config(env) {
        Ok(loaded) => loaded,
        Err(error) => {
            log.error(
                "the daemon failed to start",
                &fields([("detail", LogValue::from(format!("ConfigError: {error}")))]),
            );
            return Exit::Refused.code();
        }
    };
    say_warnings(&warnings, &log);
    serve(config, path, env.clone(), log).await.code()
}

/// Runs the daemon, turning the failures an operator can act on into an exit
/// code and one line rather than a stack trace.
///
/// A configuration that cannot be read at all is fatal here and only here: a
/// daemon with nothing to run on cannot serve. The same file failing to
/// resolve later is not, and the watcher carries on.
async fn run(env: &Vars, level: LogLevel) -> i32 {
    run_with(env, level, nix::sys::prctl::set_dumpable, load).await
}

fn main() -> std::process::ExitCode {
    let env: Vars = std::env::vars_os()
        .map(|(key, value)| {
            (
                key.to_string_lossy().into_owned(),
                value.to_string_lossy().into_owned(),
            )
        })
        .collect();
    let args: Vec<String> = std::env::args().skip(1).collect();

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("a tokio runtime is always buildable");

    match runtime.block_on(dispatch(args, env)) {
        Ok(code) => std::process::ExitCode::from(u8::try_from(code).unwrap_or(1)),
        Err(error) => {
            // A configuration problem is the operator's to fix, so it is
            // printed as itself rather than as a stack trace, and it leaves
            // by the code a service keys its restart policy on, not as a
            // crash that would be restarted into the same refusal.
            eprintln!("ConfigError: {error}");
            std::process::ExitCode::from(u8::try_from(Exit::Refused.code()).unwrap_or(1))
        }
    }
}

/// Whether the arguments ask for the fleet status report.
fn is_fleet_status(args: &[String]) -> bool {
    args.first().is_some_and(|command| command == "fleet")
        && args.get(1).is_some_and(|subcommand| subcommand == "status")
}

/// Whether the arguments ask for the node's framed standard-io bridge.
fn is_node_stdio(args: &[String]) -> bool {
    args.first().is_some_and(|command| command == "node")
        && args.get(1).is_some_and(|subcommand| subcommand == "stdio")
}

/// Whether the arguments ask to retire one named sandbox.
fn is_node_retire(args: &[String]) -> bool {
    args.first().is_some_and(|command| command == "node")
        && args.get(1).is_some_and(|subcommand| subcommand == "retire")
}

/// Reads one line of an answer to a confirmation.
type ReadLine = Arc<dyn Fn(&mut String) -> std::io::Result<usize> + Send + Sync>;

/// Asks for a yes on standard output and reads the answer through `read_line`.
///
/// Only an explicit yes counts, so an empty line, a closed stream, or a read
/// error all leave the sandbox alone.
fn confirm_yes(prompt: &str, read_line: &ReadLine) -> bool {
    println!("{prompt}");
    let mut answer = String::new();
    match read_line(&mut answer) {
        Ok(_) => matches!(answer.trim(), "yes" | "y"),
        Err(_) => false,
    }
}

/// Names the live session recorded in the index for `sandbox`, if any.
///
/// A separate command cannot see the daemon's memory, so liveness is read
/// from the durable index: a record not marked stopped still owns its
/// sandbox, and retiring it would cut a session the operator did not stop.
fn recorded_live_session(state_dir: &str, sandbox: &str, log: &Logger) -> Option<String> {
    let path = ThreadRegistry::path_for(state_dir);
    let mut registry = ThreadRegistry::new(path, log.clone());
    registry.load();
    registry.all().into_iter().find_map(|record| {
        if record.stopped {
            return None;
        }
        let podman = crate::sandbox::backend::sandbox_name(&record.session_id);
        let incus = crate::sandbox::incus::instance_name(&record.session_id);
        (podman == sandbox || incus == sandbox).then_some(record.session_id)
    })
}

/// Removes one sandbox this deployment owns, after confirmation.
///
/// The backend is built from the same configuration the daemon uses, so the
/// label query names the sandboxes this deployment would recognise. Nothing
/// is removed until the operator answers yes and no live session claims the
/// sandbox.
async fn node_retire(args: &[String], env: &Vars, level: LogLevel) -> Result<i32, ConfigError> {
    let log = logger(level);
    let (_path, config, warnings) = load(env)?;
    say_warnings(&warnings, &log);
    let Some(name) = args.get(2) else {
        eprintln!("say which sandbox, as `errand node retire <name>`");
        return Ok(Exit::Refused.code());
    };
    let deployment =
        match crate::fleet::registry::NodeRegistry::existing_deployment_id(&config.state_dir, &log)
        {
            Ok(deployment) => deployment,
            Err(why) => {
                eprintln!("{why}; nothing was retired");
                return Ok(Exit::Refused.code());
            }
        };
    let storage = Arc::new(Plan::for_host(&config));
    let backend = Arc::new(crate::daemon::create_sandbox(
        &config,
        log.clone(),
        None,
        BTreeMap::new(),
        storage,
    ));

    let listing = Arc::clone(&backend);
    let list: crate::cli::node::ListOrphans = Arc::new(move || {
        let backend = Arc::clone(&listing);
        Box::pin(async move { backend.list_orphans().await })
    });
    let removal = Arc::clone(&backend);
    let remove: crate::cli::node::RemoveOrphans = Arc::new(move |names| {
        let backend = Arc::clone(&removal);
        Box::pin(async move { backend.remove_orphans(&names).await })
    });
    let read_line: ReadLine = Arc::new(|answer| std::io::stdin().read_line(answer));
    let confirm: crate::cli::node::Confirm =
        Arc::new(move |prompt| confirm_yes(prompt, &read_line));
    let state_dir = config.state_dir.clone();
    let live_log = log.clone();
    let live_session: crate::cli::node::LiveSessionOf =
        Arc::new(move |sandbox| recorded_live_session(&state_dir, sandbox, &live_log));

    let outcome = crate::cli::node::retire(&crate::cli::node::Retire {
        name: name.clone(),
        deployment,
        list,
        remove,
        confirm,
        live_session,
    })
    .await;
    let code = match outcome {
        crate::cli::node::Outcome::Removed => {
            println!("retired sandbox {name}");
            Exit::Served.code()
        }
        crate::cli::node::Outcome::NotFound => {
            eprintln!("no sandbox named {name} belongs to this deployment");
            Exit::Refused.code()
        }
        crate::cli::node::Outcome::Foreign => {
            eprintln!("sandbox {name} belongs to another deployment and was left alone");
            Exit::Refused.code()
        }
        crate::cli::node::Outcome::Live { session } => {
            eprintln!("sandbox {name} still has a live session {session}; stop it first");
            Exit::Refused.code()
        }
        crate::cli::node::Outcome::Declined => {
            eprintln!("nothing was removed");
            Exit::Refused.code()
        }
        crate::cli::node::Outcome::ListFailed { reason } => {
            eprintln!("could not list sandboxes: {reason}");
            Exit::Failed.code()
        }
    };
    Ok(code)
}

/// Runs the node's framed standard-input and output bridge.
///
/// The logger is bound to stderr before the link starts, so every line a node
/// writes stays off the frame stream. The startup check refuses to run if a
/// log line could land on stdout.
fn node_stdio(level: LogLevel) -> Result<i32, ConfigError> {
    use crate::log::stderr_sink;
    use crate::node::protocol::{FRAME_VERSION, Frame};
    use crate::node::stdio::{StdioLink, check_frame_stream, frame_logger};

    let log = frame_logger(level, stderr_sink());
    if let Err(error) = check_frame_stream(level, &log) {
        eprintln!("cannot start the node frame stream: {error}");
        return Ok(Exit::Refused.code());
    }
    let stdin = std::io::stdin().lock();
    let stdout = std::io::stdout().lock();
    let mut link = StdioLink::new(stdin, stdout);
    let nonce = format!("node-{}", std::process::id());
    if let Err(error) = link.write_frame(&Frame::Hello {
        version: FRAME_VERSION,
        nonce,
        applied_seq: BTreeMap::new(),
    }) {
        log.error(
            "the node could not announce itself",
            &fields([("detail", LogValue::from(error))]),
        );
        return Ok(Exit::Failed.code());
    }
    loop {
        match link.read_frame() {
            Ok(Frame::Shutdown { .. }) => return Ok(Exit::Served.code()),
            Ok(frame) => {
                let tag = serde_json::to_value(&frame)
                    .ok()
                    .and_then(|value| value["type"].as_str().map(str::to_owned))
                    .unwrap_or_default();
                log.info(
                    "the node ignored a frame it cannot act on yet",
                    &fields([("type", LogValue::from(tag))]),
                );
            }
            Err(error) => {
                log.error(
                    "the node frame stream ended",
                    &fields([("detail", LogValue::from(error))]),
                );
                return Ok(Exit::Failed.code());
            }
        }
    }
}

async fn dispatch(mut args: Vec<String>, env: Vars) -> Result<i32, ConfigError> {
    let level = take_verbosity(&mut args);
    let Some(command) = args.first().cloned() else {
        println!("{}", usage(&env));
        return Ok(2);
    };
    match command.as_str() {
        "run" => Ok(run(&env, level).await),
        "fleet" if is_fleet_status(&args) => fleet_status(&env, level),
        "threads" => threads(&args[1..], &env, level).await,
        "node" if is_node_stdio(&args) => node_stdio(level),
        "node" if is_node_retire(&args) => node_retire(&args, &env, level).await,
        "help" | "--help" => {
            println!("{}", usage(&env));
            Ok(0)
        }
        "version" | "--version" | "-V" => {
            println!("errand {}", env!("ERRAND_VERSION"));
            Ok(0)
        }
        other => {
            eprintln!("there is no command called {other}");
            eprintln!("{}", usage(&env));
            Ok(2)
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::path::Path;
    use std::sync::Arc;
    use std::sync::Mutex;

    use super::grant_pair;
    use super::is_fleet_status;
    use super::is_node_stdio;
    use super::project_of;
    use super::project_reader;
    use super::remove_thread_data;
    use super::usage;
    use super::workspace_grant;
    use crate::config::schema::NetworkMode;
    use crate::config::schema::defaults;
    use crate::log::LogLevel;
    use crate::sandbox::backend::{Denials, SandboxLaunch};
    use crate::sandbox::policy::{PolicyOptions, policy_contents};
    use crate::sandbox::runtime::AgentRuntime;
    use crate::serve::Exit;
    use crate::storage::Plan;
    use crate::storage::testing::FakeProbe;

    /// Fleet status is a real command, named in the usage text and matched
    /// by dispatch, not an unknown command.
    #[test]
    fn dispatch_knows_fleet_status() {
        let args = vec!["fleet".to_owned(), "status".to_owned()];
        assert!(is_fleet_status(&args));
        assert!(!is_fleet_status(&["fleet".to_owned()]));
        assert!(!is_fleet_status(&[
            "threads".to_owned(),
            "status".to_owned()
        ]));
        assert!(usage(&BTreeMap::new()).contains("fleet status"));
    }

    /// The node's framed bridge is a real command, named in the usage text
    /// and matched by dispatch, not an unknown command.
    #[test]
    fn dispatch_knows_node_stdio() {
        let args = vec!["node".to_owned(), "stdio".to_owned()];
        assert!(is_node_stdio(&args));
        assert!(!is_node_stdio(&["node".to_owned()]));
        assert!(!is_node_stdio(&["threads".to_owned(), "stdio".to_owned()]));
        assert!(usage(&BTreeMap::new()).contains("node stdio"));
    }

    /// A temporary primary project root and state root, both created.
    fn primary_roots() -> (tempfile::TempDir, std::path::PathBuf, std::path::PathBuf) {
        let dir = tempfile::tempdir().expect("a temp directory");
        let project = dir.path().join("projects");
        let state = dir.path().join("state");
        std::fs::create_dir_all(&project).expect("the project root");
        std::fs::create_dir_all(&state).expect("the state root");
        (dir, project, state)
    }

    /// A plan over the roots a test made, with any extras it names.
    fn plan_of(roots: (&str, &str), extras: &[(&str, &str)]) -> Plan {
        let primary = crate::storage::Pair {
            project_root: roots.0.to_owned(),
            state_dir: roots.1.to_owned(),
            primary: true,
        };
        let extra = extras
            .iter()
            .map(|(project_root, state_dir)| crate::storage::Pair {
                project_root: (*project_root).to_owned(),
                state_dir: (*state_dir).to_owned(),
                primary: false,
            })
            .collect();
        Plan::from_pairs(primary, extra, Arc::new(FakeProbe::new()))
    }

    /// Writes the policy a session leaves behind, naming `project`.
    fn write_policy(state: &Path, project: &Path) {
        let policy = format!(
            "[mount]\nworkspace = {{ path = \"{}\", at = \"/workspace\" }}\n",
            project.display()
        );
        std::fs::write(state.join("policy.toml"), policy).expect("the policy");
    }

    /// A configuration the daemon refuses must leave by the refusal exit,
    /// not a crash exit: a unit would restart a crash into the same refusal,
    /// forever.
    #[tokio::test]
    async fn a_refused_configuration_leaves_by_the_exit_the_docs_name() {
        let dir = tempfile::tempdir().expect("a temp directory");
        let path = dir.path().join("errand.toml");
        std::fs::write(&path, "[chat]\nchannelId = \"1\"\n").expect("the file");
        let mut env = BTreeMap::new();
        env.insert(
            crate::config::load::CONFIG_VARIABLE.to_owned(),
            path.to_str().expect("a UTF-8 path").to_owned(),
        );

        assert_eq!(
            super::run_with(&env, LogLevel::Error, |_| Ok(()), super::load).await,
            Exit::Refused.code()
        );
    }

    /// The process is made non-dumpable before the file holding the provider
    /// credential is read, so a same-uid peer cannot dump that credential.
    #[tokio::test]
    async fn set_dumpable_precedes_config_load() {
        let order = Arc::new(Mutex::new(Vec::new()));
        let dumpable_order = Arc::clone(&order);
        let set_dumpable = move |enabled: bool| {
            assert!(!enabled, "dumpable must be cleared");
            dumpable_order
                .lock()
                .expect("the order lock")
                .push("dumpable");
            Ok::<(), nix::Error>(())
        };
        let load_order = Arc::clone(&order);
        let load_config = move |_: &BTreeMap<String, String>| {
            load_order.lock().expect("the order lock").push("load");
            Err(super::ConfigError {
                problems: vec!["no configuration".to_owned()],
            })
        };

        let code =
            super::run_with(&BTreeMap::new(), LogLevel::Error, set_dumpable, load_config).await;

        assert_eq!(
            *order.lock().expect("the order lock"),
            vec!["dumpable", "load"]
        );
        assert_eq!(code, Exit::Refused.code());
    }

    /// A process that cannot be made non-dumpable never reads the credential.
    #[tokio::test]
    async fn a_failed_dumpable_call_refuses_without_loading_config() {
        let set_dumpable = |_| Err(nix::Error::EINVAL);
        let load_config = |_: &BTreeMap<String, String>| -> Result<
            (String, crate::config::schema::Config, Vec<String>),
            super::ConfigError,
        > { panic!("the configuration was read after dumpable failed") };

        assert_eq!(
            super::run_with(&BTreeMap::new(), LogLevel::Error, set_dumpable, load_config).await,
            Exit::Refused.code()
        );
    }

    /// The revive reader scans inline tables for the grant placed at the
    /// workspace. The generated policy grows new kinds of entries over time
    /// (`[[device]]` tables, network ports); a block it cannot read must
    /// never make the whole scan give up before the workspace grant is
    /// found, or every revive refuses.
    #[test]
    fn the_policy_reader_finds_the_workspace_grant_in_a_policy_with_devices() {
        let launch = SandboxLaunch {
            session_id: "s-1".to_owned(),
            project_path: "/home/operator/code/demo".to_owned(),
            state_dir: "/home/operator/.local/state/errand/s-1".to_owned(),
            deployment: String::new(),
            env: BTreeMap::new(),
            system_prompt_path: None,
            provider: "zai-coding-cn".to_owned(),
            model: Some("glm-5.3".to_owned()),
            subagent_model: None,
            providers: serde_json::Map::new(),
            credential_names: BTreeMap::new(),
            plugins: Vec::new(),
            denied: Denials::default(),
            max_provider_retries: defaults::MAX_PROVIDER_RETRIES,
            resume: false,
            grants: None,
        };
        let runtime = AgentRuntime {
            read_paths: vec!["/opt/agent/bin".to_owned()],
            path_entries: vec!["/opt/agent/bin".to_owned()],
        };
        for network in [NetworkMode::Restricted, NetworkMode::None] {
            let options = PolicyOptions {
                launch: &launch,
                network,
                egress_ports: Some(&[443]),
                runtime: &runtime,
                file_max: "1g",
                tmp_size: "512m",
                shm_size: "256m",
                disk_tmp: false,
                resolv_conf: "/var/lib/errand/resolv.conf",
                extra: None,
                env: None,
                path_extra: None,
            };
            let policy = policy_contents(&options);
            assert_eq!(
                workspace_grant(&policy).as_deref(),
                Some("/home/operator/code/demo"),
                "the workspace grant is lost in a {network:?} policy"
            );
        }
    }

    /// The session can write its state directory, so a policy planted there
    /// as a link to a host file must not be followed, while a policy written
    /// in place still names the project.
    #[test]
    fn a_policy_planted_as_a_link_names_no_project() {
        let dir = tempfile::tempdir().expect("a temp directory");
        let root = dir.path().join("code");
        let state = dir.path().join("state");
        std::fs::create_dir_all(root.join("demo")).expect("the project");
        std::fs::create_dir_all(&state).expect("the state directory");
        let policy = format!(
            "[mount]\nworkspace = {{ path = \"{}\", at = \"/workspace\" }}\n",
            root.join("demo").display()
        );
        let host_policy = dir.path().join("host-policy.toml");
        std::fs::write(&host_policy, &policy).expect("the host file");
        let state_dir = state.to_str().expect("a UTF-8 path");
        let root = root.to_str().expect("a UTF-8 path");
        let plan = plan_of((root, state_dir), &[]);

        std::os::unix::fs::symlink(&host_policy, state.join("policy.toml")).expect("the link");
        assert!(project_of(state_dir, &plan).is_none());

        std::fs::remove_file(state.join("policy.toml")).expect("the link is removed");
        std::fs::write(state.join("policy.toml"), &policy).expect("the policy");
        assert_eq!(
            project_of(state_dir, &plan)
                .map(|project| project.name)
                .as_deref(),
            Some("demo")
        );
    }

    /// A project under any configured root is accepted, not only one under
    /// the primary root.
    #[test]
    fn project_of_finds_a_project_under_an_extra_root() {
        let (_dir, primary_project, primary_state) = primary_roots();
        let dir = tempfile::tempdir().expect("a temp directory");
        let extra_project = dir.path().join("extra");
        let extra_state = dir.path().join("extra-state");
        std::fs::create_dir_all(&extra_project).expect("the extra project root");
        std::fs::create_dir_all(&extra_state).expect("the extra state root");
        let project = extra_project.join("demo");
        std::fs::create_dir_all(&project).expect("the project");
        let state = extra_state.join("s-9");
        std::fs::create_dir_all(&state).expect("the state directory");
        write_policy(&state, &project);
        let plan = plan_of(
            (
                primary_project.to_str().expect("a UTF-8 path"),
                primary_state.to_str().expect("a UTF-8 path"),
            ),
            &[(
                extra_project.to_str().expect("a UTF-8 path"),
                extra_state.to_str().expect("a UTF-8 path"),
            )],
        );

        let found = project_of(state.to_str().expect("a UTF-8 path"), &plan)
            .expect("the extra root holds the project");
        assert_eq!(found.name, "demo");
        assert_eq!(found.path, project.display().to_string());
    }

    /// A project the policy names outside every root is accepted when it is a
    /// directory, so an operator's own checkout can be resumed.
    #[test]
    fn project_of_finds_a_named_project_outside_the_roots() {
        let (_dir, project_root, state_root) = primary_roots();
        let outside = project_root.parent().expect("a parent").join("outside");
        let project = outside.join("named");
        std::fs::create_dir_all(&project).expect("the project");
        let state = state_root.join("s-9");
        std::fs::create_dir_all(&state).expect("the state directory");
        write_policy(&state, &project);
        let plan = plan_of(
            (
                project_root.to_str().expect("a UTF-8 path"),
                state_root.to_str().expect("a UTF-8 path"),
            ),
            &[],
        );

        let found = project_of(state.to_str().expect("a UTF-8 path"), &plan)
            .expect("an existing directory outside the roots is accepted");
        assert_eq!(found.name, "named");
        assert_eq!(found.path, project.display().to_string());
    }

    /// Outside the roots, a file is not a project the agent can work in.
    #[test]
    fn project_of_refuses_a_named_project_outside_the_roots_that_is_a_file() {
        let (_dir, project_root, state_root) = primary_roots();
        let outside = project_root.parent().expect("a parent").join("outside");
        std::fs::create_dir_all(&outside).expect("the outside directory");
        let project = outside.join("file");
        std::fs::write(&project, b"contents").expect("a regular file");
        let state = state_root.join("s-9");
        std::fs::create_dir_all(&state).expect("the state directory");
        write_policy(&state, &project);
        let plan = plan_of(
            (
                project_root.to_str().expect("a UTF-8 path"),
                state_root.to_str().expect("a UTF-8 path"),
            ),
            &[],
        );

        assert!(project_of(state.to_str().expect("a UTF-8 path"), &plan).is_none());
    }

    /// A project inside a state root would put the agent's work among the
    /// session state it must not touch.
    #[test]
    fn project_of_refuses_a_project_inside_a_state_root() {
        let (_dir, project_root, state_root) = primary_roots();
        let state = state_root.join("s-9");
        std::fs::create_dir_all(&state).expect("the state directory");
        let project = state.join("named");
        std::fs::create_dir_all(&project).expect("the project");
        write_policy(&state, &project);
        let plan = plan_of(
            (
                project_root.to_str().expect("a UTF-8 path"),
                state_root.to_str().expect("a UTF-8 path"),
            ),
            &[],
        );

        assert!(project_of(state.to_str().expect("a UTF-8 path"), &plan).is_none());
    }

    /// The reader the threads command uses sees every state root in the plan,
    /// not only the primary one.
    #[tokio::test]
    async fn project_of_reader_refuses_a_project_inside_an_extra_state_root() {
        let (_dir, project_root, state_root) = primary_roots();
        let dir = tempfile::tempdir().expect("a temp directory");
        let extra_project = dir.path().join("extra");
        let extra_state = dir.path().join("extra-state");
        std::fs::create_dir_all(&extra_project).expect("the extra project root");
        std::fs::create_dir_all(&extra_state).expect("the extra state root");
        let state = extra_state.join("s-9");
        std::fs::create_dir_all(&state).expect("the state directory");
        let project = state.join("named");
        std::fs::create_dir_all(&project).expect("the project");
        write_policy(&state, &project);
        let plan = plan_of(
            (
                project_root.to_str().expect("a UTF-8 path"),
                state_root.to_str().expect("a UTF-8 path"),
            ),
            &[(
                extra_project.to_str().expect("a UTF-8 path"),
                extra_state.to_str().expect("a UTF-8 path"),
            )],
        );

        let found =
            project_reader(Arc::new(plan))(state.to_str().expect("a UTF-8 path").to_owned()).await;

        assert!(found.is_none());
    }

    /// The policy can name a path that sits under a project root as written
    /// while resolving into a state root. The plan resolves it, so the text
    /// under the project root does not hide where it lands.
    #[test]
    fn project_of_refuses_a_project_symlinked_into_a_state_root() {
        let (_dir, project_root, state_root) = primary_roots();
        let state = state_root.join("s-9");
        std::fs::create_dir_all(&state).expect("the state directory");
        let link = project_root.join("escape");
        std::os::unix::fs::symlink(&state, &link).expect("the link");
        write_policy(&state, &link);
        let plan = plan_of(
            (
                project_root.to_str().expect("a UTF-8 path"),
                state_root.to_str().expect("a UTF-8 path"),
            ),
            &[],
        );

        assert!(project_of(state.to_str().expect("a UTF-8 path"), &plan).is_none());
    }

    /// A link under a project root that resolves to a directory outside every
    /// root is accepted as a named project outside the roots, because the
    /// plan judges containment by where the path resolves.
    #[test]
    fn project_of_accepts_a_project_symlinked_out_of_the_roots() {
        let (_dir, project_root, state_root) = primary_roots();
        let outside = project_root.parent().expect("a parent").join("outside");
        std::fs::create_dir_all(&outside).expect("the outside directory");
        let state = state_root.join("s-9");
        std::fs::create_dir_all(&state).expect("the state directory");
        let link = project_root.join("escape");
        std::os::unix::fs::symlink(&outside, &link).expect("the link");
        write_policy(&state, &link);
        let plan = plan_of(
            (
                project_root.to_str().expect("a UTF-8 path"),
                state_root.to_str().expect("a UTF-8 path"),
            ),
            &[],
        );

        let found = project_of(state.to_str().expect("a UTF-8 path"), &plan)
            .expect("the outside target is accepted");
        assert_eq!(found.path, link.display().to_string());
    }

    /// A project deleted since the session ran is refused rather than
    /// recreated, so the agent does not start in an empty directory with no
    /// context.
    #[test]
    fn project_of_refuses_a_missing_project_and_creates_nothing() {
        let (_dir, project_root, state_root) = primary_roots();
        let state = state_root.join("s-9");
        std::fs::create_dir_all(&state).expect("the state directory");
        let project = project_root.join("missing");
        write_policy(&state, &project);
        let plan = plan_of(
            (
                project_root.to_str().expect("a UTF-8 path"),
                state_root.to_str().expect("a UTF-8 path"),
            ),
            &[],
        );

        assert!(project_of(state.to_str().expect("a UTF-8 path"), &plan).is_none());
        assert!(!project.exists(), "the refused project was created");
    }

    /// The pairs after the first arrive with a comma in front, and the
    /// reader has to step over it rather than give up on the whole scan.
    #[test]
    fn a_grant_pair_reads_the_pair_a_comma_precedes() {
        let body = " path = \"/a\", at = \"/workspace\" ";
        let (rest, path) = grant_pair(body, "path").expect("the path pair is read");
        assert_eq!(path, "/a");
        let (rest, at) = grant_pair(rest, "at").expect("the at pair is read");
        assert_eq!(at, "/workspace");
        assert!(rest.trim().is_empty());
    }

    /// Removing a thread takes the record and the broker beside its state
    /// directory, so what they describe does not outlive the session.
    #[tokio::test]
    async fn removing_thread_data_takes_the_state_record_and_broker() {
        let (_dir, _project, state) = primary_roots();
        let state_dir = state.join("s-1");
        std::fs::create_dir_all(&state_dir).expect("the state directory");
        let state_dir = state_dir.display().to_string();
        let record = crate::session::record::record_dir(&state_dir);
        let broker = crate::sandbox::incus::broker_dir(&state_dir);
        std::fs::create_dir_all(&record).expect("the record directory");
        std::fs::create_dir_all(&broker).expect("the broker directory");

        remove_thread_data(state_dir.clone())
            .await
            .expect("the thread's data is deleted");

        assert!(!Path::new(&state_dir).exists());
        assert!(!Path::new(&record).exists());
        assert!(!Path::new(&broker).exists());
    }

    /// A partial removal is finished by the next one, so an absent state
    /// directory is not a failure.
    #[tokio::test]
    async fn removing_thread_data_ignores_a_missing_state_and_broker() {
        let (_dir, _project, state) = primary_roots();
        let state_dir = state.join("gone");

        remove_thread_data(state_dir.display().to_string())
            .await
            .expect("an absent thread is already deleted");
    }

    /// A broker that cannot be deleted is named, since the state directory is
    /// already gone and naming it would point at the wrong path.
    #[tokio::test]
    async fn removing_thread_data_names_the_broker_it_cannot_delete() {
        let (_dir, _project, state) = primary_roots();
        let state_dir = state.join("s-1");
        std::fs::create_dir_all(&state_dir).expect("the state directory");
        let state_dir = state_dir.display().to_string();
        let broker = crate::sandbox::incus::broker_dir(&state_dir);
        std::fs::write(&broker, "not a directory").expect("the broker file");

        let error = remove_thread_data(state_dir.clone())
            .await
            .expect_err("the broker is a file");

        assert!(error.contains("broker"), "{error}");
        assert!(error.contains(&broker), "{error}");
        assert!(!Path::new(&state_dir).exists());
        assert!(Path::new(&broker).exists());
    }
}
