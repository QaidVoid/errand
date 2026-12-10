//! One live session: a sandboxed agent, a project, and the surfaces watching.
//!
//! Everything a session does passes through here, which is why so little of it
//! is decided here. What may be typed and by whom is in `commands`, where a
//! path may point is in `sandbox::paths`, what a message looks like is in
//! `chat::render`. This is the lifecycle: start it, route what arrives, take a
//! turn, and tear it down exactly once.
//!
//! The session owns its state outright in one task, reached only through a
//! command channel; agent callbacks and scheduler wake-ups are signals on the
//! same channel, so nothing but the task itself touches the state.

use std::collections::{BTreeMap, HashSet};
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use futures_util::{Stream, StreamExt};
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};

use crate::admission::scheduler::{QueueEntry, Scheduler, SubmitOutcome, Ticket};
use crate::agent::client::AnswerOutcome;
use crate::agent::client::{AgentClient, AgentHandlers, AgentProcess};
use crate::agent::delegate::{DelegationOutcome, TurnDelegations};
use crate::agent::delegation::Sources;
use crate::agent::protocol::{
    AgentImage, DialogMethod, DialogRequest, ProducedMedia, StreamingBehavior, Usage,
    background_agent_started, background_agents_reported,
};
use crate::agent::requests::{
    DELEGATE_COMMAND, RECALL_COMMAND, delegate_command_contents, recall_command_contents,
};
use crate::chat::chars::{PrefixKey, prefixed};
use crate::chat::render::{
    bytes as byte_count, connection_line, dialog_lines, marker, question_line, tool_line, truncate,
    warning_line,
};
use crate::config::schema::{Config, ForgeConfig, ForgeKind};
use crate::config::size::parse_size;
use crate::log::{LogValue, Logger, fields};
use crate::log::{chained, now_ms};
use crate::memory::handle::Memory;
use crate::net::public_address::{LOOKUP_TIMEOUT, NoAddress, Resolve, public_addresses};
use crate::provider::ask::{Endpoint, HttpSender};
use crate::provider::discover::Catalog;
use crate::provider::images::{Drawn, Endpoint as ImageEndpoint, image_mime};
use crate::provider::speech::{Endpoint as SpeechEndpoint, Spoken};
use crate::sandbox::backend::{Denials, SandboxLaunch, SandboxLaunchError, WORKSPACE_PATH};
use crate::sandbox::broker::grants::{GRANTS_FILENAME, GrantStore};
use crate::sandbox::paths;
use crate::session::attachments::{self, RawAttachment, receive};
use crate::session::commands::{
    ASIDE, asks_for_pull_request, is_addressed_to_bot, is_aside, is_command,
};
use crate::session::delegating::{Delegating, POLL_MS, Reported};
use crate::session::disk::Verdict;
use crate::session::disk::{MIN_CHECK_MS, next_check_ms, tree_bytes, verdict};
use crate::session::event::{
    Card, CardField, Delegated, EndReason, NoticeLevel, ReactionOutcome, SessionEvent,
    SessionUsage, ToolActivity, ToolResult,
};
use crate::session::github::app::SessionToken;
use crate::session::github::{
    FORGE_CREDENTIAL_FILENAME, GH_SHIM_FILENAME, GITCONFIG_FILENAME, TOKEN_VARIABLE,
    forge_credential_contents, forge_gh_shim_contents, gh_shim_contents, git_config_contents,
    git_identity_env,
};
use crate::session::model::ChosenModel;
use crate::session::pr::{self, PullRequestError};
use crate::session::projects::ProjectSelection;
use crate::session::recalling::Recalling;
use crate::session::record::{
    prepare_record_dir, withdraw_from_agent_session, withdraw_from_record,
};
use crate::session::redacted::Redacting;
use crate::session::rules::rules_block;

/// A message as a session sees it, whatever surface it arrived from.
#[derive(Debug, Clone)]
pub struct IncomingMessage {
    /// The message's own id, as the surface names it.
    pub id: String,
    /// Who sent it.
    pub author_id: String,
    /// The channel or thread it was posted in, when the surface named one.
    ///
    /// Where an answer belongs: a question asked in a thread is answered in
    /// that thread, not in the channel the thread hangs off. Empty where
    /// there is no such place, as for a message from the interface.
    pub channel_id: String,
    /// Display name, when the service gave one.
    pub author_name: Option<String>,
    /// What was said, which may be empty when only files were sent.
    pub content: String,
    /// Files it carried, in the order they were attached.
    pub attachments: Vec<RawAttachment>,
    /// Said in the interface rather than in the thread, so the thread holds
    /// no copy of it.
    pub from_interface: bool,
}

/// A length of time in whole milliseconds, as the thread is told it.
fn millis(duration: std::time::Duration) -> i64 {
    i64::try_from(duration.as_millis()).unwrap_or(i64::MAX)
}

/// Which of the session's own timers fired.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionTimer {
    /// Nothing happened for the configured idle span.
    Idle,
    /// The disk budget is due its next measurement.
    Disk,
    /// An interruption's deadline came due.
    AbortDeadline,
    /// The delegation exchange directory is due a look.
    Delegating,
    /// The recall exchange directory is due a look.
    Recalling,
    /// The session's GitHub App token is due to be renewed.
    GithubToken,
}

/// Sets the session's timers, so a test fires deadlines by decision.
pub trait Timers: Send + Sync {
    fn set_timeout(&self, action: SessionTimer, ms: u64) -> u64;
    fn clear_timeout(&self, handle: u64);
}

/// The real timers, firing back into the session's channel.
///
/// A cleared timer's sleep still runs out, so each one checks whether it was
/// cleared before it fires.
pub struct SystemTimers {
    sink: mpsc::Sender<Signal>,
    cleared: Arc<Mutex<HashSet<u64>>>,
}

impl SystemTimers {
    /// Timers that fire into a session's command channel.
    fn new(sink: mpsc::Sender<Signal>) -> Self {
        Self {
            sink,
            cleared: Arc::new(Mutex::new(HashSet::new())),
        }
    }
}

impl Timers for SystemTimers {
    fn set_timeout(&self, action: SessionTimer, ms: u64) -> u64 {
        let sink = self.sink.clone();
        let cleared = Arc::clone(&self.cleared);
        let handle = next_timer_handle();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(ms)).await;
            if cleared
                .lock()
                .expect("the cleared timer set")
                .contains(&handle)
            {
                return;
            }
            let _ = sink
                .send(Signal::Timer {
                    timer: action,
                    handle,
                })
                .await;
        });
        handle
    }

    fn clear_timeout(&self, handle: u64) {
        self.cleared
            .lock()
            .expect("the cleared timer set")
            .insert(handle);
    }
}

fn next_timer_handle() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// Endings a thread is not told about.
///
/// None of them is a failure and none of them is final: the next message
/// picks the session up, and that session says so when it starts.
fn is_quiet_ending(why: EndReason) -> bool {
    matches!(
        why,
        EndReason::Idle | EndReason::Shutdown | EndReason::ThreadArchived
    )
}

/// Tools whose effect is worth showing as a diff.
const EDITING_TOOLS: [&str; 5] = ["edit", "write", "create", "str_replace", "multi_edit"];

/// Largest file diffed. Beyond this the change is summarised, not shown.
const MAX_DIFFABLE_BYTES: u64 = 512 * 1024;

/// Most images and clips a turn posts, and most it may generate before it is
/// stopped. In-flight or failed generation calls may already have incurred
/// cost.
const MAX_MEDIA_PER_TURN: usize = 4;

/// kage's media tools, which title their calls with these names. Only their
/// media, and what the model draws or speaks into a reply, cost a
/// generation: a `read` of a picture returns one too, and must not stop a
/// turn.
const GENERATING_TOOLS: [&str; 4] = [
    "generate_image",
    "edit_image",
    "generate_speech",
    "generate_music",
];

/// Said when a session ends for a limit it could carry on past.
///
/// The agent's history outlives its sandbox, so posting picks the work up on
/// a fresh sandbox, which clears a filled `/tmp` on its own. Said because the
/// ending otherwise reads as final, and the recovery went unnoticed.
const CONTINUE_HINT: &str = "Post here to continue on a fresh sandbox.";

/// Where the agent's recorded session id is kept in the state directory.
const KAGE_SESSION_FILENAME: &str = "kage-session";

/// The most of `kage-session` read back. An id is a few dozen bytes, and the
/// file sits where the agent writes.
const MAX_SESSION_ID_BYTES: u64 = 4 * 1024;

/// Tool outputs kept so a delegation can name one, newest first.
const MAX_REMEMBERED_OUTPUTS: usize = 50;

/// Shortest gap between two progress lines in a thread.
///
/// A batch of children reports far more often than a thread can be edited,
/// and every line costs an edit. Long enough to keep the thread readable,
/// short enough that a reader sees the work moving.
const PROGRESS_INTERVAL_MS: i64 = 15_000;

/// A progress line as a thread shows it: one line, bounded, and marked as
/// tool output.
/// What a dialog may be answered with, each written as it answers it: the
/// options of a select, yes or no for a confirm, and nothing for free text.
fn dialog_choices(request: &DialogRequest) -> Vec<String> {
    match request.method {
        DialogMethod::Select => request.options.clone().unwrap_or_default(),
        DialogMethod::Confirm => vec!["yes".to_owned(), "no".to_owned()],
        DialogMethod::Input | DialogMethod::Editor => Vec::new(),
    }
}

fn progress_line(text: &str) -> String {
    let line = text
        .lines()
        .rev()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or_default();
    if line.is_empty() {
        return String::new();
    }
    // A tool's own words can be a whole page, and a thread line cannot.
    let mut said = line.to_owned();
    if said.chars().count() > 120 {
        said = said.chars().take(120).collect::<String>() + "...";
    }
    // Backticks inside the text would end the inline code span early.
    let said = said.replace('`', "'");
    prefixed(PrefixKey::Tool, &format!("`{said}`"))
}

/// The first line of something said, cut for a thread that wants one line.
fn first_line(text: &str) -> String {
    let line = text.split('\n').next().unwrap_or_default();
    if line.chars().count() > 80 {
        let cut: String = line.chars().take(80).collect();
        format!("{cut}...")
    } else {
        line.to_owned()
    }
}

/// The one line a thread is told when a provider's spend cap is exhausted.
///
/// The detail is the provider's own words, which may carry a reset time. It
/// is trimmed to one line so a provider that answers with a long body cannot
/// flood the thread. The action tells the reader what to do, since retrying
/// this prompt cannot help.
fn quota_spent_line(provider: &str, detail: &str) -> String {
    let reset = detail
        .to_ascii_lowercase()
        .find("reset")
        .map(|at| format!(" {}", first_line(&detail[at..])))
        .unwrap_or_default();
    format!("{provider} has spent its budget, so this prompt cannot run; check billing.{reset}")
}

/// The signal a shell's `128 + n` exit code stands for, when it is one.
///
/// A shell reports a signal death this way, and so does the sandbox, so a
/// code above 128 says the process was killed rather than that it failed.
/// 137 is handled before this, since a kill for a resource limit is the
/// likelier reading of that one.
fn killed_by(code: i64) -> Option<i32> {
    let signal = i32::try_from(code).ok()?.checked_sub(128)?;
    (1..=64).contains(&signal).then_some(signal)
}

/// A signal as a reader has to act on it: its name and its number.
fn signal_name(signal: i32) -> String {
    match nix::sys::signal::Signal::try_from(signal) {
        Ok(named) => format!("{} ({signal})", named.as_str()),
        Err(_) => format!("signal {signal}"),
    }
}

/// What the agent is told of the files attached to a message: where each
/// was saved, and which were sent as pictures it is not shown.
///
/// A picture the model cannot be shown, a HEIC photo say, would otherwise
/// reach the agent as a bare path, with no word of why it was not shown the
/// picture it was sent.
fn attachment_note(taken: &[attachments::Taken]) -> String {
    use std::fmt::Write as _;

    let listed = taken
        .iter()
        .map(|file| file.path.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    let mut note = format!("Files attached to this message, saved in the project at: {listed}");
    let unshown: Vec<&str> = taken
        .iter()
        .filter(|file| {
            file.content_type
                .as_deref()
                .is_some_and(|declared| declared.starts_with("image/"))
                && image_mime(&file.bytes).is_none()
        })
        .map(|file| file.path.as_str())
        .collect();
    if !unshown.is_empty() {
        let _ = write!(
            note,
            "\nSent as pictures but not shown, since they are not PNG, JPEG, GIF or WebP: {}. \
             Open or convert them to look.",
            unshown.join(", ")
        );
    }
    note
}

/// Encodes bytes as base64, as the agent protocol carries an image.
fn encode_base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let block = [
            chunk[0],
            chunk.get(1).copied().unwrap_or(0),
            chunk.get(2).copied().unwrap_or(0),
        ];
        let combined =
            (u32::from(block[0]) << 16) | (u32::from(block[1]) << 8) | u32::from(block[2]);
        out.push(ALPHABET[(combined >> 18) as usize & 0x3f] as char);
        out.push(ALPHABET[(combined >> 12) as usize & 0x3f] as char);
        out.push(if chunk.len() > 1 {
            ALPHABET[(combined >> 6) as usize & 0x3f] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            ALPHABET[combined as usize & 0x3f] as char
        } else {
            '='
        });
    }
    out
}

/// Called when the guest list changes, so it can be persisted.
pub type OnGuestsChanged = Arc<dyn Fn(&[String]) + Send + Sync>;

/// Told when the session moves to another model.
pub type OnModelChanged = Arc<dyn Fn(&str, &str) + Send + Sync>;

/// Why a command or a fetch failed, in words worth posting.
fn reason(error: &dyn std::fmt::Display) -> String {
    error.to_string()
}

/// Maps an agent-visible path to its host path.
pub type HostPathOf = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

/// Stops a sandbox, ending everything the agent started.
pub type StopBox = Arc<dyn Fn() -> Pin<Box<dyn Future<Output = bool> + Send>> + Send + Sync>;

/// What a session needs from the sandbox it runs in.
pub struct RunningBox {
    /// The agent process, driven over the protocol.
    pub process: Arc<dyn AgentProcess>,
    /// Turns a path as the agent sees it into one on this host.
    pub to_host_path: HostPathOf,
    /// Ends the sandbox, reporting whether it went.
    pub stop: StopBox,
}

/// Starts one sandbox. The daemon adapts its backend enum into this.
pub type Launcher = Arc<
    dyn Fn(
            SandboxLaunch,
        ) -> Pin<Box<dyn Future<Output = Result<RunningBox, SandboxLaunchError>> + Send>>
        + Send
        + Sync,
>;

/// Opens a pull request. Injected so a session can be driven without one.
pub type OpenPullRequest = Arc<
    dyn Fn(pr::Request) -> Pin<Box<dyn Future<Output = Result<String, PullRequestError>> + Send>>
        + Send
        + Sync,
>;

/// Why a prompt cannot run yet, or nothing when it can.
pub type Unavailable =
    Arc<dyn Fn(&str) -> Pin<Box<dyn Future<Output = Option<String>> + Send>> + Send + Sync>;

/// One attachment fetch, as a boxed future.
pub type FetchBox =
    Pin<Box<dyn Future<Output = Result<Vec<u8>, Box<dyn std::error::Error + Send + Sync>>> + Send>>;

/// Fetches an attachment up to a byte cap. Injected so tests need no network.
pub type FetchAttachment = Arc<dyn Fn(String, u64) -> FetchBox + Send + Sync>;

