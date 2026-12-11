//! The head's session dispatch over one link per node.
//!
//! A head holds chat, the thread index and the fleet registry. It keeps one
//! link to each node that runs its sessions and carries every thread on that
//! node over it. One reader per link hands each frame to the thread the frame
//! names, and each thread shows its events in order on its own task, so a
//! slow chat thread does not hold up another. A start is placed by asking the
//! configured nodes in order and waiting, for a bounded time, for the answer
//! that names its thread. No sandbox and no session runtime is built here:
//! the node owns both.
//!
//! What each node last reported, its models and usage windows among it, is
//! kept in memory, so a command typed in the channel is answered here
//! without asking a node and waiting. A command that acts on one node, such
//! as `!gc`, names it and is relayed there.
//!
//! The fleet's memory of people and projects is kept here too, in one store
//! every node asks, so a fact learned on one node is known on all of them.
//!
//! Which node runs each thread, and the last sequence shown in it, is kept
//! in the registry. A restarted head reads it back and dials those nodes
//! naming what it showed, so its threads carry on without a repeat.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::{mpsc, oneshot};

use crate::chat::inbound::{InboundDecision, RawMessage};
use crate::chat::render::thread_name;
use crate::chat::render::{listed_models, model_pages, models_refresh_report, usage_card};
use crate::config::live::LiveConfig;
use crate::daemon::{
    IMAGE_GENERATION, ReplyInChannel, ReplyWithFile, SPEECH_GENERATION, SlashCommand,
    answer_about_memory, posted_reply,
};
use crate::fleet::placement::{
    Channel, ConfiguredNode, Dial, FrameReader, FrameWriter, PlacementFailure, Placer, Reservation,
};
use crate::fleet::registry::{NodeRegistry, Placement};
use crate::log::{LogValue, Logger, fields};
use crate::memory::handle::{self as memory, Memory, MemoryAnswer, MemoryAsk};
use crate::memory::store::MemoryStore;
use crate::node::protocol::{
    Attachment, EndCause, FRAME_VERSION, Frame, Limits, Message, ModelsRefresh, Refusal, Relayed,
    ServedModel, SessionViewClass, Spec, UsageWindow, class_of,
};
use crate::node::ssh::Stop;
use crate::provider::models::{AvailableModel, Matched, match_model};
use crate::provider::usage::Quota;
use crate::session::attachments::RawAttachment;
use crate::session::commands::{
    answer_without_session, argument_of, first_word, is_addressed_to_bot, is_aside, is_command,
};
use crate::session::event::{Answer, Card, CardColor, NoticeLevel, SessionEvent};
use crate::session::manager::ThreadFactory;
use crate::session::model::{expand_alias, select_model, split_level};
use crate::session::session::IncomingMessage;
use crate::session::views::SessionView;

/// How long a head waits for a node to answer a start before trying the next.
///
/// A start builds a sandbox before the node answers, which can take a while
/// on a cold node, so this is generous. A node that has not answered by then
/// is told to end the session and treated as having refused.
pub const START_ANSWER_TIMEOUT: Duration = Duration::from_secs(180);

/// How long a command relayed to a node waits for its answer.
///
/// `!gc` sweeps every cold session on the node, which can take minutes, and
/// a slash command can answer for fifteen.
pub const COMMAND_ANSWER_TIMEOUT: Duration = Duration::from_secs(600);

/// How long a head waits before its first redial of a lost node.
///
/// Each failed redial doubles the wait, up to [`REDIAL_MAX`].
pub const REDIAL_FIRST: Duration = Duration::from_secs(1);

/// The longest a head waits between two redials of a lost node.
pub const REDIAL_MAX: Duration = Duration::from_secs(60);

/// How often a head asks each node it holds a link to for a heartbeat.
///
/// The answer keeps the registry current for fleet status, and each round
/// writes how far every thread has been shown, so a head that dies without
/// stopping repeats at most this much in each thread when it comes back.
pub const HEARTBEAT_EVERY: Duration = Duration::from_secs(15);

/// How long a head waits for a node's `Hello` on a new link, and for one
/// frame to be written to a node.
///
/// A link that has not managed either by then is stopped and redialled.
pub const LINK_TIMEOUT: Duration = Duration::from_secs(30);

/// How long a refresh ask waits for a node's report before the card says
/// it did not answer. A rebuild is bounded by the provider fetch timeout,
/// and the report rides the next heartbeat after it, so this is generous.
const REFRESH_ANSWER_TIMEOUT: Duration = Duration::from_secs(90);

/// What a head needs to place and drive sessions.
pub struct HeadOptions {
    /// The configuration in force, read for who counts as an operator.
    pub config: LiveConfig,
    /// The configured nodes and their capacity.
    pub placer: Arc<Placer>,
    /// Opens a channel to a node.
    pub dial: Arc<dyn Dial>,
    /// What makes a chat thread for a new session.
    pub threads: Arc<dyn ThreadFactory>,
    /// Posts a refusal back to the channel.
    pub reply_in_channel: ReplyInChannel,
    /// Posts a file, a picture or a clip a node made, to the channel.
    pub reply_with_file: ReplyWithFile,
    /// The node registry, kept current from heartbeats.
    pub registry: Arc<Mutex<NodeRegistry>>,
    /// The provider name a session starts under.
    pub provider: String,
    /// The model a session starts on.
    pub model: String,
    /// How long a start waits for its node's answer.
    pub answer_timeout: Duration,
    /// How long the first redial of a lost node waits.
    pub redial_first: Duration,
    /// How long a new link waits for the node's `Hello`, and a frame for its
    /// write to finish.
    pub link_timeout: Duration,
    /// How often each linked node is asked for a heartbeat.
    pub heartbeat_every: Duration,
    /// How long a command relayed to a node waits for its answer.
    pub command_timeout: Duration,
    /// The fleet's memory, which every node reads and writes through the head.
    pub memory: Arc<MemoryStore>,
    /// Where the head reports what it is doing.
    pub log: Logger,
}

/// The head's live view of the sessions it placed.
pub struct Head {
    shared: Arc<Shared>,
}

struct Shared {
    options: HeadOptions,
    state: Mutex<State>,
    dialing: Mutex<BTreeMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// Set once shutdown begins. Each thread's task reads it too, so nothing
    /// is shown after the last shown sequences are written.
    closing: Arc<AtomicBool>,
}

#[derive(Default)]
struct State {
    links: BTreeMap<String, Link>,
    threads: BTreeMap<String, Placed>,
    pending: BTreeMap<String, Pending>,
    lost: BTreeSet<String>,
    reports: BTreeMap<String, Report>,
    /// Refresh asks in flight, by the nonce each node echoes back.
    refreshes: BTreeMap<u64, (String, oneshot::Sender<Result<ModelsRefresh, String>>)>,
    refresh_nonce: u64,
    /// Commands relayed to a node, by the nonce it echoes back.
    commands: BTreeMap<u64, (String, oneshot::Sender<Result<Relayed, String>>)>,
    generation: u64,
}

/// The write half of one node's link.
type Writer = Arc<NodeWriter>;

/// The write half of one node's link, with what stops the link when a write
/// does not finish.
struct NodeWriter {
    frames: Mutex<Box<dyn FrameWriter>>,
    stop: Stop,
}

/// One open link, numbered so a reader that outlived it is recognised.
struct Link {
    generation: u64,
    writer: Writer,
}

/// What a node said it serves in its last heartbeat.
#[derive(Default)]
struct Report {
    models: Vec<ServedModel>,
    aliases: BTreeMap<String, String>,
    usage: Vec<UsageWindow>,
}

/// How many events one thread may have waiting to be shown in chat.
///
/// The reader of a link hands events to every thread on it, so it must never
/// wait on one thread's chat view. A thread whose view falls this far behind
/// drops what does not fit instead.
const THREAD_BACKLOG: usize = 1024;

/// A thread whose session runs on a node.
struct Placed {
    node: String,
    events: mpsc::Sender<(Option<u64>, SessionEvent)>,
    /// The last sequence handed to the thread's worker. A new link names it,
    /// since this head will still show everything up to it.
    applied: u64,
    /// The last sequence the thread's worker has shown in chat. This is what
    /// is written to disk, so a head that dies repeats rather than loses
    /// what it had taken but not shown.
    shown: Arc<AtomicU64>,
    reservation: Option<Reservation>,
    behind: Option<Dropped>,
}

/// What a thread that fell behind has dropped so far.
#[derive(Default)]
struct Dropped {
    live: u64,
    durable: u64,
}

