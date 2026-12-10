//! Session registry and lifecycle across the whole daemon.
//!
//! Owns the thread-to-session binding and guarantees it is one to one: a
//! thread belongs to exactly one session for its lifetime and is never
//! reused, so a message can only ever reach the session it was written to.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use crate::admission::scheduler::Scheduler;
use crate::chat::render::{inert, thread_name, warning_line};
use crate::config::live::LiveConfig;
use crate::config::redact::{contains_secret, secret_values};
use crate::config::schema::Config;
use crate::config::size::parse_size;
use crate::log::now_ms;
use crate::log::{LogValue, Logger, fields};
use crate::memory::handle::Memory;
use crate::provider::discover::Catalog;
use crate::provider::models::{Matched, match_model};
use crate::provider::usage::SpentAccounts;
use crate::sandbox::backend::{
    CapabilityReport, Orphan, SandboxLaunch, SandboxLaunchError, SandboxUnavailableError,
};
use crate::session::event::{EndReason, NoticeLevel, SessionEvent};
use crate::session::event_log::{EventLog, EventRecord, RealFiles};
use crate::session::github::transcript_link;
use crate::session::ids::{TOKEN_LENGTH, session_token};
use crate::session::model::{
    ChosenModel, configured_model, expand_alias, select_model, split_level,
};
use crate::session::pr;
use crate::session::projects::{ProjectSelection, ensure_project_directory, own_project};
use crate::session::reading::ReadAnswer;
use crate::session::record::{prepare_record_dir, record_dir, withdraw_from_record};
use crate::session::redacted::{Redacting, redact_event};
use crate::session::registry::{ThreadRecord, ThreadRegistry};
use crate::session::rules::house_rules_text;
pub use crate::session::session::Unavailable;
use crate::session::session::{
    DescribeImages, DrawImage, FetchLinked, IncomingMessage, Launcher, OnGuestsChanged,
    OnModelChanged, OpenPullRequest, RunningBox, SessionHandle, SessionOptions, SpeakText,
};
use crate::session::transcript::{TRANSCRIPT_FILENAME, Transcript};
use crate::session::views::{Attached, DEFAULT_TRANSCRIPT_LIMIT, Held, SessionView, ViewFanOut};
use crate::storage::Plan;

/// How a request to start a session turned out.
pub enum StartOutcome {
    Started { session: SessionHandle },
    Refused { reason: String },
}

impl StartOutcome {
    /// Whether a session came of it.
    pub fn is_started(&self) -> bool {
        matches!(self, StartOutcome::Started { .. })
    }

    /// The refusal's words, for a test's sake.
    #[allow(
        dead_code,
        reason = "read by this module's tests, which assert on state the daemon never asks for"
    )]
    pub fn refused_reason(&self) -> &str {
        match self {
            StartOutcome::Started { .. } => "",
            StartOutcome::Refused { reason } => reason,
        }
    }

    /// The session, when there is one.
    #[allow(
        dead_code,
        reason = "read by this module's tests, which assert on state the daemon never asks for"
    )]
    pub fn session(&self) -> Option<&SessionHandle> {
        match self {
            StartOutcome::Started { session } => Some(session),
            StartOutcome::Refused { .. } => None,
        }
    }
}

/// What a startup sweep of the sandboxes left by earlier runs did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SweepResult {
    /// Sandboxes this deployment owned and removed.
    pub removed: usize,
    /// Sandboxes left alone because another deployment owns them.
    ///
    /// Their presence refuses the start, so a daemon never fights a
    /// deployment it did not create.
    pub foreign: Vec<String>,
}

/// A thread creation, as a boxed future.
pub type MadeThread = Pin<Box<dyn Future<Output = Result<CreatedThread, String>> + Send>>;
/// A thread view lookup, as a boxed future.
pub type FoundView = Pin<Box<dyn Future<Output = Option<Arc<dyn SessionView>>> + Send>>;

/// One thread made for a session: where it lives, and the view to show it.
pub struct CreatedThread {
    /// The thread's own id, as the service names it.
    pub id: String,
    /// The view a session posts to.
    pub view: Arc<dyn SessionView>,
}

/// Waits for one session start before admission is reserved.
///
/// A start that waits here holds no admission slot, so a burst cannot fill
/// the host's capacity with sessions that have not begun. Production uses
/// the chat request governor's start rate; a test advances a fake clock.
pub trait StartPacer: Send + Sync {
    /// Waits until this start may take an admission slot.
    fn pace(&self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>>;
}

/// What the manager needs in order to create a session's thread.
pub trait ThreadFactory: Send + Sync {
    /// Creates the thread for a session.
    ///
    /// Fails when the chat service refuses, in which case no sandbox is
    /// started: an agent nobody can see or stop is worse than no agent.
    fn create(self: Arc<Self>, message: IncomingMessage, name: String) -> MadeThread;

    /// The id `create` will give this message's thread, when that is known
    /// before the thread exists, so a session can be admitted before its
    /// thread is made. None when only making it tells.
    fn id_for(&self, _message: &IncomingMessage) -> Option<String> {
        None
    }

    /// Creates a thread with no message to hang it on, by posting one first.
    ///
    /// A session started from the interface still gets a thread, so a turn
    /// finishing still reaches a phone wherever the work began.
    fn open(self: Arc<Self>, name: String, opener: String) -> MadeThread;

    /// A view for a thread that already exists, so a session can be resumed
    /// into it after a restart. None when the thread cannot be reached.
    fn port_for(self: Arc<Self>, thread_id: String) -> FoundView;

    /// Forgets a thread once its session has ended.
    fn release(&self, _thread_id: &str) {}
}

/// What the manager needs from the sandbox layer.
pub trait SandboxPool: Send + Sync {
    /// Checks that this backend can run here and reports what it can enforce.
    fn probe(
        &self,
    ) -> Pin<Box<dyn Future<Output = Result<CapabilityReport, SandboxUnavailableError>> + Send + '_>>;

    /// Starts one session's sandbox.
    ///
    /// Takes the pool by value so the returned future is `Send` on its own,
    /// which is what a session's launcher holds.
    fn launch(
        self: Arc<Self>,
        launch: SandboxLaunch,
    ) -> Pin<Box<dyn Future<Output = Result<RunningBox, SandboxLaunchError>> + Send>>;

    /// Names the sandboxes a previous run left behind, with the deployment
    /// each carries.
    ///
    /// A failure to list is an error, never an empty list: a sandbox left
    /// running must not look like one that is gone.
    fn list_orphans(
        &self,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<Orphan>, SandboxLaunchError>> + Send + '_>>;

    /// Removes the named sandboxes, returning how many went.
    fn remove_orphans<'a>(
        &'a self,
        names: &'a [String],
    ) -> Pin<Box<dyn Future<Output = usize> + Send + 'a>>;

    /// Deletes what is inside each of `paths` as the guest would, for files
    /// a guest wrote under host ids the daemon's own uid may not delete.
    ///
    /// A backend whose guests write only as the daemon's uid has nothing to
    /// offer here, and says so.
    fn remove_as_guest<'a>(
        &'a self,
        _paths: &'a [std::path::PathBuf],
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + 'a>> {
        Box::pin(async { Err("this sandbox backend cannot delete as its guest".to_owned()) })
    }
}