/// One chunk of a streamed HTTP body.
pub type FetchChunk = Result<Vec<u8>, String>;

/// What a fetch learns from an HTTP answer, without depending on `reqwest`.
pub struct FetchReply {
    /// The status the service answered with.
    pub status: u16,
    /// The redirect target, when the answer named one.
    pub location: Option<String>,
    /// The body of a successful answer, as chunks as they arrive.
    pub body: Pin<Box<dyn Stream<Item = FetchChunk> + Send>>,
}

impl std::fmt::Debug for FetchReply {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("FetchReply")
            .field("status", &self.status)
            .field("location", &self.location)
            .finish_non_exhaustive()
    }
}

/// Sends one GET and reads the answer. Injected so tests can answer with a
/// redirect without a network, a local server or a real HTTP client.
pub type FetchHttp = Arc<
    dyn Fn(String) -> Pin<Box<dyn Future<Output = Result<FetchReply, String>> + Send>>
        + Send
        + Sync,
>;

/// Describes an attached image, for a session whose model cannot see one.
pub type DescribeImages = Arc<
    dyn Fn(Vec<AgentImage>, String) -> Pin<Box<dyn Future<Output = Result<String, String>> + Send>>
        + Send
        + Sync,
>;

/// Draws a picture with the image model, for `!gen-image`.
///
/// The endpoint is resolved by the caller, which owns the configuration and
/// the catalog the name is read from; this only puts the prompt to it. Its
/// error is words worth posting into a thread.
pub type DrawImage = Arc<
    dyn Fn(ImageEndpoint, String) -> Pin<Box<dyn Future<Output = Result<Drawn, String>> + Send>>
        + Send
        + Sync,
>;

/// Reads a text aloud with the speech model, for `!gen-speech`.
///
/// The endpoint is resolved by the caller, which owns the configuration and
/// the catalog the name is read from; this only puts the text to it. Its
/// error is words worth posting into a thread.
pub type SpeakText = Arc<
    dyn Fn(
            SpeechEndpoint,
            String,
            Option<String>,
            Option<String>,
        ) -> Pin<Box<dyn Future<Output = Result<Spoken, String>> + Send>>
        + Send
        + Sync,
>;

/// Fetches a song the agent's music tool could only link to, for a link
/// the session has checked is on the music provider's host. Its error is
/// words worth posting into a thread.
pub type FetchLinked = Arc<
    dyn Fn(String) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, String>> + Send>> + Send + Sync,
>;

/// Everything the manager gives a session at construction.
pub struct SessionOptions {
    /// This session's own identifier, which also names its sandbox.
    pub id: String,
    /// Which directory it works in.
    pub project: ProjectSelection,
    /// Provider and model this session runs on, when the opening message named
    /// them. Absent leaves the configured pair, which is the ordinary case.
    pub chosen: Option<ChosenModel>,
    /// The model the agents it starts run, as `provider/model` with an
    /// optional `:level`, when the opening message named one. Absent runs
    /// them on the session's own model.
    pub subagent: Option<String>,
    /// Where it keeps what it will outlive the sandbox with.
    pub state_dir: String,
    /// Durable deployment id handed to every sandbox this session starts.
    pub deployment: String,
    /// What the session reports through, with secrets scrubbed at it.
    pub views: Arc<Redacting>,
    /// Starts the sandbox this session runs in.
    pub launcher: Launcher,
    /// Admits this session's turns up to the configured cap.
    pub scheduler: Arc<Scheduler>,
    /// The configuration it runs on.
    pub config: Config,
    /// Where it says what it is doing.
    pub log: Logger,
    /// Injected by tests; the session builds real timers when none is
    /// given.
    pub timers: Option<Arc<dyn Timers>>,
    /// The account that started this session and may control it.
    pub owner_id: String,
    /// The owner's display name, when the service gave one.
    pub owner_name: Option<String>,
    /// The turn a resumed session carries on from.
    pub start_turn: Option<u32>,
    /// Opens a pull request, or none when GitHub is not configured.
    pub open_pull_request: Option<OpenPullRequest>,
    /// Reaches the GitHub API, which a session's App token is minted
    /// through. None where nothing should reach it.
    pub github_api: Option<crate::session::pr::Api>,
    /// The thread this session runs in, for linking back to the conversation.
    pub thread_id: Option<String>,
    /// The guild the thread is in, which a thread link needs.
    pub guild_id: Option<String>,
    /// Where the interface is published, when it is.
    pub public_url: Option<String>,
    /// The provider definitions a launch is given and the models a session
    /// can switch to, shared so a refresh reaches every session.
    pub catalog: Catalog,
    /// Where the provider is reached for a delegated question.
    pub delegate_base_url: Option<String>,
    /// Why nothing can run yet, or none when it can.
    pub unavailable: Option<Unavailable>,
    /// Records a provider as spent when its agent reports a permanent quota
    /// failure, so later starts on it are refused before a sandbox opens.
    pub spent_accounts: crate::provider::usage::SpentAccounts,
    /// Counts provider 429s that reach this node's retry path, for the
    /// heartbeat the head records.
    pub provider429: crate::provider::usage::Provider429Counter,
    /// Accounts that may control any session, not only their own.
    pub operator_ids: Vec<String>,
    /// Accounts the owner has invited to take part in this thread.
    pub guest_ids: Vec<String>,
    /// Called when the guest list changes, so it can be persisted.
    pub on_guests_changed: Option<OnGuestsChanged>,
    /// Told when the session moves to another model, so a restart puts it back
    /// on the one it was working with rather than the configured one.
    pub on_model_changed: Option<OnModelChanged>,
    /// Memory, or none when it is switched off.
    pub memory: Option<Memory>,
    /// The node's name as its head configured it, on a fleet node, so a
    /// session's status can say where it runs.
    pub node_name: Option<crate::node::daemon::NodeName>,
    /// Fetches a file a message carried, or none when nothing can.
    pub fetch_attachment: Option<FetchAttachment>,
    /// Hosts an attachment may be fetched from, compared with the host parsed
    /// out of the URL the chat service supplied.
    pub allowed_attachment_hosts: Arc<Vec<String>>,
    /// Sends one attachment GET. Built from the configuration when none is
    /// given, so tests can answer with a redirect without a network.
    pub fetch_http: Option<FetchHttp>,
    /// Describes an image this session's model cannot see.
    pub describe_images: Option<DescribeImages>,
    /// Draws a picture with the image model, or none when the host cannot.
    pub draw_image: Option<DrawImage>,
    /// Reads a text aloud with the speech model, or none when the host
    /// cannot.
    pub speak_text: Option<SpeakText>,
    /// Fetches a song the agent could only link to, or none when the host
    /// cannot.
    pub fetch_linked: Option<FetchLinked>,
    /// Continue the agent conversation already stored in the state directory.
    pub resume: bool,
    /// Called once the session is finished with, so the manager can forget it.
    pub on_ended: Arc<dyn Fn(EndReason) + Send + Sync>,
}

/// What the session's own delegation sources read.
struct SessionSources {
    project_root: String,
    outputs: Arc<Mutex<Vec<(String, String)>>>,
    project_path: String,
    /// The most an attachment may hold, as intake took it in.
    max_attachment_bytes: u64,
}

impl Sources for SessionSources {
    fn project_root(&self) -> &str {
        &self.project_root
    }

    /// The path arrives already checked for spelling, and is resolved again
    /// here so a link planted between the two reads nothing.
    #[expect(
        clippy::unused_async_trait_impl,
        reason = "the trait's signature is async; reading a small file needs no await"
    )]
    async fn read_file(&self, path: &str) -> std::io::Result<String> {
        let relative = path.strip_prefix(&self.project_root).unwrap_or(path);
        paths::read_beneath(&self.project_root, relative, paths::MAX_READ_BYTES)
    }

    fn output_of(&self, call_id: &str) -> Option<String> {
        self.outputs
            .lock()
            .expect("the tool output list")
            .iter()
            .rev()
            .find(|(id, _)| id == call_id)
            .map(|(_, text)| text.clone())
    }

    fn attachment(&self, name: &str) -> Option<String> {
        // Held to the same containment as everything else, so a name that
        // climbs out of the attachments directory reads nothing.
        paths::read_beneath(
            &self.project_path,
            &format!("{}/{}", attachments::ATTACHMENTS_DIR, name),
            self.max_attachment_bytes,
        )
        .ok()
    }
}

/// One thing another task or timer wants the session to do or know.
enum Signal {
    Start {
        first: IncomingMessage,
        reply: oneshot::Sender<bool>,
    },
    Handle {
        message: IncomingMessage,
        reply: oneshot::Sender<()>,
    },
    Stop {
        reason: EndReason,
        reply: oneshot::Sender<()>,
    },
    Withdraw {
        message_id: String,
        reply: oneshot::Sender<bool>,
    },
    Guests {
        reply: oneshot::Sender<Vec<String>>,
    },
    Ended {
        reply: oneshot::Sender<bool>,
    },
    LastActive {
        reply: oneshot::Sender<i64>,
    },
    Timer {
        timer: SessionTimer,
        handle: u64,
    },
    /// A prompt the queue admitted.
    Admitted {
        ticket: Ticket,
        content: String,
        message: IncomingMessage,
        images: Vec<Value>,
    },
    /// A prompt the queue gave up on.
    Expired {
        message_id: String,
        said: String,
    },
    PositionChanged {
        position: usize,
    },
    /// The broker refused a host nothing granted, and the thread is to be
    /// told how to grant it.
    Ungranted {
        host: String,
    },
    /// The agent began a turn.
    TurnStart,
    /// The agent began a run nobody prompted, to read a background agent's
    /// result.
    UnpromptedTurn,
    /// A user message joined the agent's conversation.
    UserText(String),
    AssistantText(String),
    TurnSettled {
        produced: bool,
        failure: Option<String>,
    },
    ToolStart {
        id: String,
        name: String,
        target: Option<String>,
    },
    /// A running tool call said where it has got to, or what an agent it
    /// started is doing.
    ToolProgress {
        id: String,
        text: String,
    },
    ToolEnd {
        id: String,
        name: String,
        failed: bool,
        output: String,
        media: Vec<ProducedMedia>,
    },
    AgentMedia(ProducedMedia),
    Thinking,
    Thought(String),
    Usage(Usage),
    Error(String),
    CommandRejected {
        command: String,
        detail: String,
    },
    Retry(String),
    /// The provider spent its budget, with the agent's detail.
    QuotaSpent(String),
    Dialog(DialogRequest),
    DialogTimeout,
    UnsupportedDialog,
    ProtocolViolation(String),
    Exit {
        code: i64,
        /// Whether the agent was in the middle of a turn when it went.
        during_turn: bool,
    },
    DelegationReported(Reported),
}

/// The handle callers hold: a way in, and the facts that never change.
#[derive(Clone)]
pub struct SessionHandle {
    id: String,
    project: ProjectSelection,
    owner_id: String,
    commands: mpsc::Sender<Signal>,
}

impl SessionHandle {
    /// Starts the session's task and returns the way into it.
    pub fn spawn(mut options: SessionOptions) -> Self {
        let (commands, receiver) = mpsc::channel::<Signal>(256);
        let id = options.id.clone();
        let project = options.project.clone();
        let owner_id = options.owner_id.clone();
        let timers: Arc<dyn Timers> = match options.timers.take() {
            Some(injected) => injected,
            None => Arc::new(SystemTimers::new(commands.clone())),
        };
        options.timers = Some(timers);
        let running = Running::new(options, commands.clone());
        tokio::spawn(running.run(receiver));
        Self {
            id,
            project,
            owner_id,
            commands,
        }
    }

    /// The session's stable identifier.
    pub fn id(&self) -> &str {
        &self.id
    }

    /// The project this session works in.
    pub fn project(&self) -> &ProjectSelection {
        &self.project
    }

    /// The account that started this session.
    pub fn owner_id(&self) -> &str {
        &self.owner_id
    }

    /// What this session was first asked to do, for naming it.
    pub fn opening(&self) -> String {
        self.project.prompt.trim().to_owned()
    }

    /// Starts the sandbox and waits for the agent to answer.
    ///
    /// Returns false when the session could not start, having already
    /// reported why in the thread and released everything it reserved.
    pub async fn start(&self, first: IncomingMessage) -> bool {
        let (reply, answer) = oneshot::channel();
        if self
            .commands
            .send(Signal::Start { first, reply })
            .await
            .is_err()
        {
            return false;
        }
        answer.await.unwrap_or(false)
    }

    /// Routes a message from the thread.
    pub async fn handle(&self, message: IncomingMessage) {
        let (reply, answer) = oneshot::channel();
        if self
            .commands
            .send(Signal::Handle { message, reply })
            .await
            .is_ok()
        {
            let _ = answer.await;
        }
    }

    /// Ends the session on request, reporting the reason in the thread.
    pub async fn stop(&self, reason: EndReason) {
        let (reply, answer) = oneshot::channel();
        if self
            .commands
            .send(Signal::Stop { reason, reply })
            .await
            .is_ok()
        {
            let _ = answer.await;
        }
    }

    /// Reconciles a message the person who sent it took back.
    pub async fn withdraw(&self, message_id: String) -> bool {
        let (reply, answer) = oneshot::channel();
        if self
            .commands
            .send(Signal::Withdraw { message_id, reply })
            .await
            .is_err()
        {
            return false;
        }
        answer.await.unwrap_or(false)
    }

    /// Everyone invited to take part, for reporting and persistence.
    #[allow(
        dead_code,
        reason = "the daemon persists the guest list through on_guests_changed instead"
    )]
    pub async fn guest_list(&self) -> Vec<String> {
        let (reply, answer) = oneshot::channel();
        if self.commands.send(Signal::Guests { reply }).await.is_err() {
            return Vec::new();
        }
        answer.await.unwrap_or_default()
    }

    /// True once the session has finished, by any path.
    pub async fn is_ended(&self) -> bool {
        let (reply, answer) = oneshot::channel();
        if self.commands.send(Signal::Ended { reply }).await.is_err() {
            return true;
        }
        answer.await.unwrap_or(true)
    }

    /// When this session last did or was told anything.
    pub async fn last_active_at(&self) -> i64 {
        let (reply, answer) = oneshot::channel();
        if self
            .commands
            .send(Signal::LastActive { reply })
            .await
            .is_err()
        {
            return 0;
        }
        answer.await.unwrap_or(0)
    }
}

/// A prompt the queue admitted while another turn was still running.
///
/// A session runs one turn at a time, so the admission keeps its scheduler
/// slot and waits here until the running turn settles, rather than replacing
/// its ticket and leaving that turn no way to give its own slot back. While
/// it waits it is past the queue's expiry, which would be odd to apply
/// mid-hand; the running turn's own deadlines bound the wait.
struct PendingTurn {
    ticket: Ticket,
    content: String,
    message: IncomingMessage,
    images: Vec<Value>,
}

/// The session's whole state, owned by its one task.
///
/// The flags mirror the original's fields one for one; gathering them into
/// sub-structures would make the port harder to check against it.
#[expect(clippy::struct_excessive_bools)]
struct Running {
    options: SessionOptions,
    commands: mpsc::Sender<Signal>,
    log: Logger,
    views: Arc<Redacting>,
    timers: Arc<dyn Timers>,