impl Placed {
    /// Queues an event for the thread's chat view without waiting.
    ///
    /// When the backlog is full the event is dropped and counted, and the
    /// fall is logged once. A live event only shows current state, so losing
    /// one is harmless. Once there is room again, the thread is told how many
    /// of its durable events it did not see, and the log says it caught up.
    fn show(&mut self, seq: Option<u64>, event: SessionEvent, thread: &str, log: &Logger) {
        if let Some(dropped) = self.behind.take() {
            let caught_up = if dropped.durable == 0 {
                true
            } else {
                self.events
                    .try_send((
                        None,
                        notice(if dropped.durable == 1 {
                            "1 event was not shown here because this thread fell behind".to_owned()
                        } else {
                            format!(
                                "{} events were not shown here because this thread fell behind",
                                dropped.durable
                            )
                        }),
                    ))
                    .is_ok()
            };
            if caught_up {
                log.info(
                    "a thread that fell behind caught up",
                    &fields([
                        ("thread", LogValue::from(thread)),
                        ("dropped_live", LogValue::from(dropped.live)),
                        ("dropped_durable", LogValue::from(dropped.durable)),
                    ]),
                );
            } else {
                self.behind = Some(dropped);
            }
        }
        let Err(mpsc::error::TrySendError::Full((_, event))) = self.events.try_send((seq, event))
        else {
            return;
        };
        let dropped = self.behind.get_or_insert_with(|| {
            log.warn(
                "a thread's chat view fell behind, so its events are dropped until it catches up",
                &fields([("thread", LogValue::from(thread))]),
            );
            Dropped::default()
        });
        if matches!(class_of(&event), SessionViewClass::Live) {
            dropped.live += 1;
        } else {
            dropped.durable += 1;
        }
    }
}

/// A view's wait for what it was shown to reach the thread.
type Delivered = std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>;

/// A start a node admitted, waiting for the thread that shows it.
struct Admitted {
    node: String,
    /// Takes the thread's view, which releases the events held for it.
    show: oneshot::Sender<Arc<dyn SessionView>>,
    /// What the thread is told first, about nodes that kept it waiting.
    waited: Vec<String>,
}

/// A start waiting for its node's answer.
struct Pending {
    node: String,
    answer: oneshot::Sender<StartAnswer>,
}

/// How a node answered a start.
enum StartAnswer {
    Started,
    Rejected(Refusal),
    Lost(String),
}

impl Head {
    /// Builds a head over its placer, chat threads and node registry.
    #[must_use]
    pub fn new(options: HeadOptions) -> Self {
        Self {
            shared: Arc::new(Shared {
                options,
                state: Mutex::new(State::default()),
                dialing: Mutex::new(BTreeMap::new()),
                closing: Arc::new(AtomicBool::new(false)),
            }),
        }
    }

    /// Picks up the threads a previous head placed, then keeps them current.
    ///
    /// Each kept thread is registered before this returns, so a message to
    /// it is delivered rather than refused. Its chat view is fetched only
    /// once it has something to show, because fetching reopens an archived
    /// thread. Its node is dialled in the background, naming the last
    /// sequence shown, so the node sends only what the thread has not seen.
    /// A thread whose node is no longer configured is forgotten and logged. A
    /// node that cannot be reached is redialled as a lost one. From then on,
    /// every linked node is asked for a heartbeat on a fixed period.
    pub fn resume(&self) {
        let shared = &self.shared;
        let kept = shared
            .options
            .registry
            .lock()
            .expect("the registry lock")
            .placements()
            .clone();
        let mut nodes = BTreeSet::new();
        for (thread, placement) in kept {
            if let Some(node) = shared.restore(&thread, placement) {
                nodes.insert(node);
            }
        }
        shared.persist();
        for node in nodes {
            let shared = Arc::clone(shared);
            tokio::spawn(async move {
                if let Err(detail) = shared.link(&node).await {
                    shared.went_away(
                        &node,
                        detail,
                        "a node with kept threads could not be reached",
                    );
                }
            });
        }
        shared.ping();
    }

    /// Whether a thread has a session this head placed on a node.
    #[must_use]
    pub fn places(&self, thread_id: &str) -> bool {
        self.shared.lock().threads.contains_key(thread_id)
    }

    /// Handles one message the gateway admitted.
    ///
    /// A message in the channel starts a session only when it is work. An
    /// aside is left alone. A command for this system is answered here, and
    /// another bot's command is left alone, as a combined daemon does.
    pub async fn handle(&self, raw: RawMessage, decision: InboundDecision) {
        if let InboundDecision::Ignore { .. } = decision {
            return;
        }
        let message = incoming(&raw);
        match decision {
            InboundDecision::Thread { thread_id } => {
                self.shared.deliver(thread_id, message).await;
            }
            InboundDecision::Start | InboundDecision::Ignore { .. } => {
                if is_aside(&message.content) {
                    return;
                }
                if is_addressed_to_bot(&message.content) {
                    if is_generation(first_word(&message.content)) {
                        self.shared.generate(message).await;
                    } else if is_command(&message.content) {
                        let answer = self.shared.answer_in_channel(&message).await;
                        self.shared.reply(message, answer).await;
                    }
                    return;
                }
                self.shared.start(message).await;
            }
        }
    }

    /// Answers a slash command.
    pub async fn run_command(&self, command: &SlashCommand) -> String {
        let word = command
            .content
            .split_whitespace()
            .next()
            .unwrap_or_default();
        let incoming = IncomingMessage {
            id: format!("slash-{}", command.user_id),
            author_id: command.user_id.clone(),
            channel_id: String::new(),
            author_name: Some(command.user_name.clone()),
            content: command.content.clone(),
            attachments: Vec::new(),
            from_interface: false,
        };
        // A command asked in the channel, or in a thread no session runs
        // in, is answered from what the nodes reported rather than delivered.
        let placed = command
            .thread_id
            .as_deref()
            .is_some_and(|thread_id| self.places(thread_id));
        if !placed {
            if is_generation(word) {
                return self.shared.generate(incoming).await;
            }
            return self.shared.answer_in_channel(&incoming).await.words();
        }
        let thread_id = command
            .thread_id
            .as_deref()
            .expect("a placed session names its thread");
        if word == "!stop" {
            return match self.shared.end_thread(thread_id, EndCause::Stopped).await {
                Ok(()) => "the session was stopped".to_owned(),
                Err(error) => format!(
                    "the stop did not reach the node, so the session is still running: \
                     {error}; ask again once the node is back"
                ),
            };
        }
        if is_node_command(word) {
            let here = self.shared.node_of(thread_id);
            return self
                .shared
                .on_node(&incoming, here.as_deref())
                .await
                .words();
        }
        let message = Message {
            id: format!("slash-{}", command.user_id),
            author_id: command.user_id.clone(),
            author_name: Some(command.user_name.clone()),
            content: command.content.clone(),
            attachments: Vec::new(),
        };
        let frame = Frame::Deliver {
            version: FRAME_VERSION,
            thread_id: thread_id.to_owned(),
            message,
        };
        match self.shared.send(thread_id, frame).await {
            Ok(()) => String::new(),
            Err(error) => format!("the message did not reach the node: {error}"),
        }
    }

    /// Ends a thread's session because its thread is gone.
    ///
    /// The thread is forgotten even when the node cannot be told, since
    /// nothing is left to show its session in. The node ends it when it
    /// goes idle.
    pub async fn thread_closed(&self, thread_id: &str) {
        if let Err(error) = self
            .shared
            .end_thread(thread_id, EndCause::ThreadArchived)
            .await
        {
            self.shared.options.log.warn(
                "a closed thread's end did not reach its node; the session runs until it is idle",
                &fields([
                    ("thread", LogValue::from(thread_id)),
                    ("detail", LogValue::from(error)),
                ]),
            );
            self.shared.abandon(thread_id);
        }
    }

    /// Takes back a message from the thread it was sent in.
    pub async fn withdraw(&self, message_id: &str, thread_id: Option<&str>) {
        let Some(thread_id) = thread_id else {
            return;
        };
        let frame = Frame::Withdraw {
            version: FRAME_VERSION,
            thread_id: thread_id.to_owned(),
            message_id: message_id.to_owned(),
        };
        if let Err(error) = self.shared.send(thread_id, frame).await {
            self.shared.options.log.warn(
                "a withdrawal did not reach the node",
                &fields([
                    ("thread", LogValue::from(thread_id)),
                    ("detail", LogValue::from(error)),
                ]),
            );
        }
    }

    /// Closes every node link and leaves the sessions running on the nodes.
    ///
    /// A node's sessions outlive the head: the next head to dial in picks
    /// them up from the applied sequences it names. Only a node's own stop
    /// ends them.
    ///
    /// Frames still arriving are no longer shown once this begins, and only
    /// then are the applied sequences written, so the next head replays
    /// exactly what this one did not show.
    pub async fn shutdown(&self) {
        let links: Vec<Writer> = {
            let mut state = self.shared.lock();
            self.shared.closing.store(true, Ordering::SeqCst);
            std::mem::take(&mut state.links)
                .into_values()
                .map(|link| link.writer)
                .collect()
        };
        let waiting: Vec<Pending> = std::mem::take(&mut self.shared.lock().pending)
            .into_values()
            .collect();
        for pending in waiting {
            let _ = pending
                .answer
                .send(StartAnswer::Lost("the head is shutting down".to_owned()));
        }
        self.shared.persist();
        for writer in links {
            let _ = write(
                writer,
                Frame::Shutdown {
                    version: FRAME_VERSION,
                },
                self.shared.options.link_timeout,
            )
            .await;
        }
    }
}

