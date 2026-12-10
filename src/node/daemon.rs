//! The node's session runtime, independent of the link that controls it.
//!
//! Sessions are owned by the node's session manager, keyed by the thread id
//! the head uses. A link is a control channel that can be replaced: the next
//! one drives the same sessions, and a session keeps running while no link is
//! attached. The runtime behind this daemon is injected, so admission and
//! control can be tested without a sandbox, a provider or a network.

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use tokio::sync::mpsc::UnboundedSender;

use crate::config::schema::{Config, EgressMode, NetworkMode};
use crate::daemon::RefreshModels;
use crate::log::{LogValue, Logger, fields};
use crate::memory::handle::{HeadMemory, MemoryAnswer, SendAsk};
use crate::node::protocol::{
    EndCause, FRAME_VERSION, Frame, Limits, Message, ModelsRefresh, Refusal, RejectReason, Relayed,
    ServedModel, Spec, UsageWindow, events_behind,
};
use crate::provider::discover::Catalog;
use crate::provider::usage::Provider429Counter;
use crate::session::commands::first_word;
use crate::session::event::Answer;
use crate::session::event_log::EventRecord;
use crate::session::link_view::LinkQueue;

/// A future returned by an asynchronous session operation.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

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
    #[cfg(test)]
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

/// The session runtime behind a node daemon.
///
/// The daemon keeps no session record of its own: the session manager owns
/// the sessions, the sequenced log owns their history, and the link queue
/// carries live events to whichever writer is attached. Every method that
/// touches a sandbox, a route or a network stays behind this seam.
pub trait SessionOps: Send + Sync {
    /// Starts a session and returns the queue its live events will use.
    ///
    /// # Errors
    ///
    /// Returns the reason the session could not start.
    fn start<'a>(
        &'a self,
        thread_id: &'a str,
        spec: &'a Spec,
    ) -> BoxFuture<'a, Result<LinkQueue, Refusal>>;

    /// Delivers a message to a live session, or resumes a dormant one.
    ///
    /// # Errors
    ///
    /// Returns the reason the message could not be delivered.
    fn deliver<'a>(
        &'a self,
        thread_id: &'a str,
        message: &'a Message,
    ) -> BoxFuture<'a, Result<Option<LinkQueue>, Refusal>>;

    /// Ends one session.
    fn end<'a>(&'a self, thread_id: &'a str, cause: EndCause) -> BoxFuture<'a, ()>;

    /// Takes back a message from one session.
    fn withdraw<'a>(&'a self, thread_id: &'a str, message_id: &'a str) -> BoxFuture<'a, ()>;

    /// Returns the recorded events at or after `from_seq` for one session.
    fn records_from(&self, thread_id: &str, from_seq: u64) -> Vec<EventRecord>;

    /// The highest sequence recorded for a session, or zero when it has none.
    fn last_seq(&self, thread_id: &str) -> u64;

    /// Every thread id currently running on the node.
    fn sessions(&self) -> Vec<String>;

    /// The queue a session's live events use, when it has one.
    fn queue(&self, thread_id: &str) -> Option<LinkQueue>;
}

/// What the rest of the program supplies to a node daemon.
pub struct NodeDaemonOptions {
    /// The configured name this node reports itself under.
    pub node: String,
    /// The session runtime behind the daemon.
    pub ops: Arc<dyn SessionOps>,
    /// The admission limits advertised on a heartbeat.
    pub limits: Limits,
    /// Provider 429s counted by the sessions on this node.
    pub provider429: Provider429Counter,
    /// The provider and egress rules this node admits starts under.
    pub admission: Arc<dyn AdmissionRules>,
    /// The models this node serves, reported on each heartbeat.
    pub catalog: Catalog,
    /// Each provider's usage window as last read, reported on each heartbeat.
    pub usage: Arc<Mutex<Vec<UsageWindow>>>,
    /// Asks the providers for their models again when the head asks.
    pub refresh_models: Option<RefreshModels>,
    /// The head's memory, reached over whichever link is current.
    pub memory: Option<Arc<HeadMemory>>,
    /// Runs a command the head forwards, one that acts on this node.
    pub host_command: Option<HostCommand>,
    /// Where the name the head gives this node is kept for its sessions.
    pub name: NodeName,
    /// Where the daemon reports link and session transitions.
    pub log: Logger,
}

/// The name the head configured this node under, as its last `Hello` said.
///
/// Empty until a head has named the node. The sessions share it, so a
/// session's status can say which node it runs on.
pub type NodeName = Arc<Mutex<String>>;

/// Runs a command that acts on the node itself, such as `!gc` or `!drain`,
/// for someone the head has already allowed it.
pub type HostCommand = Arc<dyn Fn(Message) -> BoxFuture<'static, Relayed> + Send + Sync>;

