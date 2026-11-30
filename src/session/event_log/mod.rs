//! A sequenced record of everything a session reported.
//!
//! The transcript keeps what a view needs to catch up and drops the rest, and
//! it stops reading after a bounded number of entries. Replay of a long
//! session needs the whole stream in order, including the entries the
//! transcript drops: turn boundaries, reactions, usage, and the moments when
//! the session was busy or waiting.
//!
//! This log keeps them all, each with a sequence number handed out by one
//! writer. Entries go into segments of a bounded size, and a small meta file
//! says where the stream starts and ends. A reader starts from a sequence,
//! not a byte offset, so an arbitrary point can be replayed without walking
//! the whole history.

#[cfg(test)]
use std::collections::HashMap;
use std::io;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::log::fields;
use crate::log::{Logger, now_ms};
use crate::session::event::SessionEvent;

/// The largest segment, in bytes, before a new one is started.
pub const SEGMENT_BYTES: u64 = 1024 * 1024;

/// The filename holding the stream's bounds.
pub const META_FILENAME: &str = "meta.json";

/// The prefix of a segment name. The starting sequence follows it.
pub const SEGMENT_PREFIX: &str = "events-";

/// The suffix of a segment name.
pub const SEGMENT_SUFFIX: &str = ".jsonl";

/// One event in the log, with the order it was recorded in.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EventRecord {
    /// The place of this event in the stream, starting at one.
    pub seq: u64,
    /// When it happened, in milliseconds since the epoch.
    pub at: i64,
    /// The event itself, exactly as the session reported it.
    pub event: SessionEvent,
}

/// The bounds written to the meta file.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Meta {
    /// The first sequence still held, or zero when nothing was recorded.
    first_seq: u64,
    /// The last sequence recorded, or zero when nothing was recorded.
    last_seq: u64,
    /// How many bytes the segments hold.
    bytes: u64,
}

/// One line: the payload's byte length, a checksum, and the encoded record.
struct Frame {
    len: usize,
    checksum: u64,
    payload: String,
}

impl Frame {
    fn wrap(record: &EventRecord) -> Self {
        let payload = serde_json::to_string(record).expect("an event record serializes");
        Self {
            len: payload.len(),
            checksum: checksum(&payload),
            payload,
        }
    }

    /// Reads a line, refusing one whose length or checksum does not agree.
    fn parse(line: &str) -> Option<EventRecord> {
        let mut parts = line.splitn(3, ' ');
        let len: usize = parts.next()?.parse().ok()?;
        let given: u64 = parts.next()?.parse().ok()?;
        let payload = parts.next()?;
        if payload.len() != len || checksum(payload) != given {
            return None;
        }
        serde_json::from_str(payload).ok()
    }

    fn line(&self) -> String {
        format!("{} {} {}\n", self.len, self.checksum, self.payload)
    }
}

/// FNV-1a over the bytes of one payload.
fn checksum(text: &str) -> u64 {
    text.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3)
    })
}

/// The file operations the log needs, so a test needs no real filesystem.
///
/// Paths are names relative to a root the implementation chooses. `write`
/// creates or replaces a file, and `list` returns the names directly under
/// the root.
pub trait Files: Send + Sync {
    /// Creates a file, replacing one already at the name.
    fn write(&self, name: &str, bytes: &[u8]) -> io::Result<()>;
    /// Appends to a file, creating it when absent.
    fn append(&self, name: &str, bytes: &[u8]) -> io::Result<()>;
    /// Reads the whole of a file.
    fn read(&self, name: &str) -> io::Result<Vec<u8>>;
    /// Renames one file to another.
    fn rename(&self, from: &str, to: &str) -> io::Result<()>;
    /// Lists the names of the files directly under the root.
    fn list(&self) -> io::Result<Vec<String>>;
}

/// The filesystem the daemon uses.
pub struct RealFiles {
    root: PathBuf,
}

impl RealFiles {
    /// Opens a filesystem rooted at `root`.
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.root.join(name)
    }
}

impl Files for RealFiles {
    fn write(&self, name: &str, bytes: &[u8]) -> io::Result<()> {
        std::fs::write(self.path(name), bytes)
    }