impl Shared {
    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().expect("the head state lock")
    }

    async fn start(self: &Arc<Self>, message: IncomingMessage) {
        // The same gate a combined daemon applies before opening a thread:
        // an aside is people talking, and a `!` word is a command the head
        // answers itself or refuses, never a prompt for a session.
        if is_aside(&message.content) {
            return;
        }
        if is_generation(first_word(&message.content)) {
            self.generate(message).await;
            return;
        }
        if is_addressed_to_bot(&message.content) {
            let answer = self.answer_in_channel(&message).await;
            self.reply(message, answer).await;
            return;
        }
        if let Some(unserved) = self.unserved(&message.content) {
            self.reply(message, format!("no session was started: {unserved}"))
                .await;
            return;
        }
        let name = thread_name(&message.content);
        let (thread, made) = match self.options.threads.id_for(&message) {
            Some(id) => (id, None),
            None => match Arc::clone(&self.options.threads)
                .create(message.clone(), name.clone())
                .await
            {
                Ok(created) => (created.id, Some(created.view)),
                Err(error) => {
                    self.reply(message, format!("no session was started: {error}"))
                        .await;
                    return;
                }
            },
        };
        let spec = Spec {
            model: self.options.model.clone(),
            provider: self.options.provider.clone(),
            initial_prompt: message.content.clone(),
            author_id: message.author_id.clone(),
            author_name: message.author_name.clone(),
            attachments: message.attachments.iter().map(attachment).collect(),
        };
        let admitted = match self.place(&thread, &spec).await {
            Ok(admitted) => admitted,
            Err(failure) => {
                self.options.log.warn(
                    "no node took a session",
                    &fields([
                        ("thread", LogValue::from(thread.as_str())),
                        ("detail", LogValue::from(failure.to_string())),
                    ]),
                );
                self.reply(message, failure.to_string()).await;
                return;
            }
        };
        let view = match made {
            Some(view) => view,
            None => match self.make_thread(message.clone(), name, &thread).await {
                Ok(view) => view,
                Err(error) => {
                    if let Err(detail) = self.call_off(&thread, &admitted.node).await {
                        self.abandon(&thread);
                        self.options.log.warn(
                            "an admitted session could not be told to end; its node runs it \
                             until it idles out",
                            &fields([
                                ("thread", LogValue::from(thread.as_str())),
                                ("node", LogValue::from(admitted.node.as_str())),
                                ("detail", LogValue::from(detail)),
                            ]),
                        );
                    }
                    self.options.log.warn(
                        "an admitted session was ended because its thread could not be made",
                        &fields([
                            ("thread", LogValue::from(thread.as_str())),
                            ("node", LogValue::from(admitted.node.as_str())),
                            ("detail", LogValue::from(error.as_str())),
                        ]),
                    );
                    self.reply(message, format!("no session was started: {error}"))
                        .await;
                    return;
                }
            },
        };
        for waited in admitted.waited {
            let _ = view.observe(&notice(waited)).await;
        }
        let _ = admitted.show.send(view);
        self.options.log.info(
            "a session was placed on a node",
            &fields([
                ("thread", LogValue::from(thread.as_str())),
                ("node", LogValue::from(admitted.node)),
            ]),
        );
    }

    /// Makes the thread an admitted session was placed under.
    ///
    /// The session was started under the id the factory promised, so a
    /// thread that came back under another id could never show it.
    async fn make_thread(
        &self,
        message: IncomingMessage,
        name: String,
        thread: &str,
    ) -> Result<Arc<dyn SessionView>, String> {
        let created = Arc::clone(&self.options.threads)
            .create(message, name)
            .await?;
        if created.id != thread {
            return Err(format!(
                "the thread was made as {} rather than {thread}",
                created.id
            ));
        }
        Ok(created.view)
    }

    /// Asks each configured node with room, in order, to take the session.
    ///
    /// The thread's chat thread need not exist yet. Its events wait until
    /// the view is sent on the returned sender, and are dropped if it is
    /// dropped instead. The thread is registered on a node before its start
    /// is sent, so an
    /// event that arrives just before the answer is not taken for a stranger.
    /// A refusal, a link that cannot be opened and a node that does not
    /// answer in time all move on to the next node; the last of them is what
    /// the caller sees when none admits. A start whose answer may have been
    /// lost stays on its node and comes back as admitted, with a note for its
    /// thread saying so.
    async fn place(
        self: &Arc<Self>,
        thread: &str,
        spec: &Spec,
    ) -> Result<Admitted, PlacementFailure> {
        let nodes = self.options.placer.nodes().to_vec();
        if nodes.is_empty() {
            return Err(PlacementFailure::NoNodes);
        }
        let mut last = None;
        let mut waited = Vec::new();
        for node in nodes {
            let name = node.name.clone();
            let reservation = match self.options.placer.capacity().try_reserve(&name, thread) {
                Ok(reservation) => reservation,
                Err(reason) => {
                    last = Some(PlacementFailure::Rejected {
                        node: name,
                        refusal: reason.into(),
                    });
                    continue;
                }
            };
            let (answer, answered) = oneshot::channel();
            let (show, shown_in) = oneshot::channel();
            {
                let mut state = self.lock();
                state.threads.insert(
                    thread.to_owned(),
                    self.placed(&name, thread, Some(shown_in), Some(reservation)),
                );
                state.pending.insert(
                    thread.to_owned(),
                    Pending {
                        node: name.clone(),
                        answer,
                    },
                );
            }
            let start = Frame::Start {
                version: FRAME_VERSION,
                thread_id: thread.to_owned(),
                spec: spec.clone(),
            };
            let writer = match self.link(&name).await {
                Ok(writer) => writer,
                Err(detail) => {
                    self.abandon(thread);
                    last = Some(PlacementFailure::LinkFailed { node: name, detail });
                    continue;
                }
            };
            self.persist();
            if let Err(detail) = write(writer, start, self.options.link_timeout).await {
                waited.push(self.unconfirmed(thread, &name, &detail));
                return Ok(Admitted {
                    node: name,
                    show,
                    waited,
                });
            }
            let unanswered = match tokio::time::timeout(self.options.answer_timeout, answered).await
            {
                Ok(Ok(StartAnswer::Started)) => {
                    return Ok(Admitted {
                        node: name,
                        show,
                        waited,
                    });
                }
                Ok(Ok(StartAnswer::Rejected(refusal))) => {
                    self.abandon(thread);
                    last = Some(PlacementFailure::Rejected {
                        node: name,
                        refusal,
                    });
                    continue;
                }
                Ok(Ok(StartAnswer::Lost(detail))) => detail,
                Ok(Err(_)) => "the start was dropped without an answer".to_owned(),
                Err(_) => match self.silent_node(thread, &name).await {
                    Ok(note) => {
                        waited.push(note);
                        last = Some(PlacementFailure::NoAnswer { node: name });
                        continue;
                    }
                    Err(detail) => detail,
                },
            };
            waited.push(self.unconfirmed(thread, &name, &unanswered));
            return Ok(Admitted {
                node: name,
                show,
                waited,
            });
        }
        Err(last.expect("a non-empty node list leaves a last failure"))
    }

    /// Gives up on a node that did not answer a start, logs it, and returns
    /// what to tell the thread once it has one.
    ///
    /// The node may still start the session later, so it is told to end it
    /// before the next node is asked. The node handles a thread's frames in
    /// order, so an `End` that was written lands after the `Start`. An `End`
    /// that could not be written is returned as an error, and the caller must
    /// not try another node: two nodes could then run the same thread.
    async fn silent_node(self: &Arc<Self>, thread: &str, node: &str) -> Result<String, String> {
        self.call_off(thread, node).await?;
        let seconds = self.options.answer_timeout.as_secs();
        self.options.log.warn(
            "a node did not answer a start in time; trying the next node",
            &fields([
                ("thread", LogValue::from(thread)),
                ("node", LogValue::from(node)),
                ("waited_s", LogValue::from(seconds)),
            ]),
        );
        Ok(format!(
            "{node} did not answer within {seconds}s, so the next node was asked"
        ))
    }

    /// Forgets a start and tells its node to end whatever it started.
    ///
    /// An `End` that could not be written is returned as an error, and the
    /// start is then still registered on the node.
    async fn call_off(&self, thread: &str, node: &str) -> Result<(), String> {
        let writer = self
            .lock()
            .links
            .get(node)
            .map(|link| Arc::clone(&link.writer))
            .ok_or_else(|| format!("the link to {node} is gone"))?;
        self.lock().pending.remove(thread);
        write(
            writer,
            Frame::End {
                version: FRAME_VERSION,
                thread_id: thread.to_owned(),
                reason: EndCause::Stopped,
            },
            self.options.link_timeout,
        )
        .await?;
        self.abandon(thread);
        Ok(())
    }

    /// Keeps a thread on a node that may have started its session, and
    /// returns what to tell the thread once it has one.
    ///
    /// The start reached the node, or may have, but its answer did not come
    /// back. Asking another node could leave two running the same thread, so
    /// the thread stays where it is and the link is redialled. If the node
    /// started the session, its events follow once the link is back; if it
    /// did not, the next message there is refused by the node and says so.
    fn unconfirmed(&self, thread: &str, node: &str, detail: &str) -> String {
        self.lock().pending.remove(thread);
        self.persist();
        self.options.log.warn(
            "a start reached a node but its answer did not come back; the thread stays there",
            &fields([
                ("thread", LogValue::from(thread)),
                ("node", LogValue::from(node)),
                ("detail", LogValue::from(detail)),
            ]),
        );
        format!(
            "the link to {node} dropped before it answered the start, so this thread \
             stays on {node}; if the session started there it carries on once the link \
             is back, and if not, the next message here says so"
        )
    }

    /// Forgets a start that was not admitted and returns its capacity.
    fn abandon(&self, thread: &str) {
        let placed = {
            let mut state = self.lock();
            state.pending.remove(thread);
            state.threads.remove(thread)
        };
        if let Some(reservation) = placed.and_then(|placed| placed.reservation) {
            self.options.placer.capacity().release(&reservation);
        }
        self.persist();
    }

    /// Holds a slot on a thread's node while its session runs.
    ///
    /// A session that closes on its own, by idling out or failing, gives its
    /// slot back but keeps its node, since the next message in its thread
    /// resumes it there. Its first event after that takes a slot again. One
    /// that finds no room still runs, because the node already admitted it.
    fn hold(&self, placed: &mut Placed, event: &SessionEvent, thread: &str) {
        let capacity = self.options.placer.capacity();
        if matches!(event, SessionEvent::Close { .. }) {
            if let Some(reservation) = placed.reservation.take() {
                capacity.release(&reservation);
            }
        } else if placed.reservation.is_none() {
            placed.reservation = capacity.try_reserve(&placed.node, thread).ok();
        }
    }

    /// Keeps each thread's node, and how far it was shown, on disk.
    ///
    /// A start still waiting for its answer is kept too: the node may have
    /// started it, and a head that restarts must still know where it is.
    fn persist(&self) {
        let placements = {
            let state = self.lock();
            state
                .threads
                .iter()
                .map(|(thread, placed)| {
                    (
                        thread.clone(),
                        Placement {
                            node: placed.node.clone(),
                            applied: placed.shown.load(Ordering::Relaxed),
                        },
                    )
                })
                .collect()
        };
        self.options
            .registry
            .lock()
            .expect("the registry lock")
            .keep_placements(placements);
    }

    /// Registers a thread a previous head placed, and names its node.
    ///
    /// No slot is held for it: most kept sessions have long since idled out,
    /// and one that still runs takes its slot back with its next event.
    fn restore(&self, thread: &str, placement: Placement) -> Option<String> {
        if self.options.placer.node(&placement.node).is_none() {
            self.options.log.warn(
                "a kept thread names a node that is no longer configured; it is forgotten",
                &fields([
                    ("thread", LogValue::from(thread)),
                    ("node", LogValue::from(placement.node.as_str())),
                ]),
            );
            return None;
        }
        let mut placed = self.placed(&placement.node, thread, None, None);
        placed.applied = placement.applied;
        placed.shown.store(placement.applied, Ordering::Relaxed);
        self.lock().threads.insert(thread.to_owned(), placed);
        Some(placement.node)
    }

    /// Asks every linked node for a heartbeat, on a fixed period, and keeps
    /// the placements on disk after each round.
    fn ping(self: &Arc<Self>) {
        let shared = Arc::clone(self);
        tokio::spawn(async move {
            let mut every = tokio::time::interval(shared.options.heartbeat_every);
            every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            every.tick().await;
            loop {
                every.tick().await;
                let links: Vec<(String, Writer)> = {
                    let state = shared.lock();
                    if shared.closing.load(Ordering::SeqCst) {
                        return;
                    }
                    state
                        .links
                        .iter()
                        .map(|(node, link)| (node.clone(), Arc::clone(&link.writer)))
                        .collect()
                };
                for (node, writer) in links {
                    if let Err(detail) =
                        write(writer, ping(&node), shared.options.link_timeout).await
                    {
                        shared.options.log.warn(
                            "a heartbeat could not be sent; the link reader will see it end",
                            &fields([
                                ("node", LogValue::from(node)),
                                ("detail", LogValue::from(detail)),
                            ]),
                        );
                    }
                }
                shared.persist();
            }
        });
    }

    /// Registers a thread on a node, with a task that shows its events in order.
    ///
    /// A start's view arrives on `made` once its thread exists, and events
    /// wait for it; none comes when the start is called off. Without one, a
    /// view is fetched when the first event arrives. A view
    /// is dropped once its session closes, because a closed view drops
    /// whatever it is given and the session can be resumed in the same
    /// thread.
    ///
    /// A sequence counts as shown once what its view did for it has reached
    /// the thread, or been given up on there. That is waited for on a second
    /// task, in order, so a slow delivery does not hold up showing the events
    /// behind it. Once the head is closing nothing more is shown, so what was
    /// queued and not yet delivered is replayed by the next head.
    fn placed(
        &self,
        node: &str,
        thread: &str,
        made: Option<oneshot::Receiver<Arc<dyn SessionView>>>,
        reservation: Option<Reservation>,
    ) -> Placed {
        let (events, mut received) = mpsc::channel::<(Option<u64>, SessionEvent)>(THREAD_BACKLOG);
        let shown = Arc::new(AtomicU64::new(0));
        let showing = Arc::clone(&shown);
        let log = self.options.log.clone();
        let thread = thread.to_owned();
        let closing = Arc::clone(&self.closing);
        let threads = Arc::clone(&self.options.threads);
        let (deliveries, mut delivering) = mpsc::unbounded_channel::<(u64, Delivered)>();
        tokio::spawn(async move {
            while let Some((seq, delivered)) = delivering.recv().await {
                delivered.await;
                showing.fetch_max(seq, Ordering::SeqCst);
            }
        });
        tokio::spawn(async move {
            let mut view = match made {
                Some(made) => match made.await {
                    Ok(view) => Some(view),
                    Err(_) => return,
                },
                None => None,
            };
            while let Some((seq, event)) = received.recv().await {
                if closing.load(Ordering::SeqCst) {
                    return;
                }
                if view.is_none() {
                    view = Arc::clone(&threads).port_for(thread.clone()).await;
                }
                let Some(showing) = view.as_ref() else {
                    log.warn(
                        "an event could not be shown; its thread could not be reached",
                        &fields([("thread", LogValue::from(thread.as_str()))]),
                    );
                    continue;
                };
                let result = showing.observe(&event).await;
                if let Some(seq) = seq {
                    let _ = deliveries.send((seq, showing.delivered()));
                }
                if matches!(event, SessionEvent::Close { .. }) {
                    view = None;
                }
                if let Err(error) = result {
                    log.warn(
                        "an event could not be shown in its thread",
                        &fields([
                            ("thread", LogValue::from(thread.as_str())),
                            ("detail", LogValue::from(error.to_string())),
                        ]),
                    );
                }
            }
        });
        Placed {
            node: node.to_owned(),
            events,
            applied: 0,
            shown,
            reservation,
            behind: None,
        }
    }

    async fn deliver(self: &Arc<Self>, thread_id: String, message: IncomingMessage) {
        if self.lock().pending.contains_key(&thread_id) {
            self.reply(
                message,
                "the session is still starting; say that again in a moment".to_owned(),
            )
            .await;
            return;
        }
        if !self.lock().threads.contains_key(&thread_id) {
            // A thread this head never placed is not its conversation: people
            // open threads under the channel for their own talk, and a
            // session the head lost track of is the node's to resume, not a
            // reason to answer.
            self.options.log.debug(
                "a message arrived for a thread with no session",
                &fields([("thread", LogValue::from(thread_id.as_str()))]),
            );
            return;
        }
        if is_node_command(first_word(&message.content)) {
            let here = self.node_of(&thread_id);
            let answer = self.on_node(&message, here.as_deref()).await;
            self.reply(message, answer).await;
            return;
        }
        let frame = Frame::Deliver {
            version: FRAME_VERSION,
            thread_id: thread_id.clone(),
            message: Message {
                id: message.id.clone(),
                author_id: message.author_id.clone(),
                author_name: message.author_name.clone(),
                content: message.content.clone(),
                attachments: message.attachments.iter().map(attachment).collect(),
            },
        };
        if let Err(error) = self.send(&thread_id, frame).await {
            self.reply(
                message,
                format!("the message did not reach the node: {error}"),
            )
            .await;
        }
    }

    fn node_of(&self, thread_id: &str) -> Option<String> {
        self.lock()
            .threads
            .get(thread_id)
            .map(|placed| placed.node.clone())
    }

    /// Asks a thread's node to end its session, and forgets the thread once
    /// the node has been told. A thread whose node cannot be told is kept,
    /// since its session is still running there.
    async fn end_thread(self: &Arc<Self>, thread_id: &str, cause: EndCause) -> Result<(), String> {
        let frame = Frame::End {
            version: FRAME_VERSION,
            thread_id: thread_id.to_owned(),
            reason: cause,
        };
        self.send(thread_id, frame).await?;
        self.abandon(thread_id);
        Ok(())
    }

    /// Sends a frame to the node a thread runs on, dialling it if needed.
    async fn send(self: &Arc<Self>, thread_id: &str, frame: Frame) -> Result<(), String> {
        let node = self
            .lock()
            .threads
            .get(thread_id)
            .map(|placed| placed.node.clone())
            .ok_or_else(|| "this thread has no session on a node".to_owned())?;
        let writer = self.link(&node).await?;
        write(writer, frame, self.options.link_timeout).await
    }

    /// The node's open link, dialling one when there is none.
    ///
    /// Dials to one node are made one at a time, so two starts that need it
    /// at once share one link rather than each replacing the other's. Dials
    /// to different nodes do not wait on each other, and each is bounded by
    /// the link timeout, so a node that never answers holds up only itself.
    async fn link(self: &Arc<Self>, node: &str) -> Result<Writer, String> {
        if let Some(link) = self.lock().links.get(node) {
            return Ok(Arc::clone(&link.writer));
        }
        let gate = Arc::clone(
            self.dialing
                .lock()
                .expect("the dialing lock")
                .entry(node.to_owned())
                .or_default(),
        );
        let _dialing = gate.lock().await;
        let applied = {
            let state = self.lock();
            if let Some(link) = state.links.get(node) {
                return Ok(Arc::clone(&link.writer));
            }
            if self.closing.load(Ordering::SeqCst) {
                return Err("the head is shutting down".to_owned());
            }
            state
                .threads
                .iter()
                .filter(|(_, placed)| placed.node == node)
                .map(|(thread, placed)| (thread.clone(), placed.applied))
                .collect::<BTreeMap<_, _>>()
        };
        let configured = self
            .options
            .placer
            .node(node)
            .cloned()
            .ok_or_else(|| format!("{node} is not a configured node"))?;
        let channel = open(
            Arc::clone(&self.options.dial),
            configured,
            applied,
            self.options.link_timeout,
        )
        .await?;
        let writer: Writer = Arc::new(NodeWriter {
            frames: Mutex::new(channel.writer),
            stop: channel.stop,
        });
        let (generation, restored) = {
            let mut state = self.lock();
            state.generation += 1;
            let generation = state.generation;
            state.links.insert(
                node.to_owned(),
                Link {
                    generation,
                    writer: Arc::clone(&writer),
                },
            );
            (generation, state.lost.remove(node))
        };
        self.options.log.info(
            if restored {
                "a lost node link is open again"
            } else {
                "a node link is open"
            },
            &fields([("node", LogValue::from(node))]),
        );
        self.read(node.to_owned(), generation, channel.reader);
        Ok(writer)
    }

    /// Reads one link's frames and hands each to the thread it names.
    fn read(self: &Arc<Self>, node: String, generation: u64, mut reader: Box<dyn FrameReader>) {
        let (frames, mut received) = mpsc::unbounded_channel::<Result<Frame, String>>();
        std::thread::spawn(move || {
            loop {
                let frame = reader.read();
                let ended = frame.is_err();
                if frames.send(frame).is_err() || ended {
                    break;
                }
            }
        });
        let shared = Arc::clone(self);
        tokio::spawn(async move {
            let mut strangers = BTreeSet::new();
            let ended = loop {
                match received.recv().await {
                    Some(Ok(frame)) => {
                        if let Err(reason) = shared.apply(&node, frame, &mut strangers) {
                            break reason;
                        }
                    }
                    Some(Err(error)) => break error,
                    None => break "the link reader stopped".to_owned(),
                }
            };
            shared.lost(&node, generation, ended);
        });
    }

    /// Applies one frame from a node, or says why the link is over.
    fn apply(
        self: &Arc<Self>,
        node: &str,
        frame: Frame,
        strangers: &mut BTreeSet<String>,
    ) -> Result<(), String> {
        if self.closing.load(Ordering::SeqCst) {
            return Err("the head is closing its links".to_owned());
        }
        match frame {
            Frame::Started { thread_id, .. } => {
                self.answer(node, &thread_id, StartAnswer::Started);
            }
            Frame::Rejected {
                thread_id,
                reason,
                detail,
                ..
            } => {
                let refusal = Refusal { reason, detail };
                let words = format!("the node could not take that message: {refusal}");
                if !self.answer(node, &thread_id, StartAnswer::Rejected(refusal)) {
                    self.tell(&thread_id, words);
                }
            }
            Frame::Event {
                thread_id,
                seq,
                event,
                ..
            } => {
                let mut state = self.lock();
                if self.closing.load(Ordering::SeqCst) {
                    return Err("the head is closing its links".to_owned());
                }
                match state.threads.get_mut(&thread_id) {
                    Some(placed) if placed.node == node => {
                        if seq > placed.applied {
                            placed.applied = seq;
                            self.hold(placed, &event, &thread_id);
                            placed.show(Some(seq), event, &thread_id, &self.options.log);
                        }
                    }
                    _ => {
                        drop(state);
                        if strangers.insert(thread_id.clone()) {
                            self.options.log.warn(
                                "a node sent events for a thread this head does not place \
                                 there; they are dropped",
                                &fields([
                                    ("node", LogValue::from(node)),
                                    ("thread", LogValue::from(thread_id)),
                                ]),
                            );
                        }
                    }
                }
            }
            Frame::Gap {
                thread_id,
                from_seq,
                to_seq,
                reason,
                ..
            } => {
                if let Some(placed) = self.lock().threads.get_mut(&thread_id)
                    && placed.node == node
                {
                    placed.applied = placed.applied.max(to_seq);
                    let said = notice(format!(
                        "events {from_seq} to {to_seq} of this session could not be \
                         replayed ({reason:?})"
                    ));
                    placed.show(Some(to_seq), said, &thread_id, &self.options.log);
                }
            }
            Frame::Heartbeat { .. } => self.reported(node, frame),
            Frame::Recall { nonce, ask, .. } => self.recall(node, nonce, ask),
            Frame::Answered { nonce, answer, .. } => {
                if let Some((_, waiting)) = self.lock().commands.remove(&nonce) {
                    let _ = waiting.send(Ok(answer));
                } else {
                    self.options.log.warn(
                        "a node answered a command nobody was waiting for",
                        &fields([("node", LogValue::from(node))]),
                    );
                }
            }
            // A withdrawal starts in chat, where the message is already gone,
            // so a node echoing one back has nothing left to change here.
            Frame::Hello { .. } | Frame::Withdraw { .. } => {}
            Frame::NodeLost { reason, .. } => return Err(format!("the node reported {reason:?}")),
            Frame::Shutdown { .. } => return Err("the node is shutting down".to_owned()),
            Frame::Start { .. }
            | Frame::Deliver { .. }
            | Frame::End { .. }
            | Frame::Recalled { .. }
            | Frame::Command { .. }
            | Frame::RefreshModels { .. } => {
                self.options.log.warn(
                    "a node sent a frame meant for a node",
                    &fields([("node", LogValue::from(node))]),
                );
            }
        }
        Ok(())
    }

    /// Answers a node's memory ask from the fleet's store.
    ///
    /// Answered as the frame is read, since the store is small and local,
    /// and written back beside the reader so a slow link holds nothing up.
    fn recall(self: &Arc<Self>, node: &str, nonce: u64, ask: MemoryAsk) {
        let answer = memory::answer(&self.options.memory, ask);
        if let MemoryAnswer::Failed(why) = &answer {
            self.options.log.warn(
                "the fleet's memory could not answer a node",
                &fields([
                    ("node", LogValue::from(node)),
                    ("detail", LogValue::from(why.as_str())),
                ]),
            );
        }
        let shared = Arc::clone(self);
        let node = node.to_owned();
        tokio::spawn(async move {
            let frame = Frame::Recalled {
                version: FRAME_VERSION,
                nonce,
                answer,
            };
            let written = match shared.link(&node).await {
                Ok(writer) => write(writer, frame, shared.options.link_timeout).await,
                Err(error) => Err(error),
            };
            if let Err(error) = written {
                shared.options.log.warn(
                    "a memory answer could not reach its node",
                    &fields([
                        ("node", LogValue::from(node)),
                        ("detail", LogValue::from(error)),
                    ]),
                );
            }
        });
    }

    /// Relays a command that acts on one node, such as `!gc forge`, to the
    /// node it names, or in a session's thread to the node running it.
    ///
    /// The node has no list of operators, so who may is decided here,
    /// against the head's configuration, and the node is told only the
    /// command.
    async fn on_node(self: &Arc<Self>, message: &IncomingMessage, here: Option<&str>) -> Answer {
        let command = first_word(&message.content);
        let rest = argument_of(&message.content, command);
        let nodes: Vec<String> = self
            .options
            .placer
            .nodes()
            .iter()
            .map(|node| node.name.clone())
            .collect();
        let (named, after) = rest
            .split_once(char::is_whitespace)
            .map_or((rest, ""), |(node, after)| (node, after.trim()));
        let (node, after) = match here {
            _ if nodes.iter().any(|name| name == named) => (named, after),
            Some(here) => (here, rest),
            None => {
                return Answer::Text(format!(
                    "say which node, as `{command} <node>`; the nodes are {}",
                    nodes.join(", ")
                ));
            }
        };
        let allowed = if command == "!shutdown" {
            self.options
                .config
                .get()
                .shutdown
                .allowed_user_ids
                .iter()
                .any(|id| id == &message.author_id)
        } else {
            self.is_operator(&message.author_id)
        };
        if !allowed {
            return Answer::Text(if command == "!shutdown" {
                "you are not on the list of accounts that may power off a node".to_owned()
            } else {
                format!("only an operator may use `{command}`")
            });
        }

        let content = if after.is_empty() {
            command.to_owned()
        } else {
            format!("{command} {after}")
        };
        match self.relay(node, message, content).await {
            Ok(Relayed::Said(Answer::Text(text))) => Answer::Text(format!("{node}: {text}")),
            Ok(Relayed::Said(Answer::Card(mut card))) => {
                card.title = format!("{node}: {}", card.title);
                Answer::Card(card)
            }
            Ok(Relayed::File { name, .. }) => Answer::Text(format!(
                "{node} answered with a file, {name}, nobody asked for"
            )),
            Err(failure) => Answer::Text(failure.to_string()),
        }
    }

    /// Draws a picture or reads a text aloud, asked for in the channel, on
    /// the first node that can be reached, and posts it there.
    ///
    /// The head holds no provider key, so a node makes it. Every node serves
    /// the same image and speech models, so any reachable one will do, tried
    /// in the order they are configured. What the person sees in the channel
    /// is the file, or why there is none, which is also what a slash command
    /// acknowledges with.
    async fn generate(self: &Arc<Self>, message: IncomingMessage) -> String {
        let (done, file) = if first_word(&message.content) == IMAGE_GENERATION {
            ("drew it", "picture")
        } else {
            ("read it", "clip")
        };
        let nodes: Vec<String> = self
            .options
            .placer
            .nodes()
            .iter()
            .map(|node| node.name.clone())
            .collect();
        let mut unreachable = Vec::new();
        for node in nodes {
            let relayed = match self.relay(&node, &message, message.content.clone()).await {
                Ok(relayed) => relayed,
                Err(RelayFailure::Unreachable { why, .. }) => {
                    unreachable.push(format!("{node} ({why})"));
                    continue;
                }
                Err(failure) => {
                    let said = failure.to_string();
                    self.reply(message, said.clone()).await;
                    return said;
                }
            };
            return match relayed {
                Relayed::File {
                    name,
                    bytes,
                    caption,
                } => {
                    let posted =
                        (self.options.reply_with_file)(message, name, bytes, caption).await;
                    posted_reply(posted, done, file)
                }
                Relayed::Said(answer) => {
                    let said = answer.clone().words();
                    self.reply(message, answer).await;
                    said
                }
            };
        }
        let said = format!("no node could be reached: {}", unreachable.join(", "));
        self.reply(message, said.clone()).await;
        said
    }

    /// Sends a command to one node and waits for what it made of it.
    async fn relay(
        self: &Arc<Self>,
        node: &str,
        message: &IncomingMessage,
        content: String,
    ) -> Result<Relayed, RelayFailure> {
        let nonce = {
            let mut state = self.lock();
            state.refresh_nonce += 1;
            state.refresh_nonce
        };
        let (answer, answered) = oneshot::channel();
        self.lock()
            .commands
            .insert(nonce, (node.to_owned(), answer));
        let frame = Frame::Command {
            version: FRAME_VERSION,
            nonce,
            message: Message {
                id: message.id.clone(),
                author_id: message.author_id.clone(),
                author_name: message.author_name.clone(),
                content,
                attachments: Vec::new(),
            },
        };
        let sent = match self.link(node).await {
            Ok(writer) => write(writer, frame, self.options.link_timeout).await,
            Err(error) => Err(error),
        };
        if let Err(why) = sent {
            self.lock().commands.remove(&nonce);
            return Err(RelayFailure::Unreachable {
                node: node.to_owned(),
                why,
            });
        }
        match tokio::time::timeout(self.options.command_timeout, answered).await {
            Ok(Ok(Ok(relayed))) => Ok(relayed),
            Ok(Ok(Err(lost))) => Err(RelayFailure::Failed(format!("{node} went away: {lost}"))),
            Ok(Err(_)) => Err(RelayFailure::Failed(format!(
                "{node} went away before it answered"
            ))),
            Err(_) => {
                self.lock().commands.remove(&nonce);
                Err(RelayFailure::Failed(format!(
                    "{node} did not answer within {}s; it may still be working",
                    self.options.command_timeout.as_secs()
                )))
            }
        }
    }

    /// Whether this account may ask the providers again, under the
    /// configuration in force.
    fn is_operator(&self, author_id: &str) -> bool {
        self.options
            .config
            .get()
            .chat
            .as_ref()
            .is_some_and(|chat| chat.operator_user_ids.iter().any(|id| id == author_id))
    }

    /// Answers a command typed in the channel from what the nodes reported.
    ///
    /// Nothing here waits on a node's answer. A command that acts on a
    /// node's host, rather than describing the fleet, is refused with where
    /// to ask; `!models refresh` is the one that reaches every node, since
    /// each keeps its own catalog.
    async fn answer_in_channel(self: &Arc<Self>, message: &IncomingMessage) -> Answer {
        let content = message.content.as_str();
        if let Some(card) = answer_without_session(content) {
            return Answer::Card(card);
        }
        match first_word(content) {
            "!status" => Answer::Card(Card {
                color: CardColor::Ready,
                title: "fleet".to_owned(),
                description: self.fleet_status(),
                fields: Vec::new(),
                footer: None,
                pages: Vec::new(),
            }),
            "!model" if argument_of(content, "!model").is_empty() => self.fleet_models(),
            "!model" => Answer::Text(
                "a session runs on one model at a time, so switch it inside a session \
                 thread with `!model <name>`"
                    .to_owned(),
            ),
            "!usage" if argument_of(content, "!usage").is_empty() => {
                let rows = self.fleet_usage();
                if rows.is_empty() {
                    Answer::Text("no node has reported a usage window yet".to_owned())
                } else {
                    Answer::Card(usage_card(&rows))
                }
            }
            "!usage" => Answer::Text(
                "a head shows the windows its nodes last read; say `!usage` alone".to_owned(),
            ),
            "!models" if argument_of(content, "!models") != "refresh" => Answer::Text(
                "say `!models refresh` to ask every node's providers for their models again"
                    .to_owned(),
            ),
            "!models" => self.refresh_nodes_models(message).await,
            "!facts" | "!forget" => {
                let memory = Memory::Local(Arc::clone(&self.options.memory));
                let operator = self.is_operator(&message.author_id);
                answer_about_memory(&memory, content, &message.author_id, operator)
                    .await
                    .map_or_else(
                        || Answer::Text("say who, as `!facts @somebody`".to_owned()),
                        Answer::Text,
                    )
            }
            command if is_node_command(command) => self.on_node(message, None).await,
            _ => Answer::Text(
                "that command runs on a node, so say it inside a session thread".to_owned(),
            ),
        }
    }

    /// Asks every node to ask its providers for their models again.
    ///
    /// Each node rebuilds its own catalog and reports what came of it on
    /// its next heartbeat, matched by the nonce sent with the ask. The
    /// answer here is only that the asking began; a card with what each
    /// provider gained and lost follows in the channel when they answer.
    async fn refresh_nodes_models(self: &Arc<Self>, message: &IncomingMessage) -> Answer {
        if !self.is_operator(&message.author_id) {
            return Answer::Text("only an operator may ask the providers again".to_owned());
        }
        let mut asked = 0_usize;
        let mut unreachable = Vec::new();
        let mut waiting = Vec::new();
        for node in self.options.placer.nodes() {
            let name = node.name.clone();
            let nonce = {
                let mut state = self.lock();
                state.refresh_nonce += 1;
                state.refresh_nonce
            };
            let (answer, answered) = oneshot::channel();
            let sent = match self.link(&name).await {
                Ok(writer) => write(
                    writer,
                    Frame::RefreshModels {
                        version: FRAME_VERSION,
                        nonce,
                    },
                    self.options.link_timeout,
                )
                .await
                .is_ok(),
                Err(_) => false,
            };
            if sent {
                self.lock().refreshes.insert(nonce, (name.clone(), answer));
                asked += 1;
                waiting.push((name, answered));
            } else {
                unreachable.push(name);
            }
        }
        let shared = Arc::clone(self);
        let message = message.clone();
        let missed = unreachable.clone();
        tokio::spawn(async move {
            shared.collect_refresh(message, waiting, missed).await;
        });
        let mut said = format!(
            "asked {asked} node{} to ask their providers for their models again; \
             the card follows when they answer",
            if asked == 1 { "" } else { "s" }
        );
        if !unreachable.is_empty() {
            use std::fmt::Write as _;
            let _ = write!(said, "; could not reach {}", unreachable.join(", "));
        }
        Answer::Text(said)
    }

    /// Posts the card a refresh ask comes to, once every node has answered
    /// or the wait has run out.
    async fn collect_refresh(
        self: &Arc<Self>,
        message: IncomingMessage,
        waiting: Vec<(String, oneshot::Receiver<Result<ModelsRefresh, String>>)>,
        unreachable: Vec<String>,
    ) {
        let mut sections = Vec::new();
        let mut failed = !unreachable.is_empty();
        for node in &unreachable {
            sections.push(format!("{node}:\ndid not answer"));
        }
        for (node, answered) in waiting {
            let report = match tokio::time::timeout(REFRESH_ANSWER_TIMEOUT, answered).await {
                Ok(Ok(Ok(report))) => Some(report),
                _ => None,
            };
            if let Some(report) = report {
                sections.push(format!(
                    "{node}:\n{}",
                    models_refresh_report(&report.providers)
                ));
            } else {
                failed = true;
                sections.push(format!("{node}:\ndid not answer"));
            }
        }
        let card = Card {
            color: if failed {
                CardColor::Warning
            } else {
                CardColor::Ready
            },
            title: "models refreshed".to_owned(),
            description: sections.join("\n\n"),
            fields: Vec::new(),
            footer: Some("`!model` lists what each node now serves".to_owned()),
            pages: Vec::new(),
        };
        (self.options.reply_in_channel)(message, Answer::Card(card)).await;
    }

    /// Each configured node's state and load, as the registry last saw it.
    fn fleet_status(&self) -> String {
        let registry = self.options.registry.lock().expect("the registry lock");
        let known = registry.nodes();
        let mut lines = vec![format!("{} nodes", self.options.placer.nodes().len())];
        for node in self.options.placer.nodes() {
            let status = known.iter().find(|status| status.name == node.name);
            let line = match status {
                Some(status) if status.lost => format!(
                    "{}: lost, last seen with {} sessions",
                    node.name, status.sessions
                ),
                Some(status) if status.heartbeat_at.is_some() => format!(
                    "{}: up, {}/{} sessions, {} waiting",
                    node.name, status.sessions, status.limits.max_live_sessions, status.queue
                ),
                _ => format!("{}: not heard from yet", node.name),
            };
            lines.push(line);
        }
        lines.join("\n")
    }

    /// Every model some node last reported serving, and every alias.
    fn served(&self) -> (Vec<AvailableModel>, BTreeMap<String, String>) {
        let mut available: Vec<AvailableModel> = Vec::new();
        let mut aliases = BTreeMap::new();
        for report in self.lock().reports.values() {
            for (short, target) in &report.aliases {
                aliases
                    .entry(short.clone())
                    .or_insert_with(|| target.clone());
            }
            for model in &report.models {
                if !available
                    .iter()
                    .any(|known| known.provider == model.provider && known.id == model.id)
                {
                    available.push(AvailableModel {
                        provider: model.provider.clone(),
                        id: model.id.clone(),
                        default_level: None,
                    });
                }
            }
        }
        (available, aliases)
    }

    /// Why no node will run a model the opening message names, so a start
    /// that cannot work is refused before its thread is made.
    ///
    /// Judged only once every configured node has reported, because a model
    /// served by a node not heard from yet is not one nobody serves. A name
    /// several providers serve is left to the node, which prefers its own
    /// default provider among them.
    fn unserved(&self, content: &str) -> Option<String> {
        {
            let state = self.lock();
            if self
                .options
                .placer
                .nodes()
                .iter()
                .any(|node| !state.reports.contains_key(&node.name))
            {
                return None;
            }
        }
        let (available, aliases) = self.served();
        let asked = select_model(content);
        [
            (asked.value, "a model"),
            (asked.subagent, "a subagent model"),
        ]
        .into_iter()
        .find_map(|(value, kind)| {
            let value = value?;
            let (wanted, _) = split_level(&expand_alias(&value, &aliases));
            matches!(
                match_model(&available, &wanted, &self.options.provider),
                Matched::None
            )
            .then(|| {
                format!("no node serves {kind} called `{value}`; say `!model` to see what does")
            })
        })
    }

    /// Every model some node serves, listed the way a combined daemon lists
    /// its own.
    fn fleet_models(&self) -> Answer {
        let (available, aliases) = self.served();
        if available.is_empty() {
            return Answer::Text("no node has reported its models yet".to_owned());
        }
        let shown = if self.options.model.is_empty() {
            "each node's default".to_owned()
        } else {
            format!("`{}/{}`", self.options.provider, self.options.model)
        };
        let list = listed_models(
            &available,
            &self.options.provider,
            &self.options.model,
            &aliases,
        );
        Answer::Card(Card::paged(
            CardColor::Ready,
            "models on this fleet".to_owned(),
            model_pages(&format!("a new session runs on {shown}"), &list),
            Some("switch with `!model <name>` in a session thread".to_owned()),
        ))
    }

    /// One usage window per provider, as the first node to report it read it.
    fn fleet_usage(&self) -> Vec<(String, Option<Quota>)> {
        let mut rows: Vec<(String, Option<Quota>)> = Vec::new();
        for report in self.lock().reports.values() {
            for window in &report.usage {
                if rows
                    .iter()
                    .any(|(provider, _)| *provider == window.provider)
                {
                    continue;
                }
                let quota = window.percentage.map(|percentage| Quota {
                    percentage,
                    resets_at: window.resets_at,
                });
                rows.push((window.provider.clone(), quota));
            }
        }
        rows
    }

    /// Keeps what a node said in a heartbeat, under the name the head knows
    /// it by.
    fn reported(&self, node: &str, mut frame: Frame) {
        let Frame::Heartbeat {
            node: ref mut named,
            limits,
            ref mut models,
            ref mut aliases,
            ref mut usage,
            ref mut refresh,
            ..
        } = frame
        else {
            return;
        };
        node.clone_into(named);
        let report = Report {
            models: std::mem::take(models),
            aliases: std::mem::take(aliases),
            usage: std::mem::take(usage),
        };
        let answered = refresh.take().and_then(|refresh| {
            self.lock()
                .refreshes
                .remove(&refresh.nonce)
                .map(|(_, answer)| (refresh, answer))
        });
        self.lock().reports.insert(node.to_owned(), report);
        if let Some((refresh, answer)) = answered {
            let _ = answer.send(Ok(refresh));
        }
        self.options.placer.capacity().set_limits(node, limits);
        let unshown = self.unshown(node);
        {
            let mut registry = self.options.registry.lock().expect("the registry lock");
            registry.record_heartbeat(&frame, unshown);
            registry.save();
        }
        self.persist();
    }

    /// Events received from a node and not yet delivered to their threads.
    fn unshown(&self, node: &str) -> u64 {
        self.lock()
            .threads
            .values()
            .filter(|placed| placed.node == node)
            .map(|placed| {
                placed
                    .applied
                    .saturating_sub(placed.shown.load(Ordering::SeqCst))
            })
            .sum()
    }

    /// Hands a start its answer, and reports whether one was waiting.
    ///
    /// Only the node the start was sent to can answer it. A late answer from
    /// a node that was given up on names the same thread, and must not be
    /// taken for the answer of the node asked after it.
    fn answer(&self, node: &str, thread: &str, answer: StartAnswer) -> bool {
        let mut state = self.lock();
        if state
            .pending
            .get(thread)
            .is_none_or(|pending| pending.node != node)
        {
            return false;
        }
        let pending = state.pending.remove(thread).expect("the start is waiting");
        drop(state);
        let _ = pending.answer.send(answer);
        true
    }

    /// Shows a warning in a thread, in order with its events.
    fn tell(&self, thread: &str, text: String) {
        if let Some(placed) = self.lock().threads.get_mut(thread) {
            placed.show(None, notice(text), thread, &self.options.log);
        }
    }

    /// Handles a link that ended, unless a newer link already replaced it.
    ///
    /// Starts waiting on the link are answered as failed, the node is marked
    /// lost, and a redial begins. The sessions are still running on the node,
    /// so their slots stay held.
    fn lost(self: &Arc<Self>, node: &str, generation: u64, detail: String) {
        let pending = {
            let mut state = self.lock();
            if state
                .links
                .get(node)
                .is_none_or(|link| link.generation != generation)
            {
                return;
            }
            state.links.remove(node);
            if self.closing.load(Ordering::SeqCst) {
                return;
            }
            let waiting: Vec<String> = state
                .pending
                .iter()
                .filter(|(_, pending)| pending.node == node)
                .map(|(thread, _)| thread.clone())
                .collect();
            let unanswered: Vec<u64> = state
                .refreshes
                .iter()
                .filter(|(_, (name, _))| name == node)
                .map(|(nonce, _)| *nonce)
                .collect();
            for nonce in unanswered {
                if let Some((_, answer)) = state.refreshes.remove(&nonce) {
                    let _ = answer.send(Err(detail.clone()));
                }
            }
            let relayed: Vec<u64> = state
                .commands
                .iter()
                .filter(|(_, (name, _))| name == node)
                .map(|(nonce, _)| *nonce)
                .collect();
            for nonce in relayed {
                if let Some((_, answer)) = state.commands.remove(&nonce) {
                    let _ = answer.send(Err(detail.clone()));
                }
            }
            waiting
                .into_iter()
                .filter_map(|thread| state.pending.remove(&thread))
                .collect::<Vec<_>>()
        };
        for pending in pending {
            let _ = pending.answer.send(StartAnswer::Lost(detail.clone()));
        }
        self.went_away(node, detail, "a node link was lost; redialing");
    }

    /// Marks a node lost and starts redialing it.
    ///
    /// Its threads are not told. The head keeps every thread it ever placed,
    /// most of them long idle, and a post reopens an archived thread. Someone
    /// who writes to one meanwhile is answered that the message did not reach
    /// the node.
    fn went_away(self: &Arc<Self>, node: &str, detail: String, what: &str) {
        if !self.lock().lost.insert(node.to_owned()) {
            return;
        }
        self.options.log.warn(
            what,
            &fields([
                ("node", LogValue::from(node)),
                ("detail", LogValue::from(detail)),
            ]),
        );
        self.options
            .registry
            .lock()
            .expect("the registry lock")
            .mark_lost(node);
        self.redial(node.to_owned());
    }

    /// Dials a lost node again until it answers, waiting longer each time.
    ///
    /// The loop stops once the node is back, by this loop or because a
    /// message dialled it first, or once no thread is left on it.
    fn redial(self: &Arc<Self>, node: String) {
        let shared = Arc::clone(self);
        tokio::spawn(async move {
            let mut delay = shared.options.redial_first;
            loop {
                tokio::time::sleep(delay).await;
                {
                    let state = shared.lock();
                    let wanted = state.threads.values().any(|placed| placed.node == node);
                    if shared.closing.load(Ordering::SeqCst)
                        || !state.lost.contains(&node)
                        || !wanted
                    {
                        return;
                    }
                }
                match shared.link(&node).await {
                    Ok(_) => return,
                    Err(detail) => {
                        delay = (delay * 2).min(REDIAL_MAX);
                        shared.options.log.warn(
                            "a node could not be redialed; trying again",
                            &fields([
                                ("node", LogValue::from(node.as_str())),
                                ("detail", LogValue::from(detail)),
                                ("retry_in_s", LogValue::from(delay.as_secs())),
                            ]),
                        );
                    }
                }
            }
        });
    }

    async fn reply(&self, message: IncomingMessage, answer: impl Into<Answer>) {
        (self.options.reply_in_channel)(message, answer.into()).await;
    }
}

