//! The node's session runtime, independent of the link that controls it.
//!
//! Sessions are registered here, keyed by thread id, and stay here when a link
//! ends or is dropped. A link is a control channel that can be replaced: the
//! next one attached drives the same sessions. Operations that need a sandbox,
//! a route or a network are injected, so the runtime can be tested without
//! any of them.

#![allow(
    dead_code,
    reason = "the head that drives this runtime is wired in later work"
)]

use std::collections::BTreeMap;
use std::io::{BufRead, Write};
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, Mutex};

use crate::chat::budget::ResponseCounter;
use crate::config::schema::{Config, EgressMode, NetworkMode};
use crate::issues::poll::PollCounters;
use crate::log::{LogValue, Logger, fields};
use crate::node::protocol::{
    FRAME_VERSION, Frame, GapReason, Limits, RejectReason, Spec, bytes_behind,
};
use crate::node::stdio::StdioLink;
use crate::provider::usage::Provider429Counter;
use crate::session::event::SessionEvent;

/// The clock that stamps session progress. Injected so a test can advance it.
pub type Clock = Arc<dyn Fn() -> i64 + Send + Sync>;

/// What a node admits, decided from its own configuration and nothing on the link.
///
/// A head can name any provider it likes in a frame. The node holds the routes
/// and the egress rules, so only it can say whether a start may run. Both are
/// read from the local configuration: no frame carries a route or an egress
/// setting, and a forged name or a weaker local mode is refused here before
/// any session runtime is asked to start.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Admission {
    /// The provider names this node defines.
    providers: std::collections::BTreeSet<String>,
    /// Whether the node's own egress forces every session through its broker.
    proxy_egress: bool,
}

impl Admission {
    /// Reads the admission rules from the node's local configuration.
    ///
    /// A session without a network cannot reach a provider however egress is
    /// set, so that mode is not proxy for admission. Any other mode than
    /// `proxy` is refused as well: only a brokered route keeps the provider
    /// credential outside the sandbox.
    #[must_use]
    pub fn from_config(config: &Config) -> Self {
        Self {
            providers: config.agent.providers.keys().cloned().collect(),
            proxy_egress: config.sandbox.network == NetworkMode::Restricted
                && config.sandbox.egress.mode == EgressMode::Proxy,
        }
    }

    /// Builds admission rules from provider names and an egress mode.
    ///
    /// This is the seam a test uses to forge a node without reading a file.
    #[must_use]
    pub fn new(
        providers: impl IntoIterator<Item = impl Into<String>>,
        egress_mode: EgressMode,
    ) -> Self {
        Self {
            providers: providers.into_iter().map(Into::into).collect(),
            proxy_egress: egress_mode == EgressMode::Proxy,
        }
    }

    /// Whether a start with this spec is admitted, or why it is refused.
    ///
    /// # Errors
    ///
    /// Returns the reason the node will not start the session.
    pub fn allows(&self, spec: &Spec) -> Result<(), RejectReason> {
        if !self.providers.contains(&spec.provider) {
            return Err(RejectReason::UnknownProvider);
        }
        if !self.proxy_egress {
            return Err(RejectReason::NonProxyEgress);
        }
        Ok(())
    }
}

/// The operations a node performs for a session.
///
/// The daemon keeps only what these report. A sandbox, a provider route and a
/// network call all stay behind this seam.
pub trait SessionOps: Send + Sync {
    /// Starts a session and returns the events already observed.
    ///
    /// # Errors
    ///
    /// Returns the reason the session cannot start.
    fn start(&self, thread_id: &str, spec: &Spec) -> Result<Vec<SessionEvent>, RejectReason>;

    /// Returns events observed since `after_seq` for one session.
    fn events(&self, _thread_id: &str, _after_seq: u64) -> Vec<SessionEvent> {
        Vec::new()
    }

    /// Takes back a message from one session.
    fn withdraw(&self, _thread_id: &str, _message_id: &str) {}

    /// Ends one session.
    fn stop(&self, _thread_id: &str) {}
}

/// A framed channel the node daemon controls through.
///
/// The standard-io bridge implements this. A test supplies a channel that
/// keeps its frames in memory.
pub trait Link: Send {
    /// Reads the next frame, or reports that the channel ended.
    ///
    /// # Errors
    ///
    /// Returns the reason no frame could be read.
    fn read_frame(&mut self) -> Result<Frame, String>;

