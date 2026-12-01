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
//! says where the stream starts and ends. A reader starts from a [`Seq`],
//! not a byte offset, so an arbitrary point can be replayed without walking
//! the whole history. The transcript's entry and byte caps therefore cannot
//! cut a replay short. Frames, gaps, and the meta file carry a format version;
//! a log written before the marker reads as [`LEGACY_FORMAT_VERSION`].
//!
//! One session keeps at most [`DEFAULT_SESSION_CAP_BYTES`] of segments. When
//! that cap is exceeded the oldest whole segments are dropped, and a gap
//! covering their sequences is written to `gaps.jsonl` before they go. Caps
//! can also leave a hole without an eviction: a fresh log opened on a meta
//! whose first sequence is ahead of its segment may already have lost the
//! early events, usually because a previous process stopped between writing
//! an event and writing the meta. A reader sees both kinds as a gap, so a
//! replay can say where it starts instead of pretending the stream was whole.

#[cfg(test)]
use std::collections::HashMap;
use std::collections::VecDeque;
use std::io;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::log::fields;
use crate::log::{Logger, now_ms};
use crate::session::event::SessionEvent;

/// The largest segment, in bytes, before a new one is started.
pub const SEGMENT_BYTES: u64 = 1024 * 1024;

/// The default most of one session's segments that is kept.
pub const DEFAULT_SESSION_CAP_BYTES: u64 = 16 * 1024 * 1024;

/// The cap used by the ordinary tests, small enough to rotate quickly.
#[cfg(test)]
pub(crate) const TEST_CAP_BYTES: u64 = 2 * SEGMENT_BYTES;

/// The filename holding the stream's bounds.
pub const META_FILENAME: &str = "meta.json";

/// The filename holding gaps in the stream.
pub const GAPS_FILENAME: &str = "gaps.jsonl";

/// The prefix of a segment name. The starting sequence follows it.
pub const SEGMENT_PREFIX: &str = "events-";

/// The suffix of a segment name.
pub const SEGMENT_SUFFIX: &str = ".jsonl";

/// The format version written to new frames, gaps, and the meta file.
pub const FORMAT_VERSION: u8 = 2;

/// The format version of logs written before a version marker was added.
///
/// A frame, gap, or meta file without a version reads as this value.
pub const LEGACY_FORMAT_VERSION: u8 = 1;

/// A one-based position in a session's event stream.
///
/// The reader takes a `Seq` so replay begins at a record's position instead
/// of a byte offset in a segment. The type serializes as a plain integer, so
/// records written before the version marker stay readable.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Seq(u64);

impl Seq {
    /// The position numbered `value`.
    pub const fn new(value: u64) -> Self {
        Self(value)
    }

    /// The number of this position.
    pub const fn get(self) -> u64 {
        self.0
    }
}

impl From<u64> for Seq {
    fn from(value: u64) -> Self {
        Self(value)
    }
}

impl From<Seq> for u64 {
    fn from(seq: Seq) -> Self {
        seq.0
    }
}

/// A queue of records waiting to be replayed, with a fixed fairness budget.
///
/// Live events and replayed history share the same delivery path. If replay
/// could emit without limit, a session with a long log would keep the path
/// busy and starve new events. This queue lets replay send at most one record
/// for every [`Self::budget`] live events delivered: each live event adds one
/// credit up to the budget, and one replay record spends a credit. The head
/// therefore always makes progress through history while live events keep
/// their priority. A budget of `n` means one replay record per `n` live
/// events.
#[derive(Debug, Clone, PartialEq)]
pub struct ReplayQueue {
    pending: VecDeque<EventRecord>,
    budget: u32,
    credits: u32,
}

impl ReplayQueue {
    /// A queue that sends one replay record per `budget` live events.
    ///
    /// A budget of zero would never spend a credit, so it reads as one.
    #[must_use]
    pub fn new(budget: u32) -> Self {
        Self {
            pending: VecDeque::new(),
            budget: budget.max(1),
            credits: 0,
        }
    }

    /// How many live events are needed for one replay record.
    #[must_use]
    pub const fn budget(&self) -> u32 {
        self.budget
    }