    sandbox: Option<RunningBox>,
    client: Option<AgentClient>,
    /// What the owner granted this session's broker, once it has started.
    grants: Option<Arc<GrantStore>>,
    /// The GitHub App token the session holds, when it holds one.
    github_token: Option<SessionToken>,
    /// Whether the last renewal of that token failed, so a failing streak
    /// is said in the thread once.
    github_renewal_failing: bool,
    /// The renewal set for that token.
    github_timer: Option<u64>,
    /// Every token the session has held and when it expires, so one is
    /// scrubbed until it is worthless and no longer.
    github_scrubbed: Vec<(String, i64)>,
    ticket: Option<Ticket>,
    /// A turn admitted for this session while another ran, started once that
    /// one settles.
    pending_turn: Option<PendingTurn>,
    /// Withdrawals a running turn held back: the words each withdrawn
    /// message carried, rewritten into the agent's own copy once it stops
    /// appending to that file.
    pending_withdrawals: Vec<String>,
    /// A `!model` asked for while a turn ran, applied once it settles: what
    /// followed the command, and the message that asked.
    pending_switch: Option<(String, IncomingMessage)>,
    /// The model the agent last said answered, when it said.
    reported_model: Option<String>,
    current_message_id: Option<String>,
    current_author_id: Option<String>,
    /// When the prompt that opened this turn was sent, on the monotonic
    /// clock, since only the time since is ever asked for.
    turn_started_at: Option<tokio::time::Instant>,
    /// When this turn first produced anything, thinking included.
    ///
    /// Held apart from the start so the wait before the first token can be
    /// reported on its own: it is the part a person in a thread feels, and it
    /// is not the same number as how long the whole turn took.
    turn_first_output_at: Option<tokio::time::Instant>,
    /// Output tokens the session had produced when this turn opened, so the
    /// turn's own share can be told apart from the running total.
    turn_output_from: u64,
    /// Every image and clip returned this turn, counted toward the posting
    /// cap.
    turn_media: usize,
    /// Media generated this turn, including when posting is disabled.
    /// Crossing [`MAX_MEDIA_PER_TURN`] requests interruption once.
    turn_generated: usize,
    idle_timer: Option<u64>,
    disk_timer: Option<u64>,
    delegating_timer: Option<u64>,
    /// Bytes held by the project and state directory when the session started.
    disk_baseline: u64,
    /// True once the session has been told it is close to its budget.
    disk_warned: bool,
    /// What the previous measurement saw, so a write rate can be derived.
    disk_last_written: u64,
    disk_last_at: i64,
    abort_timer: Option<u64>,
    aborting: bool,
    /// An interruption already asked for and not yet answered.
    abort_in_flight: bool,
    /// What came of the last pull request, said at the start of the next
    /// prompt. It is opened after the agent's turn ends, so the agent has
    /// not seen the outcome, and could only guess at why a retry is needed.
    pull_request_outcome: Option<String>,
    /// Why the media cap interrupted the last turn, said once in the next prompt.
    image_cap_note: Option<String>,

    /// Who has already been told why they cannot take part.
    explained: HashSet<String>,
    pending_edits: Vec<(String, String)>,
    /// What each tool call produced, so a delegation can name one by its id.
    outputs: Arc<Mutex<Vec<(String, String)>>>,
    /// Tool calls the agent has announced and not yet reported finished.
    ///
    /// The idle deadline measures silence, and a tool call in flight is not
    /// silence: a `swarm` or `agent` call reports nothing to this session for
    /// as long as it runs, however much its children are doing.
    open_tools: HashSet<String>,
    /// The background agents still at work, by their session id: started by
    /// an `agent` call that returned at once, and not yet reported back.
    ///
    /// They outlive the turn that started them, so they hold the idle
    /// deadline off between turns the way an open call does within one.
    background_agents: HashSet<String>,
    /// When a running call last put a line in the thread, so a batch of
    /// children cannot edit it faster than a reader can follow.
    progress_shown_at: i64,
    /// The delegations of the turn now running, if any.
    turn_delegations: Option<TurnDelegations<SessionSources, HttpSender>>,
    watcher: Option<Delegating>,
    recaller: Option<Recalling>,
    recalling_timer: Option<u64>,
    /// What delegation has cost and saved this session, for reporting it.
    delegated_asked: u64,
    delegated_answered: u64,
    delegated_tokens: i64,
    delegated_kept_out: usize,
    guests: HashSet<String>,
    /// Where a `!model` moved this session, which outlives the command.
    switched: Option<(String, String)>,
    /// Speakers whose memory has already been given to the agent this session.
    introduced: HashSet<String>,
    /// Whoever spoke most recently, so a recorded fact is attributed to them.
    last_speaker_id: Option<String>,
    ended: bool,
    last_active: i64,
    /// When this session started, in epoch milliseconds, for `!status`.
    started_at: i64,
    /// The command being answered, so its replies can be marked as such.
    replying_to: Option<String>,
    /// Turns opened so far. Zero means nothing has been asked for yet.
    turn: u32,
    usage: SessionUsage,
}

impl Running {
    fn new(options: SessionOptions, commands: mpsc::Sender<Signal>) -> Self {
        let log = options
            .log
            .with(fields([("session", LogValue::from(options.id.as_str()))]));
        let guests = options.guest_ids.iter().cloned().collect();
        Self {
            views: Arc::clone(&options.views),
            timers: options.timers.clone().expect("spawn always sets timers"),
            turn: options.start_turn.unwrap_or(0),
            guests,
            explained: HashSet::new(),
            pending_edits: Vec::new(),
            outputs: Arc::new(Mutex::new(Vec::new())),
            open_tools: HashSet::new(),
            background_agents: HashSet::new(),
            progress_shown_at: 0,
            introduced: HashSet::new(),
            delegated_asked: 0,
            delegated_answered: 0,
            delegated_tokens: 0,
            delegated_kept_out: 0,
            switched: None,
            last_speaker_id: None,
            ended: false,
            last_active: now_ms(),
            started_at: now_ms(),
            replying_to: None,
            usage: SessionUsage {
                input: 0,
                output: 0,
                cache_read: 0,
                cache_write: 0,
                total_tokens: 0,
                cost: 0.0,
                context_tokens: 0,
                context_window: None,
                turns: 0,
                model: None,
            },
            aborting: false,
            abort_in_flight: false,
            pull_request_outcome: None,
            image_cap_note: None,
            abort_timer: None,
            sandbox: None,
            grants: None,
            github_token: None,
            github_renewal_failing: false,
            github_timer: None,
            github_scrubbed: Vec::new(),
            client: None,
            ticket: None,
            pending_turn: None,
            pending_withdrawals: Vec::new(),
            pending_switch: None,
            reported_model: None,
            current_message_id: None,
            current_author_id: None,
            turn_started_at: None,
            turn_first_output_at: None,
            turn_output_from: 0,
            turn_media: 0,
            turn_generated: 0,
            idle_timer: None,
            disk_timer: None,
            delegating_timer: None,
            disk_baseline: 0,
            disk_warned: false,
            disk_last_written: 0,
            disk_last_at: 0,
            turn_delegations: None,
            watcher: None,
            recaller: None,
            recalling_timer: None,
            options,
            commands,
            log,
        }
    }

    /// The session's whole life: take one command at a time, in order, until
    /// it has ended.
    ///
    /// One arm per signal keeps the dispatch readable; the bodies they call
    /// are the small methods below.
    #[expect(clippy::too_many_lines)]
    async fn run(mut self, mut commands: mpsc::Receiver<Signal>) {
        while let Some(signal) = commands.recv().await {
            match signal {
                Signal::Start { first, reply } => {
                    let started = self.start(first).await;
                    let _ = reply.send(started);
                }
                Signal::Handle { message, reply } => {
                    if !self.ended {
                        self.reset_idle_timer();
                        self.route(message).await;
                    }
                    let _ = reply.send(());
                }
                Signal::Stop { reason, reply } => {
                    self.end_because(
                        reason,
                        &format!("this session ended ({})", end_reason_name(reason)),
                    )
                    .await;
                    let _ = reply.send(());
                }
                Signal::Withdraw { message_id, reply } => {
                    let held = self.withdraw(&message_id);
                    let _ = reply.send(held);
                }
                Signal::Guests { reply } => {
                    let _ = reply.send(self.guests.iter().cloned().collect::<Vec<_>>());
                }
                Signal::Ended { reply } => {
                    let _ = reply.send(self.ended);
                }
                Signal::LastActive { reply } => {
                    let _ = reply.send(self.last_active);
                }
                Signal::Timer { timer, handle } => self.on_timer(timer, handle).await,
                Signal::Admitted {
                    ticket,
                    content,
                    message,
                    images,
                } => {
                    let spent = self.check_unavailable().await;
                    if spent.is_none() {
                        self.send_prompt(Some(ticket), &content, &message, &images)
                            .await;
                    } else if self.ticket.is_some() {
                        // A turn already holds this session's slot: this
                        // admission's slot goes back rather than replacing
                        // the live ticket, and the prompt is answered where
                        // it was asked. The live turn keeps its own message
                        // as the one its settle reacts on.
                        self.options.scheduler.release(&ticket);
                        self.views.send(SessionEvent::Waiting { text: None }).await;
                        self.notify(&spent.unwrap_or_default(), NoticeLevel::Warning)
                            .await;
                        self.react(&message.id, ReactionOutcome::Failed).await;
                    } else {
                        self.ticket = Some(ticket);
                        self.current_message_id = Some(message.id);
                        self.views.send(SessionEvent::Waiting { text: None }).await;
                        self.notify(&spent.unwrap_or_default(), NoticeLevel::Warning)
                            .await;
                        self.settle_turn(ReactionOutcome::Failed).await;
                    }
                }
                Signal::Expired { message_id, said } => {
                    self.views.send(SessionEvent::Waiting { text: None }).await;
                    self.notify(
                        &format!(
                            "this message waited longer than the queue allows and was not sent: {said}"
                        ),
                        NoticeLevel::Warning,
                    )
                    .await;
                    self.react(&message_id, ReactionOutcome::Failed).await;
                }
                Signal::Ungranted { host } => {
                    if !self.ended {
                        self.notify(
                            &format!(
                                "this session tried to reach `{host}`, which is not on the egress \
                                 allowlist or granted. `!grant {host}` lets its next connection \
                                 through, and `!grant {host} 10m` or `!grant {host} always` lets \
                                 it through for longer"
                            ),
                            NoticeLevel::Warning,
                        )
                        .await;
                    }
                }
                Signal::PositionChanged { position } => {
                    self.views
                        .send(SessionEvent::Waiting {
                            text: Some(format!("waiting for a turn slot, position {position}")),
                        })
                        .await;
                }
                Signal::TurnStart => self.reset_idle_timer(),
                Signal::UnpromptedTurn => self.begin_unprompted_turn().await,
                Signal::UserText(text) => self.note_user_text(&text).await,
                Signal::Thinking => {
                    self.reset_idle_timer();
                    self.note_first_output();
                }
                Signal::AssistantText(text) => {
                    self.reset_idle_timer();
                    self.note_first_output();
                    self.say(&text).await;
                }
                Signal::TurnSettled { produced, failure } => {
                    self.on_settled(produced, failure.as_deref()).await;
                }
                Signal::ToolStart { id, name, target } => {
                    self.reset_idle_timer();
                    self.open_tools.insert(id.clone());
                    self.views
                        .send(SessionEvent::Activity {
                            line: tool_line(&name, target.as_deref()),
                            tool: Some(ToolActivity {
                                id: Some(id.clone()),
                                name: name.clone(),
                                target: target.clone(),
                                failed: None,
                            }),
                        })
                        .await;
                    if EDITING_TOOLS.contains(&name.as_str())
                        && let Some(target) = target
                    {
                        self.snapshot(&target);
                    }
                }
                Signal::ToolProgress { id, text } => {
                    self.on_tool_progress(&id, &text).await;
                }
                Signal::ToolEnd {
                    id,
                    name,
                    failed,
                    output,
                    media,
                } => {
                    self.on_tool_end(&id, &name, failed, &output, &media).await;
                }
                Signal::AgentMedia(media) => self.on_media(&media, true).await,
                Signal::Thought(text) => {
                    self.views.send(SessionEvent::Thinking { text }).await;
                }
                Signal::Usage(usage) => self.accrue(&usage).await,
                Signal::Error(detail) => {
                    self.log.warn(
                        "the agent reported an error",
                        &fields([("detail", LogValue::from(detail.as_str()))]),
                    );
                    self.notify(
                        &format!("the agent reported an error: {detail}"),
                        NoticeLevel::Warning,
                    )
                    .await;
                }
                Signal::CommandRejected { command, detail } => {
                    // A prompt answered with an error is a run that failed,
                    // most often at the model provider, not a refusal.
                    let (event, line) = if command == "prompt" {
                        ("the turn failed", format!("the turn failed: {detail}"))
                    } else {
                        (
                            "the agent refused a command",
                            format!("the agent refused the {command}: {detail}"),
                        )
                    };
                    self.log.warn(
                        event,
                        &fields([
                            ("command", LogValue::from(command.as_str())),
                            ("detail", LogValue::from(detail.as_str())),
                        ]),
                    );
                    // No turn follows and nothing else will ever settle
                    // this. Reporting and settling here is what keeps the
                    // thread from going quiet and the admission slot from
                    // leaking.
                    self.notify(&line, NoticeLevel::Warning).await;
                    self.settle_turn(ReactionOutcome::Failed).await;
                    self.start_pending_turn().await;
                }
                Signal::Retry(detail) => {
                    self.options.provider429.increment();
                    self.options.scheduler.note_rate_limit();
                    self.log.warn(
                        "the agent is retrying the model provider",
                        &fields([("detail", LogValue::from(detail.as_str()))]),
                    );
                    self.views
                        .send(SessionEvent::Notice {
                            text: warning_line(&format!(
                                "waiting on the model provider before continuing: {detail}"
                            )),
                            level: NoticeLevel::Warning,
                            card: None,
                        })
                        .await;
                }
                Signal::QuotaSpent(detail) => {
                    let provider = self.provider();
                    let message = quota_spent_line(&provider, &detail);
                    self.options.spent_accounts.mark(&provider, message.clone());
                    self.log.warn(
                        "the provider's spend cap is exhausted",
                        &fields([
                            ("provider", LogValue::from(provider.as_str())),
                            ("detail", LogValue::from(detail.as_str())),
                        ]),
                    );
                    self.notify(&message, NoticeLevel::Warning).await;
                    self.settle_turn(ReactionOutcome::Failed).await;
                    self.start_pending_turn().await;
                }
                Signal::Dialog(request) => {
                    self.reset_idle_timer();
                    self.views
                        .send(SessionEvent::Question {
                            text: question_line(&dialog_lines(&request)),
                            title: request.title.clone(),
                            message: request.message.clone(),
                            choices: dialog_choices(&request),
                        })
                        .await;
                }
                Signal::DialogTimeout => {
                    self.notify(
                        "the question went unanswered for too long and was cancelled; the session is still running",
                        NoticeLevel::Warning,
                    )
                    .await;
                }
                Signal::UnsupportedDialog => {
                    self.notify(
                        &warning_line(
                            "the agent asked for a text editor, which a thread cannot provide; it was told to carry on without one",
                        ),
                        NoticeLevel::Warning,
                    )
                    .await;
                }
                Signal::ProtocolViolation(detail) => {
                    self.end_because(
                        EndReason::ProtocolViolation,
                        &format!("the agent broke the protocol: {detail}"),
                    )
                    .await;
                }
                Signal::Exit { code, during_turn } => self.on_exit(code, during_turn).await,
                Signal::DelegationReported(reported) => self.note_delegation(reported).await,
            }
            // The channel never closes on its own: this task, its timers, and
            // its agent's handlers all hold senders into it. Waiting for that
            // would keep an ended session, its agent's pipes included, for the
            // life of the daemon. Callers read a closed channel as ended.
            if self.ended {
                break;
            }
        }
    }