    fn append(&self, name: &str, bytes: &[u8]) -> io::Result<()> {
        use std::io::Write as _;
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.path(name))?;
        file.write_all(bytes)
    }

    fn read(&self, name: &str) -> io::Result<Vec<u8>> {
        std::fs::read(self.path(name))
    }

    fn rename(&self, from: &str, to: &str) -> io::Result<()> {
        std::fs::rename(self.path(from), self.path(to))
    }

    fn list(&self) -> io::Result<Vec<String>> {
        let entries = std::fs::read_dir(&self.root)?;
        entries
            .map(|entry| entry.map(|entry| entry.file_name().to_string_lossy().into_owned()))
            .collect()
    }
}

/// An append-only log for one session.
///
/// One `EventLog` owns the counter and the segment, so a caller holding one
/// cannot hand the same sequence to two events. Appending never fails the
/// caller: a session matters more than its history. A failure is warned about
/// and the sequence is not advanced, so the event can be retried without a
/// hole in the log.
pub struct EventLog {
    files: Box<dyn Files>,
    log: Option<Logger>,
    now: fn() -> i64,
    meta: Meta,
    segment: String,
    segment_bytes: u64,
}

impl EventLog {
    /// Opens a log over `files`, continuing from what is already there.
    pub fn new(files: Box<dyn Files>, log: Option<Logger>) -> Self {
        Self::with_clock(files, log, now_ms)
    }

    /// The same log, reading the time from `now`.
    pub fn with_clock(files: Box<dyn Files>, log: Option<Logger>, now: fn() -> i64) -> Self {
        let meta = read_meta(files.as_ref());
        let names = segment_names(files.as_ref());
        let segment = names
            .last()
            .cloned()
            .unwrap_or_else(|| segment_name(meta.first_seq.max(1)));
        let segment_bytes = files.read(&segment).map_or(0, |bytes| bytes.len() as u64);
        Self {
            files,
            log,
            now,
            meta,
            segment,
            segment_bytes,
        }
    }

    /// The first sequence still held.
    pub fn first_seq(&self) -> u64 {
        self.meta.first_seq
    }

    /// The last sequence recorded.
    pub fn last_seq(&self) -> u64 {
        self.meta.last_seq
    }

    /// How many bytes the segments hold.
    pub fn bytes(&self) -> u64 {
        self.meta.bytes
    }

    /// Records one event and returns its sequence.
    pub fn append(&mut self, event: SessionEvent) -> u64 {
        let seq = self.meta.last_seq + 1;
        let record = EventRecord {
            seq,
            at: (self.now)(),
            event,
        };
        let line = Frame::wrap(&record).line();
        let mut current = &self.segment;
        let mut bytes = self.segment_bytes;
        if self.meta.last_seq > 0 && bytes.saturating_add(line.len() as u64) > SEGMENT_BYTES {
            self.segment = segment_name(seq);
            self.segment_bytes = 0;
            current = &self.segment;
            bytes = 0;
        }
        match self.files.append(current, line.as_bytes()) {
            Ok(()) => {
                self.segment_bytes = bytes + line.len() as u64;
                self.meta.last_seq = seq;
                if self.meta.first_seq == 0 {
                    self.meta.first_seq = seq;
                }
                self.meta.bytes += line.len() as u64;
                self.save_meta();
            }
            Err(error) => {
                if let Some(log) = &self.log {
                    log.warn(
                        "an event could not be written to the log",
                        &fields([("detail", error.to_string().into())]),
                    );
                }
            }
        }
        seq
    }

