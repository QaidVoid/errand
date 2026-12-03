//! Where the forge poll stopped, kept across daemon restarts.
//!
//! A cursor holds the window the poll is reading, the validators the forge
//! last answered with, and the ids already acted on. Without one, the first
//! poll looks back a bounded window instead of starting at the current time:
//! a comment written just before the daemon started is still picked up. On a
//! restart the saved window is resumed rather than moved forward, so nothing
//! in it is silently skipped, and the saved ids keep an old comment from being
//! acted on twice.
//!
//! The file is written under a temporary name and renamed into place, like
//! the thread index beside it, and opened only by its owner.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::log::{LogValue, Logger, fields};

/// Filename of the cursor inside the daemon's state directory.
pub const CURSOR_FILENAME: &str = "poll-cursor.json";

/// How far back a first run looks, in seconds.
pub const LOOKBACK_SECS: i64 = 24 * 60 * 60;

/// How many processed ids are kept before the oldest are dropped.
pub const MAX_PROCESSED: usize = 1_000;

/// Where a poll stopped, and what it has already acted on.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Cursor {
    /// The start of the window being read.
    #[serde(with = "timestamp")]
    pub since: jiff::Timestamp,
    /// Where each issue's reading stopped, keyed by repository and number.
    #[serde(with = "floors")]
    pub floors: std::collections::BTreeMap<String, jiff::Timestamp>,
    /// The `ETag` sent back on the next notification list request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub etag: Option<String>,
    /// The `Last-Modified` sent back on the next notification list request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_modified: Option<String>,
    /// Ids already handed on, oldest first, bounded by [`MAX_PROCESSED`].
    #[serde(default)]
    pub processed: Vec<String>,
}

impl Cursor {
    /// A first run's window: a bounded lookback, never the current time.
    ///
    /// The clock is injected so tests can pin what "now" means.
    pub fn first(now: jiff::Timestamp) -> Self {
        let since = now
            .checked_sub(jiff::Span::new().seconds(LOOKBACK_SECS))
            .unwrap_or(now);
        Self {
            since,
            floors: std::collections::BTreeMap::new(),
            etag: None,
            last_modified: None,
            processed: Vec::new(),
        }
    }

    /// Whether an id has already been handed on.
    pub fn processed(&self, id: &str) -> bool {
        self.processed.iter().any(|held| held == id)
    }

    /// Records an id as acted on, dropping the oldest past the bound.
    pub fn remember(&mut self, id: impl Into<String>) {
        let id = id.into();
        if self.processed(&id) {
            return;
        }
        if self.processed.len() >= MAX_PROCESSED {
            self.processed.remove(0);
        }
        self.processed.push(id);
    }
}

/// Timestamps are kept as RFC 3339 text, which is how the forge spells them.
mod timestamp {
    use serde::{Deserialize, Deserializer, Serializer};

    /// Writes a timestamp as RFC 3339 text.
    pub fn serialize<S: Serializer>(
        at: &jiff::Timestamp,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&at.to_string())
    }

    /// Reads a timestamp from RFC 3339 text.
    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<jiff::Timestamp, D::Error> {
        let text = String::deserialize(deserializer)?;
        text.parse().map_err(serde::de::Error::custom)
    }
}

/// Per-issue floors, as strings so their timestamps need no serde feature.
mod floors {
    use std::collections::BTreeMap;

    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    /// Writes floors as issue keys mapped to RFC 3339 text.
    pub fn serialize<S: Serializer>(
        floors: &BTreeMap<String, jiff::Timestamp>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        let text: BTreeMap<&str, String> = floors
            .iter()
            .map(|(issue, at)| (issue.as_str(), at.to_string()))
            .collect();
        text.serialize(serializer)
    }

    /// Reads floors from issue keys mapped to RFC 3339 text.
    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<BTreeMap<String, jiff::Timestamp>, D::Error> {
        let text = BTreeMap::<String, String>::deserialize(deserializer)?;
        text.into_iter()
            .map(|(issue, at)| {
                at.parse()
                    .map(|at| (issue, at))
                    .map_err(serde::de::Error::custom)
            })
            .collect()
    }
}