struct State {
    /// The last sequence the head has for each thread: what it named in its
    /// `Hello`, then what the link has sent it since.
    applied_seq: BTreeMap<String, u64>,
    /// Counts links, so a link that was replaced can tell it is stale.
    generation: u64,
}

/// The writer of one link, and which link it belongs to.
struct Writer {
    generation: u64,
    additions: UnboundedSender<(String, LinkQueue)>,
}

/// The persistent control runtime of one node.
///
/// The daemon owns the applied sequence the head last reported and the set of
/// queues already handed to the link writer. Sessions and their history stay
/// in the session manager, so losing a link only closes a control channel.
pub struct NodeDaemon {
    options: NodeDaemonOptions,
    state: Mutex<State>,
    writer: Mutex<Option<Writer>>,
    /// The catalog rebuild a refresh ask produced, sent once on the next
    /// heartbeat and then dropped.
    refresh_report: Arc<Mutex<Option<ModelsRefresh>>>,
}

impl NodeDaemon {
    /// Builds a daemon with its clock, session runtime and logger injected.
    #[must_use]
    pub fn new(options: NodeDaemonOptions) -> Self {
        Self {
            options,
            state: Mutex::new(State {
                applied_seq: BTreeMap::new(),
                generation: 0,
            }),
            writer: Mutex::new(None),
            refresh_report: Arc::new(Mutex::new(None)),
        }
    }

    /// Keeps the name a head configured this node under. A head that names
    /// nothing leaves the last name in place.
    pub fn name(&self, name: String) {
        if !name.is_empty() {
            *self.options.name.lock().expect("the node name lock") = name;
        }
    }

    /// Attaches a new link and reports what it must send first.
    ///
    /// The returned frames are the node's `Hello`. The returned queues are
    /// the sessions already running, which the caller hands to its writer
    /// before live events arrive. A thread the head names that is no longer
    /// running gets a closed queue, so its writer still replays what the
    /// head missed of it, such as the end of a session that stopped while
    /// the link was down. The returned number names this link, so
    /// its handler can register and later clear its writer without touching
    /// a newer link's. A previously attached link is replaced: the caller
    /// closes it before this call.
    pub fn attach(
        &self,
        applied_seq: BTreeMap<String, u64>,
    ) -> (Vec<Frame>, Vec<(String, LinkQueue)>, u64) {
        let mut state = self.state.lock().expect("the daemon state lock");
        state.applied_seq = applied_seq;
        state.generation += 1;
        let mut queues: BTreeMap<String, LinkQueue> = self
            .options
            .ops
            .sessions()
            .into_iter()
            .filter_map(|thread| self.options.ops.queue(&thread).map(|queue| (thread, queue)))
            .collect();
        for thread in state.applied_seq.keys() {
            queues.entry(thread.clone()).or_insert_with(|| {
                let ended = LinkQueue::with_default_limit();
                ended.sender().close();
                ended
            });
        }
        let queues = queues.into_iter().collect();
        let frames = vec![Self::hello(&state.applied_seq)];
        (frames, queues, state.generation)
    }

    /// Notes that the link sent the head a thread's events up to `seq`, so
    /// the heartbeat's backlog counts only what is still unsent.
    pub fn sent(&self, thread_id: &str, seq: u64) {
        let mut state = self.state.lock().expect("the daemon state lock");
        let applied = state.applied_seq.entry(thread_id.to_owned()).or_insert(0);
        *applied = (*applied).max(seq);
    }

    /// Registers the writer link `generation`'s live events go to.
    ///
    /// A link that was replaced since it attached registers nothing.
    pub fn set_writer(&self, generation: u64, additions: UnboundedSender<(String, LinkQueue)>) {
        let state = self.state.lock().expect("the daemon state lock");
        if state.generation == generation {
            *self.writer.lock().expect("the writer lock") = Some(Writer {
                generation,
                additions,
            });
        }
    }

    /// Asks the head about memory through link `generation` from now on.
    pub fn link_memory(&self, generation: u64, send: SendAsk) {
        if let Some(memory) = &self.options.memory {
            memory.attach(generation, send);
        }
    }

    /// Drops link `generation`'s writer, unless a newer link holds the slot.
    pub fn clear_writer(&self, generation: u64) {
        if let Some(memory) = &self.options.memory {
            memory.detach(generation);
        }
        let mut writer = self.writer.lock().expect("the writer lock");
        if writer
            .as_ref()
            .is_some_and(|current| current.generation == generation)
        {
            *writer = None;
        }
    }