    /// How many replay records are waiting.
    #[must_use]
    pub fn len(&self) -> usize {
        self.pending.len()
    }

    /// Whether no replay records are waiting.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.pending.is_empty()
    }

    /// Takes every waiting record in sequence order, leaving the queue empty.
    ///
    /// A writer uses this to send a session's initial history in front of
    /// its live events before fairness credits begin to apply.
    #[must_use]
    pub fn drain(&mut self) -> Vec<EventRecord> {
        std::mem::take(&mut self.pending).into()
    }

    /// Adds records to the back of the replay queue, in order.
    pub fn push_back(&mut self, records: impl IntoIterator<Item = EventRecord>) {
        self.pending.extend(records);
    }

    /// Accounts for one live event, adding one credit up to the budget.
    pub fn observe_live(&mut self) {
        if self.credits < self.budget {
            self.credits += 1;
        }
    }

    /// Takes the next replay record when a full batch of live events has
    /// arrived.
    ///
    /// Live events come first: until [`Self::budget`] of them are observed
    /// this returns `None` even when records are waiting, so replay cannot
    /// crowd out new events. One record is released per full batch.
    pub fn next_replay(&mut self) -> Option<EventRecord> {
        if self.credits < self.budget {
            return None;
        }
        let record = self.pending.pop_front()?;
        self.credits = 0;
        Some(record)
    }
}

/// The framed kind of a withdrawal, as a reader sees it in a segment.
pub const RECORDED_WITHDRAW_KIND: &str = "withdraw";

/// The format version of a record or meta file that carries no marker.
fn legacy_format_version() -> u8 {
    LEGACY_FORMAT_VERSION
}

/// One thing recorded in the log, with the order it was recorded in.
///
/// An event is what a session reported. A withdrawal is an operation the log
/// performs: it carries the id of the message taken back, and every reader
/// applies it to the matching held prompt or aside in sequence order, so a
/// blanked line cannot come back on replay.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum Recorded {
    /// What a session reported, exactly as it reported it.
    Event {
        /// The event itself.
        event: SessionEvent,
    },
    /// A message the person who sent it took back.
    Withdraw {
        /// The id the chat service gave the message.
        message_id: String,
    },
}

/// One entry in the log, with the order it was recorded in.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EventRecord {
    /// The place of this entry in the stream, starting at one.
    pub seq: u64,
    /// When it happened, in milliseconds since the epoch.
    pub at: i64,
    /// The entry itself.
    pub entry: Recorded,
}

impl EventRecord {
    /// The event this entry reported, when it reported one.
    pub fn event(&self) -> Option<&SessionEvent> {
        match &self.entry {
            Recorded::Event { event } => Some(event),
            Recorded::Withdraw { .. } => None,
        }
    }
}

/// A range of sequences the log can no longer provide.
///
/// `from_seq` is included and `to_seq` is included. `summary` says why the
/// range is gone, so a reader can tell a cap from a restart. A gap is written
/// before the segments it covers are removed, and it never stands in for a
/// withdrawn line: withdrawal changes a line in place in the transcript,
/// leaving its sequence in the log exactly where it was.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Gap {
    /// The format version of this gap. Old gaps without one read as version 1.
    #[serde(default = "legacy_format_version")]
    pub format: u8,
    /// The first sequence that is gone.
    pub from_seq: u64,
    /// The last sequence that is gone.
    pub to_seq: u64,
    /// Why the range could not be kept.
    pub summary: String,
}

/// The bounds written to the meta file.
///
/// The format version is persisted so a reader can tell a log that carries
/// versioned frames from one written before the marker existed. The version
/// defaults to [`LEGACY_FORMAT_VERSION`] when absent.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Meta {
    /// The format version of this log's frames and meta file.
    #[serde(default = "legacy_format_version")]
    format: u8,
    /// The first sequence still held, or zero when nothing was recorded.
    first_seq: u64,
    /// The last sequence recorded, or zero when nothing was recorded.
    last_seq: u64,
    /// How many bytes the segments hold.
    bytes: u64,
}