    /// Writes one frame to the channel.
    ///
    /// # Errors
    ///
    /// Returns the reason the frame could not be written.
    fn write_frame(&mut self, frame: &Frame) -> Result<(), String>;
}

impl<R, W> Link for StdioLink<R, W>
where
    R: BufRead + Send,
    W: Write + Send,
{
    fn read_frame(&mut self) -> Result<Frame, String> {
        StdioLink::read_frame(self)
    }

    fn write_frame(&mut self, frame: &Frame) -> Result<(), String> {
        StdioLink::write_frame(self, frame)
    }
}

/// What the daemon knows about one session, without its runtime handle.
#[derive(Debug, Clone, PartialEq)]
pub struct SessionSummary {
    /// The thread the session belongs to.
    pub thread_id: String,
    /// The spec the session started with.
    pub spec: Spec,
    /// When the session started, on the injected clock.
    pub started_at: i64,
    /// When the session was last observed, on the injected clock.
    pub updated_at: i64,
    /// The highest sequence recorded for replay.
    pub last_seq: u64,
    /// How many events are kept for replay.
    pub events: usize,
}

/// What happened to the link during one call to [`NodeDaemon::drive`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DriveOutcome {
    /// No link was attached.
    Idle,
    /// The link ended or failed, and the sessions remain in the daemon.
    Lost,
    /// A shutdown frame ended the sessions.
    Shutdown,
}

/// Where the daemon reads the head's forge poll counters.
///
/// The head owns the polls, so the node only needs a snapshot when it writes
/// a heartbeat. A closure keeps the poller and the daemon independent.
pub struct PollSource(Arc<dyn Fn() -> PollCounters + Send + Sync>);

impl PollSource {
    /// A source that reports the given counters.
    pub fn new(source: impl Fn() -> PollCounters + Send + Sync + 'static) -> Self {
        Self(Arc::new(source))
    }

    /// The counters at this moment.
    pub fn counters(&self) -> PollCounters {
        (self.0)()
    }
}

impl Default for PollSource {
    fn default() -> Self {
        Self::new(PollCounters::default)
    }
}

/// What the rest of the program supplies to a node daemon.
pub struct NodeDaemonOptions {
    /// The nonce announced on every link the daemon attaches.
    pub nonce: String,
    /// The clock that stamps session progress.
    pub clock: Clock,
    /// The session runtime behind the daemon.
    pub ops: Arc<dyn SessionOps>,
    /// The admission limits advertised on a heartbeat.
    pub limits: Limits,
    /// Provider 429s counted by the sessions on this node.
    pub provider429: Provider429Counter,
    /// Invalid chat responses the head observed, read from its budget.
    pub chat_429: ResponseCounter,
    /// Gateway identifies the head counted.
    pub identifies: Arc<AtomicU64>,
    /// The head's forge poll counters.
    pub poll: PollSource,
    /// The last sequence the head applied for each session, keyed by thread id.
    pub applied_seq: BTreeMap<String, u64>,
    /// The provider and egress rules this node admits starts under.
    pub admission: Arc<dyn AdmissionRules>,
    /// Where the daemon reports link and session transitions.
    pub log: Logger,
}

/// Whether a node admits a start, injected so a test can stand in for local config.
pub trait AdmissionRules: Send + Sync {
    /// Whether a start with this spec is admitted, or why it is refused.
    ///
    /// # Errors
    ///
    /// Returns the reason the node will not start the session.
    fn allows(&self, spec: &Spec) -> Result<(), RejectReason>;
}

impl AdmissionRules for Admission {
    fn allows(&self, spec: &Spec) -> Result<(), RejectReason> {
        Admission::allows(self, spec)
    }
}

struct SessionRecord {
    spec: Spec,
    started_at: i64,
    updated_at: i64,
    events: Vec<(u64, SessionEvent)>,
}

impl SessionRecord {
    fn new(spec: Spec, now: i64) -> Self {
        Self {
            spec,
            started_at: now,
            updated_at: now,
            events: Vec::new(),
        }
    }

    fn append(&mut self, event: SessionEvent) {
        let seq = self.events.len() as u64 + 1;
        self.events.push((seq, event));
    }

    fn last_seq(&self) -> u64 {
        self.events.last().map_or(0, |(seq, _)| *seq)
    }

    fn summary(&self, thread_id: &str) -> SessionSummary {
        SessionSummary {
            thread_id: thread_id.to_owned(),
            spec: self.spec.clone(),
            started_at: self.started_at,
            updated_at: self.updated_at,
            last_seq: self.last_seq(),
            events: self.events.len(),
        }
    }