    /// Drives one fired timer.
    async fn on_timer(&mut self, timer: SessionTimer, _handle: u64) {
        match timer {
            SessionTimer::Idle => {
                // A tool call in flight is work, not silence. A `swarm` or
                // `agent` call tells this session nothing until it returns,
                // so the deadline would otherwise end the session under it
                // while its children are still writing. The agent bounds its
                // own tools, so a call still open is one that has not reached
                // that bound yet, and a dead agent ends the session through
                // its exit rather than through this timer.
                if !self.open_tools.is_empty() || !self.background_agents.is_empty() {
                    self.log.info(
                        "the idle deadline passed with a tool call or background agent running, \
                         so the session was kept",
                        &fields([
                            ("tools", LogValue::from(self.open_tools.len())),
                            ("agents", LogValue::from(self.background_agents.len())),
                        ]),
                    );
                    self.reset_idle_timer();
                    return;
                }
                self.end_because(
                    EndReason::Idle,
                    "nothing happened for a while, so this session stopped",
                )
                .await;
            }
            SessionTimer::AbortDeadline => {
                if self.abort_in_flight {
                    self.abort_in_flight = false;
                    self.abort_timer = None;
                    self.notify(
                        "the agent did not confirm the interruption, so the session was force stopped",
                        NoticeLevel::Warning,
                    )
                    .await;
                    self.end_because(
                        EndReason::Unresponsive,
                        "force stopped after an unconfirmed interruption",
                    )
                    .await;
                }
            }
            SessionTimer::Disk => self.check_disk().await,
            SessionTimer::Delegating => {
                if let Some(watcher) = &self.watcher {
                    let mut borrowed = self.turn_delegations.take();
                    watcher.sweep(borrowed.as_mut()).await;
                    self.turn_delegations = borrowed;
                }
                self.schedule_delegating();
            }
            SessionTimer::GithubToken => self.renew_github_token().await,
            SessionTimer::Recalling => {
                if let Some(recaller) = &self.recaller {
                    recaller.sweep().await;
                }
                self.schedule_recalling();
            }
        }
    }

    fn schedule_recalling(&mut self) {
        if self.recaller.is_some() {
            self.recalling_timer = Some(self.timers.set_timeout(SessionTimer::Recalling, POLL_MS));
        }
    }

    fn schedule_delegating(&mut self) {
        if self.watcher.is_some() {
            self.delegating_timer =
                Some(self.timers.set_timeout(SessionTimer::Delegating, POLL_MS));
        }
    }

    /// What the thread is told when a session opens.
    ///
    /// The model is named here because it is the one thing about a session
    /// somebody may want to change before the first turn, and the only other
    /// way to learn it is to ask. A revived session whose agent conversation
    /// could not be reopened (`restored` false) says so, since the agent
    /// starts without what was said before and the thread would otherwise be
    /// told it carries on.
    fn opening_line(&self, restored: bool) -> String {
        let project = &self.options.project.name;
        let mut place = match self.running_model() {
            Some(model) => format!("in {project} on `{model}`"),
            None => format!("in {project}"),
        };
        if let Some(subagent) = &self.options.subagent {
            place = format!("{place}, with subagents on `{subagent}`");
        }
        if !self.options.resume {
            format!("ready, working {place}")
        } else if restored {
            format!("resumed, continuing {place}")
        } else {
            format!(
                "resumed {place}, but the agent's earlier conversation could not be reopened, so \
                 it starts without it"
            )
        }
    }

    /// Opens what the owner granted this thread's broker, kept beside the
    /// session's state where the session cannot write it, and says so in the
    /// thread when the grants kept there could not be read.
    ///
    /// A refused host is asked about through the session's own channel. The
    /// ask is a courtesy beside the refusal, which the agent sees anyway, so
    /// one that finds the channel full is logged and dropped.
    async fn open_grants(&mut self) {
        let path = std::path::Path::new(&prepare_record_dir(&self.options.state_dir))
            .join(GRANTS_FILENAME);
        let sink = self.commands.clone();
        let log = self.log.clone();
        let (store, problem) = GrantStore::open(
            path,
            Arc::new(now_ms),
            Arc::new(move |host: &str| {
                if sink
                    .try_send(Signal::Ungranted {
                        host: host.to_owned(),
                    })
                    .is_err()
                {
                    log.warn(
                        "a refused host could not be asked about in the thread",
                        &fields([("host", LogValue::from(host))]),
                    );
                }
            }),
            self.log.clone(),
        );
        self.grants = Some(Arc::new(store));
        if let Some(why) = problem {
            self.notify(
                &format!(
                    "the hosts granted to this thread could not be read, so it starts with none \
                     granted: {why}"
                ),
                NoticeLevel::Warning,
            )
            .await;
        }
    }

    /// Says the session started, what it runs on, and where its transcript
    /// is when there is one.
    ///
    /// The sandbox and the versions are named so that a session that
    /// misbehaves can be traced to what it ran on, from the thread alone.
    async fn announce_start(&self, restored: bool) {
        let opening = self.opening_line(restored);
        let runtime = self.runtime();
        // Offered once, when the thread is new. A thread shows the
        // conversation and the interface shows the work behind it, and
        // somebody reading on a phone has no other way to find the second
        // from the first.
        let transcript = self.session_links().transcript;
        let mut text = format!("{}\n{}", connection_line(&opening), runtime.line());
        if let Some(link) = &transcript {
            text.push('\n');
            text.push_str(link);
        }
        let card = crate::chat::render::started_card(&opening, transcript.as_deref(), &runtime);
        self.views
            .send(SessionEvent::Notice {
                text,
                level: NoticeLevel::Started,
                card: Some(card),
            })
            .await;
    }

    /// What this session runs on: its sandbox backend, and the versions of
    /// kage and errand.
    fn runtime(&self) -> crate::chat::render::Runtime {
        let node = self
            .options
            .node_name
            .as_ref()
            .map(|name| name.lock().expect("the node name lock").clone())
            .filter(|name| !name.is_empty());
        crate::chat::render::Runtime {
            node,
            backend: self.options.config.sandbox.backend.to_string(),
            kage: self.client.as_ref().and_then(AgentClient::agent_version),
            errand: env!("ERRAND_VERSION").to_owned(),
        }
    }

    async fn start(&mut self, first: IncomingMessage) -> bool {
        if self.options.resume {
            self.restore_status();
        }
        let forge = self.options.config.forge.clone();
        self.write_git_config(forge.as_ref());
        self.write_agent_bin(forge.as_ref());
        let system_prompt_path = self.write_memory_block().await;

        let (env, credential_names) = self.launch_env(forge.as_ref());
        self.open_grants().await;
        if !self.mint_github_token().await {
            self.finish(EndReason::StartupFailed).await;
            return false;
        }

        let launch = SandboxLaunch {
            session_id: self.options.id.clone(),
            project_path: self.options.project.path.clone(),
            state_dir: self.options.state_dir.clone(),
            deployment: self.options.deployment.clone(),
            env,
            provider: self.provider(),
            model: self.model(),
            subagent_model: self.options.subagent.clone(),
            providers: self.options.catalog.providers(),
            credential_names,
            plugins: self.options.config.agent.plugins.clone(),
            denied: Denials {
                commands: self.options.config.agent.deny.clone(),
                tools: self.options.config.agent.denied_tools.clone(),
            },
            max_provider_retries: self.options.config.agent.max_provider_retries,
            system_prompt_path,
            resume: self.options.resume,
            grants: self.grants.clone(),
        };
        self.sandbox = match (self.options.launcher)(launch).await {
            Ok(sandbox) => Some(sandbox),
            Err(error) => {
                self.notify(
                    &format!("could not start this session: {}", reason(&error)),
                    NoticeLevel::Warning,
                )
                .await;
                self.finish(EndReason::StartupFailed).await;
                return false;
            }
        };

        self.start_disk_watch().await;
        if self.ended {
            return false;
        }
        self.start_delegating();
        self.start_recalling();

        let client = AgentClient::new(
            self.sandbox
                .as_ref()
                .expect("the sandbox was just launched")
                .process
                .clone(),
            self.build_handlers(),
            self.log.clone(),
            self.options.config.timeouts.question_ms,
            None,
            WORKSPACE_PATH,
        );
        tokio::spawn({
            let client = client.clone();
            async move {
                client.run().await;
            }
        });
        self.client = Some(client);

        let client = self.client.as_ref().expect("the client was just made");
        let previous = self.kage_session_id();
        let restored = previous.is_some();
        let ready = match previous {
            // A revived session carries on in its recorded session; a fresh
            // one opens a new recording.
            Some(previous) => {
                client
                    .resume_until_ready(&previous, self.options.config.timeouts.startup_ms)
                    .await
            }
            None => {
                client
                    .wait_until_ready(self.options.config.timeouts.startup_ms)
                    .await
            }
        };
        if let Err(error) = ready {
            let exit_report = client.exit_report();
            self.report_start_failure(exit_report, error).await;
            return false;
        }
        self.remember_kage_session_id();
        self.publish_model().await;

        self.announce_start(restored).await;
        self.reset_idle_timer();
        self.route(first).await;
        true
    }

    async fn route(&mut self, message: IncomingMessage) {
        let content = message.content.trim().to_owned();
        let mut words = content.split_whitespace();
        let word = words.next().unwrap_or_default().to_owned();
        let rest = words.collect::<Vec<_>>().join(" ");

        // First, so that an aside which happens to read like a command still
        // runs nothing. Deciding this later would make the marker
        // unreliable, which is the opposite of what it is for.
        if is_aside(&content) {
            // Said in the thread, an aside is the person's own message there
            // already. Said in the interface, the bot posts it for them, so it
            // takes the same invitation a prompt does.
            if message.from_interface && !self.may_take_part(&message.author_id) {
                self.refuse(&message, &self.not_invited()).await;
                return;
            }
            self.note_aside(&content, &message).await;
            return;
        }

        if is_command(&content) {
            self.run_command(&word, &rest, message).await;
            return;
        }

        // Left alone entirely. It is another bot's command, where anything
        // from this one is noise in somebody else's exchange, or a person
        // typing to the room, where marking it failed says their message was
        // wrong when it was simply not addressed here.
        if is_addressed_to_bot(&content) {
            return;
        }

        // Before the dialog is answered and before anything is fetched. A
        // session is the owner's, and answering a question the agent is
        // blocked on, or having bytes written into the project, are both
        // taking part in it.
        if !self.may_take_part(&message.author_id) {
            self.refuse(&message, &self.not_invited()).await;
            return;
        }

        let pending = self.client.as_ref().and_then(AgentClient::pending_dialog);
        if let Some(dialog) = pending {
            self.answer_dialog(&dialog, &content, &message).await;
            return;
        }

        // A message carrying only a file still says something: that a file
        // arrived. Discarding it for having no text is why one used to vanish.
        let attached = self.take_attachments(&message).await;
        if content.is_empty() && attached.note.is_empty() {
            return;
        }

        self.submit_prompt(&content, message, false, attached).await;
    }

    /// Says something in the session.
    ///
    /// While a command is being answered this marks what it writes as that
    /// command's reply. Everywhere else it is ordinary output. Routing it in
    /// one place is what keeps every reply marked without each of them having
    /// to remember to say so.
    async fn say(&self, text: &str) {
        self.say_with_card(text, None).await;
    }

    /// Reports why the handshake failed and ends the session.
    ///
    /// An agent that has already exited failed to start, whatever the clock
    /// read. Reporting it as a timeout sends whoever reads it looking at the
    /// timeout instead of at the reason on stderr. The other errors name
    /// their own reason too, the timeout included, so none is wrapped in a
    /// clock reading here.
    async fn report_start_failure(&mut self, exit_report: Option<String>, error: String) {
        if let Some(reason) = exit_report {
            self.report_gone(&reason).await;
        } else {
            self.notify(
                &format!("this session could not start: {error}"),
                NoticeLevel::Warning,
            )
            .await;
        }
        self.finish(EndReason::StartupFailed).await;
    }

    /// Reports that the agent's process is gone, with the reason the agent
    /// gave rather than a bare exit code or a resource-limit guess.
    ///
    /// A notice is a durable event in the sequenced log, so a head that was
    /// not on the link when this happened still learns why the session could
    /// not start. The thread may be resumed after the sandbox is replaced,
    /// so this is not an ending reason and says nothing about removal.
    async fn report_gone(&self, reason: &str) {
        self.views
            .send(SessionEvent::Notice {
                text: warning_line(&format!(
                    "session {} is lost: the sandbox process is gone: {}",
                    self.options.id, reason
                )),
                level: NoticeLevel::Warning,
                card: None,
            })
            .await;
    }

    /// Says something that a surface may draw as a card, routing it the way
    /// [`Self::say`] does.
    async fn say_with_card(&self, text: &str, card: Option<Card>) {
        match &self.replying_to {
            Some(command) => {
                self.views
                    .send(SessionEvent::Reply {
                        text: text.to_owned(),
                        command: command.clone(),
                        card,
                    })
                    .await;
            }
            None => {
                self.views
                    .send(SessionEvent::Post {
                        text: text.to_owned(),
                        card,
                    })
                    .await;
            }
        }
    }

    /// Reports something the daemon did while the session runs.
    ///
    /// A notice rather than [`Self::say`]: the thread shows it as its own
    /// message, so it never joins the answer still being written the way a
    /// posted line would.
    async fn notify(&self, text: &str, level: NoticeLevel) {
        self.views
            .send(SessionEvent::Notice {
                text: text.to_owned(),
                level,
                card: None,
            })
            .await;
    }

    async fn react(&self, message_id: &str, outcome: ReactionOutcome) {
        self.views
            .send(SessionEvent::Reaction {
                message_id: message_id.to_owned(),
                outcome,
            })
            .await;
    }

    /// Takes what was attached and says what the agent should know about it.
    async fn take_attachments(&self, message: &IncomingMessage) -> Attached {
        if message.attachments.is_empty() {
            return Attached::default();
        }

        let hosts = Arc::clone(&self.options.allowed_attachment_hosts);
        let fetch = if let Some(fetch) = &self.options.fetch_attachment {
            Arc::clone(fetch)
        } else {
            let http = self
                .options
                .fetch_http
                .clone()
                .unwrap_or_else(|| default_http_fetch());
            allowed_fetch(hosts, self.options.log.clone(), http)
        };
        let outcome = receive(
            &message.attachments,
            &self.options.project.path,
            attachments::Limits {
                max_bytes: self.options.config.output.max_attachment_bytes,
                max_count: self.options.config.output.max_attachments_per_message,
            },
            move |url: String, limit: u64| {
                let fetch = Arc::clone(&fetch);
                Box::pin(async move { fetch(url, limit).await })
            },
        )
        .await;

        for refusal in &outcome.refused {
            self.notify(
                &warning_line(&format!(
                    "`{}` was not taken: {}",
                    refusal.name, refusal.reason
                )),
                NoticeLevel::Warning,
            )
            .await;
        }

        if outcome.taken.is_empty() {
            return Attached::default();
        }

        let note = attachment_note(&outcome.taken);

        // Handed over to look at as well as saved, so the agent has both the
        // picture and the path. Anything else, an AVIF or an SVG, stays a
        // file the agent can open.
        let images = outcome
            .taken
            .iter()
            .filter_map(|file| {
                image_mime(&file.bytes).map(|mime| AgentImage {
                    r#type: "image".to_owned(),
                    data: encode_base64(&file.bytes),
                    mime_type: mime.to_owned(),
                })
            })
            .collect::<Vec<_>>();

        let describe = self.options.describe_images.clone();
        if images.is_empty() || describe.is_none() {
            return Attached { note, images };
        }

        // Injected only when this session's model cannot be shown an image,
        // so reaching here means handing them over would fail the turn.
        let describe = describe.expect("checked above");
        match describe(images.clone(), message.content.clone()).await {
            Ok(described) => Attached {
                note: format!("{note}\n\n{described}"),
                images: Vec::new(),
            },
            Err(error) => {
                self.log.warn(
                    "could not describe an attached image",
                    &fields([("detail", LogValue::from(error.clone()))]),
                );
                self.notify(&warning_line(&error), NoticeLevel::Warning)
                    .await;
                Attached {
                    note,
                    images: Vec::new(),
                }
            }
        }
    }

