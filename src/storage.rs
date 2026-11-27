//! The storage roots the daemon places sessions on, and how a path is placed
//! among them.
//!
//! A pair is one project root and the state directory that goes with it. The
//! plan records the primary pair from the top-level configuration and any
//! extra pairs once, so placement, resume, and collection all judge a path
//! against the same set. Building the plan does no filesystem work; the probe
//! it carries is what later checks call.

use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use crate::config::schema::Config;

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
#[allow(
    dead_code,
    reason = "constructed by the probe the availability and placement checks build on"
)]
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
    #[allow(
        dead_code,
        reason = "called by the availability and placement checks built on this plan"
    )]
    fn stat(&self, path: &str) -> std::io::Result<RootStat>;
}

/// Every pair a daemon may place a session on, and the probe later checks use.
pub struct Plan {
    primary: Pair,
    extra: Vec<Pair>,
    has_storage: bool,
    #[allow(
        dead_code,
        reason = "read by the availability and placement checks built on this plan"
    )]
    probe: Arc<dyn RootProbe>,
}

impl Plan {
    /// Builds the plan from the resolved configuration, without touching the
    /// filesystem.
    #[allow(
        dead_code,
        reason = "built by the startup and CLI wiring that follows this module"
    )]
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
    #[allow(
        dead_code,
        reason = "read by the placement check that skips probing without one"
    )]
    pub fn has_storage(&self) -> bool {
        self.has_storage
    }

    /// The pair whose state directory contains `path`.
    #[allow(dead_code, reason = "read by the record validation built on this plan")]
    pub fn pair_for_state(&self, path: &str) -> Option<&Pair> {
        self.pairs().find(|pair| contains(&pair.state_dir, path))
    }

    /// The pair whose project root contains `path`.
    #[allow(dead_code, reason = "read by the record validation built on this plan")]
    pub fn pair_for_project(&self, path: &str) -> Option<&Pair> {
        self.pairs().find(|pair| contains(&pair.project_root, path))
    }

    /// The pair whose state directory contains `state_dir` and whose project
    /// root contains `project_path`.
    #[allow(dead_code, reason = "read by the record validation built on this plan")]
    pub fn pair_for_paths(&self, state_dir: &str, project_path: &str) -> Option<&Pair> {
        let pair = self.pair_for_state(state_dir)?;
        if contains(&pair.project_root, project_path) {
            Some(pair)
        } else {
            None
        }
    }

    /// Whether `path` is under any configured state directory.
    #[allow(dead_code, reason = "read by the record validation built on this plan")]
    pub fn contains_state(&self, path: &str) -> bool {
        self.pair_for_state(path).is_some()
    }

    /// Whether `path` is under any configured project root.
    #[allow(dead_code, reason = "read by the record validation built on this plan")]
    pub fn contains_project(&self, path: &str) -> bool {
        self.pair_for_project(path).is_some()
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

#[cfg(test)]
mod tests;