/// Options for the session manager.
pub struct ManagerOptions {
    /// The configuration every session is started from, and which a change to
    /// the file may replace while the daemon runs.
    pub config: LiveConfig,
    /// The storage plan built from the startup configuration.
    pub storage: Arc<Plan>,
    /// The backend sessions are confined by.
    pub sandbox: Arc<dyn SandboxPool>,
    /// Admits turns up to the configured cap.
    pub scheduler: Arc<Scheduler>,
    /// What makes a thread for a new session.
    pub threads: Arc<dyn ThreadFactory>,
    /// The threads this host remembers across restarts.
    pub registry: Arc<Mutex<ThreadRegistry>>,
    /// The durable deployment id every sandbox this manager launches carries.
    pub deployment: String,
    /// Where the manager says what it is doing.
    pub log: Logger,
    /// Injected so identifiers are predictable in tests.
    pub make_id: Option<Arc<dyn Fn() -> String + Send + Sync>>,
    /// Why a prompt cannot run yet, or none when it can.
    ///
    /// Held here rather than by a session so one answer serves every
    /// session, and so a refusal happens before a thread is opened.
    pub unavailable: Option<Unavailable>,
    /// Providers recorded as spent by a permanent quota failure.
    ///
    /// Checked before a fallback is chosen so a fallback cannot start on a
    /// provider that has already refused a turn.
    pub spent_accounts: SpentAccounts,
    /// Counts provider 429s on the node, for the registry's heartbeat fields.
    pub provider429: crate::provider::usage::Provider429Counter,
    /// Who may control any session, when it is not the configured list.
    pub operator_ids: Option<Vec<String>>,
    /// Memory, or none when it is switched off.
    pub memory: Option<Memory>,
    /// The node's name as its head configured it, on a fleet node, so a
    /// session's status can say where it runs.
    pub node_name: Option<crate::node::daemon::NodeName>,
    /// Describes an image for a session whose model cannot be shown one.
    pub describe_images: Option<DescribeImages>,
    /// Draws a picture with the image model, or none when the host cannot.
    pub draw_image: Option<DrawImage>,
    /// Reads a text aloud with the speech model, or none when the host
    /// cannot.
    pub speak_text: Option<SpeakText>,
    /// Fetches a song the agent could only link to, or none when the host
    /// cannot.
    pub fetch_linked: Option<FetchLinked>,
    /// Where the interface is published, when it is.
    pub public_url: Option<String>,
    /// The provider definitions sessions launch with and the models `!model`
    /// can switch to.
    pub catalog: Catalog,
    /// Where a delegated question is sent, read from the host's model store.
    pub delegate_base_url: Option<String>,
    /// Injected so record timestamps are predictable in tests.
    pub now: Option<Arc<dyn Fn() -> i64 + Send + Sync>>,
    /// Spaces session starts before any admission slot is taken.
    pub start_pacer: Arc<dyn StartPacer>,
}

/// A pacer that lets every start through at once.
#[allow(
    dead_code,
    reason = "constructed by test harnesses that need no pacing"
)]
pub struct NoStartPacing;

impl StartPacer for NoStartPacing {
    fn pace(&self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        Box::pin(async {})
    }
}

/// The parts of a session's options that do not depend on which session it
/// is, gathered once.
struct Shared {
    scheduler: Arc<Scheduler>,
    log: Logger,
    deployment: String,
    operator_ids: Vec<String>,
    memory: Option<Memory>,
    node_name: Option<crate::node::daemon::NodeName>,
    describe_images: Option<DescribeImages>,
    draw_image: Option<DrawImage>,
    speak_text: Option<SpeakText>,
    fetch_linked: Option<FetchLinked>,
    public_url: Option<String>,
    catalog: Catalog,
    delegate_base_url: Option<String>,
    unavailable: Option<Unavailable>,
    spent_accounts: SpentAccounts,
    provider429: crate::provider::usage::Provider429Counter,
    launcher: Launcher,
    guild_id: Arc<Mutex<Option<String>>>,
    registry: Arc<Mutex<ThreadRegistry>>,
    threads: Arc<dyn ThreadFactory>,
}

/// The book a session's ending has to reach, shared with its task.
struct ManagerState {
    by_thread: Mutex<HashMap<String, SessionHandle>>,
    ended_threads: Mutex<HashSet<String>>,
    views: Mutex<HashMap<String, Arc<ViewFanOut>>>,
    claimed: Mutex<HashSet<String>>,
    /// Each live session's scrubbing door, by session id, for a surface that
    /// shows what the session wrote other than through its reports.
    scrubbers: Mutex<HashMap<String, Arc<Redacting>>>,
}

/// A thread held by whoever is reopening or collecting it, released when
/// dropped.
pub struct ThreadClaim {
    state: Arc<ManagerState>,
    thread_id: String,
}

impl Drop for ThreadClaim {
    fn drop(&mut self) {
        self.state
            .claimed
            .lock()
            .expect("the claimed set lock")
            .remove(&self.thread_id);
    }
}

/// What naming a model came to.
///
/// Three outcomes rather than two, because a name that several providers
/// serve is neither a model nor a name nothing answers to: saying it does not
/// exist sends somebody looking for a model that is right there.
enum Named {
    /// Exactly one model answers to the name.
    One(ChosenModel),
    /// Nothing the host lists answers to it.
    None,
    /// Several providers serve it, qualified for a reply.
    Several(Vec<String>),
}

/// Owns every live session and the mapping from threads to them.
pub struct SessionManager {
    options: ManagerOptions,
    shared: Arc<Shared>,
    state: Arc<ManagerState>,
}

impl SessionManager {
    /// Builds a manager over the given connections and stores.
    pub fn new(options: ManagerOptions) -> Self {
        let starting = options.config.get();
        let shared = Arc::new(Shared {
            scheduler: Arc::clone(&options.scheduler),
            log: options.log.clone(),
            deployment: options.deployment.clone(),
            operator_ids: options.operator_ids.clone().unwrap_or_else(|| {
                starting
                    .chat
                    .as_ref()
                    .map_or_else(Vec::new, |chat| chat.operator_user_ids.clone())
            }),
            memory: options.memory.clone(),
            node_name: options.node_name.clone(),
            describe_images: options.describe_images.clone(),
            draw_image: options.draw_image.clone(),
            speak_text: options.speak_text.clone(),
            fetch_linked: options.fetch_linked.clone(),
            public_url: options.public_url.clone(),
            catalog: options.catalog.clone(),
            delegate_base_url: options.delegate_base_url.clone(),
            unavailable: options.unavailable.clone(),
            spent_accounts: options.spent_accounts.clone(),
            provider429: options.provider429.clone(),
            launcher: {
                let sandbox = Arc::clone(&options.sandbox);
                let log = options.log.clone();
                Arc::new(move |launch: SandboxLaunch| {
                    log.debug(
                        "launching a sandbox",
                        &fields([
                            ("session", LogValue::from(launch.session_id.as_str())),
                            ("provider", LogValue::from(launch.provider.as_str())),
                            (
                                "model",
                                LogValue::from(launch.model.as_deref().unwrap_or("")),
                            ),
                            ("resume", LogValue::from(launch.resume)),
                        ]),
                    );
                    Arc::clone(&sandbox).launch(launch)
                })
            },
            guild_id: Arc::new(Mutex::new(None)),
            registry: Arc::clone(&options.registry),
            threads: Arc::clone(&options.threads),
        });
        Self {
            options,
            shared,
            state: Arc::new(ManagerState {
                by_thread: Mutex::new(HashMap::new()),
                ended_threads: Mutex::new(HashSet::new()),
                views: Mutex::new(HashMap::new()),
                claimed: Mutex::new(HashSet::new()),
                scrubbers: Mutex::new(HashMap::new()),
            }),
        }
    }

    /// Holds a thread so nothing else reopens or collects it until the claim
    /// is dropped, or `None` when something already holds it.
    ///
    /// A resume reads the thread's index entry and then waits on chat before
    /// it is live, so liveness alone cannot keep a sweep from deleting the
    /// state it is about to read. Both take this claim first.
    pub fn claim_thread(&self, thread_id: &str) -> Option<ThreadClaim> {
        self.state
            .claimed
            .lock()
            .expect("the claimed set lock")
            .insert(thread_id.to_owned())
            .then(|| ThreadClaim {
                state: Arc::clone(&self.state),
                thread_id: thread_id.to_owned(),
            })
    }

    /// Records the guild, once the gateway has resolved it.
    pub fn set_guild(&self, guild_id: String) {
        *self.shared.guild_id.lock().expect("the guild lock") = Some(guild_id);
    }

