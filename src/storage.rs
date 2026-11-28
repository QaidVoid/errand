//! The storage roots the daemon places sessions on, and how a path is placed
//! among them.
//!
//! A pair is one project root and the state directory that goes with it. The
//! plan records the primary pair from the top-level configuration and any
//! extra pairs once, so placement, resume, and collection all judge a path
//! against the same set. Building the plan does no filesystem work; the probe
//! it carries is what later checks call.

use std::collections::{BTreeMap, HashSet};
use std::ffi::OsStr;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use crate::config::schema::Config;
use crate::session::registry::ThreadRecord;

/// The free space a pair must keep after a session's budget is admitted.
///
/// A floor, not a quota: it keeps one session from filling a pair to its last
/// byte, and nothing enforces it once the session runs.
pub const PAIR_RESERVE_BYTES: u64 = 256 * 1024 * 1024;

/// The free space the primary state root must keep for shared state.
///
/// A floor, not a quota: the registry, lock, and memory database live there
/// for every session, including one placed on an extra pair.
pub const SHARED_STATE_RESERVE_BYTES: u64 = 256 * 1024 * 1024;

/// One project root and the state directory that goes with it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pair {
    /// Absolute path under which this pair's session projects live.
    pub project_root: String,
    /// Where this pair's per-session state directories live.
    pub state_dir: String,
    /// Whether this is the primary pair from the top-level configuration.
    pub primary: bool,
}

/// What one root reports about itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RootStat {
    /// The device the root's filesystem lives on.
    pub dev: u64,
    /// Bytes available to an unprivileged writer.
    pub free: u64,
    /// Whether the root is a directory.
    pub is_dir: bool,
}

/// Reads a root's device, free space, and kind.
pub(crate) trait RootProbe: Send + Sync {
    /// Reports what `path` is and how much room it has.
    ///
    /// # Errors
    ///
    /// Returns the error the filesystem reports, which is how an unavailable
    /// root is refused rather than guessed at.
    fn stat(&self, path: &str) -> std::io::Result<RootStat>;
}

/// Reads a root's device, free space, and kind from the host filesystem.
pub(crate) struct SystemProbe;

impl RootProbe for SystemProbe {
    fn stat(&self, path: &str) -> std::io::Result<RootStat> {
        let metadata = std::fs::metadata(path)?;
        let statvfs = nix::sys::statvfs::statvfs(path)?;
        let free = u128::from(statvfs.fragment_size()) * u128::from(statvfs.blocks_available());
        Ok(RootStat {
            dev: metadata.dev(),
            free: u64::try_from(free).unwrap_or(u64::MAX),
            is_dir: metadata.is_dir(),
        })
    }
}

/// Every pair a daemon may place a session on, and the probe later checks use.
pub struct Plan {
    primary: Pair,
    extra: Vec<Pair>,
    has_storage: bool,
    probe: Arc<dyn RootProbe>,
}

impl Plan {
    /// Builds the plan from the resolved configuration, without touching the
    /// filesystem.
    pub fn new(config: &Config, probe: Arc<dyn RootProbe>) -> Self {
        let primary = Pair {
            project_root: config.project_root.clone(),
            state_dir: config.state_dir.clone(),
            primary: true,
        };
        let extra = config.storage.as_ref().map_or_else(Vec::new, |storage| {
            storage
                .roots
                .iter()
                .map(|root| Pair {
                    project_root: root.project_root.clone(),
                    state_dir: root.state_dir.clone(),
                    primary: false,
                })
                .collect()
        });
        Self {
            primary,
            extra,
            has_storage: config.storage.is_some(),
            probe,
        }
    }

    /// Builds the plan from the resolved configuration with the host probe.
    pub fn for_host(config: &Config) -> Self {
        Self::new(config, Arc::new(SystemProbe))
    }

    /// Builds a plan from pairs, for a test that has no full configuration.
    ///
    /// Placement probes because `has_storage` is true, so the fake probe the
    /// caller passes is what decides which pair is selected.
    #[cfg(test)]
    pub(crate) fn from_pairs(primary: Pair, extra: Vec<Pair>, probe: Arc<dyn RootProbe>) -> Self {
        Self {
            primary,
            extra,
            has_storage: true,
            probe,
        }
    }

