//! Garbage collection: what a cold session left on disk, collected together
//! once it has gone unused for long enough.
//!
//! A session is collected as a unit or not at all: its state directory, its
//! record, its project when that is its own, and last its index entry, so a
//! sweep cut short leaves an entry still naming what remains. A named project
//! is never collected, a live session never, and nothing is deleted through a
//! link or outside a root it belongs under. Every path a record names comes
//! from the index and is checked against the plan before anything is removed;
//! unindexed state is found under each available state root.

use std::path::{Path, PathBuf};

use crate::session::disk::tree_bytes;
use crate::session::record::transcript_path;
use crate::session::registry::ThreadRecord;
use crate::storage::Plan;

/// What sits in the state root and is not a session, so a sweep never
/// touches it.
const NOT_SESSIONS: [&str; 1] = ["probe"];

/// What a sweep is asked to judge by.
pub struct Sweep<'a> {
    /// The storage roots a record's paths must belong to.
    pub plan: &'a Plan,
    /// Now, in milliseconds since the epoch.
    pub now_ms: i64,
    /// How long a session goes unused before it is collected.
    pub older_than_ms: i64,
    /// Whether a session is running, by its id. A live session is never
    /// collected, whatever the index says of it.
    pub is_live: &'a dyn Fn(&str) -> bool,
}

/// A session a sweep would collect, and what of it is on disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cold {
    /// The session's id.
    pub session_id: String,
    /// The thread it ran in, when the index still names it.
    pub thread_id: Option<String>,
    /// Where the agent's own session history lives.
    pub state_dir: PathBuf,
    /// The session's own project, when it has one and it goes with it.
    pub project_path: Option<PathBuf>,
    /// The transcript record that sits beside the state directory.
    pub record_dir: PathBuf,
    /// The broker socket directory the daemon owns beside the state.
    pub broker_dir: PathBuf,
    /// How much the existing paths hold.
    pub bytes: u64,
}

impl Cold {
    /// The state, record, broker, and project paths that exist, which is
    /// what collection deletes.
    pub fn paths(&self) -> Vec<&Path> {
        let mut paths = self.paths_for_guest();
        paths.push(self.broker_dir.as_path());
        paths.retain(|path| std::fs::symlink_metadata(path).is_ok());
        paths
    }

    /// The state, record, and project paths that exist, which is what a
    /// cleanup guest empties. The broker directory is the daemon's, not one
    /// a guest needs to empty, so it is left out.
    pub fn paths_for_guest(&self) -> Vec<&Path> {
        let mut paths = vec![self.state_dir.as_path(), self.record_dir.as_path()];
        if let Some(project) = &self.project_path {
            paths.push(project.as_path());
        }
        paths.retain(|path| std::fs::symlink_metadata(path).is_ok());
        paths
    }
}

/// A record the sweep could not judge, and why it was left alone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Skipped {
    /// The session's id.
    pub session_id: String,
    /// The thread it ran in.
    pub thread_id: Option<String>,
    /// The state directory the record names.
    pub state_dir: PathBuf,
    /// Why the record could not be judged.
    pub reason: String,
    /// Whether the pair the record names could not be reached, rather than
    /// the record itself being unusable.
    pub root_unavailable: bool,
}

/// What one pass over the index found.
#[derive(Debug, Default)]
pub struct ColdSessions {
    /// The sessions that could be collected.
    pub cold: Vec<Cold>,
    /// The records that could not be judged.
    pub skipped: Vec<Skipped>,
}