/// Reads and writes bytes where a cursor is kept.
///
/// Injected so the cursor's tests need no real filesystem. The production
/// adapter in [`disk`] writes under a temporary name and renames it into
/// place, with mode 0600.
pub trait Filesystem: Send + Sync {
    /// Creates the parent directory of a path.
    fn create_dir(&self, path: &Path) -> Result<(), std::io::Error>;
    /// Reads a path, or reports it does not exist.
    fn read(&self, path: &Path) -> Result<String, std::io::Error>;
    /// Writes bytes to a path, replacing what was there.
    fn write(&self, path: &Path, body: &[u8]) -> Result<(), std::io::Error>;
    /// Whether a path exists.
    fn exists(&self, path: &Path) -> bool;
    /// Renames one path over another.
    fn rename(&self, from: &Path, to: &Path) -> Result<(), std::io::Error>;
    /// Restricts a path to its owner.
    fn restrict(&self, path: &Path) -> Result<(), std::io::Error>;
}

/// Reads the cursor at `path`, or makes a first-run one when it is absent.
///
/// An unreadable or malformed file is left alone and a first-run cursor is
/// used: losing the cursor can repeat a poll, but must not stop it.
pub fn load(fs: &dyn Filesystem, path: &Path, now: jiff::Timestamp, log: &Logger) -> Cursor {
    let text = match fs.read(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Cursor::first(now),
        Err(error) => {
            log.warn(
                "the poll cursor could not be read, so the window starts at the lookback",
                &fields([
                    ("path", LogValue::from(path.to_string_lossy().into_owned())),
                    ("detail", LogValue::from(error.to_string())),
                ]),
            );
            return Cursor::first(now);
        }
    };
    let cursor: Cursor = match serde_json::from_str(&text) {
        Ok(cursor) => cursor,
        Err(error) => {
            log.warn(
                "the poll cursor could not be parsed, so the window starts at the lookback",
                &fields([("detail", LogValue::from(error.to_string()))]),
            );
            return Cursor::first(now);
        }
    };
    let mut cursor = cursor;
    if cursor.processed.len() > MAX_PROCESSED {
        let extra = cursor.processed.len() - MAX_PROCESSED;
        cursor.processed.drain(..extra);
    }
    cursor
}

/// Writes the cursor under a temporary name and renames it into place.
///
/// The rename is what makes the write atomic; the temporary file is restricted
/// before it, so a crash cannot leave a readable cursor behind. A failed write
/// removes the temporary file and says so at the time, because the cost only
/// becomes visible at the next restart.
pub fn save(fs: &dyn Filesystem, path: &Path, cursor: &Cursor, log: &Logger) {
    let temporary = PathBuf::from(format!("{}.tmp", path.to_string_lossy()));
    let body = match serde_json::to_string_pretty(cursor) {
        Ok(text) => format!("{text}\n"),
        Err(error) => {
            log.error(
                "the poll cursor could not be serialized, so it was not saved",
                &fields([("detail", LogValue::from(error.to_string()))]),
            );
            return;
        }
    };
    let written = fs
        .create_dir(path)
        .and_then(|()| fs.write(&temporary, body.as_bytes()))
        .and_then(|()| fs.restrict(&temporary))
        .and_then(|()| fs.rename(&temporary, path));
    if let Err(error) = written {
        log.error(
            "the poll cursor could not be written, so a restart may act on old activity",
            &fields([
                ("path", LogValue::from(path.to_string_lossy().into_owned())),
                ("detail", LogValue::from(error.to_string())),
            ]),
        );
        if fs.exists(&temporary) {
            let _ = std::fs::remove_file(&temporary);
        }
    }
}

/// Cursor storage on the local filesystem.
pub mod disk {
    use super::Filesystem;
    use std::path::Path;

    /// The filesystem adapter used by the running daemon.
    pub struct Disk;

    impl Filesystem for Disk {
        fn create_dir(&self, path: &Path) -> Result<(), std::io::Error> {
            let parent = path.parent().unwrap_or(Path::new("."));
            std::fs::create_dir_all(parent)
        }

        fn read(&self, path: &Path) -> Result<String, std::io::Error> {
            std::fs::read_to_string(path)
        }

        fn write(&self, path: &Path, body: &[u8]) -> Result<(), std::io::Error> {
            std::fs::write(path, body)
        }

        fn exists(&self, path: &Path) -> bool {
            path.exists()
        }

        fn rename(&self, from: &Path, to: &Path) -> Result<(), std::io::Error> {
            std::fs::rename(from, to)
        }

        fn restrict(&self, path: &Path) -> Result<(), std::io::Error> {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            }
            #[cfg(not(unix))]
            {
                let _ = path;
                Ok(())
            }
        }
    }
}

/// Saves the cursor after a poll without blocking the caller on the file.
pub type Save = Arc<dyn Fn(Cursor) -> Pin<Box<dyn Future<Output = ()> + Send>> + Send + Sync>;

#[cfg(test)]
mod tests;