    /// Every pair, the primary pair first and then the extras in declaration
    /// order.
    pub fn pairs(&self) -> impl Iterator<Item = &Pair> + '_ {
        std::iter::once(self.primary()).chain(self.extra.iter())
    }

    /// The primary pair from the top-level configuration.
    pub fn primary(&self) -> &Pair {
        &self.primary
    }

    /// Whether the configuration named a storage section.
    pub fn has_storage(&self) -> bool {
        self.has_storage
    }

    /// Checks both roots of `pair` and returns the state root's stat.
    ///
    /// The returned stat is the state root's, after both roots were checked.
    ///
    /// # Errors
    ///
    /// Returns a message naming the root and the reason when a root cannot be
    /// probed, is not a directory, or, for an extra pair, is on the root
    /// filesystem or on a different device from the other root.
    #[allow(
        dead_code,
        reason = "called by resume, collection, and cleanup once they use the plan"
    )]
    pub fn pair_available(&self, pair: &Pair) -> Result<RootStat, String> {
        let project = self.probe_root(&pair.project_root)?;
        let state = self.probe_root(&pair.state_dir)?;
        let root = if pair.primary {
            None
        } else {
            Some(self.probe_root("/")?)
        };
        Self::check_pair(pair, project, state, root)
    }

    /// Picks the pair a new session goes on, or explains why none can take it.
    ///
    /// # Errors
    ///
    /// Returns one message naming every pair, its free space, and why it was
    /// skipped when no pair has room or the shared primary state reserve is
    /// not met.
    #[expect(
        clippy::too_many_lines,
        reason = "one placement pass with its refusal report"
    )]
    pub fn place(&self, live: &Config, budget: u64) -> Result<&Pair, String> {
        if !self.has_storage() {
            return Ok(self.primary());
        }

        let mut cache: BTreeMap<String, Result<RootStat, String>> = BTreeMap::new();
        let root = if self.extra.is_empty() {
            None
        } else {
            Some(self.stat_once(&mut cache, "/"))
        };
        let required = budget.saturating_add(PAIR_RESERVE_BYTES);

        let mut used: HashSet<u64> = HashSet::new();
        let mut best: Option<(&Pair, u64)> = None;
        let mut reports: Vec<(&Pair, Option<u64>, Option<String>)> = Vec::new();

        for pair in self.pairs() {
            let project = self.stat_once(&mut cache, &pair.project_root);
            let state = self.stat_once(&mut cache, &pair.state_dir);
            let free = match (&project, &state) {
                (Ok(project), Ok(state)) => Some(project.free.min(state.free)),
                _ => None,
            };

            let live_root = live.storage.as_ref().and_then(|storage| {
                storage.roots.iter().find(|root| {
                    root.project_root == pair.project_root && root.state_dir == pair.state_dir
                })
            });
            let draining = if pair.primary {
                live.storage
                    .as_ref()
                    .is_none_or(|storage| storage.primary_draining)
            } else {
                live_root.is_none_or(|root| root.draining)
            };

            let mut reason = if draining {
                Some("draining".to_owned())
            } else {
                match (&project, &state) {
                    (Ok(project), Ok(state)) => {
                        let available = if pair.primary {
                            Self::check_pair(pair, *project, *state, None)
                        } else {
                            match &root {
                                Some(Ok(root)) => {
                                    Self::check_pair(pair, *project, *state, Some(*root))
                                }
                                Some(Err(error)) => Err(error.clone()),
                                None => Err("the root filesystem was not probed".to_owned()),
                            }
                        };
                        match available {
                            Err(detail) => Some(format!("unavailable: {detail}")),
                            Ok(_)
                                if !pair.primary
                                    && (used.contains(&project.dev)
                                        || used.contains(&state.dev)) =>
                            {
                                Some(
                                    "unavailable: a root shares a device with an earlier pair"
                                        .to_owned(),
                                )
                            }
                            Ok(_) => None,
                        }
                    }
                    (Err(error), _) | (_, Err(error)) => Some(format!("unavailable: {error}")),
                }
            };

            if reason.is_none() {
                match free {
                    Some(free) if free >= required => {
                        if best.is_none_or(|(_, best_free)| free > best_free) {
                            best = Some((pair, free));
                        }
                    }
                    _ => reason = Some(format!("needs {required} free")),
                }
            }

            reports.push((pair, free, reason));

            if let Ok(stat) = project {
                used.insert(stat.dev);
            }
            if let Ok(stat) = state {
                used.insert(stat.dev);
            }
        }

        let shared = self.stat_once(&mut cache, &self.primary.state_dir);
        let shared_problem = match &shared {
            Err(error) => Some(error.clone()),
            Ok(stat) if !stat.is_dir => {
                Some(format!("{} is not a directory", self.primary.state_dir))
            }
            Ok(stat) if stat.free < SHARED_STATE_RESERVE_BYTES => Some(format!(
                "{} has {} free, needs {}",
                self.primary.state_dir, stat.free, SHARED_STATE_RESERVE_BYTES
            )),
            Ok(_) => None,
        };

        if shared_problem.is_none()
            && let Some((pair, _)) = best
        {
            return Ok(pair);
        }

        let entries: Vec<String> = reports
            .iter()
            .map(|(pair, free, reason)| {
                let free = free.map_or_else(
                    || "free space unknown".to_owned(),
                    |free| format!("free {free}"),
                );
                let reason = reason
                    .clone()
                    .unwrap_or_else(|| "the shared primary state reserve is not met".to_owned());
                format!(
                    "{} and {}: {free}, {reason}",
                    pair.project_root, pair.state_dir
                )
            })
            .collect();
        let message = format!("no pair can take a session: {}", entries.join("; "));
        match shared_problem {
            Some(problem) => Err(format!("{message}; shared primary state root {problem}")),
            None => Err(message),
        }
    }

    /// Probes one root, naming it when the probe fails.
    fn probe_root(&self, path: &str) -> Result<RootStat, String> {
        self.probe
            .stat(path)
            .map_err(|error| format!("{path}: {error}"))
    }

    /// Probes a path at most once, so a pair and the root device share one
    /// result.
    fn stat_once(
        &self,
        cache: &mut BTreeMap<String, Result<RootStat, String>>,
        path: &str,
    ) -> Result<RootStat, String> {
        if let Some(result) = cache.get(path) {
            return result.clone();
        }
        let result = self.probe_root(path);
        cache.insert(path.to_owned(), result.clone());
        result
    }

    /// The root checks both availability and placement apply to a pair.
    fn check_pair(
        pair: &Pair,
        project: RootStat,
        state: RootStat,
        root: Option<RootStat>,
    ) -> Result<RootStat, String> {
        if !project.is_dir {
            return Err(format!("{} is not a directory", pair.project_root));
        }
        if !state.is_dir {
            return Err(format!("{} is not a directory", pair.state_dir));
        }
        if !pair.primary {
            let Some(root) = root else {
                return Err(format!(
                    "{} and {} need the root filesystem device",
                    pair.project_root, pair.state_dir
                ));
            };
            if project.dev != state.dev {
                return Err(format!(
                    "{} and {} are on different devices",
                    pair.project_root, pair.state_dir
                ));
            }
            if project.dev == root.dev {
                return Err(format!(
                    "{} and {} are on the root filesystem",
                    pair.project_root, pair.state_dir
                ));
            }
        }
        Ok(state)
    }

    /// The pair whose state directory contains `path`.
    pub fn pair_for_state(&self, path: &str) -> Option<&Pair> {
        self.pairs().find(|pair| contains(&pair.state_dir, path))
    }

    /// The pair whose project root contains `path`.
    pub fn pair_for_project(&self, path: &str) -> Option<&Pair> {
        self.pairs().find(|pair| contains(&pair.project_root, path))
    }

    /// The pair whose state directory contains `state_dir` and whose project
    /// root contains `project_path`.
    pub fn pair_for_paths(&self, state_dir: &str, project_path: &str) -> Option<&Pair> {
        let pair = self.pair_for_state(state_dir)?;
        if contains(&pair.project_root, project_path) {
            Some(pair)
        } else {
            None
        }
    }

    /// Whether `path` is under any configured state directory.
    pub fn contains_state(&self, path: &str) -> bool {
        self.pair_for_state(path).is_some()
    }

    /// Whether `path` is under any configured project root.
    pub fn contains_project(&self, path: &str) -> bool {
        self.pair_for_project(path).is_some()
    }

    /// Checks that a record's state and project paths belong to this plan.
    ///
    /// The returned pair is the one whose state root holds the record's state
    /// directory, and the caller checks its availability. For an unnamed
    /// record the returned path is the resolved project directory, which
    /// collection may delete. A named record returns `None`.
    ///
    /// # Errors
    ///
    /// Returns a message naming the offending path and the reason when the
    /// state directory cannot be resolved, is not under a configured state
    /// root, or does not end in the session id; when an unnamed project is
    /// not exactly the session's own directory in the state pair; when a
    /// named project is inside a state root; or when a named project outside
    /// every project root does not exist or is not a directory.
    #[allow(
        dead_code,
        reason = "called by resume, collection, and removal once they use the plan"
    )]
    pub fn validate_record(
        &self,
        record: &ThreadRecord,
    ) -> Result<(&Pair, Option<String>), String> {
        let state = resolved(&record.state_dir).ok_or_else(|| {
            format!(
                "{}: the state directory could not be resolved",
                record.state_dir
            )
        })?;
        if state.file_name() != Some(OsStr::new(&record.session_id)) {
            return Err(format!(
                "{}: the state directory's last component is not the session id {}",
                record.state_dir, record.session_id
            ));
        }
        let pair = self.pair_for_state(&record.state_dir).ok_or_else(|| {
            format!(
                "{}: the state directory is not under any configured state root",
                record.state_dir
            )
        })?;

        if record.project_name == record.session_id {
            let Some(paths_pair) = self.pair_for_paths(&record.state_dir, &record.project_path)
            else {
                let reason = match self.pair_for_project(&record.project_path) {
                    Some(other) => format!(
                        "it is under the project root {} of another pair",
                        other.project_root
                    ),
                    None => "it is not under any configured project root".to_owned(),
                };
                return Err(format!(
                    "{}: an unnamed session's project must be under the project root {} that \
                     holds its state, but {reason}",
                    record.project_path, pair.project_root
                ));
            };
            let project = resolved(&record.project_path).ok_or_else(|| {
                format!(
                    "{}: the project path could not be resolved",
                    record.project_path
                )
            })?;
            let expected = Path::new(&pair.project_root).join(&record.session_id);
            let expected = expected.to_str().ok_or_else(|| {
                format!(
                    "{}: the project path is not valid UTF-8",
                    record.project_path
                )
            })?;
            let expected = resolved(expected).ok_or_else(|| {
                format!(
                    "{}: the project root could not be resolved",
                    pair.project_root
                )
            })?;
            if project != expected {
                return Err(format!(
                    "{}: an unnamed session's project must be exactly {}",
                    record.project_path,
                    expected.display()
                ));
            }
            let project = project.to_str().ok_or_else(|| {
                format!(
                    "{}: the project path is not valid UTF-8",
                    record.project_path
                )
            })?;
            Ok((paths_pair, Some(project.to_owned())))
        } else {
            let project = resolved(&record.project_path).ok_or_else(|| {
                format!(
                    "{}: the project path could not be resolved",
                    record.project_path
                )
            })?;
            let project_path = project.to_str().ok_or_else(|| {
                format!(
                    "{}: the project path is not valid UTF-8",
                    record.project_path
                )
            })?;
            if self.contains_state(project_path) {
                return Err(format!(
                    "{}: the project path is inside a state root",
                    record.project_path
                ));
            }
            if self.contains_project(project_path) {
                return Ok((pair, None));
            }
            let metadata = std::fs::metadata(&project)
                .map_err(|error| format!("{}: {error}", record.project_path))?;
            if !metadata.is_dir() {
                return Err(format!(
                    "{}: the project path is not a directory",
                    record.project_path
                ));
            }
            Ok((pair, None))
        }
    }
}