/// The sessions `sweep` would collect: those the index names that have gone
/// unused for long enough, and with `unindexed`, state directories the index
/// no longer names whose last activity is that old.
///
/// A session's last activity is the later of its index entry and the last
/// write to its transcript, which every turn appends to. Unindexed state is
/// only taken when asked for: an index that went missing or would not load
/// reads as empty, and would otherwise make every old session look
/// abandoned. Its project goes with it only when the id is a bare token,
/// which only an unnamed session's is, and no entry names the directory.
pub fn cold_sessions(sweep: &Sweep, records: &[ThreadRecord], unindexed: bool) -> ColdSessions {
    let cutoff = sweep.now_ms.saturating_sub(sweep.older_than_ms);
    let mut found = ColdSessions::default();
    for record in records {
        let (pair, unnamed) = match sweep.plan.validate_record(record) {
            Ok((pair, project)) => (pair, project.is_some()),
            Err(reason) => {
                let mut report = skipped(record, reason);
                report.root_unavailable = under_unavailable_root(sweep.plan, &record.state_dir);
                found.skipped.push(report);
                continue;
            }
        };
        if !plausible_id(&record.session_id) {
            found.skipped.push(skipped(
                record,
                "the session id is not a plausible name".to_owned(),
            ));
            continue;
        }
        if sweep.plan.has_storage()
            && let Err(reason) = sweep.plan.pair_available(pair)
        {
            found.skipped.push(Skipped {
                root_unavailable: true,
                ..skipped(record, reason)
            });
            continue;
        }
        let state = Path::new(&record.state_dir);
        if last_written(state).max(record.updated_at) >= cutoff
            || (sweep.is_live)(&record.session_id)
        {
            continue;
        }
        let project =
            (unnamed && owns_project(record, records)).then(|| PathBuf::from(&record.project_path));
        found.cold.extend(what_is_held(
            state,
            &record.session_id,
            project.as_deref(),
            Some(record.thread_id.clone()),
        ));
    }
    if !unindexed {
        return found;
    }
    for entry in unindexed_state(sweep.plan, records) {
        let session_id = entry.session_id;
        if (sweep.is_live)(&session_id) {
            continue;
        }
        let state = &entry.state_dir;
        let active = modified_ms(state).max(last_written(state));
        if active < cutoff {
            let project = entry.project_root.join(&session_id);
            let project =
                (is_bare_token(&session_id) && !uses_project(records, &project)).then_some(project);
            found
                .cold
                .extend(what_is_held(state, &session_id, project.as_deref(), None));
        }
    }
    found
}

/// Whether `state_dir` sits under a pair that cannot be reached.
///
/// The record is matched to its pair by the text of its path, because the
/// path itself is what could not be resolved.
fn under_unavailable_root(plan: &Plan, state_dir: &str) -> bool {
    plan.has_storage()
        && plan.pairs().any(|pair| {
            Path::new(state_dir).starts_with(&pair.state_dir) && plan.pair_available(pair).is_err()
        })
}

/// A record that could not be judged.
fn skipped(record: &ThreadRecord, reason: String) -> Skipped {
    Skipped {
        session_id: record.session_id.clone(),
        thread_id: Some(record.thread_id.clone()),
        state_dir: PathBuf::from(&record.state_dir),
        reason,
        root_unavailable: false,
    }
}

/// Collects one cold session: its state, its record, then its project when
/// it is its own. Stops at the first failure, saying which path, so a later
/// sweep finds the rest and tries again. The index entry is the caller's, to
/// forget once this succeeds.
pub fn collect(sweep: &Sweep, cold: &Cold) -> Result<(), String> {
    for path in cold.paths() {
        remove_path(sweep.plan, path)
            .map_err(|error| format!("could not delete {}: {error}", path.display()))?;
    }
    Ok(())
}

/// Deletes `path`, which must be strictly inside a configured state or
/// project root.
///
/// The parent is resolved so a path that climbs out through a link is
/// refused, while the final component is not followed, so a link planted at
/// a session's name is removed as a link and what it points at survives. A
/// path that is not there is nothing to do.
///
/// # Errors
///
/// Returns an error when the path has no parent, lies outside every
/// configured root, is a configured root itself, or cannot be removed.
pub fn remove_path(plan: &Plan, path: &Path) -> std::io::Result<()> {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    let Some(name) = path.file_name() else {
        return Err(std::io::Error::other(format!(
            "{} has no final component",
            path.display()
        )));
    };
    let Some(parent) = path.parent() else {
        return Err(std::io::Error::other(format!(
            "{} has no parent",
            path.display()
        )));
    };
    let joined = std::fs::canonicalize(parent)?.join(name);
    let inside = plan.pairs().any(|pair| {
        [&pair.state_dir, &pair.project_root].iter().any(|root| {
            std::fs::canonicalize(root)
                .is_ok_and(|real_root| joined.starts_with(&real_root) && joined != real_root)
        })
    });
    if !inside {
        return Err(std::io::Error::other(format!(
            "{} is not inside a configured root",
            joined.display()
        )));
    }
    if meta.is_dir() {
        std::fs::remove_dir_all(&joined)
    } else {
        std::fs::remove_file(&joined)
    }
}