    async fn answer_dialog(
        &mut self,
        dialog: &DialogRequest,
        content: &str,
        message: &IncomingMessage,
    ) {
        let outcome = self
            .client
            .as_ref()
            .map_or(AnswerOutcome::Unknown, |client| {
                client.answer_dialog(&dialog.id, content)
            });
        if outcome == AnswerOutcome::Accepted {
            // Recorded like any other prompt. It is what the agent was
            // waiting for, and a transcript without it shows a question that
            // answered itself.
            self.note_prompt(message, content).await;
            self.react(&message.id, ReactionOutcome::Accepted).await;
            return;
        }
        self.notify(
            &question_line(&format!(
                "that did not answer the question. {}",
                dialog_lines(dialog)
            )),
            NoticeLevel::Warning,
        )
        .await;
    }

    async fn submit_prompt(
        &mut self,
        content: &str,
        message: IncomingMessage,
        hold: bool,
        attached: Attached,
    ) {
        if content.is_empty() && attached.note.is_empty() {
            return;
        }

        if asks_for_pull_request(content) {
            self.note_pull_request_asked(&message);
        }

        // What arrived is said as part of the prompt, so the agent knows a
        // file is there and where to read it.
        let said = if attached.note.is_empty() {
            content.to_owned()
        } else {
            format!("{content}\n\n{}", attached.note).trim().to_owned()
        };

        // A session is the owner's: their project, their model spend, their
        // turn in the queue. Taking part is something they invite you to.
        if !self.may_take_part(&message.author_id) {
            self.refuse(&message, &self.not_invited()).await;
            return;
        }

        // Checked before the turn is queued or the running one redirected, so
        // a spent window is answered with when to come back rather than with
        // a turn that starts and then fails against the provider.
        if let Some(spent) = self.check_unavailable().await {
            self.notify(&spent, NoticeLevel::Warning).await;
            self.react(&message.id, ReactionOutcome::Failed).await;
            return;
        }

        // Saying something to a working agent redirects what it is doing,
        // which is the point of saying it now rather than waiting. It is the
        // same turn, so it neither opens one nor reserves a slot.
        if self.ticket.is_some() && !hold {
            let images = attached.images.iter().map(image_value).collect::<Vec<_>>();
            self.redirect(&said, message, images).await;
            return;
        }

        // One held prompt at a time: the pending one starts the moment the
        // running turn settles, so a second held one would never run at all.
        if self.pending_turn.is_some() {
            self.notify(
                "a prompt is already waiting for the running turn to settle, so this one was not taken",
                NoticeLevel::Warning,
            )
            .await;
            self.react(&message.id, ReactionOutcome::Failed).await;
            return;
        }

        // Opened before the prompt is noted, so the prompt is the first thing
        // in the turn it starts rather than the last thing in the one before
        // it.
        self.turn += 1;
        self.turn_delegations = self.new_delegations();
        self.views
            .send(SessionEvent::BeginTurn { turn: self.turn })
            .await;

        self.react(&message.id, ReactionOutcome::Accepted).await;
        self.note_prompt(&message, &said).await;

        let with_context = self.introduce(&message, &said).await;
        self.last_speaker_id = Some(message.author_id.clone());
        let image_values = attached.images.iter().map(image_value).collect::<Vec<_>>();

        let outcome = self.options.scheduler.submit(QueueEntry {
            session_id: self.options.id.clone(),
            on_admitted: {
                let commands = self.commands.clone();
                let content = with_context.clone();
                let message = message.clone();
                let images = image_values.clone();
                Box::new(move |ticket| {
                    let _ = commands.try_send(Signal::Admitted {
                        ticket,
                        content,
                        message,
                        images,
                    });
                })
            },
            on_expired: {
                let commands = self.commands.clone();
                let message_id = message.id.clone();
                let said = first_line(&said);
                Box::new(move || {
                    let _ = commands.try_send(Signal::Expired { message_id, said });
                })
            },
            on_position_changed: {
                let commands = self.commands.clone();
                Some(Box::new(move |position| {
                    let _ = commands.try_send(Signal::PositionChanged { position });
                }))
            },
        });

        match outcome {
            SubmitOutcome::Admitted { ticket } => {
                self.send_prompt(Some(ticket), &with_context, &message, &image_values)
                    .await;
            }
            SubmitOutcome::Rejected { reason } => {
                self.notify(&reason, NoticeLevel::Warning).await;
                self.react(&message.id, ReactionOutcome::Failed).await;
            }
            SubmitOutcome::Queued { position } => {
                self.views
                    .send(SessionEvent::Waiting {
                        text: Some(format!("waiting for a turn slot, position {position}")),
                    })
                    .await;
            }
        }
    }

    async fn check_unavailable(&self) -> Option<String> {
        let unavailable = self.options.unavailable.as_ref()?;
        unavailable(&self.provider()).await
    }

    async fn send_prompt(
        &mut self,
        ticket: Option<Ticket>,
        content: &str,
        message: &IncomingMessage,
        images: &[Value],
    ) {
        if let Some(ticket) = ticket {
            if self.ticket.is_some() {
                if self.pending_turn.is_some() {
                    // One held prompt at a time, wherever the admission came
                    // from: a second would replace the first and never run.
                    self.options.scheduler.release(&ticket);
                    self.views.send(SessionEvent::Waiting { text: None }).await;
                    self.notify(
                        "a prompt is already waiting for the running turn to settle, so this one was not taken",
                        NoticeLevel::Warning,
                    )
                    .await;
                    self.react(&message.id, ReactionOutcome::Failed).await;
                    return;
                }
                // One session runs one turn at a time: the admission keeps
                // its slot and waits for the running turn to settle, rather
                // than replacing its ticket and leaving that turn no way to
                // give its own slot back.
                self.pending_turn = Some(PendingTurn {
                    ticket,
                    content: content.to_owned(),
                    message: message.clone(),
                    images: images.to_vec(),
                });
                self.views
                    .send(SessionEvent::Waiting {
                        text: Some("waiting for the running turn to settle".to_owned()),
                    })
                    .await;
                return;
            }
            self.ticket = Some(ticket);
        }
        self.current_message_id = Some(message.id.clone());
        self.current_author_id = Some(message.author_id.clone());
        self.turn_started_at = Some(tokio::time::Instant::now());
        self.turn_first_output_at = None;
        self.turn_output_from = self.usage.output;
        self.turn_media = 0;
        self.turn_generated = 0;
        self.views.send(SessionEvent::Waiting { text: None }).await;
        self.views.send(SessionEvent::Busy { busy: true }).await;
        let content = match self.pull_request_outcome.take() {
            Some(outcome) => format!("{outcome}\n\n{content}"),
            None => content.to_owned(),
        };
        let content = match self.image_cap_note.take() {
            Some(note) => format!("{note}\n\n{content}"),
            None => content,
        };
        let content = content.as_str();

        self.log.debug(
            "sending a prompt",
            &fields([
                ("message", LogValue::from(message.id.as_str())),
                ("chars", LogValue::from(content.chars().count())),
                ("images", LogValue::from(images.len())),
            ]),
        );
        let sent = self.client.as_ref().is_some_and(|client| {
            client.prompt(
                content,
                (!images.is_empty()).then(|| images.to_vec()),
                Some(StreamingBehavior::FollowUp),
            )
        });
        if !sent {
            self.notify(
                "the agent is not accepting prompts; this session has ended",
                NoticeLevel::Warning,
            )
            .await;
            self.settle_turn(ReactionOutcome::Failed).await;
            self.finish(EndReason::Crashed).await;
        }
    }

    /// Notes something said to the people in the thread rather than to the
    /// agent.
    async fn note_aside(&mut self, content: &str, message: &IncomingMessage) {
        let said = content
            .trim_start()
            .strip_prefix(ASIDE)
            .unwrap_or_default()
            .trim()
            .to_owned();
        self.note_aside_recorded(message, &said).await;
        self.react(&message.id, ReactionOutcome::Succeeded).await;
    }

    async fn note_aside_recorded(&self, message: &IncomingMessage, text: &str) {
        self.views
            .send(SessionEvent::Aside {
                author: display_name(message),
                text: text.to_owned(),
                id: Some(message.id.clone()),
                withdrawn: false,
                from_interface: message.from_interface,
            })
            .await;
    }

    /// Redirects the turn already running.
    async fn redirect(&mut self, content: &str, message: IncomingMessage, images: Vec<Value>) {
        self.reset_idle_timer();
        self.last_speaker_id = Some(message.author_id.clone());

        self.react(&message.id, ReactionOutcome::Accepted).await;
        self.note_prompt(&message, content).await;

        let introduced = self.introduce(&message, content).await;
        let sent = self.client.as_ref().is_some_and(|client| {
            client.steer(&introduced, (!images.is_empty()).then(|| images.clone()))
        });
        if !sent {
            self.notify(
                "the agent is not accepting anything further; this session has ended",
                NoticeLevel::Warning,
            )
            .await;
            self.react(&message.id, ReactionOutcome::Failed).await;
        }
    }

    /// What the agent is told when a message it was sent is taken back while
    /// it works, so it stops acting on words that are no longer there.
    const WITHDRAWN_NOTICE: &str = "A message you were sent has been withdrawn by the person who sent it. \
        Disregard it; do not act on it further and do not reply about it.";

    /// Reconciles a message the person who sent it took back.
    ///
    /// The record is rewritten at once; its writes all go through this loop,
    /// so a running turn cannot interleave. A running turn is told straight
    /// away, since a steer joins the turn it is working in rather than
    /// opening one. Only the rewrite of the agent's own copy waits for the
    /// settle, because the agent appends to that file while it works.
    fn withdraw(&mut self, message_id: &str) -> bool {
        let state_dir = self.options.state_dir.clone();
        let said = match self
            .views
            .withdraw(message_id, || withdraw_from_record(&state_dir, message_id))
        {
            Ok(Some(said)) => said,
            Ok(None) => return false,
            Err(error) => {
                self.log.warn(
                    "a withdrawal from the record could not be made",
                    &fields([("detail", LogValue::from(error.to_string()))]),
                );
                return false;
            }
        };
        if self.ticket.is_some() {
            // Told, not corrected: mid-turn the notice reaches the working
            // agent without asking it for another turn. Once the turn has
            // settled the work is done and the rewritten copies already
            // carry the withdrawal, so telling it then would only be
            // answered once more.
            if let Some(client) = &self.client {
                client.steer(Self::WITHDRAWN_NOTICE, None);
            }
            self.pending_withdrawals.push(said);
            return true;
        }
        self.withdraw_agent_copy(&said);
        true
    }

    /// Rewrites the agent's own copy of a withdrawn message, warning when it
    /// cannot be reached.
    fn withdraw_agent_copy(&self, said: &str) {
        if let Err(error) = withdraw_from_agent_session(&self.options.state_dir, said) {
            self.log.warn(
                "a withdrawal could not reach the agent's own copy of the conversation",
                &fields([("detail", LogValue::from(error.to_string()))]),
            );
        }
    }

    /// Rewrites the agent's own copies a running turn held back. The record
    /// and the telling already happened when each withdrawal arrived.
    fn drain_withdrawals(&mut self) {
        let pending = std::mem::take(&mut self.pending_withdrawals);
        for said in pending {
            self.withdraw_agent_copy(&said);
        }
    }

    /// Releases the turn's admission slot and sets the outcome reaction.
    ///
    /// Every path that ends a turn goes through here, so the slot is released
    /// exactly once and the scheduler's view never drifts from reality.
    async fn settle_turn(&mut self, outcome: ReactionOutcome) {
        // Nothing a turn started is still running once it has settled, so no
        // call may stay open and hold the idle deadline off for good.
        self.open_tools.clear();
        let ticket = self.ticket.take();
        self.views.send(SessionEvent::Busy { busy: false }).await;
        // Now that the agent is not writing to its own conversation, anything
        // a running turn held back can be applied to it.
        self.drain_withdrawals();
        if let Some((rest, message)) = self.pending_switch.take() {
            self.switch_model(&rest, &message).await;
        }

        if let Some(ticket) = ticket
            && !self.options.scheduler.release(&ticket)
        {
            self.log.warn(
                "a turn slot was already released",
                &fields([("outcome", LogValue::from(outcome.as_str()))]),
            );
        }

        let message_id = self.current_message_id.take();
        self.current_author_id = None;
        if let Some(message_id) = message_id {
            self.react(&message_id, outcome).await;
        }
    }

    /// Opens the turn of a run the agent began by itself, to read a background
    /// agent's result.
    ///
    /// The run is already going, so it takes a turn slot whether or not one
    /// is free: queued prompts then wait behind the load it adds, and a drain
    /// waits for it to end. Nobody's message started it, so its done line
    /// pings whoever spoke last.
    async fn begin_unprompted_turn(&mut self) {
        if self.ticket.is_some() || self.turn_started_at.is_some() {
            return;
        }
        self.log.info(
            "the agent woke to read a background agent's result",
            &fields([("agents", LogValue::from(self.background_agents.len()))]),
        );
        self.turn += 1;
        self.turn_delegations = self.new_delegations();
        self.views
            .send(SessionEvent::BeginTurn { turn: self.turn })
            .await;
        self.ticket = Some(self.options.scheduler.admit_running());
        self.turn_started_at = Some(tokio::time::Instant::now());
        self.turn_first_output_at = None;
        self.turn_output_from = self.usage.output;
        self.turn_media = 0;
        self.turn_generated = 0;
        self.views.send(SessionEvent::Busy { busy: true }).await;
        self.reset_idle_timer();
    }

    /// Notes the background agents whose results a user message carries,
    /// which the agent reads once each one ends.
    async fn note_user_text(&mut self, text: &str) {
        let mut ended = false;
        for agent in background_agents_reported(text) {
            ended |= self.background_agents.remove(&agent);
        }
        if ended {
            self.report_background_agents().await;
        }
    }

    /// Tells the views how many background agents are at work, so a drain
    /// can wait for them.
    async fn report_background_agents(&self) {
        self.views
            .send(SessionEvent::BackgroundAgents {
                running: self.background_agents.len(),
            })
            .await;
    }

    /// Starts a prompt the queue admitted while a turn ran, once that turn
    /// has settled.
    ///
    /// The admission kept its scheduler slot while it waited, so starting it
    /// here needs nothing newly granted: the session runs it as its next
    /// turn.
    async fn start_pending_turn(&mut self) {
        if self.ended {
            return;
        }
        let Some(pending) = self.pending_turn.take() else {
            return;
        };
        self.send_prompt(
            Some(pending.ticket),
            &pending.content,
            &pending.message,
            &pending.images,
        )
        .await;
    }