    /// Why a prompt on `provider` cannot run yet, or none when it can.
    ///
    /// A permanent quota failure leaves the provider spent, which refuses it
    /// without asking the proactive gate and without a timed backoff.
    pub async fn unavailable(&self, provider: &str) -> Option<String> {
        if let Some(spent) = self.options.spent_accounts.is_spent(provider) {
            return Some(spent);
        }
        match &self.options.unavailable {
            Some(unavailable) => unavailable(provider).await,
            None => None,
        }
    }

    /// The models a session may run on, and the short names for them.
    pub fn catalog(&self) -> Catalog {
        self.options.catalog.clone()
    }

    /// The model a session starts on when nobody names one, as `provider/id`
    /// where the configuration says which provider.
    pub fn default_model(&self) -> Option<String> {
        let agent = self.options.config.get().agent;
        configured_model(&agent).map(|chosen| match chosen.provider {
            Some(provider) => format!("{provider}/{}", chosen.model),
            None => format!("{}/{}", agent.provider, chosen.model),
        })
    }

    /// Every live session.
    pub fn sessions(&self) -> Vec<SessionHandle> {
        self.state
            .by_thread
            .lock()
            .expect("the thread map lock")
            .values()
            .cloned()
            .collect()
    }

    /// The session bound to a thread, if it is still live.
    pub fn for_thread(&self, thread_id: &str) -> Option<SessionHandle> {
        self.state
            .by_thread
            .lock()
            .expect("the thread map lock")
            .get(thread_id)
            .cloned()
    }

    /// The session with this identifier, if it is live.
    pub fn for_session(&self, session_id: &str) -> Option<SessionHandle> {
        self.sessions()
            .into_iter()
            .find(|session| session.id() == session_id)
    }

    /// The recorded events at or after `from_seq` for one thread.
    ///
    /// The sequenced log is the durable record a node replays from. A live
    /// thread's log is read through its fan-out. One whose session has ended
    /// is read from the log its record names, so a head that was away when
    /// it ended still sees how it ended.
    #[must_use]
    pub fn records_from(&self, thread_id: &str, from_seq: u64) -> Vec<EventRecord> {
        if let Some(fan_out) = self.fan_out_for(thread_id) {
            return fan_out.records_from(from_seq);
        }
        let state_dir = self
            .options
            .registry
            .lock()
            .expect("the registry lock")
            .get(thread_id)
            .map(|record| record.state_dir.clone());
        let Some(state_dir) = state_dir else {
            return Vec::new();
        };
        EventLog::new(
            Box::new(RealFiles::new(record_dir(&state_dir))),
            Some(self.shared.log.clone()),
        )
        .from_seq(from_seq)
    }

    /// The highest sequence recorded for a live thread, or zero.
    #[must_use]
    pub fn last_seq(&self, thread_id: &str) -> u64 {
        self.fan_out_for(thread_id)
            .map_or(0, |fan_out| fan_out.last_seq())
    }

    /// The fan-out a live thread reports through.
    fn fan_out_for(&self, thread_id: &str) -> Option<Arc<ViewFanOut>> {
        let session = self.for_thread(thread_id)?;
        self.state
            .views
            .lock()
            .expect("the views map lock")
            .get(session.id())
            .cloned()
    }

    /// Whether a turn is running for the named live session.
    ///
    /// The state lives on the session's fan-out, which the manager already
    /// holds, so the interface can list sessions without each one having to
    /// answer a question mid-turn.
    pub fn is_busy(&self, session_id: &str) -> bool {
        let views = self.state.views.lock().expect("the views map lock");
        views
            .get(session_id)
            .is_some_and(|fan_out| fan_out.state().busy)
    }

    /// How many background agents the session has at work, which a drain
    /// waits for as it waits for a running turn: a restart stops them.
    pub fn background_agents(&self, session_id: &str) -> usize {
        let views = self.state.views.lock().expect("the views map lock");
        views
            .get(session_id)
            .map_or(0, |fan_out| fan_out.state().background_agents)
    }

    /// True when the thread once held a session that has since ended.
    pub fn is_finished_thread(&self, thread_id: &str) -> bool {
        self.state
            .ended_threads
            .lock()
            .expect("the ended set lock")
            .contains(thread_id)
    }

    /// Removes sandboxes left behind by this deployment's previous runs.
    ///
    /// A sandbox carrying another deployment's label is never touched. It is
    /// reported so the caller can refuse to start rather than fight a
    /// deployment it does not own. A sandbox with no label is treated as
    /// owned, preserving setups created before labels existed. A labelled
    /// sandbox is ours only when this deployment has an id and the label
    /// matches it, so an empty local id leaves every labelled sandbox foreign.
    ///
    /// Runs before the gateway accepts anything, so a crashed daemon cannot
    /// leave containers running against a project while a new daemon starts
    /// more.
    pub async fn sweep_orphans(&self) -> SweepResult {
        let orphans = match self.options.sandbox.list_orphans().await {
            Ok(orphans) => orphans,
            Err(error) => {
                self.options.log.error(
                    "could not list sandboxes left by a previous run, so none were removed",
                    &fields([("detail", error.to_string().into())]),
                );
                return SweepResult::default();
            }
        };
        let ours = &self.shared.deployment;
        let (owned, foreign): (Vec<_>, Vec<_>) = orphans.into_iter().partition(|orphan| {
            orphan
                .deployment
                .as_deref()
                .is_none_or(|label| label.is_empty() || (!ours.is_empty() && label == ours))
        });
        let names: Vec<String> = owned.iter().map(|orphan| orphan.name.clone()).collect();
        let removed = self.options.sandbox.remove_orphans(&names).await;
        if !names.is_empty() {
            self.options.log.info(
                "removed sandboxes left by a previous run",
                &fields([
                    ("found", LogValue::from(names.len())),
                    ("removed", LogValue::from(removed)),
                ]),
            );
        }
        let foreign_names: Vec<String> = foreign.iter().map(|orphan| orphan.name.clone()).collect();
        if !foreign_names.is_empty() {
            self.options.log.warn(
                "sandboxes left by another deployment were left alone",
                &fields([("names", LogValue::from(foreign_names.join(", ")))]),
            );
        }
        SweepResult {
            removed,
            foreign: foreign_names,
        }
    }

    /// Starts a session for a message in the served channel.
    ///
    /// Capacity is reserved before the thread is created and released again
    /// on every failure path, so a refused or failed start cannot consume a
    /// slot.
    pub async fn start(&self, message: IncomingMessage) -> StartOutcome {
        self.start_on(message, None).await
    }

    /// Starts a session on `model` unless the message names a model itself.
    ///
    /// A node uses this for the model the head chose. A model named in the
    /// opening message still wins, as it does in a combined daemon.
    pub async fn start_on(&self, message: IncomingMessage, model: Option<String>) -> StartOutcome {
        self.pace_start().await;
        let token = self.next_id();
        self.launch(token, message, ThreadKind::Created, model)
            .await
    }

    /// Starts a session that no message created.
    ///
    /// Used by the interface. The thread is opened rather than hung off an
    /// existing message, so a session started at a keyboard is still
    /// announced in the channel and still notifies a phone when it finishes.
    pub async fn start_detached(&self, request: DetachedRequest) -> StartOutcome {
        self.pace_start().await;
        let token = self.next_id();
        let message = IncomingMessage {
            id: format!("web-{token}"),
            author_id: request.owner_id.clone(),
            // The interface is not a channel, so there is nowhere to answer
            // but the thread this is about to open.
            channel_id: String::new(),
            author_name: request.owner_name.clone(),
            content: request.prompt.clone(),
            attachments: Vec::new(),
            from_interface: true,
        };

        self.launch(token, message, ThreadKind::Opened, None).await
    }