    fn withdraw(&mut self, message_id: &str) {
        for (_, event) in &mut self.events {
            match event {
                SessionEvent::Prompt {
                    id: Some(id),
                    withdrawn,
                    ..
                }
                | SessionEvent::Aside {
                    id: Some(id),
                    withdrawn,
                    ..
                } if id == message_id => *withdrawn = true,
                _ => {}
            }
        }
    }
}

struct State {
    link: Option<Box<dyn Link>>,
    sessions: BTreeMap<String, SessionRecord>,
    /// The last sequence recorded as applied for each session.
    applied_seq: BTreeMap<String, u64>,
    /// The last sequence actually posted to a link for each session, or the
    /// applied sequence restored at startup when nothing has been posted yet.
    posted_seq: BTreeMap<String, u64>,
    stopped: bool,
}

/// The persistent session runtime of one node.
///
/// The daemon owns the session records. Losing a link only closes a control
/// channel: the records, their sequences and the work behind them stay here.
pub struct NodeDaemon {
    options: NodeDaemonOptions,
    state: Mutex<State>,
}

impl NodeDaemon {
    /// Builds a daemon with its clock, session runtime and logger injected.
    #[must_use]
    pub fn new(options: NodeDaemonOptions) -> Self {
        let applied_seq = options.applied_seq.clone();
        let posted_seq = options.applied_seq.clone();
        Self {
            options,
            state: Mutex::new(State {
                link: None,
                sessions: BTreeMap::new(),
                applied_seq,
                posted_seq,
                stopped: false,
            }),
        }
    }

    /// Attaches a link as the daemon's control channel and announces the node.
    ///
    /// Sessions already registered are left untouched, so a link replacing a
    /// lost one sees the same sessions and their recorded events.
    ///
    /// # Errors
    ///
    /// Returns the reason the announcement could not be written.
    pub fn attach_link(&self, link: Box<dyn Link>) -> Result<(), String> {
        let mut state = self.state.lock().expect("the daemon state lock");
        state.link = Some(link);
        let hello = Self::hello(&self.options.nonce, &state.applied_seq);
        Self::write_link(&mut state, &hello)?;
        Self::report_unposted_gaps(&mut state)?;
        let heartbeat = Self::heartbeat(&state, &self.options);
        Self::write_link(&mut state, &heartbeat)
    }

    /// The sessions the daemon owns, in thread order.
    ///
    /// These records live in the daemon rather than in a link, so a link that
    /// ended or was dropped does not remove them.
    #[must_use]
    pub fn sessions(&self) -> Vec<SessionSummary> {
        let state = self.state.lock().expect("the daemon state lock");
        state
            .sessions
            .iter()
            .map(|(thread_id, record)| record.summary(thread_id))
            .collect()
    }

    /// Reads frames from the attached link until it ends, fails or asks for
    /// shutdown.
    ///
    /// Stopping this call leaves every session in the daemon. Another call
    /// after [`Self::attach_link`] drives the new link over the same sessions.
    #[must_use]
    pub fn drive(&self) -> DriveOutcome {
        loop {
            let frame = {
                let mut state = self.state.lock().expect("the daemon state lock");
                match state.link.as_mut() {
                    Some(link) => link.read_frame(),
                    None => return DriveOutcome::Idle,
                }
            };
            let frame = match frame {
                Ok(frame) => frame,
                Err(error) => {
                    self.options.log.warn(
                        "the control link ended with sessions still running",
                        &fields([("detail", LogValue::from(error))]),
                    );
                    self.state
                        .lock()
                        .expect("the daemon state lock")
                        .link
                        .take();
                    return DriveOutcome::Lost;
                }
            };
            let outcome = self.handle(frame);
            match outcome {
                Ok(None) => {}
                Ok(Some(outcome)) => return outcome,
                Err(error) => {
                    self.options.log.error(
                        "a control frame could not be answered",
                        &fields([("detail", LogValue::from(error))]),
                    );
                    self.state
                        .lock()
                        .expect("the daemon state lock")
                        .link
                        .take();
                    return DriveOutcome::Lost;
                }
            }
        }
    }

    /// Asks the session runtime for events observed since the last poll and
    /// records them for replay.
    ///
    /// Advancing the clock and polling with no link attached shows that a
    /// session keeps running while the control channel is gone.
    pub fn advance(&self) {
        let mut state = self.state.lock().expect("the daemon state lock");
        let now = (self.options.clock)();
        for (thread_id, record) in &mut state.sessions {
            let events = (self.options.ops).events(thread_id, record.last_seq());
            for event in events {
                record.append(event);
            }
            record.updated_at = now;
        }
    }