    /// Takes in the agent's latest report of what the session has spent.
    ///
    /// The agent reports running totals after every request, so each report
    /// replaces the last. Adding them up counted every earlier request again
    /// with each new one.
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "the agent reports token counts as whole numbers in float fields"
    )]
    async fn accrue(&mut self, usage: &Usage) {
        let context_window = self
            .client
            .as_ref()
            .and_then(AgentClient::context_window)
            .map(|window| window as u64);
        let total = &mut self.usage;
        total.input = usage.input as u64;
        total.output = usage.output as u64;
        total.cache_read = usage.cache_read as u64;
        total.cache_write = usage.cache_write as u64;
        total.total_tokens = usage.total_tokens as u64;
        total.cost = usage.cost;
        total.context_tokens = usage.context as u64;
        total.context_window = context_window.or(total.context_window);
        total.turns += 1;
        if let Some(model) = &usage.model {
            self.reported_model = Some(model.clone());
        }
        self.usage.model = self.reported_model.clone().or_else(|| self.shown_model());
        let current = self.usage.clone();
        self.views
            .send(SessionEvent::Usage { usage: current })
            .await;
    }

    fn build_handlers(&self) -> AgentHandlers {
        let commands = self.commands.clone();
        let mut handlers = AgentHandlers::default();
        macro_rules! on {
            ($field:ident, $type:ty, $make:expr) => {{
                let commands = commands.clone();
                handlers.$field = Some(Box::new(move |input: $type| {
                    let _ = commands.try_send($make(input));
                }));
            }};
        }
        on!(on_turn_start, (), |(): ()| Signal::TurnStart);
        on!(on_unprompted_turn, (), |(): ()| Signal::UnpromptedTurn);
        on!(on_user_text, String, Signal::UserText);
        on!(on_thinking, (), |(): ()| Signal::Thinking);
        on!(on_assistant_text, String, Signal::AssistantText);
        on!(on_turn_settled, (bool, Option<String>), |(
            produced,
            failure,
        )| {
            Signal::TurnSettled { produced, failure }
        });
        on!(on_tool_start, (String, String, Option<String>), |(
            id,
            name,
            target,
        )| {
            Signal::ToolStart { id, name, target }
        });
        on!(on_tool_progress, (String, String), |(id, text)| {
            Signal::ToolProgress { id, text }
        });
        on!(
            on_tool_end,
            (String, String, bool, String, Vec<ProducedMedia>),
            |(id, name, failed, output, media)| {
                Signal::ToolEnd {
                    id,
                    name,
                    failed,
                    output,
                    media,
                }
            }
        );
        on!(on_agent_media, ProducedMedia, Signal::AgentMedia);
        on!(on_thought, String, Signal::Thought);
        on!(on_usage, Usage, Signal::Usage);
        on!(on_error, String, Signal::Error);
        on!(on_command_rejected, (String, String), |(
            command,
            detail,
        )| {
            Signal::CommandRejected { command, detail }
        });
        on!(on_retry, String, Signal::Retry);
        on!(on_quota_spent, String, Signal::QuotaSpent);
        on!(on_dialog, DialogRequest, Signal::Dialog);
        on!(on_dialog_timeout, DialogRequest, |_| Signal::DialogTimeout);
        on!(on_unsupported_dialog, String, |_| Signal::UnsupportedDialog);
        on!(on_protocol_violation, String, Signal::ProtocolViolation);
        on!(on_exit, (i64, bool), |(code, during_turn)| Signal::Exit {
            code,
            during_turn
        });
        handlers
    }

    /// What the session has spent, as the done line shows it, once the agent
    /// has reported anything.
    #[expect(
        clippy::cast_precision_loss,
        reason = "token totals sit far below f64's exact range"
    )]
    fn shown_usage(&self) -> Option<crate::chat::render::Usage> {
        if self.usage.turns == 0 {
            return None;
        }
        Some(crate::chat::render::Usage {
            input: self.usage.input as f64,
            cache_read: self.usage.cache_read as f64,
            cache_write: self.usage.cache_write as f64,
            total_tokens: self.usage.total_tokens as f64,
            cost: self.usage.cost,
            context_tokens: self.usage.context_tokens as f64,
            context_window: self
                .usage
                .context_window
                .map_or(0.0, |window| window as f64),
            output_rate: self.turn_started_at.and_then(|started| {
                crate::chat::render::output_rate(
                    self.usage.output.saturating_sub(self.turn_output_from),
                    millis(started.elapsed()),
                )
            }),
        })
    }

    async fn on_settled(&mut self, produced: bool, failure: Option<&str>) {
        self.log.debug(
            "the turn settled",
            &fields([("produced", LogValue::from(produced))]),
        );
        if let Some(failure) = failure {
            self.log.warn(
                "the turn failed",
                &fields([("detail", LogValue::from(failure))]),
            );
        }
        self.options.scheduler.note_success();
        self.harvest_memory().await;
        self.open_requested_pull_request().await;
        if self.ended {
            // A pull request failure never ends a session; a protocol
            // violation during the settle could have.
            return;
        }

        // The agent's own words were posted as it produced them. This closes
        // the turn and pings whoever asked, which is the point of driving it
        // remotely.
        //
        // The turn's own author is cleared when a turn settles, so a settle
        // that arrives without one falls back to whoever last spoke rather
        // than to nobody. A queued message must not lose its ping.
        let who = self
            .current_author_id
            .clone()
            .or_else(|| self.last_speaker_id.clone())
            .unwrap_or_else(|| self.options.owner_id.clone());
        let mention = format!("<@{who}> ");
        let spent = self.shown_usage();

        // A turn that failed is not a turn that had nothing to say. Saying so
        // is the difference between "the model was brief" and "the request
        // never reached it", which otherwise look identical from the thread.
        // Said on every ending, including a failure: how long it took before
        // giving up is as much worth knowing as how long a good turn took.
        let took = self.turn_started_at.map(|started| {
            (
                self.turn_first_output_at
                    .map(|first| millis(first.duration_since(started))),
                millis(started.elapsed()),
            )
        });
        let timing = took.map_or_else(String::new, |(first, wall)| {
            crate::chat::render::turn_timing(first, wall)
        });
        // What the agent said answered the turn, rather than what the session
        // was last asked to run: a switch the agent refused must not be
        // reported as though it had taken.
        let answered = self
            .reported_model
            .clone()
            .or_else(|| self.running_model())
            .unwrap_or_default();
        let summary = crate::chat::render::turn_summary(Some(&answered), &timing, spent.as_ref());
        let mut card = crate::chat::render::turn_card(
            Some(&answered),
            took,
            spent.as_ref(),
            produced,
            failure,
        );
        let spent = if summary.is_empty() {
            String::new()
        } else {
            format!(" {summary}")
        };

        let ending = match (produced, failure) {
            (_, Some(failure)) => {
                format!("{} the turn failed: {failure}{spent}", marker("failed"))
            }
            (true, None) => format!("{}{spent}", marker("done")),
            (false, None) => {
                format!(
                    "{} the turn finished without producing any output{spent}",
                    marker("done")
                )
            }
        };
        let ending = self.note_running_agents(ending, &mut card);
        // A warning rather than a done: the session is still alive and the
        // prompt can be sent again, which is not what "done" invites.
        self.views
            .send(SessionEvent::Notice {
                text: format!("{mention}{ending}"),
                level: if failure.is_none() {
                    NoticeLevel::Done
                } else {
                    NoticeLevel::Warning
                },
                card: Some(card),
            })
            .await;
        self.save_status();

        let interrupted = self.aborting;
        self.settle_turn(if interrupted {
            ReactionOutcome::Interrupted
        } else {
            ReactionOutcome::Succeeded
        })
        .await;
        self.turn_delegations = None;
        self.turn_started_at = None;
        self.turn_first_output_at = None;
        self.aborting = false;
        if let Some(handle) = self.abort_timer.take() {
            self.timers.clear_timeout(handle);
        }
        self.abort_in_flight = false;
        self.reset_idle_timer();
        self.start_pending_turn().await;
    }

    /// Adds the background agents still at work to a settled turn's done line
    /// and card. The turn is over, but work it started is not, and without
    /// this a reader takes "done" to mean nothing more will come.
    fn note_running_agents(&self, ending: String, card: &mut Card) -> String {
        let running = self.background_agents.len();
        if running == 0 {
            return ending;
        }
        let still = crate::chat::render::agents_still_running(running);
        card.fields.push(CardField {
            name: "Agents".to_owned(),
            value: still.clone(),
            inline: true,
        });
        format!("{ending} | {still}")
    }

    /// Shows where a running tool call has got to, or what an agent it
    /// started is doing.
    ///
    /// The only thing that arrives during a long call: a `swarm` says nothing
    /// between its start and its return, and a `shell` command says nothing
    /// between its start and its exit. Shown at a bounded rate rather than per
    /// update, because a batch of twenty-four children reports far more often
    /// than a thread can be edited, and the newest line is the one worth
    /// reading.
    async fn on_tool_progress(&mut self, _id: &str, text: &str) {
        // A call that is reporting is a session that is working, whatever it
        // has to say and however long ago the last line went up.
        self.reset_idle_timer();

        let line = progress_line(text);
        if line.is_empty() {
            return;
        }
        let now = now_ms();
        if now - self.progress_shown_at < PROGRESS_INTERVAL_MS {
            return;
        }
        self.progress_shown_at = now;
        self.views
            .send(SessionEvent::Activity { line, tool: None })
            .await;
    }

    async fn on_tool_end(
        &mut self,
        id: &str,
        name: &str,
        failed: bool,
        output: &str,
        media: &[ProducedMedia],
    ) {
        self.open_tools.remove(id);
        if !failed
            && name == "agent"
            && let Some(agent) = background_agent_started(output)
            && self.background_agents.insert(agent)
        {
            self.report_background_agents().await;
        }
        if !failed && EDITING_TOOLS.contains(&name) {
            self.report_edit(name, id).await;
        }
        if !failed {
            let generated = GENERATING_TOOLS.contains(&name);
            for item in media {
                self.on_media(item, generated).await;
            }
        }

        // Kept whole rather than truncated as the thread shows it: a
        // delegation about a log is worth nothing if it is asked about the
        // first page of one.
        if !id.is_empty() {
            let mut outputs = self.outputs.lock().expect("the tool output list");
            if let Some(existing) = outputs.iter_mut().find(|(kept, _)| kept == id) {
                existing.1.replace_range(.., output);
            } else {
                outputs.push((id.to_owned(), output.to_owned()));
            }
            while outputs.len() > MAX_REMEMBERED_OUTPUTS {
                outputs.remove(0);
            }
        }

        // Reported whatever the thread is configured to forward, because a
        // surface that can fold output away has no reason to be spared it.
        self.views
            .send(SessionEvent::ToolResult {
                result: ToolResult {
                    id: id.to_owned(),
                    name: name.to_owned(),
                    failed,
                    output: truncate(output, self.options.config.output.max_tool_output_chars),
                },
            })
            .await;
        // The result was reported once, above. Each surface decides whether
        // to show it, so it is not also posted here as though the agent had
        // said it, which would show it twice wherever it is already attached
        // to the call it came from.
        if failed && !self.options.config.output.forward_tool_output {
            self.views
                .send(SessionEvent::Activity {
                    line: tool_line(name, Some("failed")),
                    tool: Some(ToolActivity {
                        id: Some(id.to_owned()),
                        name: name.to_owned(),
                        target: None,
                        failed: Some(true),
                    }),
                })
                .await;
        }
    }

    /// What the agent's dying words say went wrong, when they say anything.
    ///
    /// Quotes the line that said it, because that line is what names the
    /// file or mount, and the reason alone leaves a reader guessing which.
    fn diagnose(&self, words: &str) -> Option<String> {
        let said = |needles: &[&str]| {
            words
                .lines()
                .find(|line| {
                    let lower = line.to_lowercase();
                    needles.iter().any(|needle| lower.contains(needle))
                })
                .map(|line| first_line(line.trim()))
        };
        if let Some(line) = said(&["enospc", "no space left on device"]) {
            let sandbox = &self.options.config.sandbox;
            let tmp = if sandbox.disk_tmp {
                "/tmp is on the host disk because sandbox.diskTmp is on".to_owned()
            } else {
                format!(
                    "/tmp is a {} in-memory tmpfs (raise sandbox.tmpSize, or turn on \
                     sandbox.diskTmp to put it on disk)",
                    sandbox.tmp_size
                )
            };
            return Some(format!(
                "it ran out of space while writing, saying \"{line}\". In the sandbox, \
                 {tmp}, and /dev/shm is {} (raise sandbox.shmSize)",
                sandbox.shm_size
            ));
        }
        if let Some(line) = said(&["enomem", "out of memory", "cannot allocate memory"]) {
            return Some(format!(
                "the host it runs on has run out of memory, saying \"{line}\""
            ));
        }
        if let Some(line) = said(&["eacces", "permission denied"]) {
            return Some(format!(
                "it was refused permission to something it needs, saying \"{line}\""
            ));
        }
        None
    }

    async fn on_exit(&mut self, code: i64, during_turn: bool) {
        if self.ended {
            return;
        }

        let words = self
            .client
            .as_ref()
            .map_or_else(String::new, AgentClient::dying_words);
        if let Some(named) = self.diagnose(&words) {
            self.end_because(
                EndReason::ResourceLimit,
                &format!("this session stopped because {named}. {CONTINUE_HINT}"),
            )
            .await;
            return;
        }

        // 137 is SIGKILL, which is how a container killed for exceeding a
        // limit ends. Naming the limit beats reporting a generic crash, and
        // saying that the kill was a signal keeps it from being read as the
        // only explanation when it is one of two.
        if code == 137 {
            let sandbox = &self.options.config.sandbox;
            self.end_because(
                EndReason::ResourceLimit,
                &format!(
                    "the session was killed by SIGKILL, which is how a configured resource limit \
                     (memory {}, cpus {}, pids {}) is enforced, and how anything else that means \
                     to be final kills a process. {CONTINUE_HINT}",
                    sandbox.memory, sandbox.cpus, sandbox.pids
                ),
            )
            .await;
            return;
        }

        // Above 128 is a shell's way of saying a signal killed the process,
        // and the sandbox reports it that way too. Naming the signal says the
        // agent did not fail on its own, which is the difference between a
        // bug to look for and a kill to account for.
        if let Some(signal) = killed_by(code) {
            let doing = if during_turn {
                "while a turn was running"
            } else {
                "while it was idle"
            };
            self.end_because(
                EndReason::Crashed,
                &format!(
                    "this session was killed by {} {doing}. Something sent it a signal rather \
                     than it exiting on its own, and a command the agent ran can do that: \
                     `pkill -f` matches every process whose command line holds the pattern, the \
                     agent's own included. {CONTINUE_HINT}",
                    signal_name(signal)
                ),
            )
            .await;
            return;
        }

        // Whatever it last said, so a reader has something to act on rather
        // than a number.
        let said = words
            .split('\n')
            .rev()
            .find(|line| !line.trim().is_empty())
            .map(first_line)
            .unwrap_or_default();
        let detail = if said.is_empty() {
            format!("this session ended unexpectedly with exit code {code}")
        } else {
            format!("this session ended unexpectedly with exit code {code}: {said}")
        };
        self.end_because(EndReason::Crashed, &detail).await;
    }

    /// Writes the git configuration into the agent's own home.
    ///
    /// Into the home rather than the project: a configuration in the working
    /// tree is one the agent could commit by accident, and it would follow
    /// the code into whatever it opens a pull request against.
    fn write_git_config(&self, forge: Option<&ForgeConfig>) {
        let Some(forge) = forge else { return };
        let home = std::path::Path::new(&self.options.state_dir).join("home");
        // Through the state directory, which a session also writes: a link
        // planted at one of these names would otherwise have the daemon
        // truncate whatever it points at.
        let written = std::fs::create_dir_all(&home).and_then(|()| {
            paths::write_beneath(
                &self.options.state_dir,
                &format!("home/{GITCONFIG_FILENAME}"),
                git_config_contents(forge).as_bytes(),
            )
        });
        if let Err(error) = written {
            self.log.warn(
                "could not write the git configuration",
                &fields([("detail", LogValue::from(error.to_string()))]),
            );
        }
    }

    /// Puts the wrappers a session runs in place of the real program.
    fn write_agent_bin(&self, forge: Option<&ForgeConfig>) {
        let bin = std::path::Path::new(&self.options.state_dir)
            .join("home")
            .join("bin");
        let delegate = self.options.config.agent.delegate.as_ref();
        let written = std::fs::create_dir_all(&bin).and_then(|()| {
            // As with the git configuration: resolved by the kernel, because
            // a session can write this tree and these names are predictable.
            use std::io::Write;
            let executable = paths::OpenOptions::truncate_mode(0o755);
            if let Some(delegate) = delegate {
                let mut file = paths::open_beneath(
                    &self.options.state_dir,
                    &format!("home/bin/{DELEGATE_COMMAND}"),
                    &executable,
                )?;
                file.write_all(delegate_command_contents(delegate.deadline_ms).as_bytes())?;
            }
            match forge.map(|forge| forge.kind) {
                Some(ForgeKind::Github) => {
                    let mut file = paths::open_beneath(
                        &self.options.state_dir,
                        &format!("home/bin/{GH_SHIM_FILENAME}"),
                        &executable,
                    )?;
                    file.write_all(
                        gh_shim_contents(forge.is_some_and(|forge| forge.app.is_some())).as_bytes(),
                    )?;
                }
                // A forge without a `gh` to stand in for still needs
                // something git can ask its credential of, and a `gh` that
                // refuses, since the agent reaches for it the same as any
                // other session and a real one, where an image happens to
                // carry it, would take the call to GitHub.
                Some(ForgeKind::Forgejo) => {
                    for (name, contents) in [
                        (
                            format!("home/bin/{FORGE_CREDENTIAL_FILENAME}"),
                            forge_credential_contents(),
                        ),
                        (
                            format!("home/bin/{GH_SHIM_FILENAME}"),
                            forge_gh_shim_contents(),
                        ),
                    ] {
                        let mut file =
                            paths::open_beneath(&self.options.state_dir, &name, &executable)?;
                        file.write_all(contents.as_bytes())?;
                    }
                }
                None => {}
            }
            if self.options.memory.is_some() {
                let mut file = paths::open_beneath(
                    &self.options.state_dir,
                    &format!("home/bin/{RECALL_COMMAND}"),
                    &executable,
                )?;
                file.write_all(recall_command_contents().as_bytes())?;
            }
            Ok(())
        });
        if let Err(error) = written {
            self.log.warn(
                "could not write the agent's wrappers",
                &fields([("detail", LogValue::from(error.to_string()))]),
            );
        }
    }

    /// The operator's standing instructions, when a file of them is
    /// configured.
    fn house_rules(&self) -> Option<String> {
        let path = self.options.config.agent.rules_path.as_ref()?;
        match std::fs::read_to_string(path).map(|text| rules_block(&text).unwrap_or_default()) {
            Ok(block) => Some(block),
            Err(error) => {
                self.log.warn(
                    "the house rules could not be read",
                    &fields([
                        ("path", LogValue::from(path.as_str())),
                        ("detail", LogValue::from(error.to_string())),
                    ]),
                );
                None
            }
        }
    }

    /// True when this account may change what the session is doing.
    fn may_control(&self, author_id: &str) -> bool {
        author_id == self.options.owner_id
            || self.options.operator_ids.contains(&author_id.to_owned())
    }

    /// True when this account may prompt the agent and read the project.
    fn may_take_part(&self, author_id: &str) -> bool {
        self.may_control(author_id) || self.guests.contains(author_id)
    }

    fn not_invited(&self) -> String {
        format!(
            "<@{}> has not invited you to this thread; they can with `!allow`",
            self.options.owner_id
        )
    }

    /// Notes that somebody asked for something.
    async fn note_prompt(&self, message: &IncomingMessage, text: &str) {
        self.views
            .send(SessionEvent::Prompt {
                author: display_name(message),
                text: text.to_owned(),
                id: Some(message.id.clone()),
                withdrawn: false,
                from_interface: message.from_interface,
            })
            .await;
    }

    /// Builds the delegations one turn may make, when a model is configured.
    ///
    /// The endpoint is the provider's own, so the cheaper model is reached
    /// with the same credential over the same connection as the session's.
    fn new_delegations(&self) -> Option<TurnDelegations<SessionSources, HttpSender>> {
        let delegate = self.options.config.agent.delegate.as_ref()?;
        let base_url = delegate
            .base_url
            .clone()
            .or_else(|| self.options.delegate_base_url.clone())?;
        let scheduler = Arc::clone(&self.options.scheduler);
        Some(TurnDelegations::new(
            &self.options.id,
            Endpoint {
                base_url,
                model: delegate.model.clone(),
                credential: self.options.config.agent.credential().to_owned(),
            },
            scheduler,
            Arc::new(SessionSources {
                project_root: self.options.project.path.clone(),
                outputs: Arc::clone(&self.outputs),
                project_path: self.options.project.path.clone(),
                max_attachment_bytes: self.options.config.output.max_attachment_bytes,
            }),
            delegate.deadline_ms,
            delegate.per_turn as usize,
            Arc::new(HttpSender),
        ))
    }

    /// The provider this session runs on: what was asked for, else
    /// configured.
    /// Marks the moment this turn first produced something, once.
    fn note_first_output(&mut self) {
        if self.turn_started_at.is_some() && self.turn_first_output_at.is_none() {
            self.turn_first_output_at = Some(tokio::time::Instant::now());
        }
    }

    fn provider(&self) -> String {
        self.switched
            .as_ref()
            .map(|(provider, _)| provider.clone())
            .or_else(|| {
                self.options
                    .chosen
                    .as_ref()
                    .and_then(|chosen| chosen.provider.clone())
            })
            .or_else(|| {
                crate::session::model::configured_model(&self.options.config.agent)
                    .and_then(|configured| configured.provider)
            })
            .unwrap_or_else(|| self.options.config.agent.provider.clone())
    }

    /// The model this session runs on, as `provider/model` the way `!model`
    /// lists it, from what errand itself chose: a switch, then the model the
    /// session was started on, then the configured one.
    ///
    /// Never read from what the agent reported, since the agent names no
    /// model in its usage and this is what fills that in.
    fn shown_model(&self) -> Option<String> {
        let model = self
            .switched
            .as_ref()
            .map(|(_, model)| model.clone())
            .or_else(|| {
                self.options
                    .chosen
                    .as_ref()
                    .map(|chosen| chosen.model.clone())
            })
            .or_else(|| {
                crate::session::model::configured_model(&self.options.config.agent)
                    .map(|configured| configured.model)
            })?;
        Some(format!("{}/{model}", self.provider()))
    }

    /// Tells every view which model the session runs on without waiting for
    /// a turn, so the interface names it from the start and straight after a
    /// switch rather than showing the host's default.
    pub(super) async fn publish_model(&mut self) {
        let Some(model) = self.shown_model() else {
            return;
        };
        self.usage.model = Some(model);
        self.views
            .send(SessionEvent::Usage {
                usage: self.usage.clone(),
            })
            .await;
    }

    /// The model this session runs on, as a name to show somebody.
    ///
    /// A switch is the most recent thing anyone said about it, so it is read
    /// first. Only after that is what the agent last reported, which settles
    /// a pattern into the model it actually picked but says nothing about a
    /// switch made since the last turn.
    fn running_model(&self) -> Option<String> {
        self.switched
            .as_ref()
            .map(|(_, model)| model.clone())
            .or_else(|| {
                self.options
                    .chosen
                    .as_ref()
                    .map(|chosen| chosen.model.clone())
            })
            .or_else(|| self.reported_model.clone())
            .or_else(|| {
                crate::session::model::configured_model(&self.options.config.agent)
                    .map(|configured| configured.model)
            })
    }

    /// The model this session runs on, on that provider.
    fn model(&self) -> Option<String> {
        self.switched
            .as_ref()
            .map(|(_, model)| model.clone())
            .or_else(|| {
                self.options
                    .chosen
                    .as_ref()
                    .map(|chosen| chosen.model.clone())
            })
            .or_else(|| {
                crate::session::model::configured_model(&self.options.config.agent)
                    .map(|configured| configured.model)
            })
    }

    /// Begins answering the delegations the agent asks for.
    fn start_delegating(&mut self) {
        if self.options.config.agent.delegate.is_none() {
            return;
        }

        let watcher = Delegating::new(
            std::path::Path::new(&self.options.state_dir),
            self.log.clone(),
            {
                let commands = self.commands.clone();
                Arc::new(move |outcome: Reported| {
                    let _ = commands.try_send(Signal::DelegationReported(outcome));
                })
            },
        );
        self.watcher = Some(watcher);
        self.schedule_delegating();
    }

    /// Begins answering the recall requests the agent makes, when memory is on.
    fn start_recalling(&mut self) {
        let Some(memory) = self.options.memory.clone() else {
            return;
        };
        self.recaller = Some(Recalling::new(
            std::path::Path::new(&self.options.state_dir),
            memory,
            self.options.owner_id.clone(),
            self.options.project.name.clone(),
            self.log.clone(),
        ));
        self.schedule_recalling();
    }

    /// Reports a delegation and keeps a running total of what it bought.
    async fn note_delegation(&mut self, reported: Reported) {
        self.delegated_asked += 1;

        if let DelegationOutcome::Refused(refused) = &reported.outcome {
            self.views
                .send(SessionEvent::Delegation {
                    delegated: Delegated {
                        question: reported.asked,
                        refused: Some(refused.refused.clone()),
                        ..Default::default()
                    },
                })
                .await;
            return;
        }

        let DelegationOutcome::Ready(answer) = &reported.outcome else {
            return;
        };
        self.delegated_answered += 1;
        self.delegated_tokens += answer.tokens.unwrap_or(0);
        self.delegated_kept_out += answer.kept_out;

        self.views
            .send(SessionEvent::Delegation {
                delegated: Delegated {
                    question: reported.asked,
                    model: Some(answer.model.clone()),
                    describes: Some(answer.describes.clone()),
                    answer: Some(answer.text.clone()),
                    tokens: answer.tokens,
                    kept_out: Some(answer.kept_out),
                    ..Default::default()
                },
            })
            .await;
    }

    /// The environment one session starts in, with the variable each
    /// provider's key travels in.
    ///
    /// Every defined provider's key crosses, so the agent can switch to any
    /// of them. Under `egress.mode = proxy` the session's broker swaps each
    /// for its nonce on the way in, under either backend, and drops the ones
    /// it has no route to, so no real provider key crosses there. The forge
    /// token crosses whole.
    fn launch_env(
        &self,
        forge: Option<&ForgeConfig>,
    ) -> (BTreeMap<String, String>, BTreeMap<String, String>) {
        let mut env = BTreeMap::new();
        let agent = &self.options.config.agent;
        let credential_names = agent.credential_vars();
        for (provider, name) in &credential_names {
            // The map holds only providers that have a key, so each has one.
            let credential = agent
                .credential_of(provider)
                .expect("a provider given a variable has a key");
            env.insert(name.clone(), credential.to_owned());
        }
        if let Some(forge) = forge {
            // A forge credential crosses too. Reading issues and leaving
            // comments is most of working on somebody's repository, and none
            // of it is possible without one. Pull requests are still composed
            // by the daemon. With an App the credential is a minted token the
            // wrapper reads from a file, so the daemon's own never crosses.
            if forge.app.is_none() {
                env.insert(TOKEN_VARIABLE.to_owned(), forge.token.clone());
            }
            for (name, value) in git_identity_env(forge) {
                env.insert(name, value);
            }
        }

        // Kage keeps sessions, configuration, and caches under the XDG roots.
        // Pointing all four at one directory inside the session state keeps
        // everything it records beside the transcript, where a revived
        // session finds it again.
        for root in [
            "XDG_DATA_HOME",
            "XDG_CONFIG_HOME",
            "XDG_CACHE_HOME",
            "XDG_STATE_HOME",
        ] {
            env.insert(
                root.to_owned(),
                crate::sandbox::backend::KAGE_HOME.to_owned(),
            );
        }
        (env, credential_names)
    }

    /// The agent's recorded session, when a previous start stored one, so a
    /// revived session reopens its history instead of starting blank.
    fn kage_session_id(&self) -> Option<String> {
        match paths::read_beneath(
            &self.options.state_dir,
            KAGE_SESSION_FILENAME,
            MAX_SESSION_ID_BYTES,
        ) {
            Ok(id) => Some(id.trim().to_owned()).filter(|id| !id.is_empty()),
            Err(error) => {
                if error.kind() != std::io::ErrorKind::NotFound {
                    self.log.warn(
                        "the recorded agent session could not be read; starting fresh",
                        &fields([
                            (
                                "path",
                                format!("{}/{KAGE_SESSION_FILENAME}", self.options.state_dir)
                                    .into(),
                            ),
                            ("detail", error.to_string().into()),
                        ]),
                    );
                }
                None
            }
        }
    }

    /// Stores the agent's recorded session in the state directory, where the
    /// next start finds it. The agent can write that directory, so a link
    /// planted at the name makes the write fail and nothing is stored.
    fn remember_kage_session_id(&self) {
        let Some(id) = self.client.as_ref().and_then(AgentClient::agent_session_id) else {
            return;
        };
        let _ = paths::write_beneath(
            &self.options.state_dir,
            KAGE_SESSION_FILENAME,
            id.as_bytes(),
        );
    }

    /// Ends the session when its disk use cannot be measured.
    async fn end_for_unreadable_disk(&mut self, path: PathBuf) {
        self.log.warn(
            "session stopped because its disk use could not be read",
            &fields([("path", path.display().to_string().into())]),
        );
        self.end_because(
            EndReason::ResourceLimit,
            &format!(
                "this session stopped because {} could not be read, and it will not run without a disk bound",
                path.display()
            ),
        )
        .await;
    }

    /// Records what the project already held, then watches how much the
    /// session adds to it.
    async fn start_disk_watch(&mut self) {
        let Some(budget) = parse_size(&self.options.config.sandbox.disk) else {
            return;
        };
        if budget == 0 {
            return;
        }

        self.disk_baseline = match self.measure_disk().await {
            Ok(baseline) => baseline,
            Err(path) => {
                self.end_for_unreadable_disk(path).await;
                return;
            }
        };
        if self.ended {
            return;
        }
        self.disk_last_at = now_ms();
        // The first interval is short on purpose: nothing has been observed
        // yet, so there is no rate to pace against, and waiting the
        // configured interval is exactly the window a fast writer would use
        // to pass the budget.
        self.disk_timer = Some(self.timers.set_timeout(SessionTimer::Disk, MIN_CHECK_MS));
    }

    #[expect(
        clippy::unused_async,
        clippy::unused_async_trait_impl,
        reason = "keeping the signature async keeps every caller's await uniform"
    )]
    async fn measure_disk(&self) -> Result<u64, PathBuf> {
        let project = tree_bytes(&self.options.project.path)
            .ok_or_else(|| PathBuf::from(&self.options.project.path))?;
        let state = tree_bytes(&self.options.state_dir)
            .ok_or_else(|| PathBuf::from(&self.options.state_dir))?;
        Ok(project + state)
    }

    /// Ends the session once it has written more than its budget.
    ///
    /// This is a measurement rather than a boundary: the agent can exceed the
    /// budget between two checks, and nothing here can stop it mid-write.
    /// What it does guarantee is that a session filling a disk stops rather
    /// than continuing until the disk is full.
    #[expect(
        clippy::cast_precision_loss,
        reason = "byte counts sit far below f64's exact range"
    )]
    async fn check_disk(&mut self) {
        if self.ended {
            return;
        }

        let budget = parse_size(&self.options.config.sandbox.disk).unwrap_or(0);
        let written = match self.measure_disk().await {
            Ok(total) => total.saturating_sub(self.disk_baseline),
            Err(path) => {
                self.end_for_unreadable_disk(path).await;
                return;
            }
        };
        if self.ended {
            return;
        }

        match verdict(written, budget) {
            Verdict::Over => {
                self.log.warn(
                    "session stopped for writing past its disk budget",
                    &fields([
                        ("written", LogValue::from(written)),
                        ("budget", LogValue::from(budget)),
                    ]),
                );
                self.end_because(
                    EndReason::ResourceLimit,
                    &format!(
                        "this session stopped after writing {}, past its {} budget",
                        byte_count(written as f64),
                        byte_count(budget as f64)
                    ),
                )
                .await;
                return;
            }
            Verdict::Close if !self.disk_warned => {
                self.disk_warned = true;
                self.views
                    .send(SessionEvent::Notice {
                        text: format!(
                            "this session has written {} of its {} budget, and ends if it passes it",
                            byte_count(written as f64),
                            byte_count(budget as f64)
                        ),
                        level: NoticeLevel::Warning,
                        card: None,
                    })
                    .await;
            }
            _ => {}
        }

        let now = now_ms();
        let next = next_check_ms(
            written,
            self.disk_last_written,
            budget,
            (now - self.disk_last_at).max(0).cast_unsigned(),
            self.options.config.sandbox.disk_check_ms,
        );
        self.disk_last_written = written;
        self.disk_last_at = now;
        self.disk_timer = Some(self.timers.set_timeout(SessionTimer::Disk, next));
    }

    fn reset_idle_timer(&mut self) {
        self.last_active = now_ms();
        if let Some(handle) = self.idle_timer.take() {
            self.timers.clear_timeout(handle);
        }
        self.idle_timer = Some(
            self.timers
                .set_timeout(SessionTimer::Idle, self.options.config.timeouts.idle_ms),
        );
    }

    /// Ends the session, saying so only when there is something to say.
    ///
    /// A session that idles out, or that goes down with the daemon, is picked
    /// up again by the next message in its thread, and the resumed session
    /// announces itself. Announcing the pause as well would be a message in
    /// every thread that says nothing a reader has to act on.
    ///
    /// A failure is different: it stopped part way through something, and
    /// somebody should know why. And a thread archived from outside is left
    /// alone, because posting into it would open it again, which is the
    /// opposite of what whoever archived it asked for.
    async fn end_because(&mut self, why: EndReason, detail: &str) {
        if self.ended {
            return;
        }

        if !is_quiet_ending(why) {
            self.views
                .send(SessionEvent::Notice {
                    text: connection_line(detail),
                    level: NoticeLevel::Ended,
                    card: None,
                })
                .await;
        }
        self.finish(why).await;
    }

    /// Tears everything down exactly once: pending dialogs, the turn slot,
    /// the queued prompts, the sandbox, and the session reservation.
    async fn finish(&mut self, why: EndReason) {
        if self.ended {
            return;
        }
        self.ended = true;

        for timer in [
            self.idle_timer.take(),
            self.disk_timer.take(),
            self.delegating_timer.take(),
            self.recalling_timer.take(),
            self.abort_timer.take(),
            self.github_timer.take(),
        ]
        .into_iter()
        .flatten()
        {
            self.timers.clear_timeout(timer);
        }
        self.drop_github_token().await;

        if let Some(client) = self.client.as_ref() {
            client.cancel_dialogs();
        }
        let interrupted = matches!(why, EndReason::Stopped | EndReason::Unresponsive);
        self.settle_turn(if interrupted {
            ReactionOutcome::Interrupted
        } else {
            ReactionOutcome::Failed
        })
        .await;
        self.options.scheduler.cancel_session(&self.options.id);
        // A turn admitted while another ran never started; its slot goes
        // back with the session rather than with the struct's drop, and the
        // message it was asked in is marked rather than left accepted.
        if let Some(pending) = self.pending_turn.take() {
            self.react(&pending.message.id, ReactionOutcome::Failed)
                .await;
            self.options.scheduler.release(&pending.ticket);
        }

        if let Some(sandbox) = &self.sandbox {
            let _ = (sandbox.stop)().await;
        }

        self.options.scheduler.release_session();
        self.views.send(SessionEvent::Waiting { text: None }).await;
        self.views.send(SessionEvent::Close { reason: why }).await;
        self.log.info(
            "session ended",
            &fields([("reason", LogValue::from(end_reason_name(why)))]),
        );
        (self.options.on_ended)(why);
    }
}