    /// Returns the records at or after `seq`, in sequence order.
    ///
    /// A sequence before the stream's start begins at its first held record,
    /// and one past its end returns nothing. Torn lines and lines whose
    /// checksum fails are skipped rather than ending the read.
    #[expect(
        clippy::wrong_self_convention,
        reason = "a reader names the sequence it starts from, not an object it converts"
    )]
    pub fn from_seq(&self, seq: u64) -> Vec<EventRecord> {
        let mut records = Vec::new();
        for name in segment_names(self.files.as_ref()) {
            let Ok(bytes) = self.files.read(&name) else {
                continue;
            };
            let text = String::from_utf8_lossy(&bytes);
            for line in text.lines() {
                let Some(record) = Frame::parse(line) else {
                    continue;
                };
                if record.seq >= seq {
                    records.push(record);
                }
            }
        }
        records
    }

    fn save_meta(&self) {
        let body = serde_json::to_vec(&self.meta).expect("the log meta serializes");
        let temporary = format!("{META_FILENAME}.tmp");
        if let Err(error) = self
            .files
            .write(&temporary, &body)
            .and_then(|()| self.files.rename(&temporary, META_FILENAME))
            && let Some(log) = &self.log
        {
            log.warn(
                "the event log meta could not be written",
                &fields([("detail", error.to_string().into())]),
            );
        }
    }
}

/// The names of the log's segments, ordered by the sequence each starts at.
fn segment_names(files: &dyn Files) -> Vec<String> {
    let mut names = files
        .list()
        .unwrap_or_default()
        .into_iter()
        .filter(|name| segment_start(name).is_some())
        .collect::<Vec<_>>();
    names.sort_by_key(|name| segment_start(name).unwrap_or(0));
    names
}

/// The name of the segment a sequence belongs at the start of.
fn segment_name(seq: u64) -> String {
    format!("{SEGMENT_PREFIX}{seq:020}{SEGMENT_SUFFIX}")
}

/// The starting sequence carried by a segment name.
fn segment_start(name: &str) -> Option<u64> {
    let stem = name
        .strip_prefix(SEGMENT_PREFIX)?
        .strip_suffix(SEGMENT_SUFFIX)?;
    if stem.len() != 20 || !stem.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    stem.parse().ok()
}

fn read_meta(files: &dyn Files) -> Meta {
    match files.read(META_FILENAME) {
        Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_default(),
        Err(_) => Meta::default(),
    }
}

/// A test filesystem held entirely in memory.
#[cfg(test)]
#[derive(Clone)]
pub(crate) struct MemoryFiles {
    inner: std::sync::Arc<std::sync::Mutex<HashMap<String, Vec<u8>>>>,
}

#[cfg(test)]
impl MemoryFiles {
    /// Creates an empty filesystem.
    pub(crate) fn new() -> Self {
        Self {
            inner: std::sync::Arc::new(std::sync::Mutex::new(HashMap::new())),
        }
    }

    /// Puts bytes at a name, replacing what was there.
    pub(crate) fn set(&self, name: &str, bytes: &[u8]) {
        self.inner
            .lock()
            .expect("the memory filesystem lock")
            .insert(name.to_owned(), bytes.to_vec());
    }

    /// Reads the bytes at a name, when one was written there.
    pub(crate) fn get(&self, name: &str) -> Option<Vec<u8>> {
        self.inner
            .lock()
            .expect("the memory filesystem lock")
            .get(name)
            .cloned()
    }
}

#[cfg(test)]
impl Files for MemoryFiles {
    fn write(&self, name: &str, bytes: &[u8]) -> io::Result<()> {
        self.set(name, bytes);
        Ok(())
    }

    fn append(&self, name: &str, bytes: &[u8]) -> io::Result<()> {
        let mut inner = self.inner.lock().expect("the memory filesystem lock");
        inner
            .entry(name.to_owned())
            .or_default()
            .extend_from_slice(bytes);
        Ok(())
    }

    fn read(&self, name: &str) -> io::Result<Vec<u8>> {
        self.inner
            .lock()
            .expect("the memory filesystem lock")
            .get(name)
            .cloned()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, name))
    }

    fn rename(&self, from: &str, to: &str) -> io::Result<()> {
        let mut inner = self.inner.lock().expect("the memory filesystem lock");
        let bytes = inner
            .remove(from)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, from))?;
        inner.insert(to.to_owned(), bytes);
        Ok(())
    }

    fn list(&self) -> io::Result<Vec<String>> {
        Ok(self
            .inner
            .lock()
            .expect("the memory filesystem lock")
            .keys()
            .cloned()
            .collect())
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod real_files_tests;