/// Why a command relayed to a node came to nothing.
enum RelayFailure {
    /// The node could not be sent the command at all.
    Unreachable { node: String, why: String },
    /// The node had it, and then went away or did not answer in time.
    Failed(String),
}

impl std::fmt::Display for RelayFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RelayFailure::Unreachable { node, why } => {
                write!(f, "{node} could not be reached: {why}")
            }
            RelayFailure::Failed(why) => f.write_str(why),
        }
    }
}

/// Whether a command asks for a picture or a clip, which a node makes.
fn is_generation(word: &str) -> bool {
    word == IMAGE_GENERATION || word == SPEECH_GENERATION
}

/// Whether a command acts on a node's host rather than on a session.
fn is_node_command(word: &str) -> bool {
    matches!(
        word,
        "!gc" | "!drain" | "!undrain" | "!restart" | "!shutdown"
    )
}

/// Opens a channel to a node and exchanges `Hello`s on it.
///
/// The head names what it has applied for each thread on the node, so the
/// node sends only what the head has not shown, and names the node as it is
/// configured, so the node's sessions can say where they run. A node that answers with
/// another frame version is refused with both versions named.
///
/// The node's `Hello` must arrive within `limit`. A node that accepts the
/// connection and then says nothing has its channel stopped, which releases
/// the read waiting on it.
async fn open(
    dial: Arc<dyn Dial>,
    node: ConfiguredNode,
    applied_seq: BTreeMap<String, u64>,
    limit: Duration,
) -> Result<Channel, String> {
    let name = node.name.clone();
    let mut channel = tokio::task::spawn_blocking(move || {
        let mut channel = dial.dial(&node)?;
        channel.writer.write(&Frame::Hello {
            version: FRAME_VERSION,
            applied_seq,
            node: node.name.clone(),
        })?;
        Ok::<_, String>(channel)
    })
    .await
    .map_err(|error| format!("the dial task failed: {error}"))??;
    let mut reader = channel.reader;
    let reading = tokio::task::spawn_blocking(move || {
        let frame = reader.read();
        (reader, frame)
    });
    let Ok(joined) = tokio::time::timeout(limit, reading).await else {
        (channel.stop)();
        return Err(format!(
            "{name} did not answer the link's Hello within {}s",
            limit.as_secs()
        ));
    };
    let (reader, frame) = joined.map_err(|error| format!("the read task failed: {error}"))?;
    channel.reader = reader;
    match frame? {
        Frame::Hello { version, .. } if version == FRAME_VERSION => Ok(channel),
        Frame::Hello { version, .. } => Err(format!(
            "{name} speaks frame version {version} and this head speaks {FRAME_VERSION}; \
             upgrade the older side"
        )),
        _ => Err(format!("{name} did not answer with Hello")),
    }
}