    /// A model named as `--model` names one, with the provider that serves it.
    ///
    /// Nothing rather than a guess when the name is not one the host lists. A
    /// name that resolved to no provider used to start the session on the
    /// default one, which turns a typo into a turn that fails at the provider
    /// instead of a refusal here that costs nothing.
    ///
    /// A name several providers serve is not nothing, and it is not a name to
    /// pick from on the person's behalf either: the two are different models
    /// that happen to share an id, and the one meant is the one they had in
    /// mind. So the providers are carried back to be named, the same way
    /// `!model` names them.
    ///
    /// The level is taken off before the lookup and put back after: an alias
    /// may carry one, and `muse-lite:max` is not the name of anything the
    /// host lists.
    fn resolve(&self, value: &str) -> Named {
        let agent = &self.options.config.get().agent;
        let (wanted, level) = split_level(&expand_alias(value, &agent.aliases));
        match match_model(&self.options.catalog.models(), &wanted, &agent.provider) {
            Matched::One(found) => Named::One(ChosenModel {
                provider: Some(found.provider.clone()),
                model: found.with_level(&level),
            }),
            Matched::None => Named::None,
            Matched::Several(options) => Named::Several(options),
        }
    }

    /// The first fallback model whose provider has not spent its window.
    ///
    /// A fallback naming a model the host does not list is skipped like one
    /// whose window is spent, since running on it would fail the same way and
    /// for a reason the operator wrote down. One naming a model more than one
    /// provider serves is skipped for the same reason, and the log says which
    /// providers it could have meant.
    async fn fallback(&self) -> Option<ChosenModel> {
        let agent = self.options.config.get().agent;
        for named in &agent.fallback {
            let resolved = match self.resolve(named) {
                Named::One(found) => found,
                Named::None => {
                    self.options.log.warn(
                        "a fallback names a model no provider here serves",
                        &fields([("model", LogValue::from(named.as_str()))]),
                    );
                    continue;
                }
                Named::Several(options) => {
                    let served = options.join(", ");
                    self.options.log.warn(
                        "a fallback names a model more than one provider serves",
                        &fields([
                            ("model", LogValue::from(named.as_str())),
                            ("served", LogValue::from(served.as_str())),
                        ]),
                    );
                    continue;
                }
            };
            let provider = resolved
                .provider
                .clone()
                .unwrap_or_else(|| agent.provider.clone());
            if self.unavailable(&provider).await.is_none() {
                return Some(resolved);
            }
        }
        None
    }

    /// Refuses a start, saying why in the log as well as to whoever asked.
    fn refused(&self, reason: String) -> StartOutcome {
        self.options.log.debug(
            "refused to start a session",
            &fields([("reason", LogValue::from(reason.as_str()))]),
        );
        StartOutcome::Refused { reason }
    }

    fn next_id(&self) -> String {
        match &self.options.make_id {
            Some(make) => make(),
            None => session_token(TOKEN_LENGTH),
        }
    }

    /// Waits for a start slot before any admission capacity is reserved.
    async fn pace_start(&self) {
        self.options.start_pacer.pace().await;
    }