    /// Ends every session and drops the control link.
    pub fn shutdown(&self) {
        let mut state = self.state.lock().expect("the daemon state lock");
        self.end_all(&mut state);
    }

    fn handle(&self, frame: Frame) -> Result<Option<DriveOutcome>, String> {
        let mut state = self.state.lock().expect("the daemon state lock");
        let version = match frame {
            Frame::Start { version, .. }
            | Frame::Rejected { version, .. }
            | Frame::Hello { version, .. }
            | Frame::Heartbeat { version, .. }
            | Frame::Gap { version, .. }
            | Frame::Withdraw { version, .. }
            | Frame::Replay { version, .. }
            | Frame::Event { version, .. }
            | Frame::Shutdown { version }
            | Frame::NodeLost { version, .. } => version,
        };
        if version != FRAME_VERSION {
            self.options.log.warn(
                "a frame used a version this node does not speak",
                &fields([("version", LogValue::from(i64::from(version)))]),
            );
            return Ok(None);
        }
        match frame {
            Frame::Start {
                thread_id, spec, ..
            } => self.start(&mut state, thread_id, spec)?,
            Frame::Rejected {
                thread_id, reason, ..
            } => {
                self.options.log.warn(
                    "a start was refused elsewhere",
                    &fields([
                        ("thread", LogValue::from(thread_id)),
                        ("reason", LogValue::from(format!("{reason:?}"))),
                    ]),
                );
            }
            Frame::Hello { .. } => {
                Self::report_unposted_gaps(&mut state)?;
                let hello = Self::hello(&self.options.nonce, &state.applied_seq);
                Self::write_link(&mut state, &hello)?;
                let heartbeat = Self::heartbeat(&state, &self.options);
                Self::write_link(&mut state, &heartbeat)?;
            }
            Frame::Heartbeat { .. } => {
                let heartbeat = Self::heartbeat(&state, &self.options);
                Self::write_link(&mut state, &heartbeat)?;
            }
            Frame::Withdraw {
                thread_id,
                message_id,
                ..
            } => {
                (self.options.ops).withdraw(&thread_id, &message_id);
                if let Some(record) = state.sessions.get_mut(&thread_id) {
                    record.withdraw(&message_id);
                }
                self.options.log.info(
                    "a message was taken back",
                    &fields([("thread", LogValue::from(thread_id))]),
                );
            }
            Frame::Replay {
                session, from_seq, ..
            } => Self::replay(&mut state, &session, from_seq)?,
            Frame::Shutdown { .. } => {
                self.end_all(&mut state);
                return Ok(Some(DriveOutcome::Shutdown));
            }
            Frame::Gap { .. } | Frame::Event { .. } | Frame::NodeLost { .. } => {
                self.options.log.warn(
                    "the head sent a frame meant for the other side",
                    &fields([]),
                );
            }
        }
        Ok(None)
    }