/// Writes one frame off the async runtime, since a full pipe would block.
///
/// A write that does not finish within `limit` stops the link, which
/// releases the blocked write. The link's reader then sees it end, and the
/// node is redialled as a lost one.
async fn write(writer: Writer, frame: Frame, limit: Duration) -> Result<(), String> {
    let writing = {
        let writer = Arc::clone(&writer);
        tokio::task::spawn_blocking(move || {
            writer
                .frames
                .lock()
                .expect("the node link writer lock")
                .write(&frame)
        })
    };
    let Ok(joined) = tokio::time::timeout(limit, writing).await else {
        (writer.stop)();
        return Err(format!(
            "a write to the node did not finish within {}s, so the link was closed",
            limit.as_secs()
        ));
    };
    joined.map_err(|error| format!("the write task failed: {error}"))?
}

/// The heartbeat a head sends to ask a node for its own.
///
/// Only the node's answer carries counts; this one names the node and
/// leaves every count at zero.
fn ping(node: &str) -> Frame {
    Frame::Heartbeat {
        version: FRAME_VERSION,
        node: node.to_owned(),
        sessions: 0,
        queue: 0,
        events_behind: 0,
        provider_429: 0,
        limits: Limits {
            max_concurrent_turns: 0,
            max_live_sessions: 0,
            max_queue_length: 0,
        },
        models: Vec::new(),
        aliases: BTreeMap::new(),
        usage: Vec::new(),
        refresh: None,
    }
}

/// A warning shown in a thread.
fn notice(text: String) -> SessionEvent {
    SessionEvent::Notice {
        text,
        level: NoticeLevel::Warning,
        card: None,
    }
}

/// The message a node receives, built from a chat message.
fn incoming(raw: &RawMessage) -> IncomingMessage {
    IncomingMessage {
        id: raw.id.clone(),
        author_id: raw.author_id.clone(),
        channel_id: raw.channel_id.clone(),
        author_name: raw.author_name.clone(),
        content: raw.content.clone(),
        attachments: raw
            .attachments
            .iter()
            .map(|file| RawAttachment {
                id: file.id.clone(),
                name: file.name.clone(),
                url: file.url.clone(),
                size: file.size,
                content_type: file.content_type.clone(),
            })
            .collect(),
        from_interface: false,
    }
}

/// The attachment metadata the node fetches itself.
fn attachment(raw: &RawAttachment) -> Attachment {
    Attachment {
        id: raw.id.clone(),
        name: raw.name.clone(),
        url: raw.url.clone(),
        size: raw.size,
        content_type: raw.content_type.clone(),
    }
}

#[cfg(test)]
mod tests;
