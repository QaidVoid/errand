//! Managing threads and what they left on disk, from the terminal.
//!
//! Deliberately not reachable from chat or from the interface. Removing a
//! thread's data is destructive and irreversible, and the people who can post
//! in a channel are not the same people who administer the host it runs on.
//!
//! Everything here reads the same index the daemon writes. Running it while
//! the daemon is up is safe for the commands that only read; the ones that
//! change the index say so.

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use crate::config::duration::parse_duration;
use crate::sandbox::broker::receipts::{Outcome, Receipt};
use crate::session::collect::{Cold, Skipped, Sweep, cold_sessions, collect, owns_project};
use crate::session::disk::human_size;
use crate::session::registry::{ThreadRecord, ThreadRegistry};
use crate::storage::Plan;

/// Where the project a session worked in is read from the policy it kept.
#[derive(Debug, Clone)]
pub struct Project {
    /// The directory name, which is what a person recognises.
    pub name: String,
    /// Where it sits on this host.
    pub path: String,
}

/// Bytes a thread's state directory holds, or none when it is gone.
type SizeOf =
    Arc<dyn Fn(String) -> Pin<Box<dyn Future<Output = Option<u64>> + Send>> + Send + Sync>;
/// Deletes a thread's state directory.
type Remove =
    Arc<dyn Fn(String) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send>> + Send + Sync>;
/// The project a session worked in, read back from what it left on disk.
pub(crate) type ProjectOf =
    Arc<dyn Fn(String) -> Pin<Box<dyn Future<Output = Option<Project>> + Send>> + Send + Sync>;

/// The newest provider calls a session's broker recorded, newest first.
type ReceiptsOf = Arc<dyn Fn(String) -> Result<Vec<Receipt>, String> + Send + Sync>;
/// Deletes an unnamed session's project, by its exact path.
type RemoveProject = Arc<dyn Fn(String) -> Result<(), String> + Send + Sync>;
/// Takes the daemon's lock, returning what releases it, or says why it could
/// not.
type HoldLock = Arc<dyn Fn() -> Result<Box<dyn FnOnce() + Send>, String> + Send + Sync>;
/// Deletes the provider-call receipts of the sessions named.
type ForgetReceipts = Arc<dyn Fn(Vec<String>) -> Result<usize, String> + Send + Sync>;

/// How many recorded provider calls `show` lists.
pub const RECEIPTS_SHOWN: u32 = 20;

/// What the commands need, injected so a test needs no disk and no clock.
pub struct Deps {
    /// The threads this host remembers.
    pub registry: Arc<Mutex<ThreadRegistry>>,
    /// Bytes a thread's state directory holds.
    pub size_of: SizeOf,
    /// Deletes a thread's state directory.
    pub remove: Remove,
    /// Where session state directories live, so a forgotten one can be found.
    pub state_root: String,
    /// The project a session worked in, read back from disk.
    pub project_of: ProjectOf,
    /// One line of output, wherever the terminal is.
    pub write: Arc<dyn Fn(&str) + Send + Sync>,
    /// The clock, injected so output is stable in a test.
    pub now: Arc<dyn Fn() -> i64 + Send + Sync>,
    /// What a session spent provider credentials on, by session id.
    pub receipts_of: ReceiptsOf,
    /// Deletes an unnamed session's project.
    pub remove_project: RemoveProject,
    /// How long a session goes unused before `gc` collects it, unless told.
    pub older_than_ms: i64,
    /// Takes the daemon's lock, which a sweep that deletes holds throughout.
    pub hold_lock: HoldLock,
    /// Deletes the receipts of collected sessions.
    pub forget_receipts: ForgetReceipts,
    /// The storage roots the daemon places sessions on.
    pub storage: Arc<Plan>,
}

const USAGE: &str = "\
usage: errand threads <command>

  list                 every remembered thread, most recent first
  show <thread>        one thread in full, with what it holds on disk and the
                       provider calls its broker recorded
  forget <thread>      stop resuming it, and keep its data
  remove <thread>      forget it and delete its data, needs --yes
  prune                forget threads whose data is already gone
  gc [--older-than D]  collect sessions unused for D (30d by default, or as
     [--dry-run]       configured), needs the daemon stopped unless --dry-run;
     [--unindexed]     --unindexed also takes state the index no longer names
  revive <session>     put a forgotten thread back, needs --thread and --owner";