    #[expect(
        clippy::too_many_lines,
        reason = "one arm per step, in the order the original refuses and reserves"
    )]
    async fn launch(
        &self,
        id: String,
        message: IncomingMessage,
        kind: ThreadKind,
        model: Option<String>,
    ) -> StartOutcome {
        // The opening message may name the model, because by the time there
        // is a thread to type `!model` in, the session has already started on
        // another. Read before the window is checked: which provider this
        // runs on decides whose window matters, and another provider's being
        // spent is not a reason to refuse work this one can do.
        let mut asked = select_model(&message.content);
        if asked.value.is_none() {
            asked.value = model;
        }
        // A name that matches nothing is refused here rather than dropped, so
        // the person is told the model was not found instead of finding out
        // from a turn that fails at the provider after a sandbox has started.
        // A name more than one provider serves is refused too, but as a name
        // to finish writing rather than one that does not exist.
        let mut chosen = match asked.value.as_deref() {
            None => None,
            Some(value) => match self.resolve(value) {
                Named::One(found) => Some(found),
                Named::None => {
                    return self.refused(format!(
                        "no provider here serves a model called `{value}`; say `!model` to see \
                         what does"
                    ));
                }
                Named::Several(options) => {
                    return self.refused(format!(
                        "more than one provider serves `{value}`: {}; name one as \
                         `provider/model`",
                        options.join(", ")
                    ));
                }
            },
        };
        // The subagents' model is refused the same way, and resolved now so
        // the agents a session starts are never handed a name nobody serves.
        let subagent = match asked.subagent.as_deref() {
            None => None,
            Some(value) => match self.resolve(value) {
                Named::One(found) => Some(format!(
                    "{}/{}",
                    found.provider.unwrap_or_default(),
                    found.model
                )),
                Named::None => {
                    return self.refused(format!(
                        "no provider here serves a subagent model called `{value}`; say \
                         `!model` to see what does"
                    ));
                }
                Named::Several(options) => {
                    return self.refused(format!(
                        "more than one provider serves `{value}`: {}; name the subagent model \
                         as `provider/model`",
                        options.join(", ")
                    ));
                }
            },
        };
        let default_provider = self.options.config.get().agent.provider;

        // Before anything is reserved or created, so a window that is already
        // spent does not open a thread and start a sandbox only to fail on
        // its first turn.
        let provider_for_window = chosen
            .as_ref()
            .and_then(|chosen| chosen.provider.clone())
            .unwrap_or_else(|| default_provider.clone());
        let mut fell_back = None;
        if let Some(spent) = self.unavailable(&provider_for_window).await {
            let Some(fallback) = self.fallback().await else {
                return self.refused(spent);
            };
            let named = match &fallback.provider {
                Some(provider) => format!("{provider}/{}", fallback.model),
                None => fallback.model.clone(),
            };
            self.options.log.info(
                "the provider's usage window is spent, so the session starts on a fallback",
                &fields([
                    ("spent", LogValue::from(provider_for_window.as_str())),
                    ("model", LogValue::from(named.as_str())),
                ]),
            );
            fell_back = Some(format!(
                "`{provider_for_window}` has spent its usage window, so this session runs on \
                 `{named}` instead"
            ));
            chosen = Some(fallback);
        }

        if self.options.scheduler.reserve_session().is_none() {
            return self.refused(self.options.scheduler.session_refused_reason());
        }

        let live = self.options.config.get();
        let budget = parse_size(&live.sandbox.disk).unwrap_or(0);
        let pair = match self.options.storage.place(&live, budget) {
            Ok(pair) => pair,
            Err(reason) => {
                self.options.scheduler.release_session();
                return self.refused(reason);
            }
        };

        let mut project = own_project(&message.content, &pair.project_root, &id);
        project.prompt = asked.prompt;

        self.options.log.debug(
            "starting a session",
            &fields([
                ("session", LogValue::from(id.as_str())),
                ("project", LogValue::from(project.name.as_str())),
                (
                    "provider",
                    LogValue::from(
                        chosen
                            .as_ref()
                            .and_then(|chosen| chosen.provider.as_deref())
                            .unwrap_or(&default_provider),
                    ),
                ),
                (
                    "model",
                    LogValue::from(chosen.as_ref().map_or("", |chosen| chosen.model.as_str())),
                ),
                ("root", LogValue::from(pair.state_dir.as_str())),
                ("project_root", LogValue::from(pair.project_root.as_str())),
                ("primary", LogValue::from(pair.primary)),
            ]),
        );

        // Refused before anything is created, so a project only ever has one
        // agent writing to it. Two would be editing one working tree with
        // neither able to see the other's changes.
        if let Some(busy) = self
            .sessions()
            .into_iter()
            .find(|other| other.project().path == project.path)
        {
            self.options.scheduler.release_session();
            return self.refused(format!(
                "{} already has a live session ({}); continue there, or stop it first",
                project.name,
                busy.id()
            ));
        }

        let state_dir = Path::new(&pair.state_dir).join(&id).display().to_string();

        // The agent stores its own state under a home inside the session's
        // state directory, so it is writable under a mapped user id.
        let home = Path::new(&state_dir).join("home");
        let project_existed = Path::new(&project.path).exists();
        let thread = match std::fs::create_dir_all(&home)
            .map_err(|error| error.to_string())
            .and_then(|()| {
                ensure_project_directory(&project, &pair.project_root)
                    .map_err(|error| error.to_string())
            }) {
            Err(error) => Err(error),
            Ok(()) => match kind {
                ThreadKind::Created => {
                    Arc::clone(&self.shared.threads)
                        .create(message.clone(), thread_name(&project.prompt))
                        .await
                }
                ThreadKind::Opened => {
                    let name = thread_name(&project.prompt);
                    Arc::clone(&self.shared.threads)
                        .open(
                            name.clone(),
                            opened_from_interface(
                                &Starter {
                                    id: &message.author_id,
                                    name: message.author_name.as_deref(),
                                },
                                &name,
                                self.shared.public_url.as_deref(),
                                &id,
                            ),
                        )
                        .await
                }
            },
        };
        let thread = match thread {
            Err(error) => {
                // No thread means no session and, deliberately, no sandbox:
                // starting one would leave an agent running that nobody could
                // see or stop.
                self.options.scheduler.release_session();
                let _ = std::fs::remove_dir_all(&state_dir);
                let _ = std::fs::remove_dir_all(record_dir(&state_dir));
                if project.name == id && !project_existed {
                    let _ = std::fs::remove_dir(&project.path);
                }
                return self.refused(format!("no session was started: {error}"));
            }
            Ok(thread) => thread,
        };

        let transcript = Transcript::new(
            std::path::Path::new(&prepare_record_dir(&state_dir)).join(TRANSCRIPT_FILENAME),
            Some(self.shared.log.clone()),
        );
        let event_log = EventLog::new(
            Box::new(RealFiles::new(record_dir(&state_dir))),
            Some(self.shared.log.clone()),
        );
        let fan_out = Arc::new(
            ViewFanOut::with_recorder(
                self.shared.log.clone(),
                DEFAULT_TRANSCRIPT_LIMIT,
                Some(Arc::new(transcript)),
            )
            .with_event_log(event_log),
        );
        fan_out
            .clone()
            .attach(Arc::clone(&thread.view) as Arc<dyn SessionView>)
            .await;
        if let Some(fell_back) = fell_back {
            fan_out
                .send(SessionEvent::Notice {
                    text: warning_line(&fell_back),
                    level: NoticeLevel::Warning,
                    card: None,
                })
                .await;
        }
        self.state
            .views
            .lock()
            .expect("the views map lock")
            .insert(id.clone(), Arc::clone(&fan_out));

        let session = SessionHandle::spawn(SessionOptions {
            id: id.clone(),
            project: project.clone(),
            chosen: chosen.clone(),
            subagent: subagent.clone(),
            state_dir: state_dir.clone(),
            deployment: self.shared.deployment.clone(),
            views: self.scrubber_for(&id, &fan_out),
            launcher: Arc::clone(&self.shared.launcher),
            scheduler: Arc::clone(&self.shared.scheduler),
            config: self.options.config.get(),
            log: self.shared.log.clone(),
            timers: None,
            owner_id: message.author_id.clone(),
            owner_name: message.author_name.clone(),
            start_turn: None,
            open_pull_request: Some(daemon_open_pull_request()),
            github_api: github_api_of(&self.options.config.get()),
            thread_id: Some(thread.id.clone()),
            guild_id: self.shared.guild_id.lock().expect("the guild lock").clone(),
            public_url: self.shared.public_url.clone(),
            catalog: self.shared.catalog.clone(),
            delegate_base_url: self.shared.delegate_base_url.clone(),
            unavailable: self.shared.unavailable.clone(),
            spent_accounts: self.shared.spent_accounts.clone(),
            provider429: self.shared.provider429.clone(),
            operator_ids: self.shared.operator_ids.clone(),
            guest_ids: Vec::new(),
            on_guests_changed: Some(on_guests_changed(&self.shared.registry, &thread.id)),
            on_model_changed: Some(on_model_changed(&self.shared.registry, &thread.id)),
            memory: self.shared.memory.clone(),
            node_name: self.shared.node_name.clone(),
            fetch_attachment: None,
            allowed_attachment_hosts: Arc::new(
                self.options
                    .config
                    .get()
                    .limits
                    .allowed_attachment_hosts
                    .clone(),
            ),
            fetch_http: None,
            describe_images: self.shared.describe_images.clone(),
            draw_image: self.shared.draw_image.clone(),
            speak_text: self.shared.speak_text.clone(),
            fetch_linked: self.shared.fetch_linked.clone(),
            resume: false,
            on_ended: on_ended(
                Arc::clone(&self.state),
                Arc::clone(&self.shared.registry),
                Arc::clone(&self.shared.threads),
                self.shared.log.clone(),
                thread.id.clone(),
                id.clone(),
            ),
        });

        self.state
            .by_thread
            .lock()
            .expect("the thread map lock")
            .insert(thread.id.clone(), session.clone());
        self.options
            .registry
            .lock()
            .expect("the registry lock")
            .remember(ThreadRecord {
                thread_id: thread.id.clone(),
                session_id: id.clone(),
                state_dir,
                project_name: project.name.clone(),
                project_path: project.path.clone(),
                owner_id: message.author_id.clone(),
                guests: Vec::new(),
                provider: chosen.as_ref().and_then(|chosen| chosen.provider.clone()),
                model: chosen.as_ref().map(|chosen| chosen.model.clone()),
                subagent: subagent.clone(),
                stopped: false,
                updated_at: self.now_ms(),
            });

        let mut first = message.clone();
        first.content = project.prompt;
        session.start(first).await;
        StartOutcome::Started { session }
    }

    /// Answers `!ls`, `!cat`, `!file` or `!pwd` in a thread with no live
    /// session, from its project on disk, and says whether it did.
    ///
    /// Reading the project needs nothing running, so the session is not
    /// woken for it: no sandbox starts, no slot is taken, and a drain does
    /// not refuse it. It is open to whoever may wake the thread, as it is in
    /// a live session, and what it posts is scrubbed of the secrets that
    /// session would scrub. A file holding one is not posted at all.
    pub async fn read_without_session(&self, thread_id: &str, message: &IncomingMessage) -> bool {
        let content = message.content.trim();
        let (word, rest) = content
            .split_once(char::is_whitespace)
            .map_or((content, ""), |(word, rest)| (word, rest.trim()));
        if !crate::session::reading::READ_COMMANDS.contains(&word) {
            return false;
        }
        let record = self
            .options
            .registry
            .lock()
            .expect("the registry lock")
            .get(thread_id)
            .filter(|record| !record.stopped)
            .cloned();
        let Some(record) = record else {
            return false;
        };
        if !self.may_wake(&record, &message.author_id) {
            return false;
        }
        let Some(view) = Arc::clone(&self.options.threads)
            .port_for(thread_id.to_owned())
            .await
        else {
            return false;
        };
        let project = crate::session::reading::Project {
            name: &record.project_name,
            path: &record.project_path,
        };
        let limit = self.options.config.get().output.max_upload_bytes;
        let Some(answer) = crate::session::reading::answer(word, rest, &project, limit) else {
            return false;
        };
        let secrets = self.secrets_for(&record.session_id);
        let reply = |text: String| SessionEvent::Reply {
            text,
            command: content.to_owned(),
            card: None,
        };
        let event = match answer {
            ReadAnswer::Say(text) => reply(text),
            ReadAnswer::Upload { name, bytes, .. } if contains_secret(&bytes, &secrets) => {
                // The size, not the name, since a name can carry the secret
                // too and the log is not scrubbed.
                self.options.log.warn(
                    "an upload held a secret and was not posted",
                    &fields([("bytes", LogValue::from(bytes.len()))]),
                );
                reply(format!(
                    "`{}` was not posted, because it holds a secret that is not to be posted",
                    inert(&name)
                ))
            }
            ReadAnswer::Upload {
                name,
                bytes,
                caption,
            } => SessionEvent::Upload {
                name,
                bytes,
                caption,
            },
        };
        if let Err(error) = view.observe(&redact_event(event, &secrets)).await {
            self.options.log.warn(
                "a read for a thread with no live session could not be posted",
                &fields([
                    ("thread", LogValue::from(thread_id)),
                    ("detail", LogValue::from(error.to_string())),
                ]),
            );
        }
        true
    }

    /// Restarts a thread's session, continuing the agent conversation.
    ///
    /// A daemon restart ends every sandbox, but the agent's history lives in
    /// the session state directory, so a thread can be picked up where it
    /// stopped rather than being told it is over.
    ///
    /// The resume mirrors the launch step for step, with the stored record in
    /// place of the opening message's choices. It is paced like a new start
    /// before it takes an admission slot, so waking a thread obeys the same
    /// start rate as starting one.
    #[expect(
        clippy::too_many_lines,
        reason = "the resume is one linear sequence; splitting it would hide the order"
    )]
    pub async fn resume(&self, thread_id: &str, message: IncomingMessage) -> StartOutcome {
        self.pace_start().await;
        let Some(_claim) = self.claim_thread(thread_id) else {
            return self.refused("this thread is already being reopened or cleaned up".to_owned());
        };
        let record = self
            .options
            .registry
            .lock()
            .expect("the registry lock")
            .get(thread_id)
            .filter(|record| !record.stopped)
            .cloned();
        let Some(record) = record else {
            return self.refused("this thread is not one of mine to resume".to_owned());
        };
        // Waking a session gives it a sandbox and a slot, and tells the thread
        // it is back, so it is the same invitation taking part in it is. A
        // live session asks this itself, but only once all of that is done.
        if !self.may_wake(&record, &message.author_id) {
            return self.refused(format!(
                "<@{}> has not invited you to this thread; they can with `!allow`",
                record.owner_id
            ));
        }
        if self
            .state
            .by_thread
            .lock()
            .expect("the thread map lock")
            .contains_key(thread_id)
        {
            return self.refused("this thread already has a live session".to_owned());
        }

        if let Some(busy) = self
            .sessions()
            .into_iter()
            .find(|other| other.project().path == record.project_path)
        {
            return self.refused(format!(
                "{} already has a live session ({}); continue there, or stop it first",
                record.project_name,
                busy.id()
            ));
        }

        let (pair, resolved_project) = match self.options.storage.validate_record(&record) {
            Ok(validated) => validated,
            Err(reason) => {
                return self.refused(format!("cannot resume {}: {reason}", record.session_id));
            }
        };

        if self.options.storage.has_storage() {
            if let Err(reason) = self.options.storage.pair_available(pair) {
                return self.refused(format!(
                    "cannot resume {}: its state directory {} is on the unavailable root {}: \
                     {reason}",
                    record.session_id, record.state_dir, pair.state_dir
                ));
            }
            if record.project_name != record.session_id
                && let Some(project_pair) =
                    self.options.storage.pair_for_project(&record.project_path)
                && project_pair != pair
                && let Err(reason) = self.options.storage.pair_available(project_pair)
            {
                return self.refused(format!(
                    "cannot resume {}: its project {} is on the unavailable root {}: {reason}",
                    record.session_id, record.project_path, project_pair.project_root
                ));
            }
        }

        let provider_for_window = record
            .provider
            .clone()
            .unwrap_or_else(|| self.options.config.get().agent.provider.clone());
        if let Some(spent) = self.options.spent_accounts.is_spent(&provider_for_window) {
            return self.refused(spent);
        }

        if self.options.scheduler.reserve_session().is_none() {
            return self.refused(self.options.scheduler.session_refused_reason());
        }

        let Some(view) = Arc::clone(&self.options.threads)
            .port_for(thread_id.to_owned())
            .await
        else {
            self.options.scheduler.release_session();
            return self.refused("this thread could not be reopened".to_owned());
        };

        let transcript = Transcript::new(
            std::path::Path::new(&prepare_record_dir(&record.state_dir)).join(TRANSCRIPT_FILENAME),
            Some(self.shared.log.clone()),
        );
        let stored = transcript.read();
        let event_log = EventLog::new(
            Box::new(RealFiles::new(record_dir(&record.state_dir))),
            Some(self.shared.log.clone()),
        );
        let fan_out = Arc::new(
            ViewFanOut::with_recorder(
                self.shared.log.clone(),
                DEFAULT_TRANSCRIPT_LIMIT,
                Some(Arc::new(transcript)),
            )
            .with_event_log(event_log),
        );

        // The thread is attached while the record is still empty, because it
        // is the surface that produced this history and already shows it.
        // Restoring first would post the whole conversation back into it.
        fan_out.clone().attach(view).await;
        fan_out.restore(
            &stored
                .entries
                .iter()
                .map(|held| Held {
                    turn: held.turn,
                    at: held.at,
                    entry: held.entry.clone(),
                })
                .collect::<Vec<_>>(),
            stored.dropped,
        );
        self.state
            .views
            .lock()
            .expect("the views map lock")
            .insert(record.session_id.clone(), Arc::clone(&fan_out));

        // Back on the model it was working with, rather than the configured
        // one, unless the configuration no longer names its provider. The
        // agent refuses to start on a provider it is not given, so every resume
        // would end the same way, with nothing left in the thread to change it.
        let gone = record.provider.clone().filter(|provider| {
            !self
                .options
                .config
                .get()
                .agent
                .providers
                .contains_key(provider)
        });
        let chosen = record
            .model
            .as_ref()
            .filter(|_| gone.is_none())
            .map(|model| ChosenModel {
                provider: record.provider.clone(),
                model: model.clone(),
            });
        if let Some(gone) = &gone {
            self.options.log.warn(
                "a resumed thread ran on a provider the configuration no longer names, so it \
                 continues on the configured model",
                &fields([
                    ("thread", LogValue::from(thread_id)),
                    ("provider", LogValue::from(gone.as_str())),
                ]),
            );
            fan_out
                .send(SessionEvent::Notice {
                    text: warning_line(&format!(
                        "`{gone}`, which this thread ran on, is no longer in the configuration, \
                         so it continues on the configured model"
                    )),
                    level: NoticeLevel::Warning,
                    card: None,
                })
                .await;
        }
        let session = SessionHandle::spawn(SessionOptions {
            id: record.session_id.clone(),
            project: ProjectSelection {
                name: record.project_name.clone(),
                path: resolved_project.unwrap_or_else(|| record.project_path.clone()),
                prompt: message.content.clone(),
            },
            chosen,
            subagent: record.subagent.clone(),
            state_dir: record.state_dir.clone(),
            deployment: self.shared.deployment.clone(),
            views: self.scrubber_for(&record.session_id, &fan_out),
            launcher: Arc::clone(&self.shared.launcher),
            scheduler: Arc::clone(&self.shared.scheduler),
            config: self.options.config.get(),
            log: self.shared.log.clone(),
            timers: None,
            owner_id: record.owner_id.clone(),
            owner_name: None,
            start_turn: Some(fan_out.current_turn()),
            open_pull_request: Some(daemon_open_pull_request()),
            github_api: github_api_of(&self.options.config.get()),
            thread_id: Some(record.thread_id.clone()),
            guild_id: self.shared.guild_id.lock().expect("the guild lock").clone(),
            public_url: self.shared.public_url.clone(),
            catalog: self.shared.catalog.clone(),
            delegate_base_url: self.shared.delegate_base_url.clone(),
            unavailable: self.shared.unavailable.clone(),
            spent_accounts: self.shared.spent_accounts.clone(),
            provider429: self.shared.provider429.clone(),
            operator_ids: self.shared.operator_ids.clone(),
            guest_ids: record.guests.clone(),
            on_guests_changed: Some(on_guests_changed(&self.shared.registry, thread_id)),
            // A thread that has been resumed can still be moved to another
            // model, and that has to be kept the same way a first run's is,
            // or the move lasts only until the next restart.
            on_model_changed: Some(on_model_changed(&self.shared.registry, thread_id)),
            memory: self.shared.memory.clone(),
            node_name: self.shared.node_name.clone(),
            fetch_attachment: None,
            allowed_attachment_hosts: Arc::new(
                self.options
                    .config
                    .get()
                    .limits
                    .allowed_attachment_hosts
                    .clone(),
            ),
            fetch_http: None,
            describe_images: self.shared.describe_images.clone(),
            draw_image: self.shared.draw_image.clone(),
            speak_text: self.shared.speak_text.clone(),
            fetch_linked: self.shared.fetch_linked.clone(),
            resume: true,
            on_ended: on_ended(
                Arc::clone(&self.state),
                Arc::clone(&self.shared.registry),
                Arc::clone(&self.shared.threads),
                self.shared.log.clone(),
                thread_id.to_owned(),
                record.session_id.clone(),
            ),
        });

        self.state
            .by_thread
            .lock()
            .expect("the thread map lock")
            .insert(thread_id.to_owned(), session.clone());
        let mut updated = record.clone();
        updated.updated_at = self.now_ms();
        if gone.is_some() {
            updated.provider = None;
            updated.model = None;
        }
        self.options
            .registry
            .lock()
            .expect("the registry lock")
            .remember(updated);
        session.start(message).await;
        StartOutcome::Started { session }
    }

    fn now_ms(&self) -> i64 {
        match &self.options.now {
            Some(now) => now(),
            None => now_ms(),
        }
    }

    /// What must not reach a channel, a transcript, or the interface.
    ///
    /// The configured secrets, plus the operator's house rules: those are
    /// handed to the agent as a file it can read, so a session reading its
    /// own prompt back would otherwise report them.
    ///
    /// Read from the configuration in force rather than from a list gathered
    /// at startup, so a credential rotated in the file is redacted from the
    /// next session's output. A session already running keeps the list it was
    /// given, so a value it might still print is still scrubbed.
    fn reported_secrets(&self) -> Vec<String> {
        let config = self.options.config.get();
        let secrets = secret_values(&config);
        match house_rules_text(config.agent.rules_path.as_deref()) {
            None => secrets,
            Some(rules) => {
                let mut all = secrets;
                all.push(rules);
                all
            }
        }
    }

    /// Attaches a view to a live session and shows it what it missed.
    pub async fn attach_view(
        &self,
        session_id: &str,
        view: Arc<dyn SessionView>,
    ) -> Option<Attached> {
        let fan_out = self
            .state
            .views
            .lock()
            .expect("the views map lock")
            .get(session_id)
            .cloned()?;
        Some(fan_out.attach(view).await)
    }

    /// The thread a session belongs to, whether it is running or only
    /// remembered.
    ///
    /// A surface uses it to link back to the conversation, where the same
    /// session is also being shown.
    pub fn thread_id_for(&self, session_id: &str) -> Option<String> {
        for (thread_id, session) in self
            .state
            .by_thread
            .lock()
            .expect("the thread map lock")
            .iter()
        {
            if session.id() == session_id {
                return Some(thread_id.clone());
            }
        }
        self.options
            .registry
            .lock()
            .expect("the registry lock")
            .all()
            .into_iter()
            .find(|record| record.session_id == session_id && !record.stopped)
            .map(|record| record.thread_id)
    }

    /// Reconciles a withdrawn message, live session or not.
    ///
    /// A live session is told, so the agent stops acting on what was taken
    /// back. One that has ended is not restarted for it: its record is
    /// reconciled where it lies, which is the whole of what is left to do.
    pub async fn withdraw(&self, message_id: &str, thread_id: &str) -> bool {
        if let Some(live) = self.for_thread(thread_id) {
            return live.withdraw(message_id.to_owned()).await;
        }
        let record = self
            .options
            .registry
            .lock()
            .expect("the registry lock")
            .get(thread_id)
            .filter(|record| !record.stopped)
            .cloned();
        let Some(record) = record else { return false };
        let fan_out = self
            .state
            .views
            .lock()
            .expect("the views map lock")
            .get(&record.session_id)
            .cloned();
        let state_dir = record.state_dir.clone();
        let record_dir = record_dir(&state_dir);
        let result = match fan_out {
            Some(fan_out) => {
                fan_out.withdraw(message_id, || withdraw_from_record(&state_dir, message_id))
            }
            None => EventLog::new(
                Box::new(RealFiles::new(&record_dir)),
                Some(self.shared.log.clone()),
            )
            .withdraw(message_id, || withdraw_from_record(&state_dir, message_id)),
        };
        match result {
            Ok(said) => said.is_some(),
            Err(error) => {
                self.options.log.warn(
                    "a withdrawal from an ended session's record could not be made",
                    &fields([("detail", LogValue::from(error.to_string()))]),
                );
                false
            }
        }
    }

    /// Delivers a message to the session bound to its thread.
    pub async fn deliver(&self, thread_id: &str, message: IncomingMessage) -> bool {
        let Some(session) = self.for_thread(thread_id) else {
            return false;
        };
        session.handle(message).await;
        true
    }

    /// Delivers a message to a session by its own identifier.
    ///
    /// The interface knows sessions, not threads: a thread is one of the
    /// surfaces showing a session, and the browser never sees it. Writing to
    /// a session that has stopped resumes it, which is what sending to it is
    /// asking for.
    ///
    /// Only somebody who may take part can wake one. A live session judges
    /// that itself, but by then a stopped one has already been given a sandbox
    /// and its owner's thread has been told it is back.
    pub async fn deliver_to_session(&self, session_id: &str, message: IncomingMessage) -> Delivery {
        if let Some(session) = self.for_session(session_id) {
            session.handle(message).await;
            return Delivery::Sent;
        }

        let Some(record) = self
            .resumable()
            .into_iter()
            .find(|candidate| candidate.session_id == session_id)
        else {
            return Delivery::NoSuchSession;
        };
        if !self.may_wake(&record, &message.author_id) {
            return Delivery::NotInvited;
        }
        if self.resume(&record.thread_id, message).await.is_started() {
            Delivery::Sent
        } else {
            Delivery::NoSuchSession
        }
    }

    /// Whether an account may wake a stopped session: its owner, somebody
    /// they invited, or an operator.
    fn may_wake(&self, record: &ThreadRecord, author: &str) -> bool {
        author == record.owner_id
            || record.guests.iter().any(|guest| guest == author)
            || self
                .shared
                .operator_ids
                .iter()
                .any(|operator| operator == author)
    }

    /// Everything to scrub from what `session_id` wrote, shown other than
    /// through its reports: what its reports are scrubbed of, the tokens it
    /// came to hold included, or for a session not running, the configured
    /// secrets and the house rules.
    pub fn secrets_for(&self, session_id: &str) -> Vec<String> {
        self.state
            .scrubbers
            .lock()
            .expect("the scrubbers lock")
            .get(session_id)
            .map_or_else(|| self.reported_secrets(), |door| door.secrets())
    }

    /// The scrubbing door a session reports through, kept for
    /// [`Self::secrets_for`] while it runs.
    fn scrubber_for(&self, session_id: &str, fan_out: &Arc<ViewFanOut>) -> Arc<Redacting> {
        let door = Arc::new(Redacting::new(Arc::clone(fan_out), self.reported_secrets()));
        self.state
            .scrubbers
            .lock()
            .expect("the scrubbers lock")
            .insert(session_id.to_owned(), Arc::clone(&door));
        door
    }

    /// Ends the session bound to a thread, if any.
    pub async fn end_thread(&self, thread_id: &str, reason: EndReason) {
        if let Some(session) = self.for_thread(thread_id) {
            session.stop(reason).await;
        }
    }

    /// Ends every live session, for shutdown.
    pub async fn shutdown(&self) {
        for session in self.sessions() {
            session.stop(EndReason::Shutdown).await;
        }
        self.state
            .by_thread
            .lock()
            .expect("the thread map lock")
            .clear();
    }

    /// True when a thread has a dormant session that was not deliberately stopped.
    pub fn can_resume(&self, thread_id: &str) -> bool {
        !self
            .state
            .by_thread
            .lock()
            .expect("the thread map lock")
            .contains_key(thread_id)
            && self
                .options
                .registry
                .lock()
                .expect("the registry lock")
                .get(thread_id)
                .is_some_and(|record| !record.stopped)
    }

    /// Where a session this daemon knows keeps its state, running or not.
    pub fn state_dir_of(&self, session_id: &str) -> Option<String> {
        self.options
            .registry
            .lock()
            .expect("the registry lock")
            .all()
            .into_iter()
            .find(|record| record.session_id == session_id && !record.stopped)
            .map(|record| record.state_dir)
    }

    /// Sessions that are not running but could be picked up again.
    ///
    /// A session that idled out is not over: the agent's history outlives its
    /// sandbox, so it is listed rather than forgotten.
    pub fn resumable(&self) -> Vec<ThreadRecord> {
        let live = self.state.by_thread.lock().expect("the thread map lock");
        self.options
            .registry
            .lock()
            .expect("the registry lock")
            .all()
            .into_iter()
            .filter(|record| !record.stopped && !live.contains_key(&record.thread_id))
            .collect()
    }
}