impl Default for Meta {
    fn default() -> Self {
        Self {
            format: FORMAT_VERSION,
            first_seq: 0,
            last_seq: 0,
            bytes: 0,
        }
    }
}

/// One line: a format version, the payload's byte length, a checksum, and
/// the encoded record. Lines written before the marker had three fields and
/// are read as [`legacy_format_version`].
struct Frame {
    version: u8,
    len: usize,
    checksum: u64,
    payload: String,
}

impl Frame {
    fn wrap(record: &EventRecord) -> Self {
        let payload = serde_json::to_string(record).expect("an event record serializes");
        Self {
            version: FORMAT_VERSION,
            len: payload.len(),
            checksum: checksum(&payload),
            payload,
        }
    }

    /// Reads a line, refusing one whose length or checksum does not agree.
    fn parse(line: &str) -> Option<EventRecord> {
        let (first, rest) = line.split_once(' ').unwrap_or(("", line));
        let (version, rest) = match first.parse::<u8>() {
            Ok(version) if (LEGACY_FORMAT_VERSION..=FORMAT_VERSION).contains(&version) => {
                (version, rest)
            }
            _ => (legacy_format_version(), line),
        };
        debug_assert!((LEGACY_FORMAT_VERSION..=FORMAT_VERSION).contains(&version));

        let len_end = rest.find(' ')?;
        let len: usize = rest[..len_end].parse().ok()?;
        let after_len = &rest[len_end + 1..];
        let sum_end = after_len.find(' ')?;
        let given: u64 = after_len[..sum_end].parse().ok()?;
        let payload = &after_len[sum_end + 1..];
        if payload.len() != len || checksum(payload) != given {
            return None;
        }
        serde_json::from_str(payload).ok()
    }