    /// Reads one frame from the head and returns the frames to answer with.
    ///
    /// # Errors
    ///
    /// Returns the reason the frame could not be handled.
    pub async fn handle(&self, frame: Frame) -> Result<Vec<Frame>, String> {
        let version = frame_version(&frame);
        if version != FRAME_VERSION {
            self.options.log.warn(
                "a frame used a version this node does not speak",
                &fields([("version", LogValue::from(i64::from(version)))]),
            );
            return Ok(Vec::new());
        }
        match frame {
            Frame::Start {
                thread_id, spec, ..
            } => self.start(thread_id, spec).await,
            Frame::Deliver {
                thread_id, message, ..
            } => self.deliver(thread_id, message).await,
            Frame::End {
                thread_id, reason, ..
            } => {
                self.finish(thread_id, reason).await;
                Ok(Vec::new())
            }
            Frame::Withdraw {
                thread_id,
                message_id,
                ..
            } => {
                self.options.ops.withdraw(&thread_id, &message_id).await;
                self.options.log.info(
                    "a message was taken back",
                    &fields([("thread", LogValue::from(thread_id))]),
                );
                Ok(Vec::new())
            }
            Frame::RefreshModels { nonce, .. } => {
                // The asks are network calls that can take a while, so they
                // run beside the link rather than holding its frames. What
                // they came to rides the next heartbeat, which the head
                // asked for on its own period.
                if let Some(refresh) = self.options.refresh_models.clone() {
                    let log = self.options.log.clone();
                    let report = Arc::clone(&self.refresh_report);
                    tokio::spawn(async move {
                        let providers = refresh().await;
                        *report.lock().expect("the refresh report lock") =
                            Some(ModelsRefresh { nonce, providers });
                        log.info(
                            "the providers were asked for their models again",
                            &fields([]),
                        );
                    });
                }
                Ok(Vec::new())
            }
            Frame::Recalled { nonce, answer, .. } => {
                self.recalled(nonce, answer);
                Ok(Vec::new())
            }
            Frame::Command { nonce, message, .. } => Ok(vec![self.command(nonce, message).await]),
            Frame::Hello { .. } | Frame::Heartbeat { .. } => {
                let state = self.state.lock().expect("the daemon state lock");
                let heartbeat = self.heartbeat(&state);
                drop(state);
                Ok(vec![heartbeat])
            }
            Frame::Shutdown { .. } => {
                self.options.log.info(
                    "the head is closing its link; sessions keep running",
                    &fields([]),
                );
                Ok(Vec::new())
            }
            Frame::Started { .. }
            | Frame::Rejected { .. }
            | Frame::Gap { .. }
            | Frame::Event { .. }
            | Frame::Recall { .. }
            | Frame::Answered { .. }
            | Frame::NodeLost { .. } => {
                self.options.log.warn(
                    "the head sent a frame meant for the other side",
                    &fields([]),
                );
                Ok(Vec::new())
            }
        }
    }

    async fn start(&self, thread_id: String, spec: Spec) -> Result<Vec<Frame>, String> {
        if self
            .options
            .ops
            .sessions()
            .iter()
            .any(|live| live == &thread_id)
        {
            return Ok(vec![Self::started(thread_id)]);
        }
        if let Err(reason) = self.options.admission.allows(&spec) {
            self.options.log.warn(
                "a start was refused before a session was made",
                &fields([
                    ("thread", LogValue::from(thread_id.as_str())),
                    ("reason", LogValue::from(format!("{reason:?}"))),
                ]),
            );
            return Ok(vec![Self::rejected(thread_id, reason.into())]);
        }
        match self.options.ops.start(&thread_id, &spec).await {
            Ok(queue) => {
                self.options.log.info(
                    "a session started on this node",
                    &fields([("thread", LogValue::from(thread_id.as_str()))]),
                );
                self.add_queue(thread_id.clone(), queue);
                let state = self.state.lock().expect("the daemon state lock");
                let heartbeat = self.heartbeat(&state);
                drop(state);
                Ok(vec![Self::started(thread_id), heartbeat])
            }
            Err(refusal) => {
                self.options.log.warn(
                    "a start was refused on this node",
                    &fields([
                        ("thread", LogValue::from(thread_id.as_str())),
                        ("reason", LogValue::from(refusal.to_string())),
                    ]),
                );
                Ok(vec![Self::rejected(thread_id, refusal)])
            }
        }
    }

    async fn deliver(&self, thread_id: String, message: Message) -> Result<Vec<Frame>, String> {
        match self.options.ops.deliver(&thread_id, &message).await {
            Ok(queue) => {
                if let Some(queue) = queue {
                    self.add_queue(thread_id, queue);
                }
                Ok(Vec::new())
            }
            Err(refusal) => {
                self.options.log.warn(
                    "a message could not be delivered on this node",
                    &fields([
                        ("thread", LogValue::from(thread_id.as_str())),
                        ("reason", LogValue::from(refusal.to_string())),
                    ]),
                );
                Ok(vec![Self::rejected(thread_id, refusal)])
            }
        }
    }