/// Which of the two ways a thread comes into being.
enum ThreadKind {
    /// Hung on the message that asked for the session.
    Created,
    /// Opened with a post of its own, for a session nobody typed to.
    Opened,
}

/// What became of a message sent to a session by its identifier.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Delivery {
    /// The session has it.
    Sent,
    /// There is no such session, or it could not be woken.
    NoSuchSession,
    /// The session is stopped and the sender may not wake it.
    NotInvited,
}

/// A request to start a session with no message to hang it on.
pub struct DetachedRequest {
    /// What to ask it first.
    pub prompt: String,
    /// Whose session it is.
    pub owner_id: String,
    /// What to call them, when the service said.
    pub owner_name: Option<String>,
}

/// Keeps the model a session moved to, so a restart comes back on it.
fn on_model_changed(registry: &Arc<Mutex<ThreadRegistry>>, thread_id: &str) -> OnModelChanged {
    let registry = Arc::clone(registry);
    let thread_id = thread_id.to_owned();
    Arc::new(move |provider: &str, model: &str| {
        let mut registry = registry.lock().expect("the registry lock");
        if let Some(current) = registry.get(&thread_id) {
            let mut updated = current.clone();
            updated.provider = Some(provider.to_owned());
            updated.model = Some(model.to_owned());
            registry.remember(updated);
        }
    })
}