fn ago(at: i64, now: i64) -> String {
    let seconds = (now - at).div_euclid(1000).max(0);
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

/// What looking for a thread found.
pub enum Found {
    /// One thread matches the requested id or fragment.
    One(Box<ThreadRecord>),
    /// Several thread ids match the fragment the caller gave.
    Ambiguous(Vec<ThreadRecord>),
}

/// Finds a thread by its id, or by a unique part of one.
///
/// A thread id is a snowflake: nineteen digits that differ only near the end,
/// so the tail is what somebody copies and what tells two of them apart. The
/// head is matched too, since that is what people try first.
pub fn find_thread(records: &[ThreadRecord], wanted: &str) -> Option<Found> {
    if let Some(exact) = records.iter().find(|record| record.thread_id == wanted) {
        return Some(Found::One(Box::new(exact.clone())));
    }

    for matches in [
        &(|id: &str| id.ends_with(wanted)) as &dyn Fn(&str) -> bool,
        &(|id: &str| id.starts_with(wanted)) as &dyn Fn(&str) -> bool,
    ] {
        let matching: Vec<ThreadRecord> = records
            .iter()
            .filter(|record| matches(&record.thread_id))
            .cloned()
            .collect();
        if matching.len() == 1 {
            return Some(Found::One(Box::new(
                matching.into_iter().next().expect("one match"),
            )));
        }
        if matching.len() > 1 {
            return Some(Found::Ambiguous(matching));
        }
    }
    None
}

async fn list(deps: &Deps) -> i32 {
    let records = deps.registry.lock().expect("the registry lock").all();
    if records.is_empty() {
        (deps.write)("no threads are remembered");
        return 0;
    }

    let widest = records
        .iter()
        .map(|record| record.thread_id.len())
        .max()
        .unwrap_or(6)
        .max(6);
    (deps.write)(&format!(
        "{:<width$}  {:<18}    used     size  owner",
        "thread",
        "project",
        width = widest
    ));
    for record in &records {
        let bytes = (deps.size_of)(record.state_dir.clone()).await;
        (deps.write)(&format!(
            "{:<width$}  {:<18}  {:>6}  {:>7}  {}",
            record.thread_id,
            truncate(&record.project_name, 18),
            format!("{:>6}", ago(record.updated_at, (deps.now)())),
            bytes.map_or_else(|| "gone".to_owned(), human_size),
            record.owner_id,
            width = widest
        ));
    }
    0
}

fn truncate(text: &str, limit: usize) -> String {
    text.chars().take(limit).collect()
}

async fn show(deps: &Deps, wanted: Option<&str>) -> i32 {
    let Some(wanted) = wanted else {
        (deps.write)("say which thread, as `errand threads show <thread>`");
        return 2;
    };

    let found = find_thread(
        &deps.registry.lock().expect("the registry lock").all(),
        wanted,
    );
    let record = match found {
        None => {
            (deps.write)(&format!("no thread here is called {wanted}"));
            return 1;
        }
        Some(Found::Ambiguous(records)) => {
            (deps.write)(&format!(
                "{wanted} matches {} threads; give more of the id",
                records.len()
            ));
            return 1;
        }
        Some(Found::One(record)) => record,
    };

    let bytes = (deps.size_of)(record.state_dir.clone()).await;
    (deps.write)(&format!("thread    {}", record.thread_id));
    (deps.write)(&format!("session   {}", record.session_id));
    (deps.write)(&format!(
        "project   {}  {}",
        record.project_name, record.project_path
    ));
    (deps.write)(&format!(
        "state     {}  {}",
        record.state_dir,
        bytes.map_or_else(|| "gone".to_owned(), human_size)
    ));
    (deps.write)(&format!("owner     {}", record.owner_id));
    (deps.write)(&format!(
        "guests    {}",
        if record.guests.is_empty() {
            "none".to_owned()
        } else {
            record.guests.join(", ")
        }
    ));
    (deps.write)(&format!(
        "used      {} ago",
        ago(record.updated_at, (deps.now)())
    ));
    i32::from(!show_receipts(deps, &record.session_id))
}

/// The provider calls a session's broker recorded: how each newest one came
/// out, then one line each. Says whether they could be read.
fn show_receipts(deps: &Deps, session_id: &str) -> bool {
    let receipts = match (deps.receipts_of)(session_id.to_owned()) {
        Ok(receipts) => receipts,
        Err(error) => {
            (deps.write)(&format!("calls     could not be read: {error}"));
            return false;
        }
    };
    if receipts.is_empty() {
        (deps.write)("calls     none recorded");
        return true;
    }
    let mut counts: Vec<(Outcome, usize)> = Vec::new();
    for receipt in &receipts {
        match counts
            .iter_mut()
            .find(|(outcome, _)| *outcome == receipt.outcome)
        {
            Some((_, count)) => *count += 1,
            None => counts.push((receipt.outcome, 1)),
        }
    }
    let summary: Vec<String> = counts
        .iter()
        .map(|(outcome, count)| format!("{count} {}", outcome.as_str()))
        .collect();
    (deps.write)(&format!(
        "calls     the newest {}: {}",
        receipts.len(),
        summary.join(", ")
    ));
    let now = (deps.now)();
    for receipt in &receipts {
        (deps.write)(&format!(
            "  {} ago  {} {} {}  {}  {}  {} ms  {} B out  {} B in",
            ago(receipt.at, now),
            receipt.provider,
            receipt.method,
            if receipt.path.is_empty() {
                "/".to_owned()
            } else {
                // Escaped again on the way out, for a store an older daemon
                // wrote.
                crate::config::redact::escape_controls(&receipt.path)
            },
            receipt
                .status
                .map_or_else(|| "-".to_owned(), |status| status.to_string()),
            receipt.outcome.as_str(),
            receipt.elapsed_ms,
            receipt.bytes_out,
            receipt.bytes_in,
        ));
    }
    true
}

fn not_found(deps: &Deps, wanted: &str, ambiguous: Option<&[ThreadRecord]>) -> i32 {
    (deps.write)(&match ambiguous {
        Some(..) => format!("{wanted} matches several threads; give more of the id"),
        None => format!("no thread here is called {wanted}"),
    });
    1
}

fn forget(deps: &Deps, wanted: Option<&str>) -> i32 {
    let Some(wanted) = wanted else {
        (deps.write)("say which thread, as `errand threads forget <thread>`");
        return 2;
    };

    let found = find_thread(
        &deps.registry.lock().expect("the registry lock").all(),
        wanted,
    );
    match found {
        None => not_found(deps, wanted, None),
        Some(Found::Ambiguous(records)) => not_found(deps, wanted, Some(&records)),
        Some(Found::One(record)) => {
            deps.registry
                .lock()
                .expect("the registry lock")
                .forget(&record.thread_id);
            (deps.write)(&format!(
                "forgot {}; its data is still at {}",
                record.thread_id, record.state_dir
            ));
            0
        }
    }
}

async fn remove(deps: &Deps, wanted: Option<&str>, confirmed: bool) -> i32 {
    let Some(wanted) = wanted else {
        (deps.write)("say which thread, as `errand threads remove <thread> --yes`");
        return 2;
    };

    let found = find_thread(
        &deps.registry.lock().expect("the registry lock").all(),
        wanted,
    );
    let record = match found {
        None => return not_found(deps, wanted, None),
        Some(Found::Ambiguous(records)) => return not_found(deps, wanted, Some(&records)),
        Some(Found::One(record)) => record,
    };

    // An unnamed session's project is named after it and is the session's
    // own. A named one is the operator's, and outlives every session in it.
    let records = deps.registry.lock().expect("the registry lock").all();
    let unnamed = owns_project(&record, &records);
    let own_project = record.project_path.clone();

    // Asked for rather than assumed: this deletes the agent's history, and
    // nothing else keeps a copy of it.
    if !confirmed {
        let bytes = (deps.size_of)(record.state_dir.clone()).await;
        (deps.write)(&format!(
            "this deletes {}{}",
            record.state_dir,
            bytes.map_or_else(String::new, |size| format!(" and its {}", human_size(size)))
        ));
        (deps.write)(&if unnamed {
            format!("and the session's own project at {own_project}")
        } else {
            format!(
                "and keeps the project {} at {}",
                record.project_name, record.project_path
            )
        });
        (deps.write)("run it again with --yes to go ahead");
        return 1;
    }

    // The daemon may be running the session, so nothing of it is deleted
    // while the daemon holds its lock, and the index is read again under it
    // so what the daemon last wrote is what is judged.
    let release = match (deps.hold_lock)() {
        Ok(release) => release,
        Err(why) => {
            (deps.write)(&format!("{why}; stop the daemon first"));
            return 1;
        }
    };
    let code = remove_held(deps, &record).await;
    release();
    code
}

/// The part of `remove` that runs under the daemon's lock.
async fn remove_held(deps: &Deps, asked: &ThreadRecord) -> i32 {
    let records = {
        let mut registry = deps.registry.lock().expect("the registry lock");
        registry.load();
        registry.all()
    };
    let Some(record) = records
        .iter()
        .find(|record| record.thread_id == asked.thread_id)
        .cloned()
    else {
        (deps.write)(&format!("{} is no longer remembered", asked.thread_id));
        return 1;
    };
    let unnamed = owns_project(&record, &records);
    let own_project = record.project_path.clone();
    if !remove_session(deps, &record, unnamed, &own_project).await {
        return 1;
    }
    deps.registry
        .lock()
        .expect("the registry lock")
        .forget(&record.thread_id);
    (deps.write)(&format!(
        "removed {} and deleted {}{}",
        record.thread_id,
        record.state_dir,
        if unnamed {
            format!(" and {own_project}")
        } else {
            String::new()
        }
    ));
    if let Err(why) = (deps.forget_receipts)(vec![record.session_id.clone()]) {
        (deps.write)(&format!("its receipts stay: {why}"));
        return 1;
    }
    0
}

/// Deletes one session's state, and its own project when it has one, saying
/// what could not be deleted.
async fn remove_session(deps: &Deps, record: &ThreadRecord, unnamed: bool, project: &str) -> bool {
    if let Err(error) = (deps.remove)(record.state_dir.clone()).await {
        (deps.write)(&format!("could not delete {}: {}", record.state_dir, error));
        return false;
    }
    if unnamed && let Err(error) = (deps.remove_project)(project.to_owned()) {
        (deps.write)(&format!(
            "could not delete the project at {project}: {error}"
        ));
        return false;
    }
    true
}

/// Collects every session unused for long enough: its unnamed project, its
/// state, its record, its index entry and its receipts, together.
///
/// The index is the daemon's while it runs, and it cannot tell this command
/// which sessions are live, so a sweep that deletes holds the daemon's lock
/// throughout and refuses while the daemon has it. `--dry-run` only reads.
fn gc(deps: &Deps, args: &[String]) -> i32 {
    let mut rest = args.iter().skip(1);
    let mut older_than = None;
    let (mut dry_run, mut unindexed) = (false, false);
    while let Some(arg) = rest.next() {
        match arg.as_str() {
            "--dry-run" => dry_run = true,
            "--unindexed" => unindexed = true,
            "--older-than" => older_than = Some(rest.next().cloned().unwrap_or_default()),
            other => {
                (deps.write)(&format!("gc does not take {other}"));
                (deps.write)(USAGE);
                return 2;
            }
        }
    }
    let older_than_ms = match older_than {
        None => deps.older_than_ms,
        Some(written) => {
            let Some(length) = parse_duration(&written) else {
                (deps.write)(&format!(
                    "{written:?} is not a length of time such as 30d, 2w or 7d 12h"
                ));
                return 2;
            };
            length
        }
    };
    let release = if dry_run {
        None
    } else {
        match (deps.hold_lock)() {
            Ok(release) => Some(release),
            Err(why) => {
                (deps.write)(&format!(
                    "{why}; stop the daemon first, which collects on its own, or look with \
                     --dry-run"
                ));
                return 1;
            }
        }
    };
    let code = sweep_once(deps, older_than_ms, dry_run, unindexed);
    if let Some(release) = release {
        release();
    }
    code
}

/// One sweep, with the daemon stopped unless it only looks. The index is read
/// again under the lock, so what the daemon last wrote is what is judged.
fn sweep_once(deps: &Deps, older_than_ms: i64, dry_run: bool, unindexed: bool) -> i32 {
    if !dry_run {
        deps.registry.lock().expect("the registry lock").load();
    }
    let records = deps.registry.lock().expect("the registry lock").all();
    let is_live = |_: &str| false;
    let sweep = Sweep {
        plan: deps.storage.as_ref(),
        now_ms: (deps.now)(),
        older_than_ms,
        is_live: &is_live,
    };
    let found = cold_sessions(&sweep, &records, unindexed);
    print_skipped(deps, &found.skipped);
    let skipped = found.skipped.len();
    let cold = found.cold;
    let mut collected = Vec::new();
    let mut failed = 0;
    for session in &cold {
        let named = session.thread_id.as_deref().unwrap_or(&session.session_id);
        let paths = session
            .paths()
            .iter()
            .map(|path| path.display().to_string())
            .collect::<Vec<_>>()
            .join(", ");
        let size = human_size(session.bytes);
        if dry_run {
            (deps.write)(&format!("would collect {named}: {paths} ({size})"));
            continue;
        }
        for path in missing_paths(session) {
            (deps.write)(&format!(
                "{path} is already gone for {session}",
                path = path.display(),
                session = session.session_id
            ));
        }
        match collect(&sweep, session) {
            Ok(()) => {
                if let Some(thread_id) = &session.thread_id {
                    deps.registry
                        .lock()
                        .expect("the registry lock")
                        .forget(thread_id);
                }
                (deps.write)(&format!("collected {named}: {paths} ({size})"));
                collected.push(session.session_id.clone());
            }
            Err(why) => {
                (deps.write)(&format!("kept {named}: {why}"));
                failed += 1;
            }
        }
    }
    if let Err(why) = (deps.forget_receipts)(collected.clone()) {
        (deps.write)(&format!("the receipts of what was collected stay: {why}"));
        failed += 1;
    }
    let bytes: u64 = cold.iter().map(|session| session.bytes).sum();
    (deps.write)(&if dry_run {
        format!(
            "{} cold, {} would be freed, {skipped} skipped",
            cold.len(),
            human_size(bytes)
        )
    } else {
        format!(
            "collected {}, {failed} kept, {skipped} skipped",
            collected.len()
        )
    });
    i32::from(failed > 0)
}

/// Prints each record a sweep could not judge, with why it was left alone.
fn print_skipped(deps: &Deps, skipped: &[Skipped]) {
    for record in skipped {
        (deps.write)(&format!(
            "skipped {}: session {}, state {}, {}",
            record.thread_id.as_deref().unwrap_or("-"),
            record.session_id,
            record.state_dir.display(),
            record.reason
        ));
    }
}

/// The paths a cold session should have that are already gone. The broker
/// directory is not one: it is absent by design when no broker is wired.
fn missing_paths(session: &Cold) -> Vec<&std::path::Path> {
    let mut paths = vec![session.state_dir.as_path(), session.record_dir.as_path()];
    if let Some(project) = &session.project_path {
        paths.push(project.as_path());
    }
    paths.retain(|path| std::fs::symlink_metadata(path).is_err());
    paths
}

async fn prune(deps: &Deps) -> i32 {
    let mut forgotten = 0;
    // The index is read into a value before the loop, so the forget inside
    // cannot wait on the lock the iteration holds.
    let records = deps.registry.lock().expect("the registry lock").all();
    for record in records {
        if (deps.size_of)(record.state_dir.clone()).await.is_some() {
            continue;
        }
        let tail = std::path::Path::new(&record.state_dir)
            .file_name()
            .map_or_else(
                || record.state_dir.clone(),
                |name| name.to_string_lossy().into_owned(),
            );
        (deps.write)(&format!(
            "forgot {}, whose data at {tail} is gone",
            record.thread_id
        ));
        deps.registry
            .lock()
            .expect("the registry lock")
            .forget(&record.thread_id);
        forgotten += 1;
    }
    (deps.write)(&if forgotten == 0 {
        "every remembered thread still has its data".to_owned()
    } else {
        format!("forgot {forgotten}")
    });
    0
}

/// Reads a flag written as `--name value`.
fn flag(args: &[String], name: &str) -> Option<String> {
    let marker = format!("--{name}");
    let at = args.iter().position(|arg| *arg == marker)?;
    let value = args.get(at + 1)?;
    (!value.starts_with("--")).then(|| value.clone())
}

/// Puts a thread back that was forgotten, so its session can be resumed.
///
/// Only the index is rebuilt: the session's own history and the project it
/// worked in are still on disk, and what was lost is which thread they belong
/// to and who owns them. Neither can be read back from the session directory,
/// so both are given here rather than guessed at.
async fn revive(deps: &Deps, session: Option<&str>, args: &[String]) -> i32 {
    let Some(session) = session else {
        (deps.write)(
            "say which session, as `errand threads revive <session> --thread <id> --owner <id>`",
        );
        return 2;
    };
    let Some(thread_id) = flag(args, "thread") else {
        (deps.write)(
            "both --thread and --owner are needed: neither is recorded in the session itself",
        );
        return 2;
    };
    let Some(owner_id) = flag(args, "owner") else {
        (deps.write)(
            "both --thread and --owner are needed: neither is recorded in the session itself",
        );
        return 2;
    };
    if deps
        .registry
        .lock()
        .expect("the registry lock")
        .get(&thread_id)
        .is_some_and(|record| !record.stopped || record.session_id != session)
    {
        (deps.write)(&format!(
            "thread {thread_id} is already remembered; nothing to put back"
        ));
        return 1;
    }

    let state_dir = std::path::Path::new(&deps.state_root)
        .join(session)
        .display()
        .to_string();
    if (deps.size_of)(state_dir.clone()).await.is_none() {
        (deps.write)(&format!(
            "there is nothing on disk for {session}, so there is nothing to resume"
        ));
        return 1;
    }
    let Some(project) = (deps.project_of)(state_dir.clone()).await else {
        (deps.write)(&format!(
            "{session} does not name a project inside the configured project root, so it cannot \
             be put back"
        ));
        return 1;
    };

    deps.registry
        .lock()
        .expect("the registry lock")
        .remember(ThreadRecord {
            thread_id: thread_id.clone(),
            session_id: session.to_owned(),
            state_dir: state_dir.clone(),
            project_name: project.name.clone(),
            project_path: project.path.clone(),
            owner_id,
            guests: Vec::new(),
            provider: None,
            model: None,
            subagent: None,
            stopped: false,
            updated_at: (deps.now)(),
        });
    (deps.write)(&format!(
        "put {session} back on thread {thread_id}, in {} ({})",
        project.name, project.path
    ));
    (deps.write)("post in the thread to resume it");
    0
}

/// Runs one thread command.
///
/// Returns the process exit code: 0 for done, 1 for refused, 2 for misused.
pub async fn run_threads(args: &[String], deps: &Deps) -> i32 {
    let command = args.first().map(String::as_str);
    let target = args.get(1).map(String::as_str);
    let confirmed = args.iter().any(|arg| arg == "--yes");

    match command {
        None | Some("list") => list(deps).await,
        Some("show") => show(deps, target).await,
        Some("forget") => forget(deps, target),
        Some("remove") => remove(deps, target, confirmed).await,
        Some("prune") => prune(deps).await,
        Some("gc") => gc(deps, args),
        Some("revive") => revive(deps, target, args).await,
        Some("help" | "--help") => {
            (deps.write)(USAGE);
            0
        }
        Some(other) => {
            (deps.write)(&format!("there is no threads command called {other}"));
            (deps.write)(USAGE);
            2
        }
    }
}

#[cfg(test)]
mod tests;