/// An attachment note and the images to hand over with it.
#[derive(Default)]
struct Attached {
    note: String,
    images: Vec<AgentImage>,
}

/// An image as the prompt carries it.
fn image_value(image: &AgentImage) -> Value {
    json!({
        "type": image.r#type,
        "data": image.data,
        "mimeType": image.mime_type,
    })
}

/// Whoever asked for a pull request.
struct Asked {
    id: String,
    name: Option<String>,
}

/// The name a message is shown under.
fn display_name(message: &IncomingMessage) -> String {
    message
        .author_name
        .clone()
        .unwrap_or_else(|| message.author_id.clone())
}

/// The name an end reason is written with.
fn end_reason_name(why: EndReason) -> &'static str {
    match why {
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

/// Builds the attachment fetcher the session uses when none is injected.
///
/// The allowlist is checked on the host parsed from each URL, and no redirect
/// is followed. Every refusal is written once to the session log.
fn allowed_fetch(hosts: Arc<Vec<String>>, log: Logger, http: FetchHttp) -> FetchAttachment {
    Arc::new(move |url: String, limit: u64| {
        let hosts = Arc::clone(&hosts);
        let log = log.clone();
        let http = Arc::clone(&http);
        Box::pin(async move {
            let answer = match refused_host(&url, &hosts) {
                Some(reason) => Err(reason),
                None => http(url).await,
            };
            let outcome = match answer {
                Err(reason) => Err(reason),
                Ok(reply) if (300..400).contains(&reply.status) => Err(match reply.location {
                    Some(target) => format!(
                        "the chat service redirected to {}, which was not fetched",
                        host_of(&target).unwrap_or_else(|| target.clone())
                    ),
                    None => format!("the chat service answered {}", reply.status),
                }),
                Ok(reply) if !(200..300).contains(&reply.status) => {
                    Err(format!("the chat service answered {}", reply.status))
                }
                Ok(reply) => read_up_to(reply.body, limit).await,
            };
            match outcome {
                Ok(bytes) => Ok(bytes),
                Err(reason) => {
                    log.warn(
                        "attachment not fetched",
                        &fields([("reason", LogValue::from(reason.as_str()))]),
                    );
                    Err(reason.into())
                }
            }
        })
    })
}

/// Reads at most `limit` bytes from a body, stopping as soon as the cap is
/// reached. A body still producing bytes past that point is refused, so the
/// remainder is never read into memory.
async fn read_up_to(
    mut body: Pin<Box<dyn Stream<Item = FetchChunk> + Send>>,
    limit: u64,
) -> Result<Vec<u8>, String> {
    let mut bytes = Vec::new();
    while let Some(chunk) = body.next().await {
        let rest = limit.saturating_sub(bytes.len() as u64);
        if rest == 0 {
            return Err(format!("larger than the {limit} byte limit"));
        }
        let chunk =
            chunk.map_err(|error| format!("the attachment body could not be read: {error}"))?;
        if chunk.len() as u64 > rest {
            return Err(format!("larger than the {limit} byte limit"));
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

/// The host parsed from a URL, compared with the allowlist without case or a
/// trailing dot changing the answer. A trailing dot or a port changes where
/// the request goes, but not which host is named, so neither is kept.
fn host_of(url: &str) -> Option<String> {
    let parsed = reqwest::Url::parse(url).ok()?;
    let host = parsed.host_str()?;
    let host = host.trim_end_matches('.');
    if host.is_empty() || host.bytes().any(|byte| byte.is_ascii_whitespace()) {
        return None;
    }
    Some(host.to_ascii_lowercase())
}

/// Why a URL may not be fetched, when its host is outside the allowlist.
fn refused_host(url: &str, hosts: &[String]) -> Option<String> {
    let Some(host) = host_of(url) else {
        return Some("the attachment URL has no host to check".to_owned());
    };
    if hosts
        .iter()
        .any(|allowed| allowed.eq_ignore_ascii_case(&host))
    {
        None
    } else {
        Some(format!("{host} is not an allowed attachment host"))
    }
}

/// How long one attempt at fetching an attachment may take.
const FETCH_TIMEOUT_MS: u64 = 30_000;

/// How many times a transport failure is retried before giving up.
///
/// The service hands the same signed URL to everyone, and a connect that
/// failed a moment ago usually works on the next try: a reset, a DNS blip, a
/// half-open pool connection. One try turned each of those into a file the
/// agent silently never saw, so a handful of tries with a short pause between
/// them is the difference between a blip and a lost attachment.
const FETCH_ATTEMPTS: u32 = 3;

/// The addresses a fetch will connect to, fixed when the host is judged.
///
/// Reqwest resolves the name again when it opens the connection. Holding the
/// judged addresses here means that later lookup cannot answer with a
/// different, host-internal address: every resolve this client makes returns
/// what was judged. The host is kept so a resolve for another name is
/// refused rather than quietly reusing an address meant for this one.
struct PinnedAddresses {
    host: String,
    addresses: Vec<std::net::SocketAddr>,
}

impl reqwest::dns::Resolve for PinnedAddresses {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let asked = name.as_str().trim_end_matches('.').to_ascii_lowercase();
        let addresses = if asked == self.host {
            self.addresses.clone()
        } else {
            Vec::new()
        };
        Box::pin(async move {
            if addresses.is_empty() {
                return Err(std::io::Error::other(format!("{asked} was not judged")).into());
            }
            Ok(Box::new(addresses.into_iter()) as reqwest::dns::Addrs)
        })
    }
}

/// Judges a host and holds the addresses that passed, for the client to use.
async fn pinned_addresses(
    host: &str,
    resolve: Option<&Resolve>,
) -> Result<PinnedAddresses, String> {
    let lookup = public_addresses(host, false, resolve);
    let Ok(looked_up) = tokio::time::timeout(LOOKUP_TIMEOUT, lookup).await else {
        return Err(format!(
            "the attachment host {host} did not resolve within {}s",
            LOOKUP_TIMEOUT.as_secs()
        ));
    };
    let public = looked_up.map_err(|refused| match refused {
        NoAddress::Internal => {
            "the attachment host resolves only to host-internal addresses".to_owned()
        }
        NoAddress::Unresolved(why) => why,
    })?;
    let addresses = public
        .iter()
        .map(|address| {
            address
                .parse::<std::net::IpAddr>()
                .map(|ip| std::net::SocketAddr::new(ip, 0))
                .map_err(|_| format!("{address} is not an address"))
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok(PinnedAddresses {
        host: host.to_owned(),
        addresses,
    })
}

/// Sends one attachment GET with no automatic redirects.
///
/// The host is judged once and the judged address is pinned for the client,
/// so the connection cannot reach a private address through a second lookup.
/// A transport failure is retried; an HTTP status is not, because a `403` on a
/// signed URL is an answer, not a blip, and trying again only waits to be told
/// no twice. When every attempt fails, the last error is reported with its
/// whole cause chain: reqwest's own `Display` says only "error sending request
/// for url", which names the symptom and hides the reason.
fn http_fetch(resolve: Option<Resolve>) -> FetchHttp {
    http_fetch_with(resolve, None)
}

/// A seam that wraps the resolver the attachment client is given, so a test
/// can see the address a judgement fixed before the connection is made.
type PinObserver =
    dyn Fn(Arc<dyn reqwest::dns::Resolve>) -> Arc<dyn reqwest::dns::Resolve> + Send + Sync;

fn http_fetch_with(resolve: Option<Resolve>, observe: Option<Arc<PinObserver>>) -> FetchHttp {
    Arc::new(move |url: String| {
        let resolve = resolve.clone();
        let observe = observe.clone();
        Box::pin(async move {
            let host = host_of(&url)
                .ok_or_else(|| "the attachment URL has no host to check".to_owned())?;
            let pinned = pinned_addresses(&host, resolve.as_ref()).await?;
            let pinned = match observe {
                Some(observe) => observe(Arc::new(pinned)),
                None => Arc::new(pinned) as Arc<dyn reqwest::dns::Resolve>,
            };
            let client = reqwest::Client::builder()
                .user_agent(concat!("errand/", env!("CARGO_PKG_VERSION")))
                .timeout(std::time::Duration::from_millis(FETCH_TIMEOUT_MS))
                .redirect(reqwest::redirect::Policy::none())
                .no_proxy()
                .dns_resolver(pinned)
                .build()
                .map_err(|error| chained(&error))?;

            let mut last = String::new();
            for attempt in 0..FETCH_ATTEMPTS {
                match client.get(&url).send().await {
                    Ok(response) => {
                        let status = response.status().as_u16();
                        let location = response
                            .headers()
                            .get(reqwest::header::LOCATION)
                            .and_then(|value| value.to_str().ok())
                            .map(str::to_owned);
                        let body: Pin<Box<dyn Stream<Item = FetchChunk> + Send>> =
                            if (200..300).contains(&status) {
                                Box::pin(response.bytes_stream().map(|chunk| {
                                    chunk
                                        .map(|bytes| bytes.to_vec())
                                        .map_err(|error| chained(&error))
                                }))
                            } else {
                                Box::pin(futures_util::stream::empty())
                            };
                        return Ok(FetchReply {
                            status,
                            location,
                            body,
                        });
                    }
                    Err(error) => {
                        last = chained(&error);
                        if attempt + 1 < FETCH_ATTEMPTS {
                            tokio::time::sleep(std::time::Duration::from_millis(
                                250 * u64::from(attempt + 1),
                            ))
                            .await;
                        }
                    }
                }
            }
            Err(format!("{last} (after {FETCH_ATTEMPTS} attempts)"))
        })
    })
}

fn default_http_fetch() -> FetchHttp {
    http_fetch(None)
}

mod answering;
mod credential;
mod files;
mod granting;
mod memory;
mod pulls;
mod saved;

#[cfg(test)]
mod live_tests;

#[cfg(test)]
mod tests;