/// Keeps the guest list, so a restart does not silently withdraw access.
fn on_guests_changed(registry: &Arc<Mutex<ThreadRegistry>>, thread_id: &str) -> OnGuestsChanged {
    let registry = Arc::clone(registry);
    let thread_id = thread_id.to_owned();
    Arc::new(move |guests: &[String]| {
        let mut registry = registry.lock().expect("the registry lock");
        if let Some(current) = registry.get(&thread_id) {
            let mut updated = current.clone();
            updated.guests = guests.to_vec();
            registry.remember(updated);
        }
    })
}

/// Lets go of a session that has ended.
///
/// A deliberate stop makes the thread non-resumable but keeps its durable
/// record for retention. Everything else, including a crash, an idle timeout,
/// and a daemon restart, leaves the thread resumable.
fn on_ended(
    state: Arc<ManagerState>,
    registry: Arc<Mutex<ThreadRegistry>>,
    threads: Arc<dyn ThreadFactory>,
    log: Logger,
    thread_id: String,
    session_id: String,
) -> OnEnded {
    Arc::new(move |reason| {
        state
            .by_thread
            .lock()
            .expect("the thread map lock")
            .remove(&thread_id);
        state
            .ended_threads
            .lock()
            .expect("the ended set lock")
            .insert(thread_id.clone());
        state
            .views
            .lock()
            .expect("the views map lock")
            .remove(&session_id);
        state
            .scrubbers
            .lock()
            .expect("the scrubbers lock")
            .remove(&session_id);
        if reason == EndReason::Stopped {
            let mut registry = registry.lock().expect("the registry lock");
            if let Some(current) = registry.get(&thread_id) {
                let mut stopped = current.clone();
                stopped.stopped = true;
                registry.remember(stopped);
            }
        }
        threads.release(&thread_id);
        log.info(
            "session removed from the registry",
            &fields([
                ("session", LogValue::from(session_id.as_str())),
                ("reason", LogValue::from(reason_name(reason))),
            ]),
        );
    })
}