    /// Sends one session's records from `from_seq` onwards, in order.
    ///
    /// A sequence is recorded as applied before its frame is posted, so a
    /// sequence that was already recorded is never posted twice. Recording
    /// first also creates a visible gap if the post fails: the head will not
    /// see the frame, and the next Hello reports the range as unposted.
    fn replay(state: &mut State, thread_id: &str, from_seq: u64) -> Result<(), String> {
        let events: Vec<(u64, SessionEvent)> = state
            .sessions
            .get(thread_id)
            .map(|record| {
                record
                    .events
                    .iter()
                    .filter(|(seq, _)| *seq >= from_seq)
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        for (seq, event) in events {
            let applied = state.applied_seq.get(thread_id).copied().unwrap_or(0);
            if seq <= applied {
                continue;
            }
            state.applied_seq.insert(thread_id.to_owned(), seq);
            let frame = Frame::Event {
                version: FRAME_VERSION,
                thread_id: thread_id.to_owned(),
                seq,
                event,
            };
            Self::write_link(state, &frame)?;
            state.posted_seq.insert(thread_id.to_owned(), seq);
        }
        Ok(())
    }

    /// Reports sequences that were recorded as applied but never posted.
    ///
    /// A crash between the advance and the write leaves the head without an
    /// event the node believes was applied. The gap tells the head to skip
    /// that range on the next replay, so the missing event becomes a hole in
    /// the stream rather than a frame posted twice. A gap is reported once:
    /// the posted sequence moves to the recorded one as the gap is written.
    fn report_unposted_gaps(state: &mut State) -> Result<(), String> {
        let mut gaps = Vec::new();
        for thread_id in state.sessions.keys() {
            let applied = state.applied_seq.get(thread_id).copied().unwrap_or(0);
            let posted = state.posted_seq.get(thread_id).copied().unwrap_or(0);
            if applied > posted {
                gaps.push((thread_id.clone(), posted + 1, applied));
            }
        }
        for (thread_id, from_seq, to_seq) in gaps {
            let frame = Frame::Gap {
                version: FRAME_VERSION,
                thread_id: thread_id.clone(),
                from_seq,
                to_seq,
                reason: GapReason::Unposted,
            };
            Self::write_link(state, &frame)?;
            state.posted_seq.insert(thread_id, to_seq);
        }
        Ok(())
    }

    fn end_all(&self, state: &mut State) {
        for thread_id in state.sessions.keys() {
            (self.options.ops).stop(thread_id);
        }
        state.link.take();
        state.stopped = true;
        self.options
            .log
            .info("the node runtime stopped", &fields([]));
    }

    fn start(&self, state: &mut State, thread_id: String, spec: Spec) -> Result<(), String> {
        if state.stopped {
            self.options.log.warn(
                "a start arrived after shutdown",
                &fields([("thread", LogValue::from(thread_id))]),
            );
            return Ok(());
        }
        if state.sessions.contains_key(&thread_id) {
            let heartbeat = Self::heartbeat(state, &self.options);
            return Self::write_link(state, &heartbeat);
        }
        if let Err(reason) = self.options.admission.allows(&spec) {
            self.options.log.warn(
                "a start was refused before a session was made",
                &fields([
                    ("thread", LogValue::from(thread_id.as_str())),
                    ("reason", LogValue::from(format!("{reason:?}"))),
                ]),
            );
            let frame = Frame::Rejected {
                version: FRAME_VERSION,
                thread_id,
                reason,
            };
            return Self::write_link(state, &frame);
        }
        match (self.options.ops).start(&thread_id, &spec) {
            Ok(events) => {
                let now = (self.options.clock)();
                let mut record = SessionRecord::new(spec, now);
                for event in events {
                    record.append(event);
                }
                state.sessions.insert(thread_id.clone(), record);
                self.options.log.info(
                    "a session started on this node",
                    &fields([("thread", LogValue::from(thread_id))]),
                );
                let heartbeat = Self::heartbeat(state, &self.options);
                Self::write_link(state, &heartbeat)
            }
            Err(reason) => {
                self.options.log.warn(
                    "a start was refused on this node",
                    &fields([
                        ("thread", LogValue::from(thread_id.as_str())),
                        ("reason", LogValue::from(format!("{reason:?}"))),
                    ]),
                );
                let frame = Frame::Rejected {
                    version: FRAME_VERSION,
                    thread_id,
                    reason,
                };
                Self::write_link(state, &frame)
            }
        }
    }

    fn hello(nonce: &str, applied_seq: &BTreeMap<String, u64>) -> Frame {
        Frame::Hello {
            version: FRAME_VERSION,
            nonce: nonce.to_owned(),
            applied_seq: applied_seq.clone(),
        }
    }

    fn heartbeat(state: &State, options: &NodeDaemonOptions) -> Frame {
        let behind = state
            .sessions
            .iter()
            .map(|(thread_id, record)| {
                let applied = state.applied_seq.get(thread_id).copied().unwrap_or(0);
                bytes_behind(record.last_seq(), applied)
            })
            .sum();
        Frame::Heartbeat {
            version: FRAME_VERSION,
            node: options.nonce.clone(),
            sessions: u32::try_from(state.sessions.len()).unwrap_or(u32::MAX),
            queue: 0,
            bytes_behind: behind,
            chat_429: options.chat_429.rate_limited_total(),
            provider_429: options.provider429.get(),
            identify_count: options
                .identifies
                .load(std::sync::atomic::Ordering::Relaxed),
            poll_count: options.poll.counters().poll_count,
            not_modified_count: options.poll.counters().not_modified_count,
            limits: options.limits,
        }
    }

    fn write_link(state: &mut State, frame: &Frame) -> Result<(), String> {
        match state.link.as_mut() {
            Some(link) => link.write_frame(frame),
            None => Err("no control link is attached".to_owned()),
        }
    }
}

#[cfg(test)]
mod tests;