/// Whether `record`'s project is its own: named after it, as only an
/// unnamed session's is, and not the project of any other entry.
///
/// A later session can name its project after an old unnamed one's token,
/// and then the directory is that session's too.
pub fn owns_project(record: &ThreadRecord, records: &[ThreadRecord]) -> bool {
    record.project_name == record.session_id
        && !records
            .iter()
            .filter(|other| other.session_id != record.session_id)
            .any(|other| same_project(&other.project_path, &record.project_path))
}

/// Whether two project paths name the same directory, following symlinks
/// where both resolve.
fn same_project(left: &str, right: &str) -> bool {
    match (
        crate::storage::resolved(left),
        crate::storage::resolved(right),
    ) {
        (Some(left), Some(right)) => left == right,
        _ => Path::new(left) == Path::new(right),
    }
}

/// Whether any entry works in `project`.
fn uses_project(records: &[ThreadRecord], project: &Path) -> bool {
    let project = project.display().to_string();
    records
        .iter()
        .any(|record| same_project(&record.project_path, &project))
}

/// Whether an id is a token alone, as an unnamed session's is. A named
/// session's id always joins its project name to a token with a dash.
fn is_bare_token(id: &str) -> bool {
    !id.is_empty()
        && id
            .bytes()
            .all(|byte| byte.is_ascii_digit() || byte.is_ascii_lowercase())
}

/// When a session's transcript was last written, or never.
fn last_written(state: &Path) -> i64 {
    modified_ms(&transcript_path(&state.display().to_string()))
}

/// When a path last changed, in milliseconds since the epoch, or the start
/// of time when it is not there.
fn modified_ms(path: &Path) -> i64 {
    std::fs::symlink_metadata(path)
        .and_then(|meta| meta.modified())
        .ok()
        .and_then(|at| at.duration_since(std::time::UNIX_EPOCH).ok())
        .and_then(|since| i64::try_from(since.as_millis()).ok())
        .unwrap_or(i64::MIN)
}

/// What of a session is on disk, when anything is.
fn what_is_held(
    state_dir: &Path,
    session_id: &str,
    project: Option<&Path>,
    thread_id: Option<String>,
) -> Option<Cold> {
    if !plausible_id(session_id) {
        return None;
    }
    let broker = crate::sandbox::incus::broker_dir(&state_dir.display().to_string());
    let cold = Cold {
        session_id: session_id.to_owned(),
        thread_id,
        state_dir: state_dir.to_path_buf(),
        project_path: project.map(Path::to_path_buf),
        record_dir: state_dir.with_file_name(format!("{session_id}.record")),
        broker_dir: PathBuf::from(broker),
        bytes: 0,
    };
    let paths = cold.paths();
    if paths.is_empty() && cold.thread_id.is_none() {
        return None;
    }
    let bytes = paths
        .iter()
        .filter_map(|path| tree_bytes(&path.display().to_string()))
        .sum();
    Some(Cold { bytes, ..cold })
}

/// A state directory the index does not name, and the pair it sits under.
struct Unindexed {
    /// The session id the directory name gives.
    session_id: String,
    /// The state directory itself.
    state_dir: PathBuf,
    /// The project root of the pair the state directory sits under.
    project_root: PathBuf,
}

/// State directories the index does not name, under each available state
/// root.
fn unindexed_state(plan: &Plan, records: &[ThreadRecord]) -> Vec<Unindexed> {
    let mut found = Vec::new();
    for pair in plan.pairs() {
        if plan.has_storage() && plan.pair_available(pair).is_err() {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(&pair.state_dir) else {
            continue;
        };
        let state_root = Path::new(&pair.state_dir);
        let names = entries
            .flatten()
            .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
            .filter_map(|entry| entry.file_name().to_str().map(str::to_owned))
            .filter(|name| {
                !NOT_SESSIONS.contains(&name.as_str())
                    && !name.ends_with(".record")
                    && !name.ends_with(".broker")
                    && plausible_id(name)
                    && !records.iter().any(|record| record.session_id == *name)
            });
        for name in names {
            found.push(Unindexed {
                session_id: name.clone(),
                state_dir: state_root.join(&name),
                project_root: PathBuf::from(&pair.project_root),
            });
        }
    }
    found
}

/// Whether a name could be a session's id: one path segment of letters,
/// digits, dashes, underscores and dots, as a project name may hold.
fn plausible_id(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

#[cfg(test)]
mod tests;