/// What a session's ending carries into the manager.
pub type OnEnded = Arc<dyn Fn(EndReason) + Send + Sync>;

/// The name an end reason is written with, for the log.
fn reason_name(reason: EndReason) -> &'static str {
    match reason {
        EndReason::Stopped => "stopped",
        EndReason::Unresponsive => "unresponsive",
        EndReason::Idle => "idle",
        EndReason::Crashed => "crashed",
        EndReason::ResourceLimit => "resource limit",
        EndReason::StartupFailed => "startup failed",
        EndReason::Shutdown => "shutdown",
        EndReason::ThreadArchived => "thread archived",
        EndReason::ProtocolViolation => "protocol violation",
    }
}

/// The API a session's App token is minted through, pointed at the
/// configured forge, or none when there is no forge to mint from.
///
/// The App mechanism is GitHub's, so a Forgejo forge never has one to mint;
/// the closure is handed over all the same, since a session that finds no
/// App asks it for nothing.
fn github_api_of(config: &Config) -> Option<pr::Api> {
    config.forge.as_ref().map(|forge| pr::api_for(forge))
}

/// The pull request opener a session is given: the daemon's own route.
fn daemon_open_pull_request() -> OpenPullRequest {
    Arc::new(move |request: pr::Request| {
        Box::pin(async move {
            let run: pr::Run = Arc::new(pr::run_command);
            let api: pr::Api = pr::api_for(&request.forge);
            let sleep: pr::Sleep = Arc::new(pr::pause);
            pr::open_pull_request(&request, &run, &api, &sleep).await
        })
    })
}

/// Who started a session from the interface, as the channel is shown them.
struct Starter<'a> {
    /// Their chat service id.
    id: &'a str,
    /// Their display name, when it is known.
    name: Option<&'a str>,
}

/// What the channel is told when the interface opens a session's thread:
/// who started it, what it is about, and where to follow it in the interface
/// when that is reachable from outside.
///
/// The starter is mentioned, as a picture drawn in the channel is addressed
/// to whoever asked for it. An id the channel cannot mention is shown as
/// their name instead, made inert so it cannot ping or format anything.
fn opened_from_interface(
    starter: &Starter<'_>,
    name: &str,
    public_url: Option<&str>,
    session_id: &str,
) -> String {
    let mentionable =
        !starter.id.is_empty() && starter.id.bytes().all(|byte| byte.is_ascii_digit());
    let who = if mentionable {
        format!("<@{}>", starter.id)
    } else {
        format!("**{}**", inert(starter.name.unwrap_or("someone")).trim())
    };
    let opened = format!("{who} started a session from the interface: {name}");
    match public_url.map(str::trim).filter(|url| !url.is_empty()) {
        Some(url) => format!("{opened}\n{}", transcript_link(url, session_id)),
        None => opened,
    }
}

#[cfg(test)]
mod tests;