/// The most symlink expansions one path may take before it is refused, which
/// stops a link cycle from running forever.
const MAX_SYMLINK_EXPANSIONS: u32 = 40;

/// One piece of a path still to be walked, either a name to look up or a
/// parent to pop.
enum Pending {
    Name(std::ffi::OsString),
    Parent,
}

/// A path as the filesystem sees it, with every existing symlink followed,
/// including one whose target is missing, and the missing tail worked out
/// lexically.
fn resolved(path: &str) -> Option<PathBuf> {
    let path = Path::new(path);
    let mut current = if path.is_absolute() {
        PathBuf::from("/")
    } else {
        std::env::current_dir().ok()?
    };
    let mut pending = pieces(path)?;
    let mut expansions = 0u32;
    while let Some(piece) = pending.pop() {
        match piece {
            Pending::Parent => {
                current.pop();
            }
            Pending::Name(name) => {
                let candidate = current.join(&name);
                match std::fs::symlink_metadata(&candidate) {
                    Ok(metadata) if metadata.file_type().is_symlink() => {
                        expansions += 1;
                        if expansions > MAX_SYMLINK_EXPANSIONS {
                            return None;
                        }
                        let target = std::fs::read_link(&candidate).ok()?;
                        if target.is_absolute() {
                            current = PathBuf::from("/");
                        }
                        pending.extend(pieces(&target)?);
                    }
                    Ok(_) => current.push(name),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        current.push(name);
                    }
                    Err(_) => return None,
                }
            }
        }
    }
    Some(current)
}