    /// Hands the head's memory answer to the session waiting on it.
    fn recalled(&self, nonce: u64, answer: MemoryAnswer) {
        let waited = self
            .options
            .memory
            .as_ref()
            .is_some_and(|memory| memory.answered(nonce, answer));
        if !waited {
            self.options.log.warn(
                "the head answered about memory after the ask was given up",
                &fields([("nonce", LogValue::from(nonce))]),
            );
        }
    }

    /// Runs a command the head relayed, answering under its nonce.
    async fn command(&self, nonce: u64, message: Message) -> Frame {
        let answer = match &self.options.host_command {
            Some(run) => {
                self.options.log.info(
                    "running a command the head relayed",
                    &fields([
                        ("command", LogValue::from(first_word(&message.content))),
                        ("user", LogValue::from(message.author_id.as_str())),
                    ]),
                );
                run(message).await
            }
            None => Relayed::Said(Answer::Text(
                "this node takes no commands from its head".to_owned(),
            )),
        };
        Frame::Answered {
            version: FRAME_VERSION,
            nonce,
            answer,
        }
    }

    async fn finish(&self, thread_id: String, cause: EndCause) {
        self.options.ops.end(&thread_id, cause).await;
        self.options.log.info(
            "a session ended on this node",
            &fields([("thread", LogValue::from(thread_id))]),
        );
    }

    /// Hands a newly started or resumed session's queue to the link writer.
    ///
    /// Handing over a queue the writer already holds is harmless: the writer
    /// skips every sequence it has sent.
    fn add_queue(&self, thread_id: String, queue: LinkQueue) {
        if let Some(writer) = self.writer.lock().expect("the writer lock").as_ref() {
            let _ = writer.additions.send((thread_id, queue));
        }
    }

    fn started(thread_id: String) -> Frame {
        Frame::Started {
            version: FRAME_VERSION,
            thread_id,
        }
    }

    fn rejected(thread_id: String, refusal: Refusal) -> Frame {
        Frame::Rejected {
            version: FRAME_VERSION,
            thread_id,
            reason: refusal.reason,
            detail: refusal.detail,
        }
    }

    fn hello(applied_seq: &BTreeMap<String, u64>) -> Frame {
        Frame::Hello {
            version: FRAME_VERSION,
            applied_seq: applied_seq.clone(),
            node: String::new(),
        }
    }

    fn heartbeat(&self, state: &State) -> Frame {
        let live = self.options.ops.sessions();
        let behind = live
            .iter()
            .map(|thread| {
                let applied = state.applied_seq.get(thread).copied().unwrap_or(0);
                events_behind(self.options.ops.last_seq(thread), applied)
            })
            .sum();
        let queue = live
            .iter()
            .filter_map(|thread| self.options.ops.queue(thread))
            .map(|queue| queue.len())
            .sum::<usize>();
        Frame::Heartbeat {
            version: FRAME_VERSION,
            node: self.options.node.clone(),
            sessions: u32::try_from(live.len()).unwrap_or(u32::MAX),
            queue: u32::try_from(queue).unwrap_or(u32::MAX),
            events_behind: behind,
            provider_429: self.options.provider429.get(),
            limits: self.options.limits,
            models: self
                .options
                .catalog
                .models()
                .into_iter()
                .map(|model| ServedModel {
                    provider: model.provider,
                    id: model.id,
                })
                .collect(),
            aliases: self.options.catalog.aliases(),
            usage: self.options.usage.lock().expect("the usage lock").clone(),
            refresh: self
                .refresh_report
                .lock()
                .expect("the refresh report lock")
                .take(),
        }
    }
}

/// The version a frame carries.
fn frame_version(frame: &Frame) -> u8 {
    match frame {
        Frame::Start { version, .. }
        | Frame::Started { version, .. }
        | Frame::Deliver { version, .. }
        | Frame::End { version, .. }
        | Frame::Rejected { version, .. }
        | Frame::Hello { version, .. }
        | Frame::Heartbeat { version, .. }
        | Frame::Gap { version, .. }
        | Frame::Withdraw { version, .. }
        | Frame::RefreshModels { version, .. }
        | Frame::Recall { version, .. }
        | Frame::Recalled { version, .. }
        | Frame::Command { version, .. }
        | Frame::Answered { version, .. }
        | Frame::Event { version, .. }
        | Frame::Shutdown { version }
        | Frame::NodeLost { version, .. } => *version,
    }
}

#[cfg(test)]
mod tests;