    fn line(&self) -> String {
        format!(
            "{} {} {} {}\n",
            self.version, self.len, self.checksum, self.payload
        )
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
    /// Removes a file.
    fn remove(&self, name: &str) -> io::Result<()>;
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

    fn remove(&self, name: &str) -> io::Result<()> {
        std::fs::remove_file(self.path(name))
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
/// caller: a session matters more than its history. An event that cannot be
/// written is warned about and abandoned, and its sequence is still used up:
/// a gap records it, so no later event can take the same number and a
/// reader never sees both a gap and a record for one sequence.
///
/// Once the segments pass `cap_bytes`, whole oldest segments are removed,
/// from the lowest sequence upwards, until the log is back under the cap.
/// The gap goes into `gaps.jsonl` before a segment is removed, so a reader
/// never sees a hole without a record of it. Removing a segment never
/// removes a gap. The cap counts framed event lines only, not segments that
/// were left torn by a crash, and it is checked on append, so the log can be
/// slightly over the cap until the next event arrives.
///
/// The cap is per session, set by the byte limit given to one `EventLog`.
pub struct EventLog {
    files: Box<dyn Files>,
    log: Option<Logger>,
    now: fn() -> i64,
    meta: Meta,
    segment: String,
    segment_bytes: u64,
    cap_bytes: u64,
}

impl EventLog {
    /// Opens a log over `files`, continuing from what is already there.
    pub fn new(files: Box<dyn Files>, log: Option<Logger>) -> Self {
        Self::with_clock(files, log, now_ms)
    }

    /// The same log, reading the time from `now`.
    pub fn with_clock(files: Box<dyn Files>, log: Option<Logger>, now: fn() -> i64) -> Self {
        Self::with_cap_and_clock(files, log, now, DEFAULT_SESSION_CAP_BYTES)
    }

    /// The same log, keeping at most `cap_bytes` of segments.
    ///
    /// A cap of zero means no cap, which lets a caller keep a whole session.
    pub fn with_cap(files: Box<dyn Files>, log: Option<Logger>, cap_bytes: u64) -> Self {
        Self::with_cap_and_clock(files, log, now_ms, cap_bytes)
    }

    /// The same log, with its own cap and clock.
    pub fn with_cap_and_clock(
        files: Box<dyn Files>,
        log: Option<Logger>,
        now: fn() -> i64,
        cap_bytes: u64,
    ) -> Self {
        let meta = read_meta(files.as_ref());
        let names = segment_names(files.as_ref());
        let segment = names
            .last()
            .cloned()
            .unwrap_or_else(|| segment_name(meta.first_seq.max(1)));
        let segment_bytes = files.read(&segment).map_or(0, |bytes| bytes.len() as u64);
        let mut log = Self {
            files,
            log,
            now,
            meta,
            segment,
            segment_bytes,
            cap_bytes,
        };
        log.record_restart_gap();
        log
    }

    /// The format version of this log's frames and meta file.
    pub fn format(&self) -> u8 {
        self.meta.format
    }

    /// Reads the format version recorded in the meta file.
    ///
    /// A meta file without a version reads as [`LEGACY_FORMAT_VERSION`]. A
    /// caller can use this before opening a writer to decide whether a log
    /// needs migrating.
    pub fn meta_format(files: &dyn Files) -> u8 {
        read_meta(files).format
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

    /// The most this log keeps before dropping oldest segments.
    pub fn cap_bytes(&self) -> u64 {
        self.cap_bytes
    }

    /// Records one event and returns its sequence.
    pub fn append(&mut self, event: SessionEvent) -> u64 {
        self.write(Recorded::Event { event })
    }

    /// Records a withdrawal, patches the transcript, and returns the sequence.
    ///
    /// The patch runs while this owner is still held by the caller, between
    /// writing the record and returning. A view attaching afterwards reads
    /// the withdrawal from the log and applies it to the held line, so a
    /// blanked line never comes back and a line recorded later keeps its
    /// place. The transcript patch is the only file write made here, and its
    /// result is passed back so the caller can reconcile the agent's own copy.
    pub fn withdraw(
        &mut self,
        message_id: &str,
        patch_transcript: impl FnOnce() -> io::Result<Option<String>>,
    ) -> io::Result<Option<String>> {
        self.write(Recorded::Withdraw {
            message_id: message_id.to_owned(),
        });
        patch_transcript()
    }

    /// Writes one entry and returns its sequence.
    fn write(&mut self, entry: Recorded) -> u64 {
        let seq = self.meta.last_seq + 1;
        let record = EventRecord {
            seq,
            at: (self.now)(),
            entry,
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
                self.enforce_cap();
            }
            Err(error) => {
                self.meta.last_seq = seq;
                self.save_meta();
                self.record_gap(seq, seq, "the event could not be written to the log");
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
    /// checksum fails are skipped rather than ending the read. Gaps are not
    /// events and are not returned here; read them with [`Self::gaps_from`].
    #[expect(
        clippy::wrong_self_convention,
        reason = "a reader names the sequence it starts from, not an object it converts"
    )]
    pub fn from_seq(&self, seq: u64) -> Vec<EventRecord> {
        self.from(Seq::new(seq))
    }

    /// Returns the records at or after `seq`, in sequence order.
    ///
    /// This is the typed form of [`Self::from_seq`]. Reading begins at a
    /// sequence number rather than a byte offset, so the transcript's entry
    /// and byte caps cannot truncate a replay. A sequence before the stream
    /// starts reads from its first held record, and one past the end returns
    /// nothing. Torn lines and bad checksums are skipped. Gaps are returned
    /// by [`Self::gaps_from`], not here.
    pub fn from(&self, seq: Seq) -> Vec<EventRecord> {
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
                if record.seq >= seq.get() {
                    records.push(record);
                }
            }
        }
        records
    }

    /// Returns the gaps at or after `seq`, in sequence order.
    ///
    /// A gap before `seq` is omitted only when it ends before `seq`. A gap
    /// that covers `seq` is kept, so a reader starting inside one can say why
    /// the events just before it are missing.
    pub fn gaps_from(&self, seq: u64) -> Vec<Gap> {
        let Ok(bytes) = self.files.read(GAPS_FILENAME) else {
            return Vec::new();
        };
        String::from_utf8_lossy(&bytes)
            .lines()
            .filter_map(|line| serde_json::from_str(line).ok())
            .filter(|gap: &Gap| gap.to_seq >= seq)
            .collect()
    }

    /// Note a hole left by a restart, when the meta says events were held but
    /// the segment named by its first sequence is gone. The hole is written
    /// down before the log is used again so replay can report it.
    fn record_restart_gap(&mut self) {
        if self.meta.first_seq == 0 || self.meta.first_seq >= self.meta.last_seq {
            return;
        }
        if self.files.read(&segment_name(self.meta.first_seq)).is_ok() {
            return;
        }
        let from = self.meta.first_seq;
        let to = self.meta.last_seq;
        self.meta.first_seq = to.saturating_add(1);
        self.save_meta();
        self.record_gap(from, to, "the earlier events were lost before a restart");
    }

    /// Drop oldest whole segments until the log fits under the cap.
    fn enforce_cap(&mut self) {
        if self.cap_bytes == 0 {
            return;
        }
        while self.meta.bytes > self.cap_bytes && segment_names(self.files.as_ref()).len() > 1 {
            let Some(name) = segment_names(self.files.as_ref()).into_iter().next() else {
                break;
            };
            if name == self.segment {
                break;
            }
            let Some(start) = segment_start(&name) else {
                break;
            };
            let Ok(bytes) = self.files.read(&name) else {
                break;
            };
            let Some(end) = Self::last_record_in(&bytes) else {
                break;
            };
            self.record_gap(start, end, "the session log exceeded its byte cap");
            if let Err(error) = self.files.remove(&name) {
                self.warn("a capped segment could not be removed", &error);
                break;
            }
            self.meta.bytes = self.meta.bytes.saturating_sub(bytes.len() as u64);
            self.meta.first_seq = self.segment_start_after(start);
            self.save_meta();
        }
    }

    /// The last sequence in one segment, ignoring torn or invalid lines.
    fn last_record_in(bytes: &[u8]) -> Option<u64> {
        String::from_utf8_lossy(bytes)
            .lines()
            .filter_map(Frame::parse)
            .map(|record| record.seq)
            .max()
    }

    /// The first sequence held after dropping the segment starting at `start`.
    fn segment_start_after(&self, start: u64) -> u64 {
        let remaining = segment_names(self.files.as_ref());
        let Some(next) = remaining
            .iter()
            .filter_map(|name| segment_start(name))
            .min()
        else {
            return self.meta.last_seq.saturating_add(1);
        };
        if next <= start {
            return self.meta.first_seq;
        }
        remaining
            .into_iter()
            .filter_map(|name| self.files.read(&name).ok())
            .filter_map(|bytes| Self::first_record_in(&bytes))
            .min()
            .unwrap_or(next)
    }

    /// The first valid sequence in one segment.
    fn first_record_in(bytes: &[u8]) -> Option<u64> {
        String::from_utf8_lossy(bytes)
            .lines()
            .filter_map(Frame::parse)
            .map(|record| record.seq)
            .min()
    }

    /// Append one gap, warning once when it cannot be written.
    fn record_gap(&self, from_seq: u64, to_seq: u64, summary: &str) {
        let gap = Gap {
            format: FORMAT_VERSION,
            from_seq,
            to_seq,
            summary: summary.to_owned(),
        };
        let Ok(line) = serde_json::to_string(&gap) else {
            return;
        };
        if let Err(error) = self
            .files
            .append(GAPS_FILENAME, format!("{line}\n").as_bytes())
        {
            self.warn("a gap could not be written to the log", &error);
        }
    }

    fn warn(&self, what: &str, error: &io::Error) {
        if let Some(log) = &self.log {
            log.warn(what, &fields([("detail", error.to_string().into())]));
        }
    }

    fn save_meta(&self) {
        let body = serde_json::to_vec(&self.meta).expect("the log meta serializes");
        let temporary = format!("{META_FILENAME}.tmp");
        if let Err(error) = self
            .files
            .write(&temporary, &body)
            .and_then(|()| self.files.rename(&temporary, META_FILENAME))
        {
            self.warn("the event log meta could not be written", &error);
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

    fn remove(&self, name: &str) -> io::Result<()> {
        let mut inner = self.inner.lock().expect("the memory filesystem lock");
        inner
            .remove(name)
            .map(|_| ())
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