/// Splits `path` into the pieces still to walk, ordered so that `pop` yields
/// them from left to right.
fn pieces(path: &Path) -> Option<Vec<Pending>> {
    let mut pending = Vec::new();
    for component in path.components() {
        match component {
            Component::RootDir | Component::CurDir => {}
            Component::ParentDir => pending.push(Pending::Parent),
            Component::Normal(name) => pending.push(Pending::Name(name.to_os_string())),
            Component::Prefix(_) => return None,
        }
    }
    pending.reverse();
    Some(pending)
}

/// Whether `path` is `root` or sits under it, compared by components.
fn contains(root: &str, path: &str) -> bool {
    let (Some(root), Some(path)) = (resolved(root), resolved(path)) else {
        return false;
    };
    path.starts_with(root)
}

/// Test-only helpers for building a plan over fake roots.
#[cfg(test)]
pub(crate) mod testing {
    use std::collections::BTreeMap;
    use std::sync::{Arc, Mutex};

    use super::{Pair, RootProbe, RootStat};

    /// A probe that answers from values a test configures by path.
    #[derive(Debug, Default)]
    pub(crate) struct FakeProbe {
        stats: BTreeMap<String, RootStat>,
        calls: Arc<Mutex<Vec<String>>>,
    }

    impl FakeProbe {
        /// A probe with no root configured.
        pub(crate) fn new() -> Self {
            Self::default()
        }

        /// Answers `path` with `stat`.
        pub(crate) fn with(mut self, path: &str, stat: RootStat) -> Self {
            self.stats.insert(path.to_owned(), stat);
            self
        }

        /// The paths this probe was asked about, in the order it was asked.
        pub(crate) fn calls(&self) -> Vec<String> {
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

    /// A pair with both roots and the primary flag a test asks for.
    pub(crate) fn pair(project_root: &str, state_dir: &str, primary: bool) -> Pair {
        Pair {
            project_root: project_root.to_owned(),
            state_dir: state_dir.to_owned(),
            primary,
        }
    }

    /// A directory on `dev` with `free` bytes available.
    pub(crate) fn stat(dev: u64, free: u64) -> RootStat {
        RootStat {
            dev,
            free,
            is_dir: true,
        }
    }
}

#[cfg(test)]
mod tests;
