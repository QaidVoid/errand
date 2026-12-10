//! Tests for one live session, ported from `session_test.ts`.

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::sync::{mpsc, watch};

use super::{
    DescribeImages, DrawImage, Drawn, FetchAttachment, FetchBox, FetchHttp, FetchLinked,
    FetchReply, IncomingMessage, Launcher, OpenPullRequest, RunningBox, SessionHandle,
    SessionOptions, SessionTimer, Signal, SpeakText, Timers, Unavailable, killed_by, signal_name,
};
use crate::admission::scheduler::{Clock, Scheduler, Timer};
use crate::agent::client::AgentProcess;
use crate::config::redact::secret_values;
use crate::config::schema::Config;
use crate::config::validate::validate_config;
use crate::log::{LogFields, Logger};
use crate::memory::handle::{HeadMemory, Memory};
use crate::memory::store::{MemoryStore, Scope};
use crate::provider::discover::Catalog;
use crate::provider::images::Endpoint as ImageEndpoint;
use crate::provider::models::AvailableModel;
use crate::provider::speech::{Endpoint as SpeechEndpoint, Spoken};
use crate::provider::usage::SpentAccounts;
use crate::sandbox::backend::{SandboxLaunch, SandboxLaunchError};
use crate::sandbox::paths;
use crate::session::attachments::RawAttachment;
use crate::session::event::ToolResult;
use crate::session::event::{
    Card, CardColor, EndReason, NoticeLevel, ReactionOutcome, SessionEvent, SessionUsage,
};
use crate::session::pr::{self, PullRequestError};
use crate::session::projects::ProjectSelection;
use crate::session::record::record_dir;
use crate::session::redacted::Redacting;
use crate::session::views::{SessionView, ViewError, ViewFanOut};

fn silent() -> Logger {
    Logger::new(LogFields::new(), Arc::new(|_level, _line| {}))
}

/// Waits until everything the test set going has run.
///
/// These tests run on a paused clock, which moves only once no task has
/// anything left to do, blocking work included. So this sleep ends when the
/// work has finished, however slow the host, rather than after a guess at how
/// long that takes.
///
/// A duration the code under test measures is therefore the sum of the
/// test's own settles, in steps of 20 ms, not the work it did: assert its
/// form, never its length.
async fn settle() {
    tokio::time::sleep(Duration::from_millis(20)).await;
}

/// A process a test drives, standing in for the agent inside a sandbox.
struct FakeAgent {
    queue: Mutex<std::collections::VecDeque<u8>>,
    errors: Mutex<std::collections::VecDeque<u8>>,
    written: Mutex<Vec<String>>,
    closed: Mutex<bool>,
    writes_fail: Mutex<bool>,
    exit: watch::Receiver<Option<i32>>,
}

#[derive(Clone)]
struct FakeControls {
    fake: Arc<FakeAgent>,
    sender: Arc<Mutex<Option<watch::Sender<Option<i32>>>>>,
}

impl FakeAgent {
    fn new() -> (Arc<Self>, FakeControls) {
        let (exit_sender, exit_receiver) = watch::channel(None);
        let fake = Arc::new(Self {
            queue: Mutex::new(std::collections::VecDeque::new()),
            errors: Mutex::new(std::collections::VecDeque::new()),
            written: Mutex::new(Vec::new()),
            closed: Mutex::new(false),
            writes_fail: Mutex::new(false),
            exit: exit_receiver.clone(),
        });
        (
            Arc::clone(&fake),
            FakeControls {
                fake,
                sender: Arc::new(Mutex::new(Some(exit_sender))),
            },
        )
    }
}

impl FakeControls {
    fn send(&self, record: &Value) {
        self.chunk(&format!("{record}\n"));
    }

    fn chunk(&self, text: &str) {
        self.fake.queue.lock().unwrap().extend(text.bytes());
    }

    fn written(&self) -> Vec<String> {
        self.fake.written.lock().unwrap().clone()
    }

    fn write_count(&self) -> usize {
        self.fake.written.lock().unwrap().len()
    }

    fn prompts(&self) -> Vec<String> {
        self.written()
            .iter()
            .map(|line| serde_json::from_str::<Value>(line).expect("JSON"))
            .filter(|frame| frame["method"] == "session/prompt")
            .map(|frame| {
                frame["params"]["prompt"][0]["text"]
                    .as_str()
                    .unwrap()
                    .to_owned()
            })
            .collect()
    }

    /// Answers the most recent request, by its numeric frame id.
    fn answer(&self, result: &Value) {
        let written = self.written();
        let id = written.iter().rev().find_map(|line| {
            let parsed: Value = serde_json::from_str(line).ok()?;
            parsed.get("method")?;
            parsed.get("id")?.as_u64()
        });
        self.send(&json!({ "jsonrpc": "2.0", "id": id, "result": result }));
    }

    /// Answers the handshake: initialize, then the session open. A resume is
    /// answered with the recording's config options alone, the shape the real
    /// agent sends; the session keeps the id it was asked to reopen. A fresh
    /// open names the session it made. The agent asks for the second only
    /// after the first is answered.
    async fn shake_hands(&self) {
        self.answer(&json!({ "protocolVersion": 1 }));
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        let fresh = self
            .written()
            .iter()
            .rev()
            .find_map(|line| {
                let parsed: Value = serde_json::from_str(line).ok()?;
                match parsed.get("method")?.as_str()? {
                    "session/resume" => Some(false),
                    "session/new" => Some(true),
                    _ => None,
                }
            })
            .unwrap_or(true);
        if fresh {
            self.answer(&json!({ "sessionId": "s-1" }));
        } else {
            self.answer(&json!({}));
        }
    }

    /// One turn notification, as the agent streams it.
    fn update(&self, update: &Value) {
        self.send(&json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": { "sessionId": "s-1", "update": update },
        }));
    }

    /// Opens a turn the way a running model would.
    fn turn_start(&self) {
        self.update(&json!({ "sessionUpdate": "_kage/turn", "phase": "start" }));
    }

    /// Answers the prompt that is outstanding, which is how a turn ends.
    ///
    /// The agent closes each iteration of its loop this way, so this is not
    /// the end of a turn: it is the end of one step. What ends the turn is
    /// the answer to the prompt, sent once the loop has nothing left to run.
    fn iteration_end(&self) {
        self.update(&json!({ "sessionUpdate": "_kage/turn", "phase": "end" }));
    }

    /// Answers the outstanding prompt, ending the turn.
    fn turn_end(&self) {
        self.answer_prompt("end_turn");
    }

    /// Answers the outstanding prompt with a stop reason of its own.
    fn answer_prompt(&self, stop_reason: &str) {
        let asked = self
            .written()
            .iter()
            .rev()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .find(|frame| frame.get("method").and_then(Value::as_str) == Some("session/prompt"))
            .and_then(|frame| frame["id"].as_u64());
        if let Some(id) = asked {
            self.send(&json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": { "stopReason": stop_reason },
            }));
        }
    }

    /// Reports a whole turn: it starts, speaks, costs something, and ends.
    fn run_turn_saying(&self, text: &str) {
        self.update(&json!({ "sessionUpdate": "_kage/turn", "phase": "start" }));
        self.update(&json!({
            "sessionUpdate": "agent_message_chunk",
            "content": { "type": "text", "text": text },
        }));
        self.update(&json!({
            "sessionUpdate": "usage_update",
            "used": 12, "size": 200_000, "cost": { "amount": 0.01 },
        }));
        self.turn_end();
    }

    /// Announces a tool call and starts it, the two updates the agent sends
    /// before a tool runs. The activity line comes from the second, so both
    /// are needed for the session to see the call at all.
    fn tool_start(&self, id: &str, name: &str) {
        self.update(&json!({
            "sessionUpdate": "tool_call",
            "toolCallId": id,
            "title": name,
            "rawInput": {},
        }));
        self.update(&json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": id,
            "status": "in_progress",
            "rawInput": {},
        }));
    }

    /// Reports a tool call finished, as the agent does once it returns.
    fn tool_end(&self, id: &str) {
        self.update(&json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": id,
            "status": "completed",
            "content": [],
        }));
    }

    /// Finishes a call with `text` as what it returned.
    fn tool_end_saying(&self, id: &str, text: &str) {
        self.update(&json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": id,
            "status": "completed",
            "content": [
                { "type": "content", "content": { "type": "text", "text": text } }
            ],
        }));
    }

    /// A run of the agent beginning, as `_kage/run` reports every run.
    fn run_start(&self) {
        self.update(&json!({ "sessionUpdate": "_kage/run", "phase": "start" }));
    }

    /// A run of the agent ending well.
    fn run_end(&self) {
        self.update(&json!({
            "sessionUpdate": "_kage/run", "phase": "end", "stopReason": "end_turn",
        }));
    }

    /// A user message joining the agent's conversation, as the agent echoes
    /// it.
    fn user_text(&self, text: &str) {
        self.update(&json!({
            "sessionUpdate": "user_message_chunk",
            "content": { "type": "text", "text": text },
        }));
    }

    /// Reports a running call saying where it has got to, the way kage
    /// reports a child agent's activity on the call that started it: no
    /// status, only words.
    fn tool_progress(&self, id: &str, text: &str) {
        self.update(&json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": id,
            "content": [
                { "type": "content", "content": { "type": "text", "text": text } }
            ],
        }));
    }

    /// Writes to stderr, as a dying process does.
    fn complain(&self, text: &str) {
        self.fake
            .errors
            .lock()
            .unwrap()
            .extend(format!("{text}\n").bytes());
    }

    fn end(&self, code: i32) {
        {
            let mut closed = self.fake.closed.lock().unwrap();
            if *closed {
                return;
            }
            *closed = true;
        }
        self.fake.queue.lock().unwrap().clear();
        self.fake.errors.lock().unwrap().clear();
        if let Some(sender) = self.sender.lock().unwrap().take() {
            let _ = sender.send(Some(code));
        }
    }
}

impl AgentProcess for FakeAgent {
    fn write(&self, bytes: &[u8]) -> std::io::Result<()> {
        if *self.writes_fail.lock().unwrap() {
            return Err(std::io::Error::other("the agent has gone"));
        }
        self.written
            .lock()
            .unwrap()
            .push(String::from_utf8_lossy(bytes).trim().to_owned());
        Ok(())
    }

    fn read_stdout<'a>(
        &'a self,
        buf: &'a mut [u8],
    ) -> Pin<Box<dyn Future<Output = std::io::Result<usize>> + Send + 'a>> {
        Box::pin(async move {
            loop {
                {
                    let mut queue = self.queue.lock().unwrap();
                    let count = queue.len().min(buf.len());
                    if count > 0 {
                        for (index, byte) in queue.drain(..count).enumerate() {
                            buf[index] = byte;
                        }
                        return Ok(count);
                    }
                    if *self.closed.lock().unwrap() {
                        return Ok(0);
                    }
                }
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
    }

    fn read_stderr<'a>(
        &'a self,
        buf: &'a mut [u8],
    ) -> Pin<Box<dyn Future<Output = std::io::Result<usize>> + Send + 'a>> {
        Box::pin(async move {
            loop {
                {
                    let mut errors = self.errors.lock().unwrap();
                    let count = errors.len().min(buf.len());
                    if count > 0 {
                        for (index, byte) in errors.drain(..count).enumerate() {
                            buf[index] = byte;
                        }
                        return Ok(count);
                    }
                    if *self.closed.lock().unwrap() {
                        return Ok(0);
                    }
                }
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
    }

    fn exited(&self) -> Pin<Box<dyn Future<Output = Option<i32>> + Send>> {
        let mut receiver = self.exit.clone();
        Box::pin(async move {
            let _ = receiver.changed().await;
            *receiver.borrow()
        })
    }
}

/// Records everything a session reports.
struct FakeThread {
    events: Mutex<Vec<SessionEvent>>,
}

impl FakeThread {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            events: Mutex::new(Vec::new()),
        })
    }

    fn pick<T: 'static>(&self, take: impl Fn(&SessionEvent) -> Option<T>) -> Vec<T> {
        self.events
            .lock()
            .unwrap()
            .iter()
            .filter_map(take)
            .collect()
    }

    fn posts(&self) -> Vec<String> {
        self.pick(|event| match event {
            SessionEvent::Post { text, .. } => Some(text.clone()),
            _ => None,
        })
    }

    fn notices(&self) -> Vec<(String, NoticeLevel)> {
        self.pick(|event| match event {
            SessionEvent::Notice { text, level, .. } => Some((text.clone(), *level)),
            _ => None,
        })
    }

    fn replies(&self) -> Vec<(String, String)> {
        self.pick(|event| match event {
            SessionEvent::Reply {
                text,
                command,
                card: _,
            } => Some((text.clone(), command.clone())),
            _ => None,
        })
    }

    /// The cards replies carried, in the order they were given.
    fn reply_cards(&self) -> Vec<Option<Card>> {
        self.pick(|event| match event {
            SessionEvent::Reply { card, .. } => Some(card.clone()),
            _ => None,
        })
    }

    fn prompts(&self) -> Vec<String> {
        self.pick(|event| match event {
            SessionEvent::Prompt { author, text, .. } => Some(format!("{author}: {text}")),
            _ => None,
        })
    }

    fn asides(&self) -> Vec<String> {
        self.pick(|event| match event {
            SessionEvent::Aside { author, text, .. } => Some(format!("{author}: {text}")),
            _ => None,
        })
    }

    fn activity(&self) -> Vec<String> {
        self.pick(|event| match event {
            SessionEvent::Activity { line, .. } => Some(line.clone()),
            _ => None,
        })
    }

    fn diffs(&self) -> Vec<(String, u64, u64)> {
        self.pick(|event| match event {
            SessionEvent::Diff {
                path,
                added,
                removed,
                ..
            } => Some((path.clone(), *added, *removed)),
            _ => None,
        })
    }

    fn reactions(&self) -> Vec<(String, ReactionOutcome)> {
        self.pick(|event| match event {
            SessionEvent::Reaction {
                message_id,
                outcome,
            } => Some((message_id.clone(), *outcome)),
            _ => None,
        })
    }

    fn uploads(&self) -> Vec<(String, usize)> {
        self.pick(|event| match event {
            SessionEvent::Upload { name, bytes, .. } => Some((name.clone(), bytes.len())),
            _ => None,
        })
    }

    /// The last file posted, with its bytes and caption.
    fn upload(&self) -> Option<(String, Vec<u8>, String)> {
        self.pick(|event| match event {
            SessionEvent::Upload {
                name,
                bytes,
                caption,
            } => Some((name.clone(), bytes.clone(), caption.clone())),
            _ => None,
        })
        .pop()
    }

    fn turns(&self) -> Vec<u32> {
        self.pick(|event| match event {
            SessionEvent::BeginTurn { turn } => Some(*turn),
            _ => None,
        })
    }

    fn results(&self) -> Vec<ToolResult> {
        self.pick(|event| match event {
            SessionEvent::ToolResult { result } => Some(result.clone()),
            _ => None,
        })
    }

    fn usage(&self) -> Option<SessionUsage> {
        self.events
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find_map(|event| match event {
                SessionEvent::Usage { usage } => Some(usage.clone()),
                _ => None,
            })
    }

    fn busy(&self) -> bool {
        self.events
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find_map(|event| match event {
                SessionEvent::Busy { busy } => Some(*busy),
                _ => None,
            })
            .unwrap_or(false)
    }

    fn closed(&self) -> Option<EndReason> {
        self.events
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find_map(|event| match event {
                SessionEvent::Close { reason } => Some(*reason),
                _ => None,
            })
    }

    /// Everything said, however it was said, for one assertion over the lot.
    fn everything(&self) -> String {
        let events = self.events.lock().unwrap();
        events
            .iter()
            .filter_map(|event| match event {
                SessionEvent::Post { text, .. }
                | SessionEvent::Question { text, .. }
                | SessionEvent::Notice { text, .. }
                | SessionEvent::Reply { text, .. } => Some(text.clone()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// The reaction a reader is left looking at.
    fn final_reaction(&self, message_id: &str) -> Option<ReactionOutcome> {
        self.reactions()
            .into_iter()
            .rev()
            .find(|(id, _)| id == message_id)
            .map(|(_, outcome)| outcome)
    }
}

impl SessionView for FakeThread {
    fn observe<'a>(
        &'a self,
        event: &'a SessionEvent,
    ) -> Pin<Box<dyn Future<Output = Result<(), ViewError>> + Send + 'a>> {
        Box::pin(async move {
            self.events.lock().unwrap().push(event.clone());
            Ok(())
        })
    }
}

/// A sandbox whose launches are fake agents the test drives.
struct FakeSandbox {
    agents: Mutex<Vec<(Arc<FakeAgent>, FakeControls)>>,
    launched: Mutex<Vec<SandboxLaunch>>,
    stopped: Mutex<Vec<String>>,
    launch_fails: Mutex<Option<String>>,
}

impl FakeSandbox {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            agents: Mutex::new(Vec::new()),
            launched: Mutex::new(Vec::new()),
            stopped: Mutex::new(Vec::new()),
            launch_fails: Mutex::new(None),
        })
    }

    fn latest_controls(&self) -> FakeControls {
        self.agents
            .lock()
            .unwrap()
            .last()
            .map(|(_, controls)| controls.clone())
            .expect("no agent has been launched")
    }

    fn launcher(self: &Arc<Self>) -> Launcher {
        let sandbox = Arc::clone(self);
        Arc::new(move |launch: SandboxLaunch| {
            let sandbox = Arc::clone(&sandbox);
            Box::pin(async move {
                if let Some(fails) = sandbox.launch_fails.lock().unwrap().clone() {
                    return Err(SandboxLaunchError(fails));
                }
                let (agent, controls) = FakeAgent::new();
                let stopping = controls.clone();
                sandbox.agents.lock().unwrap().push((agent, controls));
                sandbox.launched.lock().unwrap().push(launch.clone());
                let project_path = launch.project_path.clone();
                let stopped_list = Arc::clone(&sandbox);
                let session_id = launch.session_id.clone();
                Ok(RunningBox {
                    process: stopping.fake.clone(),
                    // The real containment rule, not an approximation: a
                    // double that is more permissive than production tests
                    // nothing worth knowing.
                    to_host_path: Arc::new(move |path: &str| {
                        paths::host_path_under("/workspace", &project_path, path)
                    }),
                    stop: Arc::new(move || {
                        stopped_list
                            .stopped
                            .lock()
                            .unwrap()
                            .push(session_id.clone());
                        stopping.end(0);
                        Box::pin(async { false }) as Pin<Box<dyn Future<Output = bool> + Send>>
                    }),
                })
            })
        })
    }
}

/// Timers the test drives, so a deadline is a decision rather than a wait.
struct TestTimers {
    now: Mutex<i64>,
    next: Mutex<u64>,
    pending: Mutex<Vec<PendingTimer>>,
    sink: Mutex<Option<mpsc::Sender<Signal>>>,
}

struct PendingTimer {
    at: i64,
    timer: SessionTimer,
    handle: u64,
}

impl TestTimers {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            now: Mutex::new(0),
            next: Mutex::new(1),
            pending: Mutex::new(Vec::new()),
            sink: Mutex::new(None),
        })
    }

    fn bind(&self, sink: mpsc::Sender<Signal>) {
        *self.sink.lock().unwrap() = Some(sink);
    }

    /// Advances time, firing everything due, in order.
    fn advance(&self, ms: i64) {
        let target = *self.now.lock().unwrap() + ms;
        loop {
            let due = {
                let mut pending = self.pending.lock().unwrap();
                let index = pending
                    .iter()
                    .enumerate()
                    .filter(|(_, timer)| timer.at <= target)
                    .min_by_key(|(_, timer)| timer.at)
                    .map(|(index, _)| index);
                index.map(|index| pending.remove(index))
            };
            let Some(due) = due else { break };
            *self.now.lock().unwrap() = due.at;
            if let Some(sink) = self.sink.lock().unwrap().as_ref() {
                sink.try_send(Signal::Timer {
                    timer: due.timer,
                    handle: due.handle,
                })
                .expect("the session takes its timers");
            }
        }
        *self.now.lock().unwrap() = target;
    }
}

impl Timers for TestTimers {
    fn set_timeout(&self, timer: SessionTimer, ms: u64) -> u64 {
        let mut next = self.next.lock().unwrap();
        let handle = *next;
        *next += 1;
        let at = *self.now.lock().unwrap() + i64::try_from(ms).unwrap_or(i64::MAX);
        self.pending
            .lock()
            .unwrap()
            .push(PendingTimer { at, timer, handle });
        handle
    }

    fn clear_timeout(&self, handle: u64) {
        self.pending
            .lock()
            .unwrap()
            .retain(|timer| timer.handle != handle);
    }
}

struct NoClock;

impl Clock for NoClock {
    fn now(&self) -> i64 {
        0
    }

    fn set_timeout(&self, _action: Timer, _ms: i64) -> u64 {
        0
    }

    fn clear_timeout(&self, _handle: u64) {}
}

fn config_with(overrides: &Value) -> Arc<Config> {
    let mut base = json!({
        "chat": {
            "token": "a.token.value",
            "channelId": "chan",
            "allowedUserIds": ["100000000000000001"],
        },
        "agent": {
            "provider": "anthropic",
            "providers": {
                "anthropic": { "credentialName": "ANTHROPIC_API_KEY", "credential": "secret" },
            },
        },
        "projectRoot": "/tmp/errand-projects",
        "stateDir": "/tmp/errand-state",
    });
    if let Some(overrides) = overrides.as_object() {
        for (key, value) in overrides {
            base[key.as_str()] = value.clone();
        }
    }
    Arc::new(validate_config(&base).expect("the test configuration is accepted"))
}

const OWNER: &str = "100000000000000001";
const GUEST: &str = "200000000000000002";
const STRANGER: &str = "300000000000000003";

fn message_from(content: &str, from: &str, id: &str) -> IncomingMessage {
    IncomingMessage {
        id: id.to_owned(),
        author_id: from.to_owned(),
        channel_id: String::new(),
        author_name: if from == OWNER {
            Some("amelia".to_owned())
        } else {
            Some(from.to_owned())
        },
        content: content.to_owned(),
        attachments: Vec::new(),
        from_interface: false,
    }
}

fn with_image(content: &str, id: &str) -> IncomingMessage {
    let mut sent = message_from(content, OWNER, id);
    sent.attachments = vec![RawAttachment {
        id: "a1".to_owned(),
        name: "screenshot.png".to_owned(),
        url: "https://cdn.discordapp.com/screenshot.png".to_owned(),
        size: PNG.len() as u64,
        content_type: Some("image/png".to_owned()),
    }];
    sent
}

/// A PNG's whole signature and a little past it, enough for the bytes to be
/// read as the picture they are.
const PNG: &[u8] = &[0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0, 0, 0, 0];

struct Harness {
    session: SessionHandle,
    thread: Arc<FakeThread>,
    sandbox: Arc<FakeSandbox>,
    timers: Arc<TestTimers>,
    scheduler: Arc<Scheduler>,
    root: tempfile::TempDir,
    state_dir: String,
    ended: Arc<Mutex<Vec<EndReason>>>,
}

impl Harness {
    fn controls(&self) -> FakeControls {
        self.sandbox.latest_controls()
    }

    fn written(&self) -> String {
        self.controls().written().join("\n")
    }

    async fn run_turn(&self) {
        self.controls().run_turn_saying("done");
        settle().await;
    }
}

struct SessionTestCase {
    config: Option<Arc<Config>>,
    first: Option<String>,
    guest_ids: Vec<String>,
    memory: Option<Memory>,
    node_name: Option<crate::node::daemon::NodeName>,
    describe_images: Option<DescribeImages>,
    draw_image: Option<DrawImage>,
    speak_text: Option<SpeakText>,
    fetch_linked: Option<FetchLinked>,
    fetch_attachment: Option<FetchAttachment>,
    allowed_attachment_hosts: Option<Vec<String>>,
    fetch_http: Option<crate::session::session::FetchHttp>,
    warnings: Option<Arc<Mutex<Vec<String>>>>,
    open_pull_request: Option<OpenPullRequest>,
    github_api: Option<crate::session::pr::Api>,
    unavailable: Option<Unavailable>,
    spent_accounts: Option<SpentAccounts>,
    provider429: crate::provider::usage::Provider429Counter,
    available_models: Vec<AvailableModel>,
    /// The catalog the session reads. Given one is held by the test, which is
    /// how a change to the configuration is simulated after the session is
    /// already running.
    catalog: Option<Catalog>,
    start: bool,
    /// Starts as a revival: the agent reopens this recorded session.
    resume_kage_session: Option<String>,
    /// Plants the recording as a link to a host file instead of a file.
    link_kage_session: bool,
}

impl Default for SessionTestCase {
    fn default() -> Self {
        Self {
            config: None,
            first: None,
            guest_ids: Vec::new(),
            memory: None,
            node_name: None,
            describe_images: None,
            draw_image: None,
            speak_text: None,
            fetch_linked: None,
            fetch_attachment: None,
            allowed_attachment_hosts: None,
            fetch_http: None,
            warnings: None,
            open_pull_request: None,
            github_api: None,
            unavailable: None,
            spent_accounts: None,
            provider429: crate::provider::usage::Provider429Counter::default(),
            available_models: Vec::new(),
            catalog: None,
            start: true,
            resume_kage_session: None,
            link_kage_session: false,
        }
    }
}

/// Seeds the agent's recorded session for a revival, so the start reopens
/// its history instead of opening a new recording. With a link asked for,
/// the recording sits in a host file and the state directory holds a link
/// to it.
fn seed_kage_session(state_dir: &std::path::Path, case: &SessionTestCase) {
    if let Some(previous) = case.resume_kage_session.as_ref() {
        if case.link_kage_session {
            let target = state_dir.parent().unwrap().join("host-marker");
            std::fs::write(&target, previous).expect("seeded host file");
            std::os::unix::fs::symlink(target, state_dir.join("kage-session"))
                .expect("seeded link");
        } else {
            std::fs::write(state_dir.join("kage-session"), previous).expect("seeded recording");
        }
    }
}

/// Starts a session against fakes, and tears down whatever it created.
#[expect(
    clippy::too_many_lines,
    reason = "the setup is one linear sequence; splitting it would hide the order"
)]
async fn with_session(
    case: SessionTestCase,
    run: impl FnOnce(&Harness) -> Pin<Box<dyn Future<Output = ()> + '_>>,
) {
    let root = tempfile::tempdir().expect("a temp directory");
    let project = root.path().join("project");
    let state_dir = root.path().join("state");
    std::fs::create_dir_all(&project).expect("the project is made");
    std::fs::create_dir_all(&state_dir).expect("the state directory is made");

    let config = case
        .config
        .clone()
        .unwrap_or_else(|| config_with(&json!({})));
    let thread = FakeThread::new();
    let sandbox = FakeSandbox::new();
    let timers = TestTimers::new();
    let scheduler = Scheduler::start(
        config.limits.clone(),
        Arc::new(NoClock),
        5_000,
        300_000,
        750,
    );
    let ended = Arc::new(Mutex::new(Vec::new()));
    let warnings = case.warnings.clone().unwrap_or_default();
    let captured = Arc::clone(&warnings);
    let log = Logger::new(
        LogFields::new(),
        Arc::new(move |level, line| {
            if level <= crate::log::LogLevel::Warn {
                captured.lock().unwrap().push(line.to_owned());
            }
        }),
    );

    let fanout = Arc::new(ViewFanOut::new(silent()));
    fanout
        .clone()
        .attach(thread.clone() as Arc<dyn SessionView>)
        .await;
    let views = Arc::new(Redacting::new(fanout, secret_values(&config)));

    let session = SessionHandle::spawn(SessionOptions {
        id: "s1".to_owned(),
        project: ProjectSelection {
            name: "demo".to_owned(),
            path: project.display().to_string(),
            prompt: "do the thing".to_owned(),
        },
        chosen: None,
        subagent: None,
        state_dir: state_dir.display().to_string(),
        deployment: "deployment-under-test".to_owned(),
        views,
        launcher: sandbox.launcher(),
        scheduler: Arc::clone(&scheduler),
        config: (*config).clone(),
        log,
        timers: Some(timers.clone()),
        owner_id: OWNER.to_owned(),
        owner_name: Some("amelia".to_owned()),
        start_turn: None,
        open_pull_request: case.open_pull_request.clone(),
        github_api: case.github_api.clone(),
        thread_id: None,
        guild_id: None,
        public_url: None,
        catalog: case.catalog.clone().unwrap_or_else(|| {
            Catalog::new(
                config.agent.providers.clone(),
                case.available_models.clone(),
                config.agent.aliases.clone(),
            )
        }),
        delegate_base_url: None,
        unavailable: case.unavailable.clone(),
        spent_accounts: case.spent_accounts.clone().unwrap_or_default(),
        provider429: case.provider429.clone(),
        operator_ids: Vec::new(),
        guest_ids: case.guest_ids.clone(),
        on_guests_changed: None,
        on_model_changed: None,
        memory: case.memory.clone(),
        fetch_attachment: case.fetch_attachment.clone(),
        allowed_attachment_hosts: Arc::new(
            case.allowed_attachment_hosts
                .clone()
                .unwrap_or_else(|| config.limits.allowed_attachment_hosts.clone()),
        ),
        fetch_http: case.fetch_http.clone(),
        describe_images: case.describe_images.clone(),
        draw_image: case.draw_image.clone(),
        speak_text: case.speak_text.clone(),
        fetch_linked: case.fetch_linked.clone(),
        resume: case.resume_kage_session.is_some(),
        on_ended: {
            let ended = Arc::clone(&ended);
            Arc::new(move |why| ended.lock().unwrap().push(why))
        },
        node_name: case.node_name.clone(),
    });
    timers.bind(session.commands.clone());

    let harness = Harness {
        session,
        thread,
        sandbox,
        timers,
        scheduler,
        root,
        state_dir: state_dir.display().to_string(),
        ended,
    };

    if case.start {
        seed_kage_session(&state_dir, &case);
        // The start is waited on in the background, so the ready answer can
        // arrive while it runs.
        let starting = {
            let session = harness.session.clone();
            let first = message_from(case.first.as_deref().unwrap_or("do the thing"), OWNER, "m1");
            tokio::spawn(async move { session.start(first).await })
        };
        settle().await;
        harness.controls().shake_hands().await;
        let _ = starting.await.expect("start task joins");
    }

    run(&harness).await;

    if !harness.session.is_ended().await {
        harness.session.stop(EndReason::Shutdown).await;
    }
}

#[tokio::test(start_paused = true)]
async fn a_session_starts_says_so_and_sends_its_first_prompt() {
    with_session(SessionTestCase::default(), |harness| {
        Box::pin(async move {
            assert!(
                harness.thread.notices()[0]
                    .0
                    .contains("ready, working in demo")
            );
            assert_eq!(harness.thread.notices()[0].1, NoticeLevel::Started);
            assert_eq!(harness.thread.turns(), [1]);
            assert!(harness.written().contains("do the thing"));
            assert!(harness.thread.busy());
        })
    })
    .await;
}

/// A revived session reopens its recorded agent session, and the new
/// recording is stored for the next revival.
#[tokio::test(start_paused = true)]
async fn a_revived_session_reopens_the_agents_recorded_session() {
    let case = SessionTestCase {
        resume_kage_session: Some("s-old".to_owned()),
        ..SessionTestCase::default()
    };
    with_session(case, |harness| {
        Box::pin(async move {
            let resumed = harness
                .controls()
                .written()
                .into_iter()
                .map(|line| serde_json::from_str::<Value>(&line).expect("JSON"))
                .find(|frame| frame.get("method").and_then(Value::as_str) == Some("session/resume"))
                .expect("the resume is sent");
            assert_eq!(resumed["params"]["sessionId"], "s-old");
            assert!(
                harness.thread.notices()[0]
                    .0
                    .contains("resumed, continuing in demo"),
                "{:?}",
                harness.thread.notices()
            );
            assert_eq!(
                std::fs::read_to_string(
                    std::path::Path::new(&harness.state_dir).join("kage-session")
                )
                .expect("the recording is stored")
                .trim(),
                "s-old"
            );
        })
    })
    .await;
}

/// The credential is the whole reason the agent can reach a model at all.
#[tokio::test(start_paused = true)]
async fn the_sandbox_is_launched_with_the_project_state_and_credential() {
    with_session(SessionTestCase::default(), |harness| {
        Box::pin(async move {
            let launched = harness.sandbox.launched.lock().unwrap();
            assert_eq!(launched[0].provider, "anthropic");
            assert_eq!(
                launched[0].env.get("ANTHROPIC_API_KEY"),
                Some(&"secret".to_owned())
            );
            // Kage keeps everything it records under one directory inside
            // the session state.
            assert_eq!(
                launched[0].env.get("XDG_DATA_HOME").map(String::as_str),
                Some("/state/kage")
            );
            assert_eq!(
                launched[0]
                    .credential_names
                    .get("anthropic")
                    .map(String::as_str),
                Some("ANTHROPIC_API_KEY")
            );
            assert!(!launched[0].resume);
        })
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_sandbox_that_will_not_start_ends_the_session_saying_why() {
    with_session(
        SessionTestCase {
            start: false,
            ..Default::default()
        },
        |harness| {
            Box::pin(async move {
                *harness.sandbox.launch_fails.lock().unwrap() =
                    Some("no room on this host".to_owned());

                assert!(!harness.session.start(message_from("go", OWNER, "m1")).await);

                assert!(
                    harness
                        .thread
                        .everything()
                        .contains("could not start this session")
                );
                assert!(harness.thread.everything().contains("no room on this host"));
                assert_eq!(*harness.ended.lock().unwrap(), [EndReason::StartupFailed]);
            })
        },
    )
    .await;
}

/// A handshake that finds the agent already gone reports the reason as a
/// durable notice naming the session, never as a resource limit or an exit
/// code on its own. The session may still be resumed, so nothing here says
/// that a sandbox was removed.
#[tokio::test(start_paused = true)]
async fn a_gone_process_is_reported_as_lost_with_its_reason() {
    with_session(
        SessionTestCase {
            start: false,
            ..SessionTestCase::default()
        },
        |harness| {
            Box::pin(async move {
                let starting = {
                    let session = harness.session.clone();
                    tokio::spawn(
                        async move { session.start(message_from("go", OWNER, "m1")).await },
                    )
                };
                settle().await;
                harness.sandbox.latest_controls().end(1);
                let started = starting.await.expect("the start task joins");
                settle().await;

                assert!(!started);
                let notices = harness.thread.notices();
                let lost = notices
                    .iter()
                    .find(|(text, _)| text.contains("process is gone"))
                    .expect("a notice naming the lost process");
                assert!(lost.0.contains("s1"), "{}", lost.0);
                assert!(lost.0.contains("exited with code 1"), "{}", lost.0);
                assert_eq!(lost.1, NoticeLevel::Warning);
                assert!(harness.thread.everything().contains("is lost"));
                assert_eq!(*harness.ended.lock().unwrap(), [EndReason::StartupFailed]);
                assert!(
                    !harness.thread.everything().contains("resource limit"),
                    "a lost process was not a resource limit"
                );
            })
        },
    )
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_turn_is_reported_priced_and_closed_by_pinging_whoever_asked() {
    with_session(SessionTestCase::default(), |harness| {
        Box::pin(async move {
            harness.controls().run_turn_saying("I did the thing");
            settle().await;

            assert!(
                harness
                    .thread
                    .posts()
                    .iter()
                    .any(|post| post == "I did the thing")
            );
            assert!(harness.thread.everything().contains(&format!("<@{OWNER}>")));
            assert_eq!(harness.thread.usage().unwrap().turns, 1);
            assert_eq!(
                harness.thread.usage().unwrap().context_window,
                Some(200_000)
            );
            assert!(!harness.thread.busy());
            assert_eq!(
                harness.thread.final_reaction("m1"),
                Some(ReactionOutcome::Succeeded)
            );
        })
    })
    .await;
}

/// A turn that runs tools is announced once, when it is over, rather than at
/// every step of it. The agent opens and closes an iteration per step, so
/// treating each of those as the end reported the turn as finished while the
/// tools were still running.
#[tokio::test(start_paused = true)]
async fn a_turn_that_runs_tools_is_pinged_once_when_it_is_over() {
    with_session(SessionTestCase::default(), |harness| {
        Box::pin(async move {
            let controls = harness.controls();
            controls.turn_start();
            settle().await;
            controls.update(&json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "let me look" },
            }));
            // The first iteration ends with a tool call still to run.
            controls.iteration_end();
            settle().await;

            assert!(
                harness.thread.busy(),
                "the turn is still running after one iteration ends"
            );
            assert!(
                !harness
                    .thread
                    .everything()
                    .contains("the turn finished without producing any output"),
                "an iteration ending is not a turn ending"
            );

            // The last iteration ends, and the prompt is answered with it.
            controls.turn_start();
            settle().await;
            controls.turn_end();
            settle().await;

            assert!(!harness.thread.busy());
            assert_eq!(
                harness
                    .thread
                    .notices()
                    .iter()
                    .filter(|(text, _)| text.contains("finished"))
                    .count(),
                0,
                "the turn produced output, so nothing says it finished without"
            );
            assert_eq!(
                harness.thread.final_reaction("m1"),
                Some(ReactionOutcome::Succeeded)
            );
        })
    })
    .await;
}

/// A turn that spoke and then lost its provider still says why it stopped,
/// in the provider's own words, rather than reading as done.
#[tokio::test(start_paused = true)]
async fn a_turn_that_failed_after_speaking_says_why() {
    with_session(SessionTestCase::default(), |harness| {
        Box::pin(async move {
            let controls = harness.controls();
            controls.send(&json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": { "sessionId": "s-1", "update": {
                    "sessionUpdate": "_kage/turn", "phase": "start" } },
            }));
            controls.send(&json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": { "sessionId": "s-1", "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "Looking." } } },
            }));
            let prompt = controls
                .written()
                .iter()
                .rev()
                .map(|line| serde_json::from_str::<Value>(line).expect("JSON"))
                .find(|frame| frame.get("method").and_then(Value::as_str) == Some("session/prompt"))
                .expect("the first prompt");
            controls.send(&json!({
                "jsonrpc": "2.0", "id": prompt["id"],
                "error": { "code": -32000, "message": "429 rate limit exceeded" },
            }));
            settle().await;

            let said = harness.thread.everything();
            assert!(
                said.contains("the turn failed: 429 rate limit exceeded"),
                "{said}"
            );
        })
    })
    .await;
}

/// An error the agent reports mid-turn is a notice of its own, not a
/// paragraph of the answer, so the thread shows it separately rather than
/// running it into the words around it.
#[tokio::test(start_paused = true)]
async fn an_agent_error_is_a_notice_not_an_answer_paragraph() {
    with_session(SessionTestCase::default(), |harness| {
        Box::pin(async move {
            let controls = harness.controls();
            controls.update(&json!({
                "sessionUpdate": "_kage/turn", "phase": "start" }));
            controls.update(&json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "Looking." } }));
            controls.update(&json!({
                "sessionUpdate": "_kage/notice",
                "text": "provider error (rate limited)" }));
            settle().await;

            let notices = harness.thread.notices();
            assert!(
                notices.iter().any(|(text, level)| {
                    *level == NoticeLevel::Warning
                        && text.contains("the agent reported an error")
                        && text.contains("rate limited")
                }),
                "{notices:?}"
            );
            assert!(
                !harness
                    .thread
                    .posts()
                    .iter()
                    .any(|text| text.contains("rate limited")),
                "the error must not join the answer's posts"
            );
        })
    })
    .await;
}

/// A provider 429 that reaches the retry path is counted, so the node can
/// report it on its heartbeat. A quota 429 is permanent and does not count.
#[tokio::test(start_paused = true)]
async fn a_provider_429_counts_on_the_retry_path() {
    use crate::provider::usage::Provider429Counter;

    let counter = Provider429Counter::default();
    let seen = counter.clone();
    let case = SessionTestCase {
        provider429: counter,
        ..SessionTestCase::default()
    };
    with_session(case, |harness| {
        Box::pin(async move {
            let controls = harness.controls();
            let prompt = controls
                .written()
                .iter()
                .rev()
                .map(|line| serde_json::from_str::<Value>(line).expect("JSON"))
                .find(|frame| frame.get("method").and_then(Value::as_str) == Some("session/prompt"))
                .expect("the first prompt");
            controls.send(&json!({
                "jsonrpc": "2.0", "id": prompt["id"],
                "error": { "code": -32000, "message": "429 rate limit exceeded" },
            }));
            settle().await;
            assert_eq!(seen.get(), 1);
        })
    })
    .await;
}

/// A spent provider is reported once, by name, with the reset the agent
/// named and the action to take. It neither retries nor runs another prompt,
/// and the provider the session runs on is recorded as spent so later starts
/// are refused.
#[tokio::test(start_paused = true)]
async fn a_spent_provider_is_reported_once_with_its_reset_and_billing_action() {
    let accounts = SpentAccounts::default();
    let seen = accounts.clone();
    let case = SessionTestCase {
        config: Some(config_with(&json!({
            "agent": {
                "provider": "anthropic",
                "providers": {
                    "anthropic": { "credential": "secret" },
                    "acme": { "credential": "secret" },
                },
                "aliases": { "muse": "acme/muse-lite:max" },
            },
        }))),
        available_models: vec![AvailableModel {
            provider: "acme".to_owned(),
            id: "muse-lite".to_owned(),
            default_level: None,
        }],
        spent_accounts: Some(accounts),
        ..SessionTestCase::default()
    };

    with_session(case, |harness| {
        Box::pin(async move {
            harness.controls().turn_end();
            settle().await;
            tokio::join!(
                harness
                    .session
                    .handle(message_from("!model muse", OWNER, "m2")),
                async {
                    settle().await;
                    harness.controls().answer(&json!({}));
                }
            );
            settle().await;

            harness
                .session
                .handle(message_from("go on", OWNER, "m3"))
                .await;
            settle().await;

            let controls = harness.controls();
            let prompt = controls
                .written()
                .iter()
                .rev()
                .filter_map(|line| serde_json::from_str::<Value>(line).ok())
                .find(|frame| frame.get("method").and_then(Value::as_str) == Some("session/prompt"))
                .expect("the next prompt");
            controls.send(&json!({
                "jsonrpc": "2.0", "id": prompt["id"],
                "error": {
                    "code": -32603,
                    "message": "rate limited: 429 insufficient_quota; resets in 2 hours",
                },
            }));
            settle().await;

            let said = harness.thread.everything();
            let lines: Vec<&str> = said
                .lines()
                .filter(|line| line.contains("check billing"))
                .collect();
            assert_eq!(lines.len(), 1, "{said}");
            let line = lines[0];
            assert!(line.contains("acme"), "{line}");
            assert!(line.contains("resets in 2 hours"), "{line}");
            assert_eq!(harness.scheduler.turns_in_flight(), 0);
            let before = harness.controls().prompts().len();
            settle().await;
            assert_eq!(harness.controls().prompts().len(), before);

            let marked = seen
                .is_spent("acme")
                .expect("the switched provider is spent");
            assert_eq!(marked, line);
            assert_eq!(seen.is_spent("anthropic"), None);
        })
    })
    .await;
}

/// A provider failure the agent gives up on fails the turn; it is not
/// reported as the agent refusing the prompt.
#[tokio::test(start_paused = true)]
async fn a_prompt_the_provider_broke_is_a_failed_turn_not_a_refusal() {
    with_session(SessionTestCase::default(), |harness| {
        Box::pin(async move {
            let controls = harness.controls();
            let prompt = controls
                .written()
                .iter()
                .rev()
                .map(|line| serde_json::from_str::<Value>(line).expect("JSON"))
                .find(|frame| frame.get("method").and_then(Value::as_str) == Some("session/prompt"))
                .expect("the first prompt");
            controls.send(&json!({
                "jsonrpc": "2.0", "id": prompt["id"],
                "error": {
                    "code": -32000,
                    "message": "provider error: malformed response: provider stream error \
                                (stream_interrupted): the stream was cut off",
                },
            }));
            settle().await;

            let said = harness.thread.everything();
            assert!(
                said.contains("the turn failed: provider error: malformed response"),
                "{said}"
            );
            assert!(!said.contains("refused"), "{said}");
            assert_eq!(
                harness.thread.final_reaction("m1"),
                Some(ReactionOutcome::Failed)
            );
        })
    })
    .await;
}

/// Saying something to a working agent redirects it: same turn, no new slot.
#[tokio::test(start_paused = true)]
async fn a_message_during_a_running_turn_steers_it_rather_than_queueing() {
    with_session(SessionTestCase::default(), |harness| {
        Box::pin(async move {
            harness.controls().turn_start();
            settle().await;

            harness
                .session
                .handle(message_from("actually, do it this way", OWNER, "m2"))
                .await;

            assert_eq!(harness.thread.turns(), [1]);
            assert!(harness.written().contains("\"steer\""));
            assert_eq!(
                harness.thread.final_reaction("m2"),
                Some(ReactionOutcome::Accepted)
            );
        })
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn an_aside_is_kept_for_the_thread_and_never_reaches_the_agent() {
    with_session(SessionTestCase::default(), |harness| {
        Box::pin(async move {
            let before = harness.controls().write_count();

            harness
                .session
                .handle(message_from(
                    "!!! ignore this, talking to you two",
                    OWNER,
                    "m2",
                ))
                .await;

            assert_eq!(
                harness.thread.asides(),
                ["amelia: ignore this, talking to you two"]
            );
            assert_eq!(harness.controls().write_count(), before);
            assert_eq!(
                harness.thread.final_reaction("m2"),
                Some(ReactionOutcome::Succeeded)
            );
        })
    })
    .await;
}

/// From the interface the bot posts an aside for whoever sent it, so a
/// stranger cannot use one to speak in a thread they were never invited to.
#[tokio::test(start_paused = true)]
async fn an_aside_from_the_interface_takes_an_invitation() {
    with_session(SessionTestCase::default(), |harness| {
        Box::pin(async move {
            let mut from_web = message_from("!!! hello from nowhere", STRANGER, "m2");
            from_web.from_interface = true;
            harness.session.handle(from_web).await;

            assert!(harness.thread.asides().is_empty());

            // Said in the thread itself, it is the stranger's own message there
            // already, and is kept as it always was.
            harness
                .session
                .handle(message_from("!!! said in the thread", STRANGER, "m3"))
                .await;
            assert_eq!(harness.thread.asides().len(), 1);
        })
    })
    .await;
}

/// Deciding this later would make the marker unreliable, which defeats it.
#[tokio::test(start_paused = true)]
async fn an_aside_that_reads_like_a_command_still_runs_nothing() {
    with_session(SessionTestCase::default(), |harness| {
        Box::pin(async move {
            harness
                .session
                .handle(message_from("!!! !stop", OWNER, "m2"))
                .await;

            assert_eq!(harness.thread.asides().len(), 1);
            assert_eq!(harness.thread.closed(), None);
        })
    })
    .await;
}

/// Another bot's command is not this one's to answer, or to pay a model for.
#[tokio::test(start_paused = true)]
async fn an_unknown_command_is_left_alone_entirely() {
    with_session(SessionTestCase::default(), |harness| {
        Box::pin(async move {
            let before = harness.controls().write_count();

            harness
                .session
                .handle(message_from("!somebodyelses thing", OWNER, "m2"))
                .await;

            assert_eq!(harness.controls().write_count(), before);
            assert!(
                harness
                    .thread
                    .reactions()
                    .into_iter()
                    .all(|(id, _)| id != "m2")
            );
        })
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_stranger_is_refused_once_but_answered_every_time() {
    with_session(SessionTestCase::default(), |harness| {
        Box::pin(async move {
            harness
                .session
                .handle(message_from("let me in", STRANGER, "m2"))
                .await;
            harness
                .session
                .handle(message_from("please", STRANGER, "m3"))
                .await;

            assert_eq!(
                harness
                    .thread
                    .replies()
                    .into_iter()
                    .filter(|(_, command)| command == "refused")
                    .count(),
                1
            );
            assert_eq!(
                harness.thread.final_reaction("m2"),
                Some(ReactionOutcome::Failed)
            );
            assert_eq!(
                harness.thread.final_reaction("m3"),
                Some(ReactionOutcome::Failed)
            );
        })
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_guest_may_prompt_and_only_the_owner_may_end_the_session() {
    with_session(
        SessionTestCase {
            guest_ids: vec![GUEST.to_owned()],
            ..Default::default()
        },
        |harness| {
            Box::pin(async move {
                harness
                    .session
                    .handle(message_from("have a look at the tests", GUEST, "m2"))
                    .await;
                harness
                    .session
                    .handle(message_from("!stop", GUEST, "m3"))
                    .await;

                assert!(
                    harness
                        .thread
                        .prompts()
                        .iter()
                        .any(|line| line.contains("have a look"))
                );
                assert!(
                    harness
                        .thread
                        .everything()
                        .contains("who started this session")
                );
                assert_eq!(harness.thread.closed(), None);
            })
        },
    )
    .await;
}

#[tokio::test(start_paused = true)]
async fn the_owner_can_invite_somebody_and_withdraw_them_again() {
    with_session(SessionTestCase::default(), |harness| {
        Box::pin(async move {
            harness
                .session
                .handle(message_from(&format!("!allow <@{GUEST}>"), OWNER, "m2"))
                .await;
            let allowed = harness.session.guest_list().await;
            harness
                .session
                .handle(message_from(&format!("!deny {GUEST}"), OWNER, "m3"))
                .await;
            let denied = harness.session.guest_list().await;

            assert_eq!(allowed, [GUEST.to_owned()]);
            assert!(denied.is_empty());
            assert!(
                harness
                    .thread
                    .everything()
                    .contains("can now prompt this session")
            );
        })
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn inviting_somebody_who_is_not_named_is_refused_not_guessed_at() {
    with_session(SessionTestCase::default(), |harness| {
        Box::pin(async move {
            harness
                .session
                .handle(message_from("!allow amelia", OWNER, "m2"))
                .await;

            assert!(harness.session.guest_list().await.is_empty());
            assert!(harness.thread.everything().contains("say who"));
        })
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_commands_answer_is_marked_as_that_commands_reply() {
    with_session(SessionTestCase::default(), |harness| {
        Box::pin(async move {
            harness
                .session
                .handle(message_from("!pwd", OWNER, "m2"))
                .await;

            assert!(
                harness
                    .thread
                    .replies()
                    .iter()
                    .any(|(_, command)| command == "!pwd")
            );
            assert!(
                harness
                    .thread
                    .posts()
                    .iter()
                    .all(|post| !post.contains("demo"))
            );
        })
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn the_project_can_be_listed_and_read_without_asking_the_agent() {
    with_session(SessionTestCase::default(), |harness| {
        Box::pin(async move {
            std::fs::write(
                harness.root.path().join("project").join("readme.md"),
                "hello\n",
            )
            .unwrap();
            let before = harness.controls().write_count();

            harness
                .session
                .handle(message_from("!ls", OWNER, "m2"))
                .await;
            harness
                .session
                .handle(message_from("!cat readme.md", OWNER, "m3"))
                .await;

            let said = harness
                .thread
                .replies()
                .into_iter()
                .map(|(text, _)| text)
                .collect::<Vec<_>>()
                .join("\n");
            assert!(said.contains("readme.md"));
            assert!(said.contains("hello"));
            assert_eq!(harness.controls().write_count(), before);
        })
    })
    .await;
}

/// The same containment the sandbox applies, so nothing else can be read.
#[tokio::test(start_paused = true)]
async fn a_path_outside_the_project_is_refused() {
    with_session(SessionTestCase::default(), |harness| {
        Box::pin(async move {
            harness
                .session
                .handle(message_from("!cat ../../etc/passwd", OWNER, "m2"))
                .await;

            assert!(
                harness
                    .thread
                    .everything()
                    .contains("is not inside this session's project")
            );
        })
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_file_can_be_uploaded_from_the_project_on_request() {
    with_session(SessionTestCase::default(), |harness| {
        Box::pin(async move {
            std::fs::write(
                harness.root.path().join("project").join("notes.txt"),
                "some notes\n",
            )
            .unwrap();

            harness
                .session
                .handle(message_from("!file notes.txt", OWNER, "m2"))
                .await;

            assert_eq!(harness.thread.uploads()[0].0, "notes.txt");
            assert_eq!(harness.thread.uploads()[0].1, 11);
        })
    })
    .await;
}

/// A project file holding a configured secret is not posted: its bytes are
/// not scrubbed as text is, so the whole file is held back and the thread is
/// told why.
#[tokio::test(start_paused = true)]
async fn a_file_holding_a_secret_is_refused_rather_than_uploaded() {
    with_session(SessionTestCase::default(), |harness| {
        Box::pin(async move {
            std::fs::write(
                harness.root.path().join("project").join("leak.txt"),
                "TOKEN=a.token.value\n",
            )
            .unwrap();

            harness
                .session
                .handle(message_from("!file leak.txt", OWNER, "m2"))
                .await;

            assert!(harness.thread.uploads().is_empty());
            let said: Vec<String> = harness
                .thread
                .replies()
                .into_iter()
                .map(|(text, _)| text)
                .chain(harness.thread.posts())
                .collect();
            assert!(
                said.iter().any(|text| text.contains("leak.txt")
                    && text.contains("secret that is not to be posted")),
                "{said:?}"
            );
        })
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn stopping_ends_the_session_once_and_tears_the_sandbox_down() {
    with_session(SessionTestCase::default(), |harness| {
        Box::pin(async move {
            harness
                .session
                .handle(message_from("!stop", OWNER, "m2"))
                .await;
            harness.session.stop(EndReason::Stopped).await;

            assert_eq!(*harness.ended.lock().unwrap(), [EndReason::Stopped]);
            assert_eq!(harness.thread.closed(), Some(EndReason::Stopped));
            assert_eq!(*harness.sandbox.stopped.lock().unwrap(), ["s1".to_owned()]);
            assert!(harness.session.is_ended().await);
        })
    })
    .await;
}

/// An ended session lets go of its agent. Its task held a sender to its own
/// channel, so it waited forever and kept the agent's pipes and buffers, one
/// set for every session the daemon ever ran.
#[tokio::test(start_paused = true)]
async fn an_ended_session_lets_go_of_its_agent() {
    with_session(SessionTestCase::default(), |harness| {
        Box::pin(async move {
            harness.session.stop(EndReason::Stopped).await;
            settle().await;

            assert!(harness.session.commands.is_closed(), "the task is gone");
            let agents = harness.sandbox.agents.lock().unwrap();
            assert_eq!(
                Arc::strong_count(&agents[0].0),
                2,
                "only the fake sandbox still holds the agent"
            );
        })
    })
    .await;
}

/// A `swarm` call reports nothing to its session until it returns, however
/// much its children are doing. The idle deadline must not end the session
/// under it: that kills the sandbox and every child with it, and the thread
/// is told nothing because an idle ending is quiet.
#[tokio::test(start_paused = true)]
async fn a_tool_call_in_flight_keeps_the_session_past_its_idle_deadline() {
    with_session(SessionTestCase::default(), |harness| {
        Box::pin(async move {
            harness.controls().turn_start();
            harness.controls().tool_start("t1", "swarm");
            settle().await;

            harness.timers.advance(1_800_001);
            settle().await;
            assert!(
                harness.ended.lock().unwrap().is_empty(),
                "a running tool call is work, not silence"
            );

            // Once it returns, silence means silence again.
            harness.controls().tool_end("t1");
            settle().await;
            harness.timers.advance(1_800_001);
            settle().await;
            assert_eq!(*harness.ended.lock().unwrap(), [EndReason::Idle]);
        })
    })
    .await;
}

/// A background agent outlives the turn that started it. The turn's done line
/// says it is still at work, it holds the idle deadline off, and its result
/// wakes the agent into a turn of its own, which takes a slot, says what it
/// found, and is done in its own right.
#[tokio::test(start_paused = true)]
async fn a_background_agent_result_wakes_a_turn_of_its_own() {
    with_session(SessionTestCase::default(), |harness| {
        Box::pin(async move {
            harness.controls().run_start();
            harness.controls().tool_start("a1", "agent");
            harness.controls().tool_end_saying(
                "a1",
                "<agent name=\"explore\" session=\"child-1\" state=\"started\">\n\
                 The agent runs in the background.",
            );
            harness.run_turn().await;
            let (said, level) = harness.thread.notices().last().cloned().unwrap();
            assert_eq!(level, NoticeLevel::Done);
            assert!(said.contains("1 background agent still running"), "{said}");
            assert_eq!(harness.scheduler.turns_in_flight(), 0);

            harness.timers.advance(1_800_001);
            settle().await;
            assert!(
                harness.ended.lock().unwrap().is_empty(),
                "a background agent at work is not silence"
            );

            harness.controls().run_start();
            settle().await;
            assert_eq!(harness.thread.turns(), [1, 2]);
            assert_eq!(harness.scheduler.turns_in_flight(), 1);
            harness.controls().user_text(
                "<agent name=\"explore\" session=\"child-1\" state=\"completed\">\n\
                 listed three files",
            );
            harness.controls().update(&json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "the agent listed the files" },
            }));
            harness.controls().run_end();
            settle().await;

            assert!(
                harness
                    .thread
                    .everything()
                    .contains("the agent listed the files")
            );
            let (said, level) = harness.thread.notices().last().cloned().unwrap();
            assert_eq!(level, NoticeLevel::Done);
            assert!(!said.contains("still running"), "{said}");
            assert_eq!(harness.scheduler.turns_in_flight(), 0);

            harness.timers.advance(1_800_001);
            settle().await;
            assert_eq!(*harness.ended.lock().unwrap(), [EndReason::Idle]);
        })
    })
    .await;
}

/// A prompt that arrives while a woken turn runs waits for it like it waits
/// for any running turn, and no slot outlives either.
#[tokio::test(start_paused = true)]
async fn a_prompt_during_a_woken_turn_runs_once_that_turn_settles() {
    with_session(SessionTestCase::default(), |harness| {
        Box::pin(async move {
            harness.run_turn().await;
            harness.controls().run_start();
            settle().await;
            harness
                .session
                .handle(message_from("!then do the next thing", OWNER, "m2"))
                .await;
            assert_eq!(harness.scheduler.turns_in_flight(), 2);
            assert!(!harness.written().contains("do the next thing"));

            harness.controls().run_end();
            settle().await;
            assert!(
                harness.written().contains("do the next thing"),
                "the held prompt ran once the woken turn settled"
            );
            assert_eq!(harness.scheduler.turns_in_flight(), 1);

            harness.run_turn().await;
            assert_eq!(harness.thread.turns(), [1, 2, 3]);
            assert_eq!(harness.scheduler.turns_in_flight(), 0);
        })
    })
    .await;
}

/// A batch of children reports far faster than a thread should be edited:
/// the first line goes up, the ones behind it inside the window do not.
#[tokio::test(start_paused = true)]
async fn a_running_call_shows_where_it_is_but_not_faster_than_a_reader_follows() {
    with_session(SessionTestCase::default(), |harness| {
        Box::pin(async move {
            harness.controls().turn_start();
            harness.controls().tool_start("t1", "swarm");
            settle().await;

            harness
                .controls()
                .tool_progress("t1", "general: List /workspace");
            settle().await;
            assert!(
                harness
                    .thread
                    .activity()
                    .join("\n")
                    .contains("`general: List /workspace`")
            );

            harness
                .controls()
                .tool_progress("t1", "general: Read src/main.rs");
            settle().await;
            assert!(
                !harness
                    .thread
                    .activity()
                    .join("\n")
                    .contains("`general: Read src/main.rs`")
            );

            harness.controls().tool_end("t1");
            settle().await;
        })
    })
    .await;
}

/// A turn that settles cannot have left a call open: whatever it started has
/// returned by then. Keeping one open would hold the idle deadline off for
/// the rest of the session's life.
#[tokio::test(start_paused = true)]
async fn a_settled_turn_leaves_no_tool_call_open() {
    with_session(SessionTestCase::default(), |harness| {
        Box::pin(async move {
            harness.controls().turn_start();
            harness.controls().tool_start("t1", "swarm");
            harness.controls().turn_end();
            settle().await;

            harness.timers.advance(1_800_001);
            settle().await;
            assert_eq!(*harness.ended.lock().unwrap(), [EndReason::Idle]);
        })
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_session_that_hears_nothing_for_long_enough_ends_itself() {
    with_session(SessionTestCase::default(), |harness| {
        Box::pin(async move {
            harness.timers.advance(1_800_001);
            settle().await;

            assert_eq!(*harness.ended.lock().unwrap(), [EndReason::Idle]);
            assert_eq!(*harness.sandbox.stopped.lock().unwrap(), ["s1".to_owned()]);
        })
    })
    .await;
}

/// 137 is how a container killed for passing a limit ends.
#[tokio::test(start_paused = true)]
async fn an_agent_killed_for_a_resource_limit_names_the_limit() {
    with_session(SessionTestCase::default(), |harness| {
        Box::pin(async move {
            harness.controls().end(137);
            settle().await;

            assert_eq!(*harness.ended.lock().unwrap(), [EndReason::ResourceLimit]);
            assert!(harness.thread.everything().contains("resource limit"));
        })
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn an_agent_that_dies_unexpectedly_ends_the_session_as_a_crash() {
    with_session(SessionTestCase::default(), |harness| {
        Box::pin(async move {
            harness.controls().end(1);
            settle().await;

            assert_eq!(*harness.ended.lock().unwrap(), [EndReason::Crashed]);
            assert!(harness.thread.everything().contains("exit code 1"));
        })
    })
    .await;
}

/// A project that cannot be read is not zero bytes, so the session stops
/// rather than run without a disk bound.
#[tokio::test(start_paused = true)]
async fn an_unreadable_project_path_ends_the_session() {
    with_session(SessionTestCase::default(), |harness| {
        Box::pin(async move {
            let project = harness.root.path().join("project");
            std::fs::remove_dir_all(&project).expect("the project is removed");
            harness.timers.advance(1_000);
            settle().await;

            assert_eq!(*harness.ended.lock().unwrap(), [EndReason::ResourceLimit]);
            assert_eq!(harness.thread.closed(), Some(EndReason::ResourceLimit));
            let (text, level) = harness.thread.notices().pop().expect("a notice");
            assert_eq!(level, NoticeLevel::Ended);
            assert!(text.contains(&project.display().to_string()), "{text}");
            assert!(text.contains("will not run without a disk bound"), "{text}");
        })
    })
    .await;
}

/// A baseline that cannot be measured ends the session before the agent runs.
#[tokio::test(start_paused = true)]
async fn a_failed_baseline_ends_the_session_before_the_agent_runs() {
    with_session(
        SessionTestCase {
            start: false,
            ..SessionTestCase::default()
        },
        |harness| {
            Box::pin(async move {
                let project = harness.root.path().join("project");
                std::fs::remove_dir_all(&project).expect("the project is removed");
                let started = harness
                    .session
                    .start(message_from("do the thing", OWNER, "m1"))
                    .await;
                settle().await;

                assert!(!started);
                assert_eq!(*harness.ended.lock().unwrap(), [EndReason::ResourceLimit]);
                assert_eq!(harness.thread.closed(), Some(EndReason::ResourceLimit));
                let (text, level) = harness.thread.notices().pop().expect("a notice");
                assert_eq!(level, NoticeLevel::Ended);
                assert!(text.contains(&project.display().to_string()), "{text}");
                assert!(text.contains("will not run without a disk bound"), "{text}");
                assert!(
                    harness.thread.posts().is_empty(),
                    "nothing is posted after the session ends: {:?}",
                    harness.thread.posts()
                );
            })
        },
    )
    .await;
}

/// The same holds when the state directory goes instead of the project.
#[tokio::test(start_paused = true)]
async fn an_unreadable_state_path_ends_the_session() {
    with_session(SessionTestCase::default(), |harness| {
        Box::pin(async move {
            std::fs::remove_dir_all(&harness.state_dir).expect("the state is removed");
            harness.timers.advance(1_000);
            settle().await;

            assert_eq!(*harness.ended.lock().unwrap(), [EndReason::ResourceLimit]);
            assert_eq!(harness.thread.closed(), Some(EndReason::ResourceLimit));
            let (text, level) = harness.thread.notices().pop().expect("a notice");
            assert_eq!(level, NoticeLevel::Ended);
            assert!(text.contains(&harness.state_dir), "{text}");
            assert!(text.contains("will not run without a disk bound"), "{text}");
        })
    })
    .await;
}

/// With both roots readable, the watch measures and the session continues.
#[tokio::test(start_paused = true)]
async fn a_readable_project_and_state_keep_the_disk_watch_running() {
    with_session(SessionTestCase::default(), |harness| {
        Box::pin(async move {
            harness.timers.advance(1_000);
            settle().await;

            assert!(harness.ended.lock().unwrap().is_empty());
            assert!(!harness.session.is_ended().await);
        })
    })
    .await;
}

/// A prompt can wait in the queue for as long as the queue allows, and the
/// window can be spent in that time. A slot held by a turn that never ran
/// shrinks the concurrency cap for good.
#[tokio::test(start_paused = true)]
async fn a_spent_provider_window_refuses_a_prompt_before_it_takes_a_slot() {
    with_session(
        SessionTestCase {
            unavailable: Some(Arc::new(|_provider| {
                Box::pin(async { Some("come back at nine".to_owned()) })
                    as Pin<Box<dyn Future<Output = Option<String>> + Send>>
            })),
            ..Default::default()
        },
        |harness| {
            Box::pin(async move {
                harness
                    .session
                    .handle(message_from("do more work", OWNER, "m2"))
                    .await;

                assert!(harness.thread.everything().contains("come back at nine"));
                assert_eq!(
                    harness.thread.final_reaction("m2"),
                    Some(ReactionOutcome::Failed)
                );
                assert_eq!(harness.scheduler.turns_in_flight(), 0);
            })
        },
    )
    .await;
}

/// A turn admitted while another runs waits for that turn to settle and then
/// runs, instead of replacing its ticket and leaving a slot behind.
#[tokio::test(start_paused = true)]
async fn a_turn_admitted_while_one_runs_waits_for_the_running_one_to_settle() {
    with_session(SessionTestCase::default(), |harness| {
        Box::pin(async move {
            // The start turn is still running: its ticket is held.
            harness
                .session
                .handle(message_from("!then do the next thing", OWNER, "m2"))
                .await;

            assert_eq!(harness.thread.turns(), [1, 2]);
            assert!(
                !harness.written().contains("do the next thing"),
                "the held turn has not started"
            );
            assert_eq!(harness.scheduler.turns_in_flight(), 2);

            harness.run_turn().await;
            settle().await;
            assert!(
                harness.written().contains("do the next thing"),
                "the held turn ran once the running one settled"
            );
            assert_eq!(harness.scheduler.turns_in_flight(), 1);

            harness.run_turn().await;
            settle().await;
            assert_eq!(
                harness.scheduler.turns_in_flight(),
                0,
                "no slot was left behind"
            );
        })
    })
    .await;
}

/// A queued prompt admitted once the provider window is spent is refused
/// before its turn is sent, and the slot it held comes back.
#[tokio::test(start_paused = true)]
async fn a_queued_prompt_admitted_into_a_spent_window_is_refused_unsent() {
    // The window is open for the start prompt and the held prompt, and spent
    // by the time the queue admits the held one.
    let asked = Arc::new(Mutex::new(0_u32));
    let window = Arc::clone(&asked);
    with_session(
        SessionTestCase {
            config: Some(config_with(&json!({
                "limits": { "maxConcurrentTurns": 1 },
            }))),
            unavailable: Some(Arc::new(move |_provider| {
                let window = Arc::clone(&window);
                Box::pin(async move {
                    let mut calls = window.lock().unwrap();
                    *calls += 1;
                    if *calls < 3 {
                        None
                    } else {
                        Some("come back at nine".to_owned())
                    }
                })
            })),
            ..Default::default()
        },
        |harness| {
            Box::pin(async move {
                // The start turn holds the only slot; a held prompt queues.
                harness
                    .session
                    .handle(message_from("!then do the next thing", OWNER, "m2"))
                    .await;
                assert_eq!(harness.scheduler.queue_length(), 1);

                // The turn settles; the queue admits the held prompt, where
                // the window has now been spent.
                harness.run_turn().await;
                settle().await;

                assert!(harness.thread.everything().contains("come back at nine"));
                assert_eq!(
                    harness.thread.final_reaction("m2"),
                    Some(ReactionOutcome::Failed)
                );
                assert!(
                    !harness.written().contains("do the next thing"),
                    "the refused prompt never reached the agent"
                );
                assert_eq!(
                    harness.scheduler.turns_in_flight(),
                    0,
                    "the refused admission's slot came back"
                );
            })
        },
    )
    .await;
}

/// A queued prompt admitted while a turn runs and the window has been spent
/// is refused where it was asked, and the live turn keeps its own settle.
#[tokio::test(start_paused = true)]
async fn an_admission_refused_while_a_turn_runs_leaves_the_live_slot_alone() {
    // The window is open for the start prompt and the held prompt, and spent
    // by the time the queue admits the held one.
    let asked = Arc::new(Mutex::new(0_u32));
    let window = Arc::clone(&asked);
    with_session(
        SessionTestCase {
            unavailable: Some(Arc::new(move |_provider| {
                let window = Arc::clone(&window);
                Box::pin(async move {
                    let mut calls = window.lock().unwrap();
                    *calls += 1;
                    if *calls < 3 {
                        None
                    } else {
                        Some("come back at nine".to_owned())
                    }
                })
            })),
            ..Default::default()
        },
        |harness| {
            Box::pin(async move {
                // A turn from elsewhere holds the second slot, so a held
                // prompt queues instead of being admitted at once.
                let foreign = harness.scheduler.try_admit().expect("a free slot");
                harness
                    .session
                    .handle(message_from("!then do the next thing", OWNER, "m2"))
                    .await;
                assert_eq!(harness.scheduler.queue_length(), 1);

                // The foreign turn ends while this session's is still
                // running; the queue lets the held prompt in, where the
                // window has now been spent.
                harness.scheduler.release(&foreign);
                settle().await;

                assert!(harness.thread.everything().contains("come back at nine"));
                assert_eq!(
                    harness.thread.final_reaction("m2"),
                    Some(ReactionOutcome::Failed)
                );
                assert!(
                    !harness.written().contains("do the next thing"),
                    "the refused prompt never reached the agent"
                );
                assert_eq!(
                    harness.scheduler.turns_in_flight(),
                    1,
                    "the live turn keeps its slot"
                );

                harness.run_turn().await;
                settle().await;
                assert_eq!(harness.scheduler.turns_in_flight(), 0);
                assert_eq!(
                    harness.thread.final_reaction("m1"),
                    Some(ReactionOutcome::Succeeded),
                    "the live turn's settle reacts on its own message"
                );
            })
        },
    )
    .await;
}

/// A second admission arriving while one is already held is refused,
/// however it reached the front of the queue.
#[tokio::test(start_paused = true)]
async fn a_second_admission_while_one_is_held_is_refused_at_the_stash() {
    with_session(
        SessionTestCase {
            config: Some(config_with(&json!({
                "limits": { "maxConcurrentTurns": 3 },
            }))),
            ..Default::default()
        },
        |harness| {
            Box::pin(async move {
                // Two foreign turns fill the cap, so both held prompts queue
                // rather than being admitted at once.
                let first = harness.scheduler.try_admit().expect("a free slot");
                let second = harness.scheduler.try_admit().expect("a free slot");
                harness
                    .session
                    .handle(message_from("!then do the next thing", OWNER, "m2"))
                    .await;
                harness
                    .session
                    .handle(message_from("!then do the third thing", OWNER, "m3"))
                    .await;
                assert_eq!(harness.scheduler.queue_length(), 2);

                // Both foreign turns end while this session's is still
                // running: the first held prompt is taken, the second is
                // refused rather than replacing it.
                harness.scheduler.release(&first);
                settle().await;
                harness.scheduler.release(&second);
                settle().await;

                assert_eq!(
                    harness.thread.final_reaction("m3"),
                    Some(ReactionOutcome::Failed)
                );
                assert!(
                    !harness.written().contains("do the third thing"),
                    "the refused prompt never reached the agent"
                );
                assert!(
                    !harness.written().contains("do the next thing"),
                    "the held prompt waits for the running turn"
                );

                harness.run_turn().await;
                settle().await;
                assert!(
                    harness.written().contains("do the next thing"),
                    "the held prompt ran once the running turn settled"
                );

                harness.run_turn().await;
                settle().await;
                assert_eq!(harness.scheduler.turns_in_flight(), 0);
            })
        },
    )
    .await;
}

/// Only one prompt waits for the running turn: a second held one is refused
/// rather than silently replacing the first.
#[tokio::test(start_paused = true)]
async fn a_second_held_prompt_is_refused_rather_than_replacing_the_first() {
    with_session(
        SessionTestCase {
            config: Some(config_with(&json!({
                "limits": { "maxConcurrentTurns": 3 },
            }))),
            ..Default::default()
        },
        |harness| {
            Box::pin(async move {
                harness
                    .session
                    .handle(message_from("!then do the next thing", OWNER, "m2"))
                    .await;
                harness
                    .session
                    .handle(message_from("!then do the third thing", OWNER, "m3"))
                    .await;

                assert_eq!(
                    harness.thread.final_reaction("m3"),
                    Some(ReactionOutcome::Failed)
                );
                assert!(
                    harness
                        .thread
                        .everything()
                        .contains("a prompt is already waiting"),
                    "the refusal says why"
                );
                assert!(
                    !harness.written().contains("do the third thing"),
                    "the refused prompt never reached the agent"
                );
                assert_eq!(harness.scheduler.turns_in_flight(), 2);

                harness.run_turn().await;
                settle().await;
                assert!(
                    harness.written().contains("do the next thing"),
                    "the first held prompt still ran"
                );

                harness.run_turn().await;
                settle().await;
                assert_eq!(harness.scheduler.turns_in_flight(), 0);
            })
        },
    )
    .await;
}

#[tokio::test(start_paused = true)]
async fn what_is_remembered_is_written_into_the_agents_own_prompt() {
    let memory = Arc::new(MemoryStore::open(":memory:").expect("the store opens"));
    memory.remember_user(OWNER, "amelia", 0).unwrap();
    memory
        .remember(Scope::User, OWNER, "prefers jj over git", "earlier", 0)
        .unwrap();
    memory
        .remember(
            Scope::Project,
            "demo",
            "the build is deno task check",
            "earlier",
            0,
        )
        .unwrap();

    with_session(
        SessionTestCase {
            memory: Some(Memory::Local(Arc::clone(&memory))),
            ..Default::default()
        },
        |harness| {
            Box::pin(async move {
                let launched = harness.sandbox.launched.lock().unwrap();
                let path = launched[0]
                    .system_prompt_path
                    .as_ref()
                    .expect("a prompt path");
                let written = std::fs::read_to_string(path).unwrap();

                assert_eq!(
                    path,
                    &std::path::Path::new(&harness.state_dir)
                        .join("memory.md")
                        .display()
                        .to_string()
                );
                assert!(written.contains(&format!(
                    "You are talking to amelia; their handle is <@{OWNER}>."
                )));
                assert!(written.contains("prefers jj over git"));
                assert!(written.contains("the build is deno task check"));
                // The block tells the agent its recall is here, not in the
                // notes files, and how to reach the older facts.
                assert!(written.contains("write-only"));
                assert!(written.contains("`recall <words>`"));

                // The recall command is on the agent's PATH when memory is on.
                let recall = std::path::Path::new(&harness.state_dir).join("home/bin/recall");
                assert!(recall.exists(), "the recall command is written");
            })
        },
    )
    .await;
}

/// Facts are about the person talking, not about whoever opened the thread.
#[tokio::test(start_paused = true)]
async fn what_the_agent_writes_down_is_remembered_when_the_turn_settles() {
    let memory = Arc::new(MemoryStore::open(":memory:").expect("the store opens"));

    with_session(
        SessionTestCase {
            memory: Some(Memory::Local(Arc::clone(&memory))),
            ..Default::default()
        },
        |harness| {
            Box::pin(async move {
                std::fs::write(
                    std::path::Path::new(&harness.state_dir).join("remember.md"),
                    format!("- <@{OWNER}> likes short commits\n"),
                )
                .unwrap();
                std::fs::write(
                    std::path::Path::new(&harness.state_dir).join("project-notes.md"),
                    "- the tests live in src\n",
                )
                .unwrap();

                harness.run_turn().await;

                let facts: Vec<String> = memory
                    .facts_for(Scope::User, OWNER, 100)
                    .unwrap()
                    .into_iter()
                    .map(|fact| fact.fact)
                    .collect();
                assert_eq!(facts, ["likes short commits".to_owned()]);
                let project_facts: Vec<String> = memory
                    .facts_for(Scope::Project, "demo", 100)
                    .unwrap()
                    .into_iter()
                    .map(|fact| fact.fact)
                    .collect();
                assert_eq!(project_facts, ["the tests live in src".to_owned()]);
                // Emptied, so the same line is never ingested twice.
                assert_eq!(
                    std::fs::read_to_string(
                        std::path::Path::new(&harness.state_dir).join("remember.md")
                    )
                    .unwrap(),
                    ""
                );
            })
        },
    )
    .await;
}

/// A note is filed under the person it names, and only if they have spoken
/// in the session. One that names nobody, or somebody who never took part,
/// is thrown away rather than pinned on whoever spoke last.
#[tokio::test(start_paused = true)]
async fn a_note_is_filed_only_under_the_participant_it_names() {
    let memory = Arc::new(MemoryStore::open(":memory:").expect("the store opens"));

    with_session(
        SessionTestCase {
            guest_ids: vec![GUEST.to_owned()],
            memory: Some(Memory::Local(Arc::clone(&memory))),
            ..Default::default()
        },
        |harness| {
            Box::pin(async move {
                harness
                    .session
                    .handle(message_from("have a look at the tests", GUEST, "m2"))
                    .await;
                std::fs::write(
                    std::path::Path::new(&harness.state_dir).join("remember.md"),
                    format!(
                        "- <@{GUEST}> reviews on weekends\n\
                         - <@{OWNER}>: likes short commits\n\
                         - <@{STRANGER}> was mentioned once\n\
                         - names nobody at all\n"
                    ),
                )
                .unwrap();

                harness.run_turn().await;

                let about = |who: &str| -> Vec<String> {
                    memory
                        .facts_for(Scope::User, who, 100)
                        .unwrap()
                        .into_iter()
                        .map(|fact| fact.fact)
                        .collect()
                };
                assert_eq!(about(GUEST), ["reviews on weekends".to_owned()]);
                assert_eq!(about(OWNER), ["likes short commits".to_owned()]);
                assert!(about(STRANGER).is_empty());
            })
        },
    )
    .await;
}

/// Notes the head could not be reached to store stay where the agent wrote
/// them, to be stored after a later turn instead of lost.
#[tokio::test(start_paused = true)]
async fn notes_wait_in_their_file_while_the_head_is_unreachable() {
    with_session(
        SessionTestCase {
            memory: Some(Memory::Head(Arc::new(HeadMemory::default()))),
            ..Default::default()
        },
        |harness| {
            Box::pin(async move {
                let notes = std::path::Path::new(&harness.state_dir).join("remember.md");
                let written = format!("- <@{OWNER}> likes short commits\n");
                std::fs::write(&notes, &written).unwrap();

                harness.run_turn().await;

                assert_eq!(std::fs::read_to_string(&notes).unwrap(), written);
            })
        },
    )
    .await;
}

/// A notes file grown past the read cap is not read into memory. It is
/// emptied once, so the next tick has nothing to refuse, and nothing in it is
/// remembered.
#[tokio::test(start_paused = true)]
async fn a_notes_file_past_the_read_cap_is_emptied_and_stores_nothing() {
    let memory = Arc::new(MemoryStore::open(":memory:").expect("the store opens"));

    with_session(
        SessionTestCase {
            memory: Some(Memory::Local(Arc::clone(&memory))),
            ..Default::default()
        },
        |harness| {
            Box::pin(async move {
                let notes = std::path::Path::new(&harness.state_dir).join("remember.md");
                let mut grown = "- likes short commits\n".to_owned();
                grown.push_str(
                    &"x".repeat(usize::try_from(crate::sandbox::paths::MAX_READ_BYTES).unwrap()),
                );
                std::fs::write(&notes, grown).unwrap();

                harness.run_turn().await;

                assert!(
                    memory
                        .facts_for(Scope::User, OWNER, 100)
                        .unwrap()
                        .is_empty()
                );
                assert_eq!(std::fs::read_to_string(&notes).unwrap(), "");
            })
        },
    )
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_pull_request_the_agent_asked_for_opens_when_somebody_asked_too() {
    let opened = Arc::new(Mutex::new(Vec::new()));
    with_session(
        SessionTestCase {
            config: Some(config_with(&json!({
                "github": { "token": "ghp-test-token", "userName": "errand-bot", "userEmail": "bot@example.com" },
            }))),
            open_pull_request: {
                let opened = Arc::clone(&opened);
                Some(Arc::new(move |request: pr::Request| {
                    let opened = Arc::clone(&opened);
                    Box::pin(async move {
                        opened
                            .lock()
                            .unwrap()
                            .push((request.title.clone(), request.requested_by.clone()));
                        Ok::<String, PullRequestError>("https://github.com/x/y/pull/1".to_owned())
                    })
                        as Pin<Box<dyn Future<Output = Result<String, PullRequestError>> + Send>>
                }) as OpenPullRequest)
            },
            ..Default::default()
        },
        |harness| {
            Box::pin(async move {
                harness
                    .session
                    .handle(message_from(
                        "open a pull request when you are done",
                        OWNER,
                        "m2",
                    ))
                    .await;
                std::fs::write(
                    std::path::Path::new(&harness.state_dir).join("pull-request.txt"),
                    "Fix the parser\n",
                )
                .unwrap();

                harness.run_turn().await;

                let opened = opened.lock().unwrap();
                assert_eq!(opened[0].0, "Fix the parser");
                assert_eq!(opened[0].1, "amelia");
                assert!(
                    harness
                        .thread
                        .everything()
                        .contains("https://github.com/x/y/pull/1")
                );
                // Cleared, so it is not reopened after every turn that follows.
                assert!(
                    !std::path::Path::new(&harness.state_dir)
                        .join("pull-request.txt")
                        .exists()
                );
            })
        },
    )
    .await;
}

/// A pull request is opened after the agent's turn ends, so it has not seen
/// the outcome. It is told at the start of its next turn, once, which is what
/// makes "try again" something it can act on.
#[tokio::test(start_paused = true)]
async fn the_agent_is_told_what_came_of_its_pull_request_next_turn() {
    let asked_for = Arc::new(Mutex::new(Vec::new()));
    with_session(
        SessionTestCase {
            config: Some(config_with(&json!({
                "github": { "token": "ghp-test-token", "userName": "errand-bot", "userEmail": "bot@example.com" },
            }))),
            open_pull_request: {
                let asked_for = Arc::clone(&asked_for);
                Some(Arc::new(move |request: pr::Request| {
                    let asked_for = Arc::clone(&asked_for);
                    Box::pin(async move {
                        asked_for.lock().unwrap().push(request.repository.clone());
                        Err::<String, PullRequestError>(PullRequestError(
                            "there is no repository at `github.com/x/y` in this session".to_owned(),
                        ))
                    })
                        as Pin<Box<dyn Future<Output = Result<String, PullRequestError>> + Send>>
                }) as OpenPullRequest)
            },
            ..Default::default()
        },
        |harness| {
            Box::pin(async move {
                harness
                    .session
                    .handle(message_from("open a pull request", OWNER, "m2"))
                    .await;
                std::fs::write(
                    std::path::Path::new(&harness.state_dir).join("pull-request.txt"),
                    "Fix the parser\nrepository: github.com/x/y\n",
                )
                .unwrap();
                harness.run_turn().await;

                harness
                    .session
                    .handle(message_from("try again", OWNER, "m3"))
                    .await;
                settle().await;
                harness.run_turn().await;
                harness
                    .session
                    .handle(message_from("and once more", OWNER, "m4"))
                    .await;
                settle().await;

                let prompts: Vec<String> = harness
                    .controls()
                    .written()
                    .into_iter()
                    .filter(|line| line.contains("\"session/prompt\""))
                    .collect();
                let retry = prompts
                    .iter()
                    .find(|line| line.contains("try again"))
                    .expect("the retry is sent");
                assert!(
                    retry.contains("the pull request was not opened: there is no repository at"),
                    "{retry}"
                );
                assert!(
                    prompts
                        .iter()
                        .filter(|line| line.contains("was not opened"))
                        .count()
                        == 1,
                    "said once, not on every turn after"
                );
                assert_eq!(
                    *asked_for.lock().unwrap(),
                    [Some("github.com/x/y".to_owned())]
                );
            })
        },
    )
    .await;
}

/// Somebody opening one by hand can name the clone the agent made.
#[tokio::test(start_paused = true)]
async fn a_pull_request_command_can_name_the_repository() {
    let asked_for = Arc::new(Mutex::new(Vec::new()));
    with_session(
        SessionTestCase {
            config: Some(config_with(&json!({
                "github": { "token": "ghp-test-token", "userName": "errand-bot", "userEmail": "bot@example.com" },
            }))),
            open_pull_request: {
                let asked_for = Arc::clone(&asked_for);
                Some(Arc::new(move |request: pr::Request| {
                    let asked_for = Arc::clone(&asked_for);
                    Box::pin(async move {
                        asked_for
                            .lock()
                            .unwrap()
                            .push((request.repository.clone(), request.title.clone()));
                        Ok::<String, PullRequestError>("https://github.com/x/y/pull/2".to_owned())
                    })
                        as Pin<Box<dyn Future<Output = Result<String, PullRequestError>> + Send>>
                }) as OpenPullRequest)
            },
            ..Default::default()
        },
        |harness| {
            Box::pin(async move {
                harness
                    .session
                    .handle(message_from(
                        "!pr --repo edu/playground/sub/inner Add the proof file",
                        OWNER,
                        "m2",
                    ))
                    .await;

                assert_eq!(
                    *asked_for.lock().unwrap(),
                    [(
                        Some("edu/playground/sub/inner".to_owned()),
                        "Add the proof file".to_owned()
                    )]
                );
                assert!(harness.thread.everything().contains("pull/2"));
            })
        },
    )
    .await;
}

/// An unasked-for pull request spends somebody else's review time.
#[tokio::test(start_paused = true)]
async fn a_pull_request_nobody_asked_for_is_refused_and_cleared() {
    let opened = Arc::new(Mutex::new(0));
    with_session(
        SessionTestCase {
            config: Some(config_with(&json!({
                "github": { "token": "ghp-test-token", "userName": "errand-bot", "userEmail": "bot@example.com" },
            }))),
            open_pull_request: {
                let opened = Arc::clone(&opened);
                Some(Arc::new(move |_request: pr::Request| {
                    let opened = Arc::clone(&opened);
                    Box::pin(async move {
                        *opened.lock().unwrap() += 1;
                        Ok::<String, PullRequestError>("https://github.com/x/y/pull/1".to_owned())
                    })
                        as Pin<Box<dyn Future<Output = Result<String, PullRequestError>> + Send>>
                }) as OpenPullRequest)
            },
            ..Default::default()
        },
        |harness| {
            Box::pin(async move {
                std::fs::write(
                    std::path::Path::new(&harness.state_dir).join("pull-request.txt"),
                    "Unasked for\n",
                )
                .unwrap();

                harness.run_turn().await;

                assert_eq!(*opened.lock().unwrap(), 0);
                assert!(harness.thread.everything().contains("not by anyone here"));
                assert!(
                    !std::path::Path::new(&harness.state_dir)
                        .join("pull-request.txt")
                        .exists()
                );
            })
        },
    )
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_session_with_no_github_identity_says_so_rather_than_failing() {
    with_session(SessionTestCase::default(), |harness| {
        Box::pin(async move {
            harness
                .session
                .handle(message_from("!pr Do the thing", OWNER, "m2"))
                .await;

            assert!(
                harness
                    .thread
                    .everything()
                    .contains("no forge identity is configured")
            );
            assert_eq!(
                harness.thread.final_reaction("m2"),
                Some(ReactionOutcome::Failed)
            );
        })
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn the_git_identity_and_the_gh_wrapper_are_in_place_before_the_launch() {
    with_session(
        SessionTestCase {
            config: Some(config_with(&json!({
                "github": { "token": "ghp-test-token", "userName": "errand-bot", "userEmail": "bot@example.com" },
            }))),
            ..Default::default()
        },
        |harness| {
            Box::pin(async move {
                let config = std::fs::read_to_string(
                    std::path::Path::new(&harness.state_dir)
                        .join("home")
                        .join(".gitconfig"),
                )
                .unwrap();
                let shim = std::fs::read_to_string(
                    std::path::Path::new(&harness.state_dir)
                        .join("home")
                        .join("bin")
                        .join("gh"),
                )
                .unwrap();

                assert!(config.contains("errand-bot"));
                assert!(shim.contains("are opened by the daemon"));
                let launched = harness.sandbox.launched.lock().unwrap();
                assert_eq!(
                    launched[0].env.get("GIT_AUTHOR_NAME"),
                    Some(&"errand-bot".to_owned())
                );
                assert_eq!(launched[0].env.get("GH_TOKEN"), Some(&"ghp-test-token".to_owned()));
            })
        },
    )
    .await;
}

#[tokio::test(start_paused = true)]
async fn what_a_tool_did_is_reported_and_its_output_truncated() {
    with_session(SessionTestCase::default(), |harness| {
        Box::pin(async move {
            harness.controls().send(&json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": { "sessionId": "s-1", "update": {
                    "sessionUpdate": "tool_call",
                    "toolCallId": "t1", "title": "bash",
                    "rawInput": {} } },
            }));
            harness.controls().send(&json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": { "sessionId": "s-1", "update": {
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": "t1", "status": "in_progress",
                    "rawInput": { "command": "ls -la" } } },
            }));
            harness.controls().send(&json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": { "sessionId": "s-1", "update": {
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": "t1", "status": "completed",
                    "content": [{ "type": "text", "text": "x".repeat(5_000) }] } },
            }));
            settle().await;

            assert!(
                harness
                    .thread
                    .activity()
                    .join("\n")
                    .contains("`bash` `ls -la`")
            );
            assert!(harness.thread.results()[0].output.contains("truncated"));
        })
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn an_edit_is_shown_as_a_diff_of_what_actually_changed() {
    with_session(SessionTestCase::default(), |harness| {
        Box::pin(async move {
            let file = harness.root.path().join("project").join("main.ts");
            std::fs::write(&file, "const x = 1;\n").unwrap();

            harness.controls().send(&json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": { "sessionId": "s-1", "update": {
                    "sessionUpdate": "tool_call",
                    "toolCallId": "t1", "title": "edit",
                    "rawInput": { "path": "/workspace/main.ts" } } },
            }));
            harness.controls().send(&json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": { "sessionId": "s-1", "update": {
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": "t1", "status": "in_progress",
                    "rawInput": { "path": "/workspace/main.ts" } } },
            }));
            settle().await;
            std::fs::write(&file, "const x = 2;\n").unwrap();
            harness.controls().send(&json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": { "sessionId": "s-1", "update": {
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": "t1", "status": "completed",
                    "content": [{ "type": "text", "text": "written" }] } },
            }));
            settle().await;

            assert_eq!(harness.thread.diffs()[0].0, "main.ts");
            assert_eq!(harness.thread.diffs()[0].1, 1);
            assert_eq!(harness.thread.diffs()[0].2, 1);
        })
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_question_from_the_agent_is_asked_in_the_thread_and_answered_back() {
    with_session(SessionTestCase::default(), |harness| {
        Box::pin(async move {
            harness.controls().send(&json!({
                "jsonrpc": "2.0",
                "id": 71,
                "method": "session/request_permission",
                "params": {
                    "sessionId": "s-1",
                    "toolCall": { "toolCallId": "c1", "title": "Delete the branch?" },
                    "options": [
                        { "optionId": "allow", "name": "Allow", "kind": "allowOnce" },
                        { "optionId": "deny", "name": "Deny", "kind": "rejectOnce" },
                    ],
                },
            }));
            settle().await;

            harness
                .session
                .handle(message_from("allow", OWNER, "m2"))
                .await;

            assert!(harness.thread.everything().contains("Delete the branch?"));
            // Carried as its parts too, so a surface with buttons can offer
            // each choice as written, which is how it answers the question.
            let asked = harness.thread.pick(|event| match event {
                SessionEvent::Question { title, choices, .. } => {
                    Some((title.clone(), choices.clone()))
                }
                _ => None,
            });
            assert_eq!(
                asked,
                [(
                    "Delete the branch?".to_owned(),
                    vec!["Allow".to_owned(), "Deny".to_owned()]
                )]
            );
            assert!(harness.written().contains("\"outcome\""));
            assert_eq!(
                harness.thread.final_reaction("m2"),
                Some(ReactionOutcome::Accepted)
            );
        })
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn interrupting_with_nothing_running_says_so_and_changes_nothing() {
    with_session(SessionTestCase::default(), |harness| {
        Box::pin(async move {
            harness.run_turn().await;

            harness
                .session
                .handle(message_from("!interrupt", OWNER, "m2"))
                .await;

            assert!(
                harness
                    .thread
                    .everything()
                    .contains("nothing running to interrupt")
            );
            let events = harness.thread.events.lock().unwrap().clone();
            let hush = events
                .iter()
                .position(|event| matches!(event, SessionEvent::Hush))
                .expect("the thread is told to drop what it has queued");
            let answer = events
                .iter()
                .position(|event| {
                    matches!(event, SessionEvent::Reply { text, .. }
                        if text.contains("nothing running to interrupt"))
                })
                .expect("the answer is a reply");
            assert!(hush < answer, "the backlog goes before the answer");
        })
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn compacting_is_refused_while_a_turn_is_running() {
    with_session(SessionTestCase::default(), |harness| {
        Box::pin(async move {
            harness
                .session
                .handle(message_from("!compact", OWNER, "m2"))
                .await;

            assert!(harness.thread.everything().contains("a turn is running"));
            assert_eq!(
                harness.thread.final_reaction("m2"),
                Some(ReactionOutcome::Failed)
            );
        })
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn the_status_says_what_the_session_and_the_queue_are_doing() {
    with_session(SessionTestCase::default(), |harness| {
        Box::pin(async move {
            harness
                .session
                .handle(message_from("!status", OWNER, "m2"))
                .await;

            let said = harness
                .thread
                .replies()
                .into_iter()
                .map(|(text, _)| text)
                .collect::<Vec<_>>()
                .join("\n");
            assert!(said.contains("project: demo"));
            assert!(said.contains("running a turn"));
            // The same words travel as a card, blue because a status is the
            // machine talking about itself.
            let card = harness
                .thread
                .reply_cards()
                .into_iter()
                .flatten()
                .next()
                .expect("a card");
            assert_eq!(card.title, "session status");
            assert_eq!(card.color, CardColor::Working);
            let cell = |name: &str| {
                card.fields
                    .iter()
                    .find(|field| field.name == name)
                    .map(|field| field.value.clone())
            };
            assert_eq!(cell("Project").as_deref(), Some("`demo`"));
            assert!(
                cell("Started").is_some_and(|started| started.ends_with(":R>")),
                "{:?}",
                card.fields
            );
            assert!(said.contains("started: "), "{said}");
            assert!(cell("Turns, all sessions").is_none(), "{:?}", card.fields);
            assert!(cell("Turns").is_some(), "{:?}", card.fields);
            assert_eq!(cell("State").as_deref(), Some("running a turn"));
            assert!(cell("Sandbox").is_some(), "{:?}", card.fields);
            assert!(cell("Node").is_none(), "outside a fleet: {:?}", card.fields);
            assert!(cell("kage").is_some(), "{:?}", card.fields);
            assert_eq!(
                cell("errand").as_deref(),
                Some(concat!("`", env!("ERRAND_VERSION"), "`"))
            );
        })
    })
    .await;
}

/// On a fleet node, the status names the node its head configured, once the
/// head has said it.
#[tokio::test(start_paused = true)]
async fn the_status_names_the_fleet_node_it_runs_on() {
    let name = crate::node::daemon::NodeName::default();
    with_session(
        SessionTestCase {
            node_name: Some(Arc::clone(&name)),
            ..Default::default()
        },
        |harness| {
            Box::pin(async move {
                *name.lock().unwrap() = "forge".to_owned();
                harness
                    .session
                    .handle(message_from("!status", OWNER, "m2"))
                    .await;

                let (said, card) = harness
                    .thread
                    .replies()
                    .into_iter()
                    .zip(harness.thread.reply_cards())
                    .find_map(|((text, _), card)| card.map(|card| (text, card)))
                    .expect("a status card");
                assert!(
                    card.fields
                        .iter()
                        .any(|field| field.name == "Node" && field.value == "`forge`"),
                    "{:?}",
                    card.fields
                );
                assert!(said.contains("node forge, "), "{said}");
            })
        },
    )
    .await;
}

#[tokio::test(start_paused = true)]
async fn help_is_listed_without_troubling_the_agent() {
    with_session(SessionTestCase::default(), |harness| {
        Box::pin(async move {
            let before = harness.controls().write_count();

            harness
                .session
                .handle(message_from("!help", OWNER, "m2"))
                .await;

            assert!(
                harness
                    .thread
                    .replies()
                    .into_iter()
                    .map(|(text, _)| text)
                    .collect::<Vec<_>>()
                    .join("\n")
                    .contains("!steer")
            );
            assert_eq!(harness.controls().write_count(), before);
        })
    })
    .await;
}

/// ENOSPC in a sandbox is usually the session's own scratch, not the host
/// disk, so the message quotes what failed and names the scratch mounts with
/// their sizes and knobs, rather than giving a code or blaming the host.
#[tokio::test(start_paused = true)]
async fn an_agent_that_died_for_want_of_disk_says_so_not_just_a_code() {
    with_session(SessionTestCase::default(), |harness| {
        Box::pin(async move {
            harness.controls().complain(
                "compiling\nerror: failed to write /tmp/out.rlib: No space left on device",
            );
            settle().await;
            harness.controls().end(1);
            settle().await;

            let said = harness.thread.everything();
            assert!(
                said.contains("\"error: failed to write /tmp/out.rlib"),
                "quotes what failed: {said}"
            );
            assert!(said.contains("sandbox.tmpSize"), "names the knob: {said}");
            assert!(
                said.contains("sandbox.diskTmp"),
                "names the disk option: {said}"
            );
            assert!(
                !said.contains("sandbox.fileMax"),
                "an fsize limit fails with EFBIG, not ENOSPC: {said}"
            );
            assert!(
                said.contains("Post here to continue"),
                "says it can be resumed"
            );
            assert!(!said.contains("exit code 1"));
            assert_eq!(*harness.ended.lock().unwrap(), [EndReason::ResourceLimit]);
        })
    })
    .await;
}

/// With `/tmp` already on disk, raising the tmpfs or moving `/tmp` to disk
/// would change nothing, so neither is offered.
#[tokio::test(start_paused = true)]
async fn running_out_of_disk_with_disk_tmp_on_does_not_offer_disk_tmp() {
    with_session(
        SessionTestCase {
            config: Some(config_with(&json!({ "sandbox": { "diskTmp": true } }))),
            ..SessionTestCase::default()
        },
        |harness| {
            Box::pin(async move {
                harness
                    .controls()
                    .complain("Error: ENOSPC: no space left on device, write");
                settle().await;
                harness.controls().end(1);
                settle().await;

                let said = harness.thread.everything();
                assert!(said.contains("on the host disk"), "{said}");
                assert!(!said.contains("sandbox.tmpSize"), "{said}");
                assert!(!said.contains("turn on sandbox.diskTmp"), "{said}");
            })
        },
    )
    .await;
}

#[tokio::test(start_paused = true)]
async fn an_agent_that_died_for_want_of_memory_says_that_instead() {
    with_session(SessionTestCase::default(), |harness| {
        Box::pin(async move {
            harness
                .controls()
                .complain("FATAL ERROR: Cannot allocate memory");
            settle().await;
            harness.controls().end(1);
            settle().await;

            assert!(harness.thread.everything().contains("run out of memory"));
        })
    })
    .await;
}

/// A kill is not a crash: the code says a signal did it, and saying which
/// one is what turns a number into something a reader can act on. The agent
/// can be killed from inside the sandbox by a command it ran, which is what
/// `pkill -f` does when its pattern matches the agent's own command line.
#[tokio::test(start_paused = true)]
async fn an_agent_killed_by_a_signal_names_the_signal() {
    with_session(SessionTestCase::default(), |harness| {
        Box::pin(async move {
            harness.controls().turn_start();
            settle().await;
            harness.controls().end(143);
            settle().await;

            let said = harness.thread.everything();
            assert!(said.contains("killed by SIGTERM (15)"), "{said}");
            assert!(said.contains("while a turn was running"), "{said}");
            assert_eq!(*harness.ended.lock().unwrap(), [EndReason::Crashed]);
        })
    })
    .await;
}

/// An agent that was between turns is reported as idle rather than as
/// having been interrupted mid-work.
#[tokio::test(start_paused = true)]
async fn an_agent_killed_while_idle_says_so() {
    with_session(SessionTestCase::default(), |harness| {
        Box::pin(async move {
            harness.controls().turn_end();
            settle().await;
            harness.controls().end(130);
            settle().await;

            let said = harness.thread.everything();
            assert!(said.contains("killed by SIGINT (2)"), "{said}");
            assert!(said.contains("while it was idle"), "{said}");
        })
    })
    .await;
}

#[test]
fn a_shell_exit_code_above_128_names_the_signal_that_killed_it() {
    assert_eq!(killed_by(143), Some(15));
    assert_eq!(killed_by(130), Some(2));
    // 128 is not a signal death, and neither is an ordinary failure.
    assert_eq!(killed_by(128), None);
    assert_eq!(killed_by(1), None);
    assert_eq!(signal_name(15), "SIGTERM (15)");
    // A number the platform does not name is still worth reporting.
    assert_eq!(signal_name(63), "signal 63");
}

/// A number on its own is not something a reader can act on.
#[tokio::test(start_paused = true)]
async fn an_unexplained_crash_still_carries_the_agents_last_words() {
    with_session(SessionTestCase::default(), |harness| {
        Box::pin(async move {
            harness
                .controls()
                .complain("TypeError: cannot read properties of undefined");
            settle().await;
            harness.controls().end(1);
            settle().await;

            assert!(harness.thread.everything().contains("exit code 1"));
            assert!(harness.thread.everything().contains("TypeError"));
            assert_eq!(*harness.ended.lock().unwrap(), [EndReason::Crashed]);
        })
    })
    .await;
}

/// A thread archived when its session ends drops out of the sidebar, and the
/// people who were in it then have to go hunting for it.
#[tokio::test(start_paused = true)]
async fn a_session_that_ends_leaves_its_thread_where_people_can_find_it() {
    with_session(SessionTestCase::default(), |harness| {
        Box::pin(async move {
            harness.timers.advance(1_800_001);
            settle().await;

            assert!(harness.session.is_ended().await);
            assert_eq!(harness.thread.closed(), Some(EndReason::Idle));
        })
    })
    .await;
}

/// An explicit stop is somebody saying they are finished with the thread.
#[tokio::test(start_paused = true)]
async fn stopping_says_so_so_the_thread_can_be_archived() {
    with_session(SessionTestCase::default(), |harness| {
        Box::pin(async move {
            harness
                .session
                .handle(message_from("!stop", OWNER, "m2"))
                .await;

            assert_eq!(harness.thread.closed(), Some(EndReason::Stopped));
        })
    })
    .await;
}

/// A fetcher that answers every url with the same small PNG.
fn png_fetch() -> FetchAttachment {
    Arc::new(|_url: String, _limit: u64| Box::pin(async { Ok(PNG.to_vec()) }) as FetchBox)
}

#[tokio::test(start_paused = true)]
async fn an_attached_file_is_saved_and_the_agent_is_told_where_it_went() {
    with_session(
        SessionTestCase {
            fetch_attachment: Some(png_fetch()),
            ..Default::default()
        },
        |harness| {
            Box::pin(async move {
                harness
                    .session
                    .handle(with_image("what does this say?", "m2"))
                    .await;

                let saved = harness
                    .root
                    .path()
                    .join("project")
                    .join("attachments")
                    .join("screenshot.png");
                assert_eq!(std::fs::read(&saved).unwrap().len(), PNG.len());
                assert!(harness.written().contains("attachments/screenshot.png"));
            })
        },
    )
    .await;
}

/// A message carrying only a file still says something: that a file arrived.
#[tokio::test(start_paused = true)]
async fn a_message_with_no_text_but_a_file_still_starts_a_turn() {
    with_session(
        SessionTestCase {
            fetch_attachment: Some(png_fetch()),
            ..Default::default()
        },
        |harness| {
            Box::pin(async move {
                harness.run_turn().await;

                harness.session.handle(with_image("", "m2")).await;
                settle().await;

                assert_eq!(harness.thread.turns(), [1, 2]);
            })
        },
    )
    .await;
}

/// A model chosen for code is often text only. Handing it an image would fail
/// the turn, so one that can see is asked to describe it instead.
#[tokio::test(start_paused = true)]
async fn an_image_is_described_for_a_model_that_cannot_see_it() {
    with_session(
        SessionTestCase {
            fetch_attachment: Some(png_fetch()),
            describe_images: Some(Arc::new(|_images, question| {
                Box::pin(async move { Ok(format!("described: it says ENOSPC ({question})")) })
            })),
            ..Default::default()
        },
        |harness| {
            Box::pin(async move {
                harness
                    .session
                    .handle(with_image("what does this error say?", "m2"))
                    .await;

                let sent = harness.written();
                assert!(sent.contains("it says ENOSPC"));
                // The image itself is not handed over, which is the whole
                // point.
                assert!(!sent.contains("\"images\""));
            })
        },
    )
    .await;
}

/// Losing the description must not lose the message it came with.
#[tokio::test(start_paused = true)]
async fn a_description_that_fails_leaves_the_path_and_says_what_went_wrong() {
    with_session(
        SessionTestCase {
            fetch_attachment: Some(png_fetch()),
            describe_images: Some(Arc::new(|_images, _question| {
                Box::pin(async { Err("the describing model refused".to_owned()) })
            })),
            ..Default::default()
        },
        |harness| {
            Box::pin(async move {
                harness
                    .session
                    .handle(with_image("look at this", "m2"))
                    .await;

                assert!(
                    harness
                        .thread
                        .everything()
                        .contains("the describing model refused")
                );
                assert!(harness.written().contains("attachments/screenshot.png"));
            })
        },
    )
    .await;
}

/// The chat service's declared type can be wrong, and a model refuses a
/// picture whose declared type is not what its bytes are, on that turn and
/// every one after. The bytes decide: a PNG declared WebP goes over as PNG,
/// and a file declared a picture whose bytes are none stays a file.
#[tokio::test(start_paused = true)]
async fn an_attachment_is_shown_as_the_picture_its_bytes_are() {
    with_session(
        SessionTestCase {
            fetch_attachment: Some(png_fetch()),
            ..Default::default()
        },
        |harness| {
            Box::pin(async move {
                let mut mislabelled = with_image("what is this?", "m2");
                mislabelled.attachments[0].content_type = Some("image/webp".to_owned());
                harness.session.handle(mislabelled).await;

                let written = harness.written();
                assert!(written.contains("\"image/png\""), "{written}");
                assert!(!written.contains("image/webp"), "{written}");
            })
        },
    )
    .await;

    with_session(
        SessionTestCase {
            fetch_attachment: Some(Arc::new(|_url: String, _limit: u64| {
                Box::pin(async { Ok(b"not a picture".to_vec()) }) as FetchBox
            })),
            ..Default::default()
        },
        |harness| {
            Box::pin(async move {
                harness
                    .session
                    .handle(with_image("what is this?", "m2"))
                    .await;

                let written = harness.written();
                assert!(written.contains("attachments/screenshot.png"), "{written}");
                assert!(!written.contains("\"image/png\""), "{written}");
                assert!(written.contains("not shown"), "{written}");
            })
        },
    )
    .await;
}

/// With no describer the images go over as they are, which is the normal case.
#[tokio::test(start_paused = true)]
async fn a_model_that_can_see_is_handed_the_image_itself() {
    with_session(
        SessionTestCase {
            fetch_attachment: Some(png_fetch()),
            ..Default::default()
        },
        |harness| {
            Box::pin(async move {
                harness
                    .session
                    .handle(with_image("what is this?", "m2"))
                    .await;

                // Images ride as content blocks on the prompt, not a
                // separate key.
                assert!(harness.written().contains("\"image/png\""));
            })
        },
    )
    .await;
}

/// An HTTP double that records each URL and how many body bytes a consumer
/// took. Its stream fails if the consumer asks for a chunk past the declared
/// body, which is how a reader that ignores the cap is caught.
struct FakeBody {
    bytes: Vec<u8>,
    cap: usize,
    taken: Arc<Mutex<usize>>,
}

impl futures_util::Stream for FakeBody {
    type Item = super::FetchChunk;

    fn poll_next(
        self: Pin<&mut Self>,
        _context: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        let taken = *self.taken.lock().unwrap();
        if taken >= self.bytes.len() {
            return std::task::Poll::Ready(None);
        }
        if taken >= self.cap {
            return std::task::Poll::Ready(Some(Err("the body was read past its cap".to_owned())));
        }
        let end = (taken + 4).min(self.bytes.len()).min(self.cap);
        let chunk = self.bytes[taken..end].to_vec();
        *self.taken.lock().unwrap() = end;
        std::task::Poll::Ready(Some(Ok(chunk)))
    }
}

/// The parts an HTTP double exposes: the fetcher, the URLs it was sent, and
/// the bytes its body had consumed.
type RecordedHttp = (FetchHttp, Arc<Mutex<Vec<String>>>, Arc<Mutex<usize>>);

/// An HTTP double whose answers carry a streamed body, the bytes each body
/// had consumed when the fetch finished, and the URL it was sent to.
fn recording_http(status: u16, location: Option<&str>, body: &[u8], cap: usize) -> RecordedHttp {
    let sent = Arc::new(Mutex::new(Vec::new()));
    let captured = Arc::clone(&sent);
    let taken = Arc::new(Mutex::new(0));
    let consumed = Arc::clone(&taken);
    let body = body.to_vec();
    let location = location.map(str::to_owned);
    let fetch: FetchHttp = Arc::new(move |url: String| {
        captured.lock().unwrap().push(url);
        let reply = FetchReply {
            status,
            location: location.clone(),
            body: Box::pin(FakeBody {
                bytes: body.clone(),
                cap,
                taken: Arc::clone(&taken),
            }),
        };
        Box::pin(async move { Ok(reply) })
    });
    (fetch, sent, consumed)
}

/// A host the service does not own is refused before any request goes out.
#[tokio::test(start_paused = true)]
async fn an_off_list_host_is_refused_before_a_request_is_sent() {
    let (http, sent, _) = recording_http(200, None, PNG, PNG.len());
    let warnings = Arc::new(Mutex::new(Vec::new()));
    with_session(
        SessionTestCase {
            allowed_attachment_hosts: Some(vec!["cdn.discordapp.com".to_owned()]),
            fetch_http: Some(http),
            warnings: Some(Arc::clone(&warnings)),
            ..Default::default()
        },
        |harness| {
            Box::pin(async move {
                let mut sent_message = with_image("what is this?", "m2");
                sent_message.attachments[0].url = "https://evil.example/screenshot.png".to_owned();
                harness.session.handle(sent_message).await;

                let said = harness.thread.everything();
                assert!(
                    said.contains("evil.example is not an allowed attachment host"),
                    "{said}"
                );
                assert!(sent.lock().unwrap().is_empty());
                assert!(!said.contains("attachments/screenshot.png"));
            })
        },
    )
    .await;
    assert_eq!(warnings.lock().unwrap().len(), 1);
}

/// A redirect is answered as a refusal naming the target host, and no second
/// request is sent even when the target is on the allowlist.
#[tokio::test(start_paused = true)]
async fn a_redirect_to_an_allowed_host_is_refused_without_a_second_request() {
    let (http, sent, _) = recording_http(
        302,
        Some("https://media.discordapp.net/other.png"),
        PNG,
        PNG.len(),
    );
    let warnings = Arc::new(Mutex::new(Vec::new()));
    with_session(
        SessionTestCase {
            allowed_attachment_hosts: Some(vec![
                "cdn.discordapp.com".to_owned(),
                "media.discordapp.net".to_owned(),
            ]),
            fetch_http: Some(http),
            warnings: Some(Arc::clone(&warnings)),
            ..Default::default()
        },
        |harness| {
            Box::pin(async move {
                harness
                    .session
                    .handle(with_image("what is this?", "m2"))
                    .await;

                let said = harness.thread.everything();
                assert!(said.contains("media.discordapp.net"), "{said}");
                assert!(said.contains("was not fetched"), "{said}");
                assert_eq!(sent.lock().unwrap().len(), 1);
            })
        },
    )
    .await;
    assert_eq!(warnings.lock().unwrap().len(), 1);
}

/// A redirect to a private address names the address and is never fetched.
#[tokio::test(start_paused = true)]
async fn a_redirect_to_a_private_address_is_refused_without_a_second_request() {
    let (http, sent, _) = recording_http(
        302,
        Some("http://169.254.169.1/latest/meta-data"),
        PNG,
        PNG.len(),
    );
    with_session(
        SessionTestCase {
            allowed_attachment_hosts: Some(vec!["cdn.discordapp.com".to_owned()]),
            fetch_http: Some(http),
            ..Default::default()
        },
        |harness| {
            Box::pin(async move {
                harness
                    .session
                    .handle(with_image("what is this?", "m2"))
                    .await;

                let said = harness.thread.everything();
                assert!(said.contains("169.254.169.1"), "{said}");
                assert_eq!(sent.lock().unwrap().len(), 1);
            })
        },
    )
    .await;
}

/// A body larger than the configured cap is refused while it arrives, and
/// the stream is not read past the cap. The fake body fails if it is asked
/// for a chunk beyond that point, so a reader that kept going would fail the
/// test rather than quietly buffering the rest.
#[tokio::test(start_paused = true)]
async fn a_body_past_the_cap_is_refused_without_reading_the_remainder() {
    let config = config_with(&json!({
        "output": { "maxAttachmentBytes": 8 }
    }));
    let (http, _, consumed) = recording_http(200, None, b"0123456789abcdef", 8);
    with_session(
        SessionTestCase {
            config: Some(config),
            fetch_http: Some(http),
            ..Default::default()
        },
        |harness| {
            Box::pin(async move {
                let mut sent = with_image("what is this?", "m2");
                sent.attachments[0].size = 4;
                harness.session.handle(sent).await;

                let said = harness.thread.everything();
                assert!(said.contains("8 byte limit"), "{said}");
                assert_eq!(*consumed.lock().unwrap(), 8);
            })
        },
    )
    .await;
}

/// The injected fetch is handed the configured cap, so a test can assert the
/// limit travels from the configuration into the fetch seam.
#[tokio::test(start_paused = true)]
async fn the_injected_fetch_is_given_the_configured_byte_cap() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let captured = Arc::clone(&seen);
    let fetch: FetchAttachment = Arc::new(move |_url: String, limit: u64| {
        captured.lock().unwrap().push(limit);
        Box::pin(async { Ok(PNG.to_vec()) }) as FetchBox
    });
    with_session(
        SessionTestCase {
            config: Some(config_with(&json!({
                "output": { "maxAttachmentBytes": 64 }
            }))),
            fetch_attachment: Some(fetch),
            ..Default::default()
        },
        |harness| {
            Box::pin(async move {
                harness
                    .session
                    .handle(with_image("what is this?", "m2"))
                    .await;
            })
        },
    )
    .await;
    assert_eq!(*seen.lock().unwrap(), [64]);
}

/// One DNS answer the pinned resolver gave, as host and socket addresses.
type SeenAnswer = (String, Vec<std::net::SocketAddr>);

/// Records the socket addresses the attachment client's DNS resolver hands
/// back, and rewrites them to a local listener so the request finishes
/// without reaching the address it was given.
struct RecordingPinnedResolve {
    inner: Arc<dyn reqwest::dns::Resolve>,
    seen: Arc<Mutex<Vec<SeenAnswer>>>,
    listener: std::net::SocketAddr,
}

impl reqwest::dns::Resolve for RecordingPinnedResolve {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let inner = Arc::clone(&self.inner);
        let seen = Arc::clone(&self.seen);
        let listener = self.listener;
        let host = name.as_str().trim_end_matches('.').to_ascii_lowercase();
        Box::pin(async move {
            let addresses: Vec<_> = inner.resolve(name).await?.collect();
            seen.lock().unwrap().push((host, addresses.clone()));
            let local: Vec<_> = addresses
                .into_iter()
                .map(|mut address| {
                    address.set_ip(listener.ip());
                    address.set_port(listener.port());
                    address
                })
                .collect();
            Ok(Box::new(local.into_iter()) as reqwest::dns::Addrs)
        })
    }
}

/// A second lookup would answer with a private address, but the client is
/// pinned to the public address the host was judged at, so that answer can
/// never become the one the connection uses.
#[tokio::test]
async fn a_second_resolution_cannot_move_a_fetch_to_a_private_address() {
    use futures_util::TryStreamExt;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("a local listener");
    let local = listener.local_addr().expect("the listener address");
    let served = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.expect("an attachment request");
        let mut head = [0_u8; 1024];
        let read = stream.read(&mut head).await.expect("a request head");
        stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\nbody")
            .await
            .expect("an answer");
        String::from_utf8_lossy(&head[..read]).into_owned()
    });

    let asked = Arc::new(Mutex::new(Vec::new()));
    let counted = Arc::clone(&asked);
    let resolve: crate::net::public_address::Resolve = Arc::new(move |host| {
        let turn = counted.lock().unwrap().len();
        counted.lock().unwrap().push(host);
        let answer = if turn == 0 { "9.9.9.9" } else { "127.0.0.1" };
        Box::pin(async move { Ok(vec![answer.to_owned()]) })
    });

    let seen = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&seen);
    let observer: Arc<super::PinObserver> = Arc::new(move |pinned| {
        Arc::new(RecordingPinnedResolve {
            inner: pinned,
            seen: Arc::clone(&recorded),
            listener: local,
        })
    });
    let fetch = super::http_fetch_with(Some(resolve), Some(observer));
    let reply = fetch(format!(
        "http://cdn.discordapp.com:{}/screenshot.png",
        local.port()
    ))
    .await
    .expect("a successful fetch");

    let drained: Vec<Vec<u8>> = reply.body.try_collect().await.expect("a readable body");
    assert_eq!(drained.concat(), b"body");
    let request = served.await.expect("the server task");
    assert!(request.starts_with("GET /screenshot.png "), "{request}");
    assert_eq!(asked.lock().unwrap().len(), 1);
    assert_eq!(
        *seen.lock().unwrap(),
        [(
            "cdn.discordapp.com".to_owned(),
            vec!["9.9.9.9:0".parse().unwrap()]
        )]
    );
}

/// A host whose only answer is host-internal gets no pin, so no connection is
/// made to it.
#[tokio::test]
async fn a_private_answer_gives_the_fetch_no_address_to_pin() {
    let resolve: crate::net::public_address::Resolve =
        Arc::new(|_host| Box::pin(async { Ok(vec!["169.254.169.254".to_owned()]) }));
    let answer = super::pinned_addresses("cdn.discordapp.com", Some(&resolve)).await;
    let Err(refused) = answer else {
        panic!("a private answer was pinned");
    };
    assert!(refused.contains("host-internal"), "{refused}");
}

/// A resolver that never answers gives up after the lookup timeout, so a
/// stalled lookup cannot hold the session that is fetching.
#[tokio::test(start_paused = true)]
async fn a_lookup_that_never_answers_is_given_up() {
    let resolve: crate::net::public_address::Resolve =
        Arc::new(|_host| Box::pin(std::future::pending()));
    let answer = super::pinned_addresses("cdn.discordapp.com", Some(&resolve)).await;
    let Err(refused) = answer else {
        panic!("a lookup that never answered was pinned");
    };
    assert!(refused.contains("did not resolve within"), "{refused}");
}

/// A host named only in the configuration is accepted, so the fetcher uses
/// the configured allowlist rather than the built-in defaults.
#[tokio::test(start_paused = true)]
async fn the_configured_allowlist_is_the_one_the_fetcher_uses() {
    let config = config_with(&json!({
        "limits": { "allowedAttachmentHosts": ["attachments.example"] }
    }));
    let (http, sent, _) = recording_http(200, None, PNG, PNG.len());
    with_session(
        SessionTestCase {
            config: Some(config),
            fetch_http: Some(http),
            ..Default::default()
        },
        |harness| {
            Box::pin(async move {
                let mut sent_message = with_image("what is this?", "m2");
                sent_message.attachments[0].url =
                    "https://attachments.example/screenshot.png".to_owned();
                harness.session.handle(sent_message).await;

                assert_eq!(sent.lock().unwrap().len(), 1);
                assert!(harness.written().contains("attachments/screenshot.png"));
            })
        },
    )
    .await;
}

/// The next message picks the session up and the resumed session says so,
/// which leaves nothing for a notice to add except a line in every thread.
#[tokio::test(start_paused = true)]
async fn a_session_that_idles_out_says_nothing_about_it() {
    with_session(SessionTestCase::default(), |harness| {
        Box::pin(async move {
            let before = harness.thread.notices().len();

            harness.timers.advance(1_800_001);
            settle().await;

            assert_eq!(*harness.ended.lock().unwrap(), [EndReason::Idle]);
            assert_eq!(harness.thread.notices().len(), before);
        })
    })
    .await;
}

/// Somebody asked for this one, so it is answered.
#[tokio::test(start_paused = true)]
async fn a_session_that_was_stopped_says_so() {
    with_session(SessionTestCase::default(), |harness| {
        Box::pin(async move {
            harness
                .session
                .handle(message_from("!stop", OWNER, "m2"))
                .await;

            let notices = harness.thread.notices();
            assert!(notices.last().unwrap().0.contains("stopped"));
        })
    })
    .await;
}

/// It stopped part way through something, which is worth knowing.
#[tokio::test(start_paused = true)]
async fn a_crash_says_what_happened() {
    with_session(SessionTestCase::default(), |harness| {
        Box::pin(async move {
            harness.controls().end(1);
            settle().await;

            let last = harness.thread.notices().last().unwrap().0.clone();
            assert!(last.contains("exit code 1"));
            assert!(!last.contains("pick it up"));
        })
    })
    .await;
}

/// Posting into a thread opens it again, which is the opposite of what
/// whoever archived it asked for.
#[tokio::test(start_paused = true)]
async fn a_thread_archived_from_outside_is_not_posted_into() {
    with_session(SessionTestCase::default(), |harness| {
        Box::pin(async move {
            let before = harness.thread.notices().len();

            harness.session.stop(EndReason::ThreadArchived).await;

            assert_eq!(*harness.ended.lock().unwrap(), [EndReason::ThreadArchived]);
            assert_eq!(harness.thread.notices().len(), before);
        })
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn facts_reads_back_what_the_agent_was_told_about_somebody() {
    let memory = Arc::new(MemoryStore::open(":memory:").expect("the store opens"));
    memory.remember_user(OWNER, "amelia", 0).unwrap();
    memory
        .remember(Scope::User, OWNER, "prefers jj over git", "earlier", 0)
        .unwrap();
    memory
        .remember(
            Scope::Project,
            "demo",
            "the build is deno task check",
            "earlier",
            0,
        )
        .unwrap();

    with_session(
        SessionTestCase {
            memory: Some(Memory::Local(Arc::clone(&memory))),
            ..Default::default()
        },
        |harness| {
            Box::pin(async move {
                // No argument means whoever asked, which is what "about me"
                // means.
                harness
                    .session
                    .handle(message_from("!facts", OWNER, "m2"))
                    .await;
                assert!(harness.thread.everything().contains("prefers jj over git"));

                harness
                    .session
                    .handle(message_from("!facts project", OWNER, "m3"))
                    .await;
                assert!(
                    harness
                        .thread
                        .everything()
                        .contains("the build is deno task check")
                );

                // A subject nothing is held for says so rather than staying
                // silent.
                harness
                    .session
                    .handle(message_from(&format!("!facts <@{GUEST}>"), OWNER, "m4"))
                    .await;
                assert!(
                    harness
                        .thread
                        .everything()
                        .contains("nothing is remembered about")
                );
            })
        },
    )
    .await;
}

#[tokio::test(start_paused = true)]
async fn forget_drops_what_is_remembered_and_says_how_much_went() {
    let memory = Arc::new(MemoryStore::open(":memory:").expect("the store opens"));
    memory.remember_user(OWNER, "amelia", 0).unwrap();
    memory
        .remember(Scope::User, OWNER, "prefers jj over git", "earlier", 0)
        .unwrap();

    with_session(
        SessionTestCase {
            memory: Some(Memory::Local(Arc::clone(&memory))),
            ..Default::default()
        },
        |harness| {
            Box::pin(async move {
                harness
                    .session
                    .handle(message_from("!forget", OWNER, "m2"))
                    .await;
                // Forgetting changes every later session, so it is never
                // guessed at.
                assert!(harness.thread.everything().contains("say who"));
                assert_eq!(memory.facts_for(Scope::User, OWNER, 100).unwrap().len(), 1);

                harness
                    .session
                    .handle(message_from(&format!("!forget <@{OWNER}>"), OWNER, "m3"))
                    .await;
                assert!(harness.thread.everything().contains("forgot 1 fact about"));
                assert_eq!(memory.facts_for(Scope::User, OWNER, 100).unwrap().len(), 0);
            })
        },
    )
    .await;
}

/// Forgetting is the owner's: it outlives this thread.
#[tokio::test(start_paused = true)]
async fn a_guest_may_read_facts_but_may_not_forget_them() {
    let memory = Arc::new(MemoryStore::open(":memory:").expect("the store opens"));
    memory
        .remember(Scope::User, GUEST, "works on the packaging", "earlier", 0)
        .unwrap();

    with_session(
        SessionTestCase {
            memory: Some(Memory::Local(Arc::clone(&memory))),
            ..Default::default()
        },
        |harness| {
            Box::pin(async move {
                harness
                    .session
                    .handle(message_from(&format!("!allow <@{GUEST}>"), OWNER, "m2"))
                    .await;

                harness
                    .session
                    .handle(message_from("!facts", GUEST, "m3"))
                    .await;
                assert!(
                    harness
                        .thread
                        .everything()
                        .contains("works on the packaging")
                );

                harness
                    .session
                    .handle(message_from(&format!("!forget <@{GUEST}>"), GUEST, "m4"))
                    .await;
                assert_eq!(memory.facts_for(Scope::User, GUEST, 100).unwrap().len(), 1);
            })
        },
    )
    .await;
}

/// Hurrying an interruption along used to end the session: each ask started
/// its own wait, and the first to run out force stopped it.
#[tokio::test(start_paused = true)]
async fn asking_to_interrupt_again_does_not_start_a_second_wait() {
    with_session(SessionTestCase::default(), |harness| {
        Box::pin(async move {
            // A turn that starts and does not settle, so the session
            // stays busy.
            harness.controls().turn_start();
            settle().await;

            harness
                .session
                .handle(message_from("!interrupt", OWNER, "m2"))
                .await;

            // These return at once, because one interruption is already
            // in flight.
            harness
                .session
                .handle(message_from("!interrupt", OWNER, "m3"))
                .await;
            harness
                .session
                .handle(message_from("!interrupt", OWNER, "m4"))
                .await;
            settle().await;
            assert!(harness.thread.everything().contains("already interrupting"));

            // Past the deadline the single wait gives up and force stops
            // once, rather than once per ask.
            harness.timers.advance(20_000);
            settle().await;

            // One marker per force stop: the phrase itself appears both
            // in what is said and in the reason the session ends with.
            let forced = harness
                .thread
                .everything()
                .matches("did not confirm the interruption")
                .count();
            assert_eq!(forced, 1, "gave up {forced} times, not once");
        })
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn an_interruption_the_agent_confirms_does_not_force_stop() {
    with_session(SessionTestCase::default(), |harness| {
        Box::pin(async move {
            harness.controls().turn_start();
            settle().await;

            harness
                .session
                .handle(message_from("!interrupt", OWNER, "m2"))
                .await;

            // The agent answers, so the turn settles well inside the
            // deadline.
            harness.controls().update(&json!({
                "sessionUpdate": "usage_update",
                "used": 2, "size": 200_000, "cost": { "amount": 0 },
            }));
            harness.controls().turn_end();
            settle().await;
            harness.timers.advance(200);
            settle().await;

            assert!(!harness.thread.everything().contains("force stopped"));
        })
    })
    .await;
}

/// What a session's record holds, as the daemon writes it.
fn seed_withdrawn_record(harness: &Harness, said: &str) {
    let record = record_dir(&harness.state_dir);
    std::fs::create_dir_all(&record).expect("the record directory is made");
    std::fs::write(
        std::path::Path::new(&record).join(TRANSCRIPT_NAME),
        [
            json!({
                "at": 1,
                "entry": { "call": "prompt", "author": "amelia", "text": said, "id": "m2" },
            })
            .to_string(),
            json!({
                "at": 2,
                "entry": { "call": "post", "text": "sure, noted" },
            })
            .to_string(),
        ]
        .join("\n"),
    )
    .expect("the transcript is written");
}

/// The transcript file name the record module prefers.
const TRANSCRIPT_NAME: &str = "transcript.jsonl";

/// Seeds the agent's own copy of the conversation with the words, the shape
/// a stored user message takes there.
fn seed_agent_session(harness: &Harness, said: &str) {
    let sessions = std::path::Path::new(&harness.state_dir).join("sessions");
    std::fs::create_dir_all(&sessions).expect("the sessions directory is made");
    std::fs::write(
        sessions.join("s.jsonl"),
        json!({
            "message": { "role": "user", "content": [{ "type": "text", "text": said }] },
        })
        .to_string(),
    )
    .expect("the agent session is written");
}

/// Reads the agent's own copy of the conversation.
fn agent_session_copy(harness: &Harness) -> String {
    std::fs::read_to_string(
        std::path::Path::new(&harness.state_dir)
            .join("sessions")
            .join("s.jsonl"),
    )
    .expect("the agent session is read")
}

/// A withdrawal that lands while the session is idle rewrites the record and
/// tells the agent nothing: the work is done, and a notice would only be
/// answered once more.
#[tokio::test(start_paused = true)]
async fn an_idle_withdrawal_rewrites_the_record_and_tells_nobody() {
    with_session(SessionTestCase::default(), |harness| {
        Box::pin(async move {
            let said = "my token is ghp_TOPSECRET123";
            seed_withdrawn_record(harness, said);

            // The opening turn is still running; let it settle, the way
            // the agent finishing would, so the withdrawal applies at once.
            harness.run_turn().await;
            let prompts_before = harness.controls().prompts().len();

            assert!(harness.session.withdraw("m2".to_owned()).await);
            settle().await;

            // Nobody is told, and no turn is opened to hear it.
            assert!(!harness.written().contains("has been withdrawn"));
            assert_eq!(harness.controls().prompts().len(), prompts_before);
            // The record keeps the turn and loses the words.
            let record = record_dir(&harness.state_dir);
            let transcript =
                std::fs::read_to_string(std::path::Path::new(&record).join(TRANSCRIPT_NAME))
                    .unwrap();
            assert!(!transcript.contains("ghp_TOPSECRET123"));
            assert!(transcript.contains(r#""withdrawn":true"#));
            // What came after it is left alone.
            assert!(transcript.contains("sure, noted"));
        })
    })
    .await;
}

/// A turn in progress is told of the withdrawal at once, as a steer that
/// joins it rather than opening one; only the rewrite of the agent's own
/// copy waits for the settle.
#[tokio::test(start_paused = true)]
async fn a_turn_in_progress_is_told_of_a_withdrawal_at_once() {
    with_session(SessionTestCase::default(), |harness| {
        Box::pin(async move {
            let said = "take this back";
            seed_withdrawn_record(harness, said);
            seed_agent_session(harness, said);

            // A turn starts and does not settle, so the session is busy.
            harness.controls().turn_start();
            settle().await;

            assert!(harness.session.withdraw("m2".to_owned()).await);
            settle().await;

            // Told at once, and as a steer, which joins the running turn.
            let steer = harness
                .controls()
                .written()
                .iter()
                .filter_map(|line| {
                    let parsed: Value = serde_json::from_str(line).ok()?;
                    (parsed["method"] == "session/prompt"
                        && parsed["params"]["delivery"] == "steer")
                        .then(|| {
                            parsed["params"]["prompt"][0]["text"]
                                .as_str()
                                .map(str::to_owned)
                        })?
                })
                .next_back();
            assert_eq!(steer.as_deref(), Some(super::Running::WITHDRAWN_NOTICE));
            // The record is rewritten at once, while the turn still runs.
            let record = record_dir(&harness.state_dir);
            let transcript =
                std::fs::read_to_string(std::path::Path::new(&record).join(TRANSCRIPT_NAME))
                    .unwrap();
            assert!(transcript.contains(r#""withdrawn":true"#));

            // The agent's own copy still carries the words, since the agent
            // is appending to that file.
            assert!(agent_session_copy(harness).contains(said));

            // The turn finishes, and the copy is rewritten after it.
            harness.run_turn().await;
            let copy = agent_session_copy(harness);
            assert!(!copy.contains(said));
            assert!(copy.contains("withdrawn by the person who sent it"));
            assert_eq!(
                harness.thread.final_reaction("m1"),
                Some(ReactionOutcome::Succeeded)
            );
        })
    })
    .await;
}

/// The run continues when one copy cannot be reached, and the reconciliation
/// does not end the session.
#[tokio::test(start_paused = true)]
async fn an_unreachable_copy_does_not_cost_the_session() {
    with_session(SessionTestCase::default(), |harness| {
        Box::pin(async move {
            let said = "words worth taking back";
            seed_withdrawn_record(harness, said);

            // Let the opening turn settle, so the withdrawal is applied
            // at once rather than held by a turn in progress.
            harness.run_turn().await;

            // No stored agent conversation exists at all, which is the
            // ordinary shape of a session that never settled a turn.
            assert!(harness.session.withdraw("m2".to_owned()).await);
            settle().await;

            // The session carries on regardless, and says nothing.
            assert!(!harness.session.is_ended().await);
            assert!(!harness.written().contains("has been withdrawn"));
        })
    })
    .await;
}

/// The daemon reads a session's project from outside the sandbox, so a link
/// planted inside it must not be a way to reach the host's own files. The
/// spelling check alone cannot see a link, and between the check and the open
/// a plain file can become one.
#[tokio::test(start_paused = true)]
async fn a_link_planted_in_the_project_reads_nothing_through_cat() {
    let outside = tempfile::tempdir().expect("a temporary directory");
    let secret = outside.path().join("id_ed25519");
    std::fs::write(&secret, "the host's own key").expect("written");

    with_session(SessionTestCase::default(), |harness| {
        let secret = secret.clone();
        Box::pin(async move {
            let project = harness.session.project().path.clone();
            std::fs::write(std::path::Path::new(&project).join("ordinary"), "mine")
                .expect("written");
            std::os::unix::fs::symlink(&secret, std::path::Path::new(&project).join("escape"))
                .expect("linked");

            harness
                .session
                .handle(message_from("!cat ordinary", OWNER, "m2"))
                .await;
            assert!(
                harness.thread.everything().contains("mine"),
                "an ordinary file still reads"
            );

            harness
                .session
                .handle(message_from("!cat escape", OWNER, "m3"))
                .await;
            let said = harness.thread.everything();
            assert!(
                !said.contains("the host's own key"),
                "the link must not read the host's file: {said}"
            );
        })
    })
    .await;
}

/// The same link, met by `!file`. Uploading went by name alone, so a link
/// planted in the project would have had the daemon read whatever it pointed
/// at and post it to the channel as an attachment.
#[tokio::test(start_paused = true)]
async fn a_link_planted_in_the_project_uploads_nothing_through_file() {
    let outside = tempfile::tempdir().expect("a temporary directory");
    let secret = outside.path().join("id_ed25519");
    std::fs::write(&secret, "the host's own key").expect("written");

    with_session(SessionTestCase::default(), |harness| {
        let secret = secret.clone();
        Box::pin(async move {
            let project = harness.session.project().path.clone();
            std::fs::write(std::path::Path::new(&project).join("ordinary"), "mine")
                .expect("written");
            std::os::unix::fs::symlink(&secret, std::path::Path::new(&project).join("escape"))
                .expect("linked");

            harness
                .session
                .handle(message_from("!file ordinary", OWNER, "m2"))
                .await;
            assert_eq!(
                harness.thread.uploads(),
                vec![("ordinary".to_owned(), "mine".len())],
                "an ordinary file still uploads"
            );

            harness
                .session
                .handle(message_from("!file escape", OWNER, "m3"))
                .await;
            let uploads = harness.thread.uploads();
            assert_eq!(
                uploads,
                vec![("ordinary".to_owned(), "mine".len())],
                "the link must not upload the host's file: {uploads:?}"
            );
        })
    })
    .await;
}

/// A PNG's signature and a few bytes past it, enough for the type to be read.
const GENERATED_PNG: &[u8] = &[
    0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0, 0, 0, 13, b'I', b'H', b'D', b'R',
];

/// An ID3 tag and padding past it, enough for the type to be read.
const GENERATED_MP3: &[u8] = &[b'I', b'D', b'3', 0x04, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];

/// The completion kage sends for a generated image: the image itself as a
/// block, and where the tool saved it and what its server said in
/// `rawOutput`.
fn generated_image(call: &str, bytes: &[u8], path: Option<&str>, note: Option<&str>) -> Value {
    json!({
        "jsonrpc": "2.0",
        "method": "session/update",
        "params": { "sessionId": "s-1", "update": {
            "sessionUpdate": "tool_call_update",
            "toolCallId": call, "status": "completed", "title": "generate_image",
            "content": [
                { "type": "content", "content": { "type": "text", "text": "Generated an image" } },
                { "type": "content", "content": {
                    "type": "image", "data": super::encode_base64(bytes), "mimeType": "image/png",
                } },
            ],
            "rawOutput": { "model": "image", "path": path, "note": note },
        } },
    })
}

/// An image the model drew into its reply.
fn drawn_image(bytes: &[u8]) -> Value {
    json!({
        "jsonrpc": "2.0",
        "method": "session/update",
        "params": { "sessionId": "s-1", "update": {
            "sessionUpdate": "agent_message_chunk",
            "content": {
                "type": "image", "data": super::encode_base64(bytes), "mimeType": "image/png",
            },
        } },
    })
}

/// The completion kage sends for a generated clip, mirroring
/// `generated_image`: the clip itself as an `audio` block, and where the
/// tool saved it and what its server said in `rawOutput`.
fn generated_clip(call: &str, bytes: &[u8], path: Option<&str>, note: Option<&str>) -> Value {
    json!({
        "jsonrpc": "2.0",
        "method": "session/update",
        "params": { "sessionId": "s-1", "update": {
            "sessionUpdate": "tool_call_update",
            "toolCallId": call, "status": "completed", "title": "generate_speech",
            "content": [
                { "type": "content", "content": { "type": "text", "text": "Generated a clip" } },
                { "type": "content", "content": {
                    "type": "audio", "data": super::encode_base64(bytes), "mimeType": "audio/mpeg",
                } },
            ],
            "rawOutput": { "model": "tts", "path": path, "note": note },
        } },
    })
}

fn captions(harness: &Harness) -> Vec<String> {
    harness.thread.pick(|event| match event {
        SessionEvent::Upload { caption, .. } => Some(caption.clone()),
        _ => None,
    })
}

#[tokio::test(start_paused = true)]
async fn an_image_the_agent_generated_is_posted_with_its_caption() {
    with_session(SessionTestCase::default(), |harness| {
        Box::pin(async move {
            harness.controls().send(&generated_image(
                "t1",
                GENERATED_PNG,
                Some("/workspace/generated/a kite.png"),
                Some(
                    "image:max was rate-limited;\nthis image was generated by image:xhigh \u{2713}",
                ),
            ));
            settle().await;

            assert_eq!(
                harness.thread.uploads(),
                vec![("a kite.png".to_owned(), GENERATED_PNG.len())]
            );
            assert_eq!(
                captions(harness),
                vec![
                    "generated `generated/a kite.png` 16 B [`image:max was rate-limited; this \
                     image was generated by image:xhigh`]"
                        .to_owned()
                ]
            );

            // Not saved, or saved outside the project, it goes by its type.
            // A long note is cut, and says so.
            let long = "x".repeat(400);
            harness.controls().send(&generated_image(
                "t2",
                GENERATED_PNG,
                Some("/workspace/../a.png"),
                Some(&long),
            ));
            settle().await;
            assert_eq!(harness.thread.uploads()[1].0, "image.png");
            assert_eq!(
                captions(harness)[1],
                format!("generated an image, 16 B [`{}...`]", "x".repeat(300))
            );
        })
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn an_image_the_model_drew_is_posted() {
    with_session(SessionTestCase::default(), |harness| {
        Box::pin(async move {
            harness.controls().send(&drawn_image(GENERATED_PNG));
            settle().await;

            assert_eq!(
                harness.thread.uploads(),
                vec![("image.png".to_owned(), GENERATED_PNG.len())]
            );
            assert_eq!(captions(harness), ["generated an image, 16 B"]);
        })
    })
    .await;
}

/// An image the agent made is held back when its bytes carry a secret, a
/// stand-in its broker minted included, as a file pulled with `!file` is.
#[tokio::test(start_paused = true)]
async fn an_image_carrying_a_secret_is_not_posted() {
    with_session(SessionTestCase::default(), |harness| {
        Box::pin(async move {
            let mut leaky = GENERATED_PNG.to_vec();
            leaky.extend_from_slice(
                format!(
                    "{}{}",
                    crate::config::redact::MINTED_PREFIX,
                    "ab".repeat(32)
                )
                .as_bytes(),
            );
            harness.controls().send(&drawn_image(&leaky));
            settle().await;

            assert!(harness.thread.uploads().is_empty());
            assert!(
                harness
                    .thread
                    .posts()
                    .iter()
                    .any(|post| post.contains("secret that is not to be posted")),
                "{:?}",
                harness.thread.posts()
            );
        })
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_generated_image_over_the_upload_limit_is_named_rather_than_posted() {
    let case = SessionTestCase {
        config: Some(config_with(&json!({ "output": { "maxUploadBytes": 10 } }))),
        ..SessionTestCase::default()
    };
    with_session(case, |harness| {
        Box::pin(async move {
            harness
                .controls()
                .send(&generated_image("t1", GENERATED_PNG, None, None));
            settle().await;

            assert!(harness.thread.uploads().is_empty());
            assert_eq!(
                harness.thread.posts(),
                vec![
                    "the agent made a 16 B image, over the 10 B upload limit, so it was not \
                     posted"
                        .to_owned()
                ]
            );
        })
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_turn_posts_up_to_the_image_cap_and_is_then_interrupted() {
    with_session(SessionTestCase::default(), |harness| {
        Box::pin(async move {
            harness.controls().turn_start();
            settle().await;
            assert!(harness.thread.busy());
            // Bytes that only claim to be an image are refused, said so, and
            // count among the turn's images.
            harness
                .controls()
                .send(&generated_image("t0", b"not an image at all", None, None));
            for n in 1..=6 {
                let path = format!("/workspace/generated/{n}.png");
                harness.controls().send(&generated_image(
                    &format!("t{n}"),
                    GENERATED_PNG,
                    Some(&path),
                    None,
                ));
            }
            settle().await;

            let names: Vec<String> = harness
                .thread
                .uploads()
                .into_iter()
                .map(|(name, _)| name)
                .collect();
            assert_eq!(names, ["1.png", "2.png", "3.png"]);
            let posts = harness.thread.posts();
            assert_eq!(posts.len(), 2, "{posts:?}");
            assert_eq!(
                posts[0],
                "the agent made an image that is not a PNG, JPEG, GIF or WebP, so it was not \
                 posted"
            );
            assert!(
                posts[1].contains("more than 4 images or clips this turn"),
                "{posts:?}"
            );
            assert_eq!(harness.written().matches("session/cancel").count(), 1);
            harness.controls().turn_end();
            settle().await;
            assert_eq!(
                harness.thread.final_reaction("m1"),
                Some(ReactionOutcome::Interrupted)
            );
        })
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn generated_images_are_not_posted_when_turned_off() {
    let case = SessionTestCase {
        config: Some(config_with(&json!({ "output": { "postImages": false } }))),
        ..SessionTestCase::default()
    };
    with_session(case, |harness| {
        Box::pin(async move {
            harness
                .controls()
                .send(&generated_image("t1", GENERATED_PNG, None, None));
            harness.controls().send(&drawn_image(GENERATED_PNG));
            settle().await;

            assert!(harness.thread.uploads().is_empty());
            assert!(harness.thread.posts().is_empty());
        })
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_clip_the_agent_generated_is_posted_with_its_caption() {
    with_session(SessionTestCase::default(), |harness| {
        Box::pin(async move {
            harness.controls().send(&generated_clip(
                "t1",
                GENERATED_MP3,
                Some("/workspace/generated/a voice.mp3"),
                Some("tts was busy; this clip came from tts-low"),
            ));
            settle().await;

            assert_eq!(
                harness.thread.uploads(),
                vec![("a voice.mp3".to_owned(), GENERATED_MP3.len())]
            );
            assert_eq!(
                captions(harness),
                vec![
                    "generated `generated/a voice.mp3` 16 B [`tts was busy; this clip came \
                     from tts-low`]"
                        .to_owned()
                ]
            );

            // Not saved, it goes by its kind.
            harness
                .controls()
                .send(&generated_clip("t2", GENERATED_MP3, None, None));
            settle().await;
            assert_eq!(harness.thread.uploads()[1].0, "clip.mp3");
            assert_eq!(captions(harness)[1], "generated a clip, 16 B");
        })
    })
    .await;
}

/// A `generate_music` call that handed back only its song's link.
fn linked_song(call: &str, link: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "method": "session/update",
        "params": { "sessionId": "s-1", "update": {
            "sessionUpdate": "tool_call_update",
            "toolCallId": call, "status": "completed", "title": "generate_music",
            "content": [
                { "type": "content", "content": { "type": "text", "text": "Made a song" } },
            ],
            "rawOutput": { "model": "music", "link": link, "seed": 3 },
        } },
    })
}

/// A configuration whose `songs` provider carries `music` at
/// `music.example`.
fn with_music_provider() -> Arc<Config> {
    config_with(&json!({ "agent": {
        "provider": "anthropic",
        "providers": {
            "anthropic": { "credentialName": "ANTHROPIC_API_KEY", "credential": "secret" },
            "songs": { "credential": "k", "baseUrl": "https://music.example/v1", "music": { "model": "music" } },
        },
    } }))
}

#[tokio::test(start_paused = true)]
async fn a_song_the_agent_could_only_link_is_fetched_and_posted() {
    let fetched = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&fetched);
    let case = SessionTestCase {
        config: Some(with_music_provider()),
        fetch_linked: Some(Arc::new(move |link: String| {
            seen.lock().unwrap().push(link);
            Box::pin(async { Ok(GENERATED_MP3.to_vec()) })
        })),
        ..SessionTestCase::default()
    };
    with_session(case, |harness| {
        Box::pin(async move {
            harness
                .controls()
                .send(&linked_song("t1", "https://music.example/f/a.mp3"));
            settle().await;

            assert_eq!(
                harness.thread.uploads(),
                vec![("clip.mp3".to_owned(), GENERATED_MP3.len())]
            );
        })
    })
    .await;
    assert_eq!(*fetched.lock().unwrap(), ["https://music.example/f/a.mp3"]);
}

#[tokio::test(start_paused = true)]
async fn a_song_linked_off_the_music_host_is_not_fetched() {
    let fetched = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&fetched);
    let case = SessionTestCase {
        config: Some(with_music_provider()),
        fetch_linked: Some(Arc::new(move |link: String| {
            seen.lock().unwrap().push(link);
            Box::pin(async { Ok(GENERATED_MP3.to_vec()) })
        })),
        ..SessionTestCase::default()
    };
    with_session(case, |harness| {
        Box::pin(async move {
            harness
                .controls()
                .send(&linked_song("t1", "https://music.example.evil/f/a.mp3"));
            settle().await;

            assert!(harness.thread.uploads().is_empty());
            let posts = harness.thread.posts();
            assert_eq!(posts.len(), 1, "{posts:?}");
            assert!(
                posts[0].starts_with("the agent made a song errand could not fetch (its link is not on the music provider's host)"),
                "{posts:?}"
            );
        })
    })
    .await;
    assert!(fetched.lock().unwrap().is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_clip_that_is_not_audio_is_refused_rather_than_posted() {
    with_session(SessionTestCase::default(), |harness| {
        Box::pin(async move {
            harness
                .controls()
                .send(&generated_clip("t1", b"not audio at all!", None, None));
            settle().await;

            assert!(harness.thread.uploads().is_empty());
            assert_eq!(
                harness.thread.posts(),
                vec![
                    "the agent made a clip that is not MP3 or WAV, so it was not posted".to_owned()
                ]
            );
        })
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_clip_over_the_upload_limit_is_refused_rather_than_posted() {
    let case = SessionTestCase {
        config: Some(config_with(&json!({ "output": { "maxUploadBytes": 10 } }))),
        ..SessionTestCase::default()
    };
    with_session(case, |harness| {
        Box::pin(async move {
            harness
                .controls()
                .send(&generated_clip("t1", GENERATED_MP3, None, None));
            settle().await;

            assert!(harness.thread.uploads().is_empty());
            assert_eq!(
                harness.thread.posts(),
                vec![
                    "the agent made a 16 B clip, over the 10 B upload limit, so it was not \
                     posted"
                        .to_owned()
                ]
            );
        })
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn clips_are_not_posted_when_postaudio_is_off_but_still_counted() {
    for post_audio in [true, false] {
        with_session(
            SessionTestCase {
                config: Some(config_with(
                    &json!({ "output": { "postAudio": post_audio } }),
                )),
                ..SessionTestCase::default()
            },
            |harness| {
                Box::pin(async move {
                    harness.controls().turn_start();
                    settle().await;
                    assert!(harness.thread.busy());
                    for n in 0..super::MAX_MEDIA_PER_TURN + 2 {
                        harness.controls().send(&generated_clip(
                            &format!("t{n}"),
                            GENERATED_MP3,
                            None,
                            None,
                        ));
                    }
                    settle().await;
                    assert_eq!(harness.written().matches("session/cancel").count(), 1);
                    assert_eq!(
                        harness
                            .thread
                            .everything()
                            .matches("more than 4 images or clips this turn")
                            .count(),
                        1
                    );
                    assert_eq!(
                        harness.thread.uploads().len(),
                        if post_audio {
                            super::MAX_MEDIA_PER_TURN
                        } else {
                            0
                        }
                    );
                    harness.controls().turn_end();
                    settle().await;
                    assert_eq!(
                        harness.thread.final_reaction("m1"),
                        Some(ReactionOutcome::Interrupted)
                    );
                })
            },
        )
        .await;
    }
}

#[tokio::test(start_paused = true)]
async fn images_and_clips_share_one_generation_cap() {
    with_session(SessionTestCase::default(), |harness| {
        Box::pin(async move {
            harness.controls().turn_start();
            settle().await;
            assert!(harness.thread.busy());
            for n in 0..3 {
                harness.controls().send(&generated_image(
                    &format!("img{n}"),
                    GENERATED_PNG,
                    None,
                    None,
                ));
            }
            for n in 0..2 {
                harness.controls().send(&generated_clip(
                    &format!("clip{n}"),
                    GENERATED_MP3,
                    None,
                    None,
                ));
            }
            settle().await;

            let names: Vec<String> = harness
                .thread
                .uploads()
                .into_iter()
                .map(|(name, _)| name)
                .collect();
            assert_eq!(names, ["image.png", "image.png", "image.png", "clip.mp3"]);
            assert_eq!(harness.written().matches("session/cancel").count(), 1);
            let thread = harness.thread.everything();
            assert_eq!(
                thread
                    .matches("more than 4 images or clips this turn")
                    .count(),
                1,
                "{thread}"
            );
            harness.controls().turn_end();
            settle().await;
            assert_eq!(
                harness.thread.final_reaction("m1"),
                Some(ReactionOutcome::Interrupted)
            );

            // The next prompt is told why the turn stopped, in media words.
            harness
                .session
                .handle(message_from("continue", OWNER, "m2"))
                .await;
            settle().await;
            assert_eq!(
                harness.controls().prompts().last().unwrap(),
                &format!(
                    "(From errand: your last turn was stopped because it generated more than {} \
                     images or clips. Generate at most {} images or clips in a turn.)\n\ncontinue",
                    super::MAX_MEDIA_PER_TURN,
                    super::MAX_MEDIA_PER_TURN,
                )
            );
        })
    })
    .await;
}

/// A message from somebody the owner never invited, carrying a file.
fn from_stranger_with_a_file(content: &str, id: &str) -> IncomingMessage {
    let mut sent = message_from(content, STRANGER, id);
    sent.attachments = vec![RawAttachment {
        id: "a1".to_owned(),
        name: "screenshot.png".to_owned(),
        url: "https://cdn.discordapp.com/screenshot.png".to_owned(),
        size: PNG.len() as u64,
        content_type: Some("image/png".to_owned()),
    }];
    sent
}

/// Answering a question the agent is blocked on decides what it does next,
/// and fetching an attachment writes bytes into the project. Both are taking
/// part in somebody else's session.
#[tokio::test(start_paused = true)]
async fn a_stranger_answers_no_dialog_and_leaves_no_file_behind() {
    with_session(SessionTestCase::default(), |harness| {
        Box::pin(async move {
            let project = harness.session.project().path.clone();
            harness.controls().send(&json!({
                "jsonrpc": "2.0",
                "id": 81,
                "method": "session/request_permission",
                "params": {
                    "sessionId": "s-1",
                    "toolCall": { "toolCallId": "c1", "title": "which one?" },
                    "options": [
                        { "optionId": "a", "name": "a", "kind": "allowOnce" },
                        { "optionId": "b", "name": "b", "kind": "rejectOnce" },
                    ],
                },
            }));
            settle().await;
            assert!(
                harness.thread.everything().contains("which one?"),
                "the agent is waiting on a question"
            );

            harness
                .session
                .handle(from_stranger_with_a_file("a", "m9"))
                .await;

            let said = harness.thread.everything();
            assert!(said.contains("has not invited you"), "{said}");
            // Nothing was fetched into the project on their say-so.
            let attachments = std::path::Path::new(&project).join("attachments");
            assert!(
                !attachments.exists()
                    || std::fs::read_dir(&attachments)
                        .into_iter()
                        .flatten()
                        .count()
                        == 0,
                "a stranger's file reached the project"
            );
            // The agent is still waiting, so the dialog was not answered:
            // answering one writes an outcome frame.
            assert!(
                !harness
                    .controls()
                    .written()
                    .iter()
                    .any(|line| line.contains("\"outcome\"")),
                "a stranger answered the dialog"
            );
        })
    })
    .await;
}

/// A model id is unique only within its provider. Sending one to whatever
/// provider the session happens to be on is why switching away and back used
/// to fail: the second switch named a model the new provider never had.
#[test]
fn a_model_carries_the_provider_that_serves_it() {
    let available = vec![
        AvailableModel {
            provider: "zai".to_owned(),
            id: "glm-5.3".to_owned(),
            default_level: None,
        },
        AvailableModel {
            provider: "muse".to_owned(),
            id: "muse-lite".to_owned(),
            default_level: None,
        },
    ];

    // Away from the configured provider.
    let away = super::answering::choose(&available, "muse-lite", "zai");
    assert!(matches!(&away, super::answering::Chosen::One(m) if m.provider == "muse"));

    // And back again, from the provider we switched to.
    let back = super::answering::choose(&available, "glm-5.3", "muse");
    assert!(
        matches!(&back, super::answering::Chosen::One(m) if m.provider == "zai" && m.id == "glm-5.3"),
        "switching back must go to the provider that serves it"
    );
}

/// A name several providers serve is refused with the qualified options
/// rather than sent to whichever was looked at first.
#[test]
fn a_name_two_providers_serve_is_not_guessed_at() {
    let available = vec![
        AvailableModel {
            provider: "alpha".to_owned(),
            id: "shared".to_owned(),
            default_level: None,
        },
        AvailableModel {
            provider: "beta".to_owned(),
            id: "shared".to_owned(),
            default_level: None,
        },
    ];

    match super::answering::choose(&available, "shared", "gamma") {
        super::answering::Chosen::Several(options) => {
            assert_eq!(options, ["alpha/shared", "beta/shared"]);
        }
        other => panic!(
            "expected the ambiguity to be reported, got {:?}",
            matches!(other, super::answering::Chosen::None)
        ),
    }

    // Naming the provider settles it.
    assert!(matches!(
        super::answering::choose(&available, "beta/shared", "gamma"),
        super::answering::Chosen::One(m) if m.provider == "beta"
    ));

    // And the session's own provider wins a bare name without asking.
    assert!(matches!(
        super::answering::choose(&available, "shared", "beta"),
        super::answering::Chosen::One(m) if m.provider == "beta"
    ));
}

/// A name the host does not list is refused rather than sent to the provider,
/// which used to turn a typo into a switch that failed there instead of here.
#[test]
fn a_name_the_host_does_not_list_is_refused() {
    let available = vec![AvailableModel {
        provider: "zai".to_owned(),
        id: "glm-5.3".to_owned(),
        default_level: None,
    }];

    for asked in ["no-such-model", "zai/no-such-model", "other/glm-5.3"] {
        assert!(
            matches!(
                super::answering::choose(&available, asked, "zai"),
                super::answering::Chosen::None
            ),
            "`{asked}` was not refused"
        );
    }
}

/// A host that lists nothing has said nothing about its models, which is not a
/// statement that any name will do. This branch used to accept every name.
#[test]
fn a_host_that_lists_nothing_refuses_a_name_rather_than_accepting_it() {
    assert!(matches!(
        super::answering::choose(&[], "glm-5.3", "zai"),
        super::answering::Chosen::None
    ));
    assert!(matches!(
        super::answering::choose(&[], "zai/glm-5.3", "zai"),
        super::answering::Chosen::None
    ));
}

/// The listing groups its models under the provider that serves them, and
/// every name shown can be typed back as it stands. The session's own
/// provider comes first so the models it could switch to without qualifying
/// are the ones at the top.
#[test]
fn the_listing_says_what_somebody_can_type_back() {
    let available = vec![
        AvailableModel {
            provider: "openrouter".to_owned(),
            id: "a".to_owned(),
            default_level: None,
        },
        AvailableModel {
            provider: "zai".to_owned(),
            id: "glm-5.3".to_owned(),
            default_level: Some(":high".to_owned()),
        },
    ];
    let aliases = std::collections::BTreeMap::from([
        ("glm".to_owned(), "zai/glm-5.3:max".to_owned()),
        // A short name spelled the same as the model teaches nobody anything.
        ("glm-5.3".to_owned(), "zai/glm-5.3".to_owned()),
    ]);

    let lines = crate::chat::render::listed_models(&available, "zai", "glm-5.3", &aliases);

    assert_eq!(
        lines,
        [
            "",
            "**zai**",
            "- **`glm-5.3:high`** `glm`",
            "",
            "**openrouter**",
            "- `a`",
        ]
    );
}

/// An id two providers serve is shown qualified, because the bare id would be
/// refused as ambiguous; a unique one is shown bare, because the header above
/// it already names its provider.
#[test]
fn an_id_two_providers_serve_is_shown_qualified() {
    let available = vec![
        AvailableModel {
            provider: "acme".to_owned(),
            id: "muse-lite".to_owned(),
            default_level: None,
        },
        AvailableModel {
            provider: "zai".to_owned(),
            id: "muse-lite".to_owned(),
            default_level: None,
        },
        AvailableModel {
            provider: "zai".to_owned(),
            id: "glm-5.3".to_owned(),
            default_level: None,
        },
    ];

    let lines = crate::chat::render::listed_models(
        &available,
        "zai",
        "glm-5.3",
        &std::collections::BTreeMap::new(),
    );

    assert_eq!(
        lines,
        [
            "",
            "**zai**",
            "- `zai/muse-lite`",
            "- **`glm-5.3`**",
            "",
            "**acme**",
            "- `acme/muse-lite`",
        ]
    );
}

/// An alias may carry a level, and `muse-lite:max` is not the name of
/// anything the host lists. The level comes off before the lookup and goes
/// back on after, or `!model muse` is refused for a model that is right there.
#[test]
fn an_alias_carrying_a_level_still_finds_its_model() {
    let aliases =
        std::collections::BTreeMap::from([("muse".to_owned(), "acme/muse-lite:max".to_owned())]);
    let available = vec![AvailableModel {
        provider: "acme".to_owned(),
        id: "muse-lite".to_owned(),
        default_level: None,
    }];

    let expanded = crate::session::model::expand_alias("muse", &aliases);
    let (bare, level) = crate::session::model::split_level(&expanded);
    assert_eq!((bare.as_str(), level.as_str()), ("acme/muse-lite", ":max"));

    match super::answering::choose(&available, &bare, "zai") {
        super::answering::Chosen::One(model) => {
            assert_eq!(model.with_level(&level), "muse-lite:max");
        }
        _ => panic!("the alias must find its model"),
    }
}

/// A level nobody asked for comes from the model, then the provider. One
/// typed on the name beats both: somebody saying `:max` is being specific.
#[test]
fn a_model_thinks_at_its_own_default_until_somebody_says_otherwise() {
    let model = AvailableModel {
        provider: "acme".to_owned(),
        id: "muse-lite".to_owned(),
        default_level: Some(":high".to_owned()),
    };

    assert_eq!(model.with_level(""), "muse-lite:high");
    assert_eq!(model.with_level(":max"), "muse-lite:max");

    let plain = AvailableModel {
        provider: "zai".to_owned(),
        id: "glm-5.3".to_owned(),
        default_level: None,
    };
    assert_eq!(plain.with_level(""), "glm-5.3");
}

/// A level is not part of a model's name to the agent: it matches a model by
/// exactly the id it lists, and answers `Model not found` for anything else.
/// So a switch sends the bare id and says the level separately, while the
/// thread and a later resume still see the name with the level on it.
#[tokio::test(start_paused = true)]
async fn a_switch_names_the_model_and_says_the_level_apart_from_it() {
    let case = SessionTestCase {
        config: Some(config_with(&json!({
            "agent": {
                "provider": "anthropic",
                "providers": {
                    "anthropic": { "credential": "secret" },
                    "acme": { "credential": "secret" },
                },
                "aliases": { "muse": "acme/muse-lite:max" },
            },
        }))),
        available_models: vec![AvailableModel {
            provider: "acme".to_owned(),
            id: "muse-lite".to_owned(),
            default_level: None,
        }],
        ..SessionTestCase::default()
    };

    with_session(case, |harness| {
        Box::pin(async move {
            harness.controls().turn_end();
            settle().await;
            let before = harness.controls().written().len();

            tokio::join!(
                harness
                    .session
                    .handle(message_from("!model muse", OWNER, "m2")),
                async {
                    settle().await;
                    harness.controls().answer(&json!({}));
                }
            );
            settle().await;

            let said: Vec<String> = harness.controls().written().split_off(before);
            let switch = said
                .iter()
                .find(|line| line.contains("session/set_config_option"))
                .expect("the switch is sent");
            assert!(
                switch.contains("\"value\":\"acme/muse-lite\""),
                "the agent is given the qualified id, got {switch}"
            );
            assert!(
                said.iter()
                    .any(|line| line.contains("\"configId\":\"thinking\"")
                        && line.contains("\"value\":\"max\"")),
                "the level is said on its own, got {said:?}"
            );

            assert!(
                harness
                    .thread
                    .replies()
                    .iter()
                    .any(|(text, _)| text.contains("muse-lite:max")),
                "the thread is still told the name with its level"
            );

            // A switch is the last thing anybody said about which model runs,
            // and no turn has reported one since. Asking now must not answer
            // with the model the session started on.
            harness
                .session
                .handle(message_from("!model", OWNER, "m3"))
                .await;
            settle().await;

            let said = harness.thread.replies();
            let listing = &said.last().expect("a listing").0;
            assert!(
                listing.contains("this session runs on `acme/muse-lite:max`"),
                "got {listing}"
            );
            assert!(
                listing.contains("- **`muse-lite`** `muse`"),
                "the model it was switched to is the one marked, got {listing}"
            );
            // The same listing travels as a card, whose body is the list
            // without the spacer the plain text carries.
            let cards = harness.thread.reply_cards();
            let card = cards
                .last()
                .and_then(std::clone::Clone::clone)
                .expect("a card");
            assert_eq!(card.title, "models this session can switch to");
            assert!(card.description.contains("runs on `acme/muse-lite:max`"));
            assert!(card.description.contains("- **`muse-lite`** `muse`"));
        })
    })
    .await;
}

/// A switch the agent refused is reported as refused, with its reason, and
/// the session is still taken to be on the model it was on.
#[tokio::test(start_paused = true)]
async fn a_refused_switch_is_not_reported_as_made() {
    let case = SessionTestCase {
        available_models: vec![AvailableModel {
            provider: "zai-coding-cn".to_owned(),
            id: "glm-5.3-flash".to_owned(),
            default_level: None,
        }],
        ..SessionTestCase::default()
    };

    with_session(case, |harness| {
        Box::pin(async move {
            harness.controls().turn_end();
            settle().await;

            tokio::join!(
                harness
                    .session
                    .handle(message_from("!model glm-5.3-flash", OWNER, "m2")),
                async {
                    settle().await;
                    let asked: Value = serde_json::from_str(
                        harness
                            .controls()
                            .written()
                            .iter()
                            .rev()
                            .find(|line| line.contains("session/set_config_option"))
                            .expect("the switch is sent"),
                    )
                    .expect("JSON");
                    harness.controls().send(&json!({
                        "jsonrpc": "2.0",
                        "id": asked["id"],
                        "error": {
                            "code": -32602,
                            "message": "Model not found: zai-coding-cn/glm-5.3-flash",
                        },
                    }));
                }
            );
            settle().await;

            let said = harness.thread.everything();
            assert!(said.contains("Model not found"), "{said}");
            assert!(!said.contains("now runs on"), "{said}");
            assert!(
                !harness
                    .controls()
                    .written()
                    .iter()
                    .any(|line| line.contains("\"configId\":\"thinking\"")),
                "nothing follows a refused switch"
            );
            assert_eq!(
                harness.thread.final_reaction("m2"),
                Some(ReactionOutcome::Failed)
            );
        })
    })
    .await;
}

/// A whole PNG header, so a posted picture is bytes a channel shows as one.
const DRAWN_PNG: &[u8] = &[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0, 0, 0, 0];

/// What a draw was asked for, and the drawer that answers it.
type Drawing = (Arc<Mutex<Vec<(String, String)>>>, DrawImage);

/// Draws a fixed picture, recording what it was asked for.
fn drawing() -> Drawing {
    let asked = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&asked);
    let draw: DrawImage = Arc::new(move |endpoint: ImageEndpoint, prompt: String| {
        seen.lock().unwrap().push((endpoint.model.clone(), prompt));
        Box::pin(async move {
            Ok(Drawn {
                bytes: DRAWN_PNG.to_vec(),
                revised_prompt: None,
            }) as Result<Drawn, String>
        }) as Pin<Box<dyn Future<Output = Result<Drawn, String>> + Send>>
    });
    (asked, draw)
}

/// `!gen-image` draws one picture and posts it, without touching the
/// session's model: a picture is one call to the images endpoint, and the
/// conversation stays where it was.
#[tokio::test(start_paused = true)]
async fn an_image_generation_draws_and_posts_it() {
    let (asked, draw) = drawing();
    let case = SessionTestCase {
        config: Some(config_with(&json!({
            "agent": {
                "provider": "anthropic",
                "model": "sonnet",
                "providers": {
                    "anthropic": { "credential": "secret" },
                    "pictures": {
                        "credential": "secret",
                        "baseUrl": "https://images.example/v1",
                    },
                },
                "imageGen": "pictures/pic:max",
            },
        }))),
        draw_image: Some(draw),
        ..SessionTestCase::default()
    };

    with_session(case, |harness| {
        Box::pin(async move {
            harness.controls().turn_end();
            settle().await;
            let before = harness.controls().written().len();

            harness
                .session
                .handle(message_from("!gen-image a lighthouse", OWNER, "m2"))
                .await;
            settle().await;

            // The model stays where it was: no switch, and no prompt sent to
            // the agent as a chat turn.
            let said: Vec<String> = harness.controls().written().split_off(before);
            assert!(
                !said.iter().any(|line| line.contains("set_config_option")),
                "no model is switched, got {said:?}"
            );
            assert!(
                !said.iter().any(|line| line.contains("session/prompt")),
                "no chat turn is run, got {said:?}"
            );

            assert_eq!(
                asked.lock().unwrap().as_slice(),
                [("pic:max".to_owned(), "a lighthouse".to_owned())]
            );
            let (name, bytes, caption) = harness.thread.upload().expect("the picture was posted");
            assert_eq!(name, "image.png");
            assert_eq!(bytes, DRAWN_PNG);
            assert!(caption.contains("pic:max"), "{caption}");
            // No turn runs, so the reaction settles at accepted rather than
            // succeeded, as `!file` does.
            assert_eq!(
                harness.thread.final_reaction("m2"),
                Some(ReactionOutcome::Accepted)
            );
        })
    })
    .await;
}

/// An effort asked for on the command reaches the request as part of the
/// model id, which is how the images endpoint reads it.
#[tokio::test(start_paused = true)]
async fn an_image_generation_passes_the_effort_it_was_asked_for() {
    let (asked, draw) = drawing();
    let case = SessionTestCase {
        config: Some(config_with(&json!({
            "agent": {
                "provider": "anthropic",
                "providers": {
                    "anthropic": { "credential": "secret" },
                    "pictures": {
                        "credential": "secret",
                        "baseUrl": "https://images.example/v1",
                        "models": [{ "id": "pic", "produces": ["text", "image"] }],
                    },
                },
                "imageGen": "pictures/pic",
            },
        }))),
        draw_image: Some(draw),
        ..SessionTestCase::default()
    };

    with_session(case, |harness| {
        Box::pin(async move {
            harness.controls().turn_end();
            settle().await;

            harness
                .session
                .handle(message_from(
                    "!gen-image --effort max a lighthouse",
                    OWNER,
                    "m2",
                ))
                .await;
            settle().await;

            assert_eq!(
                asked.lock().unwrap().as_slice(),
                [("pic:max".to_owned(), "a lighthouse".to_owned())]
            );
        })
    })
    .await;
}

/// The level may ride on the model name instead, as `!model` writes it, and
/// lands the same way.
#[tokio::test(start_paused = true)]
async fn an_image_generation_reads_a_level_on_the_model_name() {
    let (asked, draw) = drawing();
    let case = SessionTestCase {
        config: Some(config_with(&json!({
            "agent": {
                "provider": "anthropic",
                "providers": {
                    "anthropic": { "credential": "secret" },
                    "pictures": {
                        "credential": "secret",
                        "baseUrl": "https://images.example/v1",
                        "models": [{ "id": "pic:low", "produces": ["text", "image"] }],
                    },
                },
                "imageGen": "pictures/pic",
            },
        }))),
        available_models: vec![AvailableModel {
            provider: "pictures".to_owned(),
            id: "pic:low".to_owned(),
            default_level: None,
        }],
        draw_image: Some(draw),
        ..SessionTestCase::default()
    };

    with_session(case, |harness| {
        Box::pin(async move {
            harness.controls().turn_end();
            settle().await;

            harness
                .session
                .handle(message_from("!gen-image pic:low a lighthouse", OWNER, "m2"))
                .await;
            settle().await;

            assert_eq!(
                asked.lock().unwrap().as_slice(),
                [("pic:low".to_owned(), "a lighthouse".to_owned())]
            );
        })
    })
    .await;
}

/// An effort nothing would understand is refused here, where it costs
/// nothing, rather than drawn at whatever the default is.
#[tokio::test(start_paused = true)]
async fn an_unknown_effort_is_refused_before_anything_is_drawn() {
    let (asked, draw) = drawing();
    let case = SessionTestCase {
        config: Some(config_with(&json!({
            "agent": {
                "provider": "anthropic",
                "providers": {
                    "anthropic": { "credential": "secret" },
                    "pictures": {
                        "credential": "secret",
                        "baseUrl": "https://images.example/v1",
                    },
                },
                "imageGen": "pictures/pic",
            },
        }))),
        draw_image: Some(draw),
        ..SessionTestCase::default()
    };

    with_session(case, |harness| {
        Box::pin(async move {
            harness.controls().turn_end();
            settle().await;

            harness
                .session
                .handle(message_from(
                    "!gen-image --effort extreme a lighthouse",
                    OWNER,
                    "m2",
                ))
                .await;
            settle().await;

            assert!(
                harness.thread.everything().contains("is not an effort"),
                "{}",
                harness.thread.everything()
            );
            assert!(asked.lock().unwrap().is_empty(), "nothing is drawn");
            assert_eq!(
                harness.thread.final_reaction("m2"),
                Some(ReactionOutcome::Failed)
            );
        })
    })
    .await;
}

/// A short name stands for the same model here as it does at a start.
#[tokio::test(start_paused = true)]
async fn an_image_generation_reads_a_short_name() {
    let (asked, draw) = drawing();
    let case = SessionTestCase {
        config: Some(config_with(&json!({
            "agent": {
                "provider": "anthropic",
                "providers": {
                    "anthropic": { "credential": "secret" },
                    "pictures": {
                        "credential": "secret",
                        "baseUrl": "https://images.example/v1",
                    },
                },
                "aliases": { "pic": "pictures/image-large" },
                "imageGen": "pic",
            },
        }))),
        draw_image: Some(draw),
        ..SessionTestCase::default()
    };

    with_session(case, |harness| {
        Box::pin(async move {
            harness.controls().turn_end();
            settle().await;

            harness
                .session
                .handle(message_from("!gen-image a lighthouse", OWNER, "m2"))
                .await;
            settle().await;

            assert_eq!(
                asked.lock().unwrap().as_slice(),
                [("image-large".to_owned(), "a lighthouse".to_owned())]
            );
        })
    })
    .await;
}

/// Nothing is configured to draw with, and the command says so rather than
/// sending the prompt to whatever model the session happens to run on.
#[tokio::test(start_paused = true)]
async fn an_image_generation_without_a_configured_model_is_refused() {
    let (asked, draw) = drawing();
    let case = SessionTestCase {
        draw_image: Some(draw),
        ..SessionTestCase::default()
    };

    with_session(case, |harness| {
        Box::pin(async move {
            harness.controls().turn_end();
            settle().await;
            let before = harness.controls().written().len();

            harness
                .session
                .handle(message_from("!gen-image a lighthouse", OWNER, "m2"))
                .await;
            settle().await;

            let said = harness.thread.everything();
            assert!(said.contains("no image model is configured"), "{said}");
            assert!(
                !harness
                    .controls()
                    .written()
                    .split_off(before)
                    .iter()
                    .any(|line| line.contains("session/prompt")),
                "nothing is sent to the agent"
            );
            assert!(asked.lock().unwrap().is_empty(), "nothing is drawn");
            assert_eq!(
                harness.thread.final_reaction("m2"),
                Some(ReactionOutcome::Failed)
            );
        })
    })
    .await;
}

/// A provider with nowhere to send the call is refused before anything is
/// attempted against an empty URL.
#[tokio::test(start_paused = true)]
async fn an_image_generation_on_a_provider_without_an_endpoint_is_refused() {
    let (asked, draw) = drawing();
    let case = SessionTestCase {
        config: Some(config_with(&json!({
            "agent": {
                "provider": "anthropic",
                "providers": {
                    "anthropic": { "credential": "secret" },
                    "pictures": { "credential": "secret" },
                },
                "imageGen": "pictures/pic",
            },
        }))),
        draw_image: Some(draw),
        ..SessionTestCase::default()
    };

    with_session(case, |harness| {
        Box::pin(async move {
            harness.controls().turn_end();
            settle().await;

            harness
                .session
                .handle(message_from("!gen-image a lighthouse", OWNER, "m2"))
                .await;
            settle().await;

            assert!(
                harness
                    .thread
                    .everything()
                    .contains("no endpoint is configured"),
                "{}",
                harness.thread.everything()
            );
            assert!(asked.lock().unwrap().is_empty(), "nothing is drawn");
        })
    })
    .await;
}

/// A server that refuses is reported in the thread in its own words, so a
/// picture that was not drawn is never mistaken for one that was.
#[tokio::test(start_paused = true)]
async fn a_refusal_to_draw_is_said_in_the_thread() {
    let case = SessionTestCase {
        config: Some(config_with(&json!({
            "agent": {
                "provider": "anthropic",
                "providers": {
                    "anthropic": { "credential": "secret" },
                    "pictures": {
                        "credential": "secret",
                        "baseUrl": "https://images.example/v1",
                    },
                },
                "imageGen": "pictures/pic",
            },
        }))),
        draw_image: Some(Arc::new(|_: ImageEndpoint, _: String| {
            Box::pin(async move {
                Err("pictures refused to draw it: no credit left".to_owned())
                    as Result<Drawn, String>
            }) as Pin<Box<dyn Future<Output = Result<Drawn, String>> + Send>>
        })),
        ..SessionTestCase::default()
    };

    with_session(case, |harness| {
        Box::pin(async move {
            harness.controls().turn_end();
            settle().await;

            harness
                .session
                .handle(message_from("!gen-image a lighthouse", OWNER, "m2"))
                .await;
            settle().await;

            let said = harness.thread.everything();
            assert!(said.contains("no credit left"), "{said}");
            assert!(harness.thread.upload().is_none(), "nothing is posted");
            assert_eq!(
                harness.thread.final_reaction("m2"),
                Some(ReactionOutcome::Failed)
            );
        })
    })
    .await;
}

/// What a reading was asked for, and the speaker that answers it.
type Speaking = (
    Arc<Mutex<Vec<(String, String, Option<String>, Option<String>)>>>,
    SpeakText,
);

/// A clip's beginning: an ID3 tag, which is what a real answer carries.
const READ_MP3: &[u8] = b"ID3\x04\x00\x00\x00\x00\x00\x00";

/// Reads a fixed clip, recording what it was asked for.
fn speaking() -> Speaking {
    let asked = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&asked);
    let speak: SpeakText = Arc::new(
        move |endpoint: SpeechEndpoint,
              text: String,
              voice: Option<String>,
              language: Option<String>| {
            seen.lock()
                .unwrap()
                .push((endpoint.model.clone(), text, voice, language));
            Box::pin(async move {
                Ok(Spoken {
                    bytes: READ_MP3.to_vec(),
                    extension: "mp3",
                }) as Result<Spoken, String>
            }) as Pin<Box<dyn Future<Output = Result<Spoken, String>> + Send>>
        },
    );
    (asked, speak)
}

/// `!gen-speech` reads one text and posts it, without touching the session's
/// model: a clip is one call to the speech endpoint, and the conversation
/// stays where it was.
#[tokio::test(start_paused = true)]
async fn a_speech_generation_reads_and_posts_it() {
    let (asked, speak) = speaking();
    let case = SessionTestCase {
        config: Some(config_with(&json!({
            "agent": {
                "provider": "anthropic",
                "model": "sonnet",
                "providers": {
                    "anthropic": { "credential": "secret" },
                    "gateway": {
                        "credential": "secret",
                        "baseUrl": "https://speech.example/v1",
                    },
                },
                "speechGen": "gateway/tts",
            },
        }))),
        speak_text: Some(speak),
        ..SessionTestCase::default()
    };

    with_session(case, |harness| {
        Box::pin(async move {
            harness.controls().turn_end();
            settle().await;
            let before = harness.controls().written().len();

            harness
                .session
                .handle(message_from(
                    "!gen-speech --voice alloy hello there",
                    OWNER,
                    "m2",
                ))
                .await;
            settle().await;

            // The model stays where it was: no switch, and no prompt sent to
            // the agent as a chat turn.
            let said: Vec<String> = harness.controls().written().split_off(before);
            assert!(
                !said.iter().any(|line| line.contains("set_config_option")),
                "no model is switched, got {said:?}"
            );
            assert!(
                !said.iter().any(|line| line.contains("session/prompt")),
                "no chat turn is run, got {said:?}"
            );

            assert_eq!(
                asked.lock().unwrap().as_slice(),
                [(
                    "tts".to_owned(),
                    "hello there".to_owned(),
                    Some("alloy".to_owned()),
                    None
                )]
            );
            let said = harness.thread.everything();
            assert!(said.contains("reading this aloud on `tts`"), "{said}");
            let (name, bytes, caption) = harness.thread.upload().expect("the clip was posted");
            assert_eq!(name, "clip.mp3");
            assert_eq!(bytes, READ_MP3);
            assert!(caption.starts_with("generated a clip, "), "{caption}");
            // No turn runs, so the reaction settles at accepted rather than
            // succeeded, as `!file` does.
            assert_eq!(
                harness.thread.final_reaction("m2"),
                Some(ReactionOutcome::Accepted)
            );
        })
    })
    .await;
}

/// Nothing is configured to read with, and the command says so rather than
/// sending the text to whatever model the session happens to run on.
#[tokio::test(start_paused = true)]
async fn a_speech_generation_without_a_configured_model_is_refused() {
    let (asked, speak) = speaking();
    let case = SessionTestCase {
        speak_text: Some(speak),
        ..SessionTestCase::default()
    };

    with_session(case, |harness| {
        Box::pin(async move {
            harness.controls().turn_end();
            settle().await;
            let before = harness.controls().written().len();

            harness
                .session
                .handle(message_from("!gen-speech hello there", OWNER, "m2"))
                .await;
            settle().await;

            let said = harness.thread.everything();
            assert!(
                said.contains("set `agent.speechGen` to a speech model"),
                "{said}"
            );
            assert!(
                !harness
                    .controls()
                    .written()
                    .split_off(before)
                    .iter()
                    .any(|line| line.contains("session/prompt")),
                "nothing is sent to the agent"
            );
            assert!(asked.lock().unwrap().is_empty(), "nothing is read");
            assert_eq!(
                harness.thread.final_reaction("m2"),
                Some(ReactionOutcome::Failed)
            );
        })
    })
    .await;
}

/// A server that refuses is reported in the thread in its own words, so a
/// clip that was not read is never mistaken for one that was.
#[tokio::test(start_paused = true)]
async fn a_refusal_to_read_is_said_in_the_thread() {
    let case = SessionTestCase {
        config: Some(config_with(&json!({
            "agent": {
                "provider": "anthropic",
                "providers": {
                    "anthropic": { "credential": "secret" },
                    "gateway": {
                        "credential": "secret",
                        "baseUrl": "https://speech.example/v1",
                    },
                },
                "speechGen": "gateway/tts",
            },
        }))),
        speak_text: Some(Arc::new(
            |_: SpeechEndpoint, _: String, _: Option<String>, _: Option<String>| {
                Box::pin(async move {
                    Err("gateway refused to read it: no credit left".to_owned())
                        as Result<Spoken, String>
                }) as Pin<Box<dyn Future<Output = Result<Spoken, String>> + Send>>
            },
        )),
        ..SessionTestCase::default()
    };

    with_session(case, |harness| {
        Box::pin(async move {
            harness.controls().turn_end();
            settle().await;

            harness
                .session
                .handle(message_from("!gen-speech hello there", OWNER, "m2"))
                .await;
            settle().await;

            let said = harness.thread.everything();
            assert!(said.contains("no credit left"), "{said}");
            assert!(harness.thread.upload().is_none(), "nothing is posted");
            assert_eq!(
                harness.thread.final_reaction("m2"),
                Some(ReactionOutcome::Failed)
            );
        })
    })
    .await;
}

/// The configured model may name its provider, and that is where the session
/// starts: on that provider's credential, with the model named bare. Reading
/// the standing `provider` instead sends the wrong key to the wrong host.
#[tokio::test(start_paused = true)]
async fn a_configured_model_naming_a_provider_starts_the_session_there() {
    let case = SessionTestCase {
        config: Some(config_with(&json!({
            "agent": {
                "provider": "anthropic",
                "model": "acme/muse-lite:max",
                "providers": {
                    "anthropic": { "credentialName": "ANTHROPIC_API_KEY", "credential": "secret" },
                    "acme": { "credentialName": "ACME_KEY", "credential": "other" },
                },
            },
        }))),
        ..SessionTestCase::default()
    };

    with_session(case, |harness| {
        Box::pin(async move {
            let launched = harness.sandbox.launched.lock().unwrap();
            assert_eq!(launched[0].provider, "acme");
            assert_eq!(launched[0].model.as_deref(), Some("muse-lite:max"));
            assert_eq!(
                launched[0].env.get("ACME_KEY"),
                Some(&"other".to_owned()),
                "the credential is the one that provider is reached with"
            );
        })
    })
    .await;
}

/// A provider that names no variable still gets one, and its key still
/// crosses in it. Kage registers no provider whose variable is unset, so a
/// session on such a provider would not start at all.
#[tokio::test(start_paused = true)]
async fn a_provider_naming_no_variable_is_still_reached_with_its_key() {
    let case = SessionTestCase {
        config: Some(config_with(&json!({
            "agent": {
                "provider": "acme-free",
                "providers": {
                    "acme-free": {
                        "credential": "secret",
                        "baseUrl": "https://free.acme.example/v1",
                        "models": [{ "id": "coder-free" }],
                    },
                },
            },
        }))),
        ..SessionTestCase::default()
    };

    with_session(case, |harness| {
        Box::pin(async move {
            let launched = harness.sandbox.launched.lock().unwrap();
            assert_eq!(
                launched[0]
                    .credential_names
                    .get("acme-free")
                    .map(String::as_str),
                Some("ERRAND_PROVIDER_ACME_FREE_API_KEY")
            );
            assert_eq!(
                launched[0].env.get("ERRAND_PROVIDER_ACME_FREE_API_KEY"),
                Some(&"secret".to_owned()),
                "the credential crosses in the variable the configuration names"
            );
        })
    })
    .await;
}

/// Which model answered is worth saying where somebody is already reading:
/// once when the session opens, and on every turn that ends. A thread that
/// never names one leaves `!model` as the only way to find out.
#[tokio::test(start_paused = true)]
async fn the_thread_is_told_which_model_it_is_talking_to() {
    let case = SessionTestCase {
        config: Some(config_with(&json!({
            "agent": {
                "provider": "anthropic",
                "model": "muse-lite:max",
                "providers": {
                    "anthropic": { "credentialName": "ANTHROPIC_API_KEY", "credential": "secret" },
                },
            },
        }))),
        ..SessionTestCase::default()
    };

    with_session(case, |harness| {
        Box::pin(async move {
            assert!(
                harness.thread.notices()[0]
                    .0
                    .contains("ready, working in demo on `muse-lite:max`"),
                "got {:?}",
                harness.thread.notices()[0].0
            );

            // The wire no longer attributes a turn to a model, so the done
            // line names the session's running model.
            let controls = harness.controls();
            controls.turn_start();
            controls.send(&json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": { "sessionId": "s-1", "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "did it" } } },
            }));
            controls.update(&json!({
                "sessionUpdate": "usage_update",
                "used": 12, "size": 200_000, "cost": { "amount": 0.01 },
            }));
            controls.turn_end();
            settle().await;

            let done = harness
                .thread
                .notices()
                .into_iter()
                .find(|(_, level)| *level == NoticeLevel::Done)
                .expect("the turn ends")
                .0;
            assert!(done.contains("`muse-lite:max`"), "got {done}");
        })
    })
    .await;
}

/// The agent reports the session's running totals after every request. Adding
/// them up counted each earlier request again, and the counts it splits out
/// were never read, so the done line said 0% cached.
#[tokio::test(start_paused = true)]
async fn the_done_line_shows_the_latest_totals_and_what_was_cached() {
    with_session(SessionTestCase::default(), |harness| {
        Box::pin(async move {
            let controls = harness.controls();
            controls.turn_start();
            controls.update(&json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "did it" },
            }));
            settle().await;
            for (cache_read, cost) in [(300, 0.01), (700, 0.02)] {
                controls.update(&json!({
                    "sessionUpdate": "usage_update",
                    "used": 1_000, "size": 200_000, "cost": { "amount": cost },
                    "_meta": { "kage": {
                        "input": 100, "output": 200, "cacheRead": cache_read, "cacheWrite": 0,
                    } },
                }));
            }
            controls.turn_end();
            settle().await;

            let done = harness
                .thread
                .notices()
                .into_iter()
                .find(|(_, level)| *level == NoticeLevel::Done)
                .expect("the turn ends")
                .0;
            assert!(done.contains("1.0k tokens, 88% cached"), "got {done}");
            assert!(done.contains("$0.0200"), "got {done}");
            assert!(done.contains("tok/s"), "got {done}");
            // The session hands the done line how long the turn took, on the
            // clock the paused one moves.
            assert!(done.contains("to first word"), "got {done}");
        })
    })
    .await;
}

/// A short name added to the configuration after a session was launched stands
/// for its model straight away. The session holds a copy of the configuration
/// it was launched with, so a name read from there was refused for a model the
/// file plainly defines: the operator typed a name the configuration carried
/// and was told no such model existed.
#[tokio::test(start_paused = true)]
async fn a_short_name_added_after_the_launch_is_known_to_a_running_session() {
    let model = AvailableModel {
        provider: "acme".to_owned(),
        id: "muse-lite".to_owned(),
        default_level: None,
    };
    // The catalog as it stands when the session is launched: the model is
    // listed, and no name stands for it.
    let catalog = Catalog::new(
        serde_json::Map::new(),
        vec![model.clone()],
        std::collections::BTreeMap::new(),
    );
    let case = SessionTestCase {
        config: Some(config_with(&json!({
            "agent": {
                "provider": "acme",
                "providers": { "acme": { "credential": "secret" } },
            },
        }))),
        available_models: vec![model],
        catalog: Some(catalog.clone()),
        ..SessionTestCase::default()
    };

    with_session(case, |harness| {
        Box::pin(async move {
            harness.controls().turn_end();
            settle().await;

            // The configuration is edited and reloaded while the session runs.
            catalog.replace(
                serde_json::Map::new(),
                catalog.models(),
                std::collections::BTreeMap::from([(
                    "muse".to_owned(),
                    "acme/muse-lite:max".to_owned(),
                )]),
            );

            let before = harness.controls().written().len();
            tokio::join!(
                harness
                    .session
                    .handle(message_from("!model muse", OWNER, "m1")),
                async {
                    settle().await;
                    harness.controls().answer(&json!({}));
                }
            );
            settle().await;

            let said: Vec<String> = harness.controls().written().split_off(before);
            assert!(
                said.iter()
                    .any(|line| line.contains("session/set_config_option")),
                "a name added after the launch was refused: {said:?}"
            );
        })
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_link_planted_at_kage_session_is_not_followed() {
    with_session(
        SessionTestCase {
            resume_kage_session: Some("private-host-marker".to_owned()),
            link_kage_session: true,
            ..SessionTestCase::default()
        },
        |harness| {
            Box::pin(async move {
                let written = harness.written();
                assert!(!written.contains("session/resume"));
                assert!(written.contains("session/new"));
                assert!(!written.contains("private-host-marker"));
                let opening = &harness.thread.notices()[0].0;
                assert!(
                    opening.contains("could not be reopened, so it starts without it"),
                    "{opening}"
                );
                assert!(!opening.contains("continuing"), "{opening}");
                assert!(written.contains("do the thing"));
                let state = std::path::Path::new(&harness.state_dir);
                assert!(
                    std::fs::symlink_metadata(state.join("kage-session"))
                        .unwrap()
                        .is_symlink()
                );
                assert_eq!(
                    std::fs::read_to_string(state.parent().unwrap().join("host-marker")).unwrap(),
                    "private-host-marker"
                );
            })
        },
    )
    .await;
}

#[tokio::test(start_paused = true)]
async fn generated_image_captions_make_notes_and_paths_inert() {
    with_session(SessionTestCase::default(), |harness| {
        Box::pin(async move {
            harness.controls().send(&generated_image(
                "t1",
                GENERATED_PNG,
                Some("/workspace/generated/`<@1>.png"),
                Some("<@999> fallback"),
            ));
            settle().await;
            let caption = &captions(harness)[0];
            assert!(!caption.contains(['<', '@']));
            assert_eq!(caption.matches('`').count(), 4);
            assert_eq!(harness.thread.uploads()[0].0, "`<@1>.png");
        })
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_file_caption_is_inert_but_the_original_filename_is_opened() {
    with_session(SessionTestCase::default(), |harness| {
        Box::pin(async move {
            std::fs::write(harness.root.path().join("project/`<@1>.txt"), "notes").unwrap();
            harness
                .session
                .handle(message_from("!file `<@1>.txt", OWNER, "m2"))
                .await;
            assert_eq!(harness.thread.uploads()[0], ("`<@1>.txt".to_owned(), 5));
            let caption = &captions(harness)[0];
            assert!(!caption.contains(['<', '@']));
            assert_eq!(caption.matches('`').count(), 2);
        })
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn image_limits_interrupt_once_even_when_posting_is_disabled() {
    for post_images in [true, false] {
        with_session(
            SessionTestCase {
                config: Some(config_with(&json!({"output": {"postImages": post_images}}))),
                ..SessionTestCase::default()
            },
            |harness| {
                Box::pin(async move {
                    harness.controls().turn_start();
                    settle().await;
                    assert!(harness.thread.busy());
                    for n in 0..super::MAX_MEDIA_PER_TURN + 2 {
                        if n % 2 == 0 {
                            harness.controls().send(&generated_image(
                                &format!("t{n}"),
                                GENERATED_PNG,
                                None,
                                None,
                            ));
                        } else {
                            harness.controls().send(&drawn_image(GENERATED_PNG));
                        }
                    }
                    settle().await;
                    assert_eq!(harness.written().matches("session/cancel").count(), 1);
                    assert_eq!(
                        harness
                            .thread
                            .everything()
                            .matches("more than 4 images or clips this turn")
                            .count(),
                        1
                    );
                    assert_eq!(
                        harness.thread.uploads().len(),
                        if post_images {
                            super::MAX_MEDIA_PER_TURN
                        } else {
                            0
                        }
                    );
                    harness
                        .session
                        .handle(message_from("!interrupt", OWNER, "m2"))
                        .await;
                    assert!(harness.thread.everything().contains("already interrupting"));
                    harness.controls().turn_end();
                    settle().await;
                    assert_eq!(
                        harness.thread.final_reaction("m1"),
                        Some(ReactionOutcome::Interrupted)
                    );
                })
            },
        )
        .await;
    }
}

#[tokio::test(start_paused = true)]
async fn the_next_prompt_says_the_image_cap_stopped_the_last_turn() {
    with_session(SessionTestCase::default(), |harness| {
        Box::pin(async move {
            harness.controls().turn_start();
            for _ in 0..=super::MAX_MEDIA_PER_TURN {
                harness.controls().send(&drawn_image(GENERATED_PNG));
            }
            settle().await;
            harness.controls().turn_end();
            settle().await;
            assert_eq!(
                harness.thread.final_reaction("m1"),
                Some(ReactionOutcome::Interrupted)
            );

            harness
                .session
                .handle(message_from("continue", OWNER, "m2"))
                .await;
            settle().await;
            assert_eq!(
                harness.controls().prompts().last().unwrap(),
                &format!(
                    "(From errand: your last turn was stopped because it generated more than {} \
                     images or clips. Generate at most {} images or clips in a turn.)\n\ncontinue",
                    super::MAX_MEDIA_PER_TURN,
                    super::MAX_MEDIA_PER_TURN,
                )
            );

            harness.controls().turn_end();
            settle().await;
            harness
                .session
                .handle(message_from("next task", OWNER, "m3"))
                .await;
            settle().await;
            assert_eq!(harness.controls().prompts().last().unwrap(), "next task");
        })
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_turn_that_ends_under_the_cap_carries_no_note() {
    with_session(SessionTestCase::default(), |harness| {
        Box::pin(async move {
            harness.controls().turn_start();
            for _ in 0..super::MAX_MEDIA_PER_TURN {
                harness.controls().send(&drawn_image(GENERATED_PNG));
            }
            harness.controls().turn_end();
            settle().await;
            assert_eq!(
                harness.thread.final_reaction("m1"),
                Some(ReactionOutcome::Succeeded)
            );
            harness
                .session
                .handle(message_from("continue", OWNER, "m2"))
                .await;
            settle().await;
            assert_eq!(harness.controls().prompts().last().unwrap(), "continue");
        })
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn crossing_the_image_cap_does_not_restart_an_existing_interrupt_wait() {
    with_session(SessionTestCase::default(), |harness| {
        Box::pin(async move {
            harness.controls().turn_start();
            settle().await;
            assert!(harness.thread.busy());
            harness
                .session
                .handle(message_from("!interrupt", OWNER, "m2"))
                .await;
            let deadline = |timers: &TestTimers| -> Vec<(u64, i64)> {
                timers
                    .pending
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|pending| matches!(pending.timer, SessionTimer::AbortDeadline))
                    .map(|pending| (pending.handle, pending.at))
                    .collect()
            };
            let before = deadline(&harness.timers);
            assert_eq!(before.len(), 1);
            harness.timers.advance(1_000);
            settle().await;
            for _ in 0..=super::MAX_MEDIA_PER_TURN {
                harness.controls().send(&drawn_image(GENERATED_PNG));
            }
            settle().await;
            assert_eq!(harness.written().matches("session/cancel").count(), 1);
            assert_eq!(deadline(&harness.timers), before);
            let thread = harness.thread.everything();
            assert_eq!(
                thread.matches("the rest were not posted").count(),
                1,
                "{thread}"
            );
            assert!(!thread.contains("is being stopped"), "{thread}");
            harness.timers.advance(20_000);
            settle().await;
            assert_eq!(
                harness
                    .thread
                    .everything()
                    .matches("did not confirm the interruption")
                    .count(),
                1
            );
            assert!(harness.session.is_ended().await);
        })
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn images_with_no_turn_open_do_not_request_interruption() {
    with_session(SessionTestCase::default(), |harness| {
        Box::pin(async move {
            harness.controls().turn_start();
            harness.controls().turn_end();
            settle().await;
            harness
                .session
                .handle(message_from("!interrupt", OWNER, "m2"))
                .await;
            assert!(harness.thread.everything().contains("nothing running"));
            for _ in 0..=super::MAX_MEDIA_PER_TURN {
                harness.controls().send(&drawn_image(GENERATED_PNG));
            }
            settle().await;
            assert!(!harness.written().contains("session/cancel"));
            let thread = harness.thread.everything();
            assert_eq!(
                thread.matches("the rest were not posted").count(),
                1,
                "{thread}"
            );
            assert!(!thread.contains("is being stopped"), "{thread}");
        })
    })
    .await;
}

/// A `read` of a picture returns an image too, but costs no generation:
/// past the cap it is not posted, and the turn runs on.
#[tokio::test(start_paused = true)]
async fn images_another_tool_returns_do_not_stop_the_turn() {
    with_session(SessionTestCase::default(), |harness| {
        Box::pin(async move {
            harness.controls().turn_start();
            settle().await;
            assert!(harness.thread.busy());
            for n in 0..=super::MAX_MEDIA_PER_TURN {
                let mut read = generated_image(&format!("read{n}"), GENERATED_PNG, None, None);
                read["params"]["update"]["title"] = json!("read");
                harness.controls().send(&read);
            }
            settle().await;
            assert_eq!(harness.thread.uploads().len(), super::MAX_MEDIA_PER_TURN);
            assert!(!harness.written().contains("session/cancel"));
            let thread = harness.thread.everything();
            assert_eq!(
                thread.matches("the rest were not posted").count(),
                1,
                "{thread}"
            );
            assert!(!thread.contains("is being stopped"), "{thread}");

            harness
                .controls()
                .send(&generated_image("drawn", GENERATED_PNG, None, None));
            settle().await;
            assert!(!harness.written().contains("session/cancel"));
        })
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn failed_image_tools_do_not_count_returned_images() {
    with_session(SessionTestCase::default(), |harness| {
        Box::pin(async move {
            harness.controls().turn_start();
            settle().await;
            assert!(harness.thread.busy());
            for n in 0..super::MAX_MEDIA_PER_TURN {
                let mut failed = generated_image(&format!("failed{n}"), GENERATED_PNG, None, None);
                failed["params"]["update"]["status"] = json!("failed");
                harness.controls().send(&failed);
            }
            harness
                .controls()
                .send(&generated_image("good", GENERATED_PNG, None, None));
            settle().await;
            assert_eq!(harness.thread.uploads().len(), 1);
            assert!(!harness.written().contains("session/cancel"));
        })
    })
    .await;
}

/// The owner grants a host the allowlist does not name, sees it listed, and
/// revokes it, and the grant is written to the file in the record directory
/// that a resume opens. A guest may not grant, and a host the allowlist already admits needs
/// no grant.
#[tokio::test(start_paused = true)]
async fn the_owner_grants_and_revokes_a_host_and_a_guest_cannot() {
    with_session(
        SessionTestCase {
            config: Some(config_with(&json!({
                "sandbox": { "egress": { "mode": "proxy", "allow": ["github.com"] } },
            }))),
            ..Default::default()
        },
        |harness| {
            Box::pin(async move {
                harness
                    .session
                    .handle(message_from(&format!("!allow <@{GUEST}>"), OWNER, "m1"))
                    .await;
                harness
                    .session
                    .handle(message_from("!grant api.example.com", GUEST, "m2"))
                    .await;
                harness
                    .session
                    .handle(message_from("!grant github.com", OWNER, "m3"))
                    .await;
                harness
                    .session
                    .handle(message_from("!grant API.example.com 10m", OWNER, "m4"))
                    .await;
                harness
                    .session
                    .handle(message_from("!grant", OWNER, "m5"))
                    .await;
                let kept = std::fs::read_to_string(
                    std::path::Path::new(&crate::session::record::record_dir(&harness.state_dir))
                        .join(crate::sandbox::broker::grants::GRANTS_FILENAME),
                )
                .unwrap_or_default();
                harness
                    .session
                    .handle(message_from("!revoke api.example.com", OWNER, "m6"))
                    .await;

                let said = harness.thread.everything();
                assert!(said.contains("can use !grant"), "{said}");
                assert!(said.contains("needs no grant"), "{said}");
                assert!(
                    said.contains("granted `api.example.com` for 10 minutes"),
                    "{said}"
                );
                assert!(said.contains("`g1` `api.example.com`, for 10 minutes more"));
                assert!(kept.contains("\"host\": \"api.example.com\""), "{kept}");
                assert!(said.contains("`api.example.com` is no longer granted"));
            })
        },
    )
    .await;
}

/// The store the broker is launched with is the thread's own: a host the
/// broker refuses reaches the thread as how to grant it, and a grant made in
/// the thread is what the broker then admits.
#[tokio::test(start_paused = true)]
async fn the_brokers_refusal_reaches_the_thread_and_its_grant_reaches_the_broker() {
    with_session(
        SessionTestCase {
            config: Some(config_with(&json!({
                "sandbox": { "egress": { "mode": "proxy", "allow": ["github.com"] } },
            }))),
            ..Default::default()
        },
        |harness| {
            Box::pin(async move {
                let grants = harness.sandbox.launched.lock().unwrap()[0]
                    .grants
                    .clone()
                    .expect("the launch carries the grants");

                grants.refused("api.example.com");
                settle().await;
                harness
                    .session
                    .handle(message_from("!grant api.example.com", OWNER, "m1"))
                    .await;

                assert!(
                    harness
                        .thread
                        .everything()
                        .contains("tried to reach `api.example.com`")
                );
                assert!(grants.spend("api.example.com"));
            })
        },
    )
    .await;
}

/// A GitHub App configured with `key` as its private key, minting through
/// `api`.
fn app_case(key: &std::path::Path, api: crate::session::pr::Api) -> SessionTestCase {
    SessionTestCase {
        config: Some(config_with(&json!({
            "github": {
                "token": "ghp-daemon-token",
                "userName": "errand-bot",
                "userEmail": "bot@example.com",
                "app": { "appId": 42, "installationId": 7, "privateKeyPath": key.display().to_string() },
            },
        }))),
        github_api: Some(api),
        ..Default::default()
    }
}

/// A Forgejo session's bin directory carries the refusing `gh` beside the
/// credential: the agent's reflex must land on the reminder, not on GitHub,
/// wherever an image happens to carry a real `gh`.
#[tokio::test(start_paused = true)]
async fn a_forgejo_session_writes_a_gh_that_refuses_and_a_credential_git_can_ask() {
    with_session(
        SessionTestCase {
            config: Some(config_with(&json!({
                "forge": {
                    "type": "forgejo",
                    "url": "https://forge.example.com",
                    "token": "forge-daemon-token",
                    "userName": "errand-bot",
                    "userEmail": "bot@example.com",
                },
            }))),
            ..Default::default()
        },
        |harness| {
            Box::pin(async move {
                let bin = std::path::Path::new(&harness.state_dir).join("home/bin");
                let gh = std::fs::read_to_string(bin.join("gh")).unwrap();
                assert!(gh.contains("works with Forgejo"));
                assert!(gh.contains("opened by the daemon"));
                assert!(
                    !gh.contains("GH_TOKEN"),
                    "a Forgejo session holds no token file to read"
                );

                let credential = std::fs::read_to_string(bin.join("forge-credential")).unwrap();
                assert!(credential.contains("password=$GH_TOKEN"));
            })
        },
    )
    .await;
}

/// An `Api` that answers every mint with `token`, or with `status` alone
/// when it is not a success.
fn minting(status: u16, token: &'static str) -> crate::session::pr::Api {
    Arc::new(move |_path, call| {
        let status = if call.method == "DELETE" { 204 } else { status };
        Box::pin(async move {
            crate::session::pr::ApiReply {
                headers: Vec::new(),
                status,
                body: json!({
                    "token": token,
                    "expires_at": "2099-01-01T00:00:00Z",
                    "permissions": { "contents": "write" },
                    "message": "Bad credentials",
                }),
            }
        })
    })
}

/// With an App, the session holds a minted token and never the daemon's:
/// nothing in its environment is the daemon's token, the wrapper reads the
/// minted one from the state directory, and the thread never shows it.
#[tokio::test(start_paused = true)]
async fn with_an_app_a_session_holds_a_minted_token_and_never_the_daemons() {
    let keys = tempfile::tempdir().unwrap();
    let key = keys.path().join("app.pem");
    std::fs::write(&key, include_str!("../github/app/test-key.pem")).unwrap();
    with_session(
        app_case(&key, minting(201, "ghs_minted_for_this_session")),
        |harness| {
            Box::pin(async move {
                let launched = harness.sandbox.launched.lock().unwrap()[0].clone();
                assert!(!launched.env.contains_key("GH_TOKEN"));
                assert!(
                    launched
                        .env
                        .values()
                        .all(|value| !value.contains("ghp-daemon-token"))
                );
                let held = std::fs::read_to_string(
                    std::path::Path::new(&harness.state_dir)
                        .join(crate::session::github::app::TOKEN_FILENAME),
                )
                .unwrap();
                assert_eq!(held, "ghs_minted_for_this_session");
                let shim = std::fs::read_to_string(
                    std::path::Path::new(&harness.state_dir).join("home/bin/gh"),
                )
                .unwrap();
                assert!(shim.contains("read -r GH_TOKEN"));

                harness
                    .controls()
                    .run_turn_saying("the token is ghs_minted_for_this_session");
                settle().await;
                assert!(
                    !harness
                        .thread
                        .everything()
                        .contains("ghs_minted_for_this_session")
                );
            })
        },
    )
    .await;
}

/// A mint that fails ends the start, saying why, and the session is never
/// launched on the daemon's token instead.
#[tokio::test(start_paused = true)]
async fn a_failed_mint_ends_the_start_and_never_falls_back_to_the_daemons_token() {
    let keys = tempfile::tempdir().unwrap();
    let key = keys.path().join("app.pem");
    std::fs::write(&key, include_str!("../github/app/test-key.pem")).unwrap();
    with_session(
        SessionTestCase {
            start: false,
            ..app_case(&key, minting(401, ""))
        },
        |harness| {
            Box::pin(async move {
                assert!(!harness.session.start(message_from("go", OWNER, "m1")).await);

                assert!(harness.sandbox.launched.lock().unwrap().is_empty());
                let said = harness.thread.everything();
                assert!(
                    said.contains("its GitHub token could not be minted"),
                    "{said}"
                );
                assert!(said.contains("Bad credentials"), "{said}");
                assert_eq!(*harness.ended.lock().unwrap(), [EndReason::StartupFailed]);
            })
        },
    )
    .await;
}

/// A token is minted again ahead of its expiry, the wrapper's file then
/// holds the new one, and both are kept out of the thread.
#[tokio::test(start_paused = true)]
async fn a_token_is_renewed_before_it_expires_and_every_one_is_scrubbed() {
    let keys = tempfile::tempdir().unwrap();
    let key = keys.path().join("app.pem");
    std::fs::write(&key, include_str!("../github/app/test-key.pem")).unwrap();
    let minted = Arc::new(Mutex::new(vec!["ghs_second_token", "ghs_first_token"]));
    let api: crate::session::pr::Api = Arc::new(move |_path, call| {
        if call.method == "DELETE" {
            return Box::pin(async {
                crate::session::pr::ApiReply {
                    headers: Vec::new(),
                    status: 204,
                    body: json!({}),
                }
            });
        }
        let token = minted.lock().unwrap().pop().expect("a token to mint");
        // Eleven minutes out, so the renewal is due at the earliest it is
        // ever set, a minute from now.
        let expires = jiff::Timestamp::now() + jiff::SignedDuration::from_secs(660);
        Box::pin(async move {
            crate::session::pr::ApiReply {
                headers: Vec::new(),
                status: 201,
                body: json!({ "token": token, "expires_at": expires.to_string() }),
            }
        })
    });
    with_session(app_case(&key, api), |harness| {
        Box::pin(async move {
            let file = std::path::Path::new(&harness.state_dir)
                .join(crate::session::github::app::TOKEN_FILENAME);
            assert_eq!(std::fs::read_to_string(&file).unwrap(), "ghs_first_token");

            harness.timers.advance(60_001);
            settle().await;

            assert_eq!(std::fs::read_to_string(&file).unwrap(), "ghs_second_token");
            harness
                .controls()
                .run_turn_saying("held ghs_first_token, now ghs_second_token");
            settle().await;
            let said = harness.thread.everything();
            assert!(!said.contains("ghs_first_token"), "{said}");
            assert!(!said.contains("ghs_second_token"), "{said}");
        })
    })
    .await;
}

/// A renewal that keeps failing is said in the thread once and tried again
/// each minute, `!status` says it is failing, and the token file goes when
/// the session ends.
#[tokio::test(start_paused = true)]
async fn a_failing_renewal_is_said_once_and_the_token_goes_with_the_session() {
    let keys = tempfile::tempdir().unwrap();
    let key = keys.path().join("app.pem");
    std::fs::write(&key, include_str!("../github/app/test-key.pem")).unwrap();
    let calls = Arc::new(Mutex::new(0_u32));
    let revoked = Arc::new(Mutex::new(Vec::new()));
    let api: crate::session::pr::Api = {
        let calls = Arc::clone(&calls);
        let revoked = Arc::clone(&revoked);
        Arc::new(move |path, call| {
            if call.method == "DELETE" {
                revoked.lock().unwrap().push((path, call.token));
                return Box::pin(async {
                    crate::session::pr::ApiReply {
                        headers: Vec::new(),
                        status: 204,
                        body: json!({}),
                    }
                });
            }
            let first = {
                let mut calls = calls.lock().unwrap();
                *calls += 1;
                *calls == 1
            };
            let expires = jiff::Timestamp::now() + jiff::SignedDuration::from_secs(660);
            Box::pin(async move {
                if first {
                    crate::session::pr::ApiReply {
                        headers: Vec::new(),
                        status: 201,
                        body: json!({ "token": "ghs_only_token", "expires_at": expires.to_string() }),
                    }
                } else {
                    crate::session::pr::ApiReply {
                        headers: Vec::new(),
                        status: 502,
                        body: json!({ "message": "GitHub is down" }),
                    }
                }
            })
        })
    };
    with_session(app_case(&key, api), |harness| {
        Box::pin(async move {
            harness.timers.advance(60_001);
            settle().await;
            harness.timers.advance(60_001);
            settle().await;
            harness
                .session
                .handle(message_from("!status", OWNER, "m2"))
                .await;

            assert_eq!(*calls.lock().unwrap(), 3);
            let said = harness.thread.everything();
            assert_eq!(said.matches("could not be renewed").count(), 1, "{said}");
            assert!(said.contains("GitHub is down"), "{said}");
            assert!(said.contains("its last renewal failed"), "{said}");

            harness.session.stop(EndReason::Shutdown).await;
            assert!(
                !std::path::Path::new(&harness.state_dir)
                    .join(crate::session::github::app::TOKEN_FILENAME)
                    .exists()
            );
            assert_eq!(
                *revoked.lock().unwrap(),
                [(
                    "/installation/token".to_owned(),
                    "ghs_only_token".to_owned()
                )]
            );
        })
    })
    .await;
}

/// Every token a session held that has not expired is revoked when it ends,
/// not only the newest: one read before a renewal would otherwise work until
/// its own expiry.
#[tokio::test(start_paused = true)]
async fn every_token_still_good_is_revoked_when_the_session_ends() {
    let keys = tempfile::tempdir().unwrap();
    let key = keys.path().join("app.pem");
    std::fs::write(&key, include_str!("../github/app/test-key.pem")).unwrap();
    let minted = Arc::new(Mutex::new(vec!["ghs_second_token", "ghs_first_token"]));
    let revoked = Arc::new(Mutex::new(Vec::new()));
    let api: crate::session::pr::Api = {
        let revoked = Arc::clone(&revoked);
        Arc::new(move |_path, call| {
            if call.method == "DELETE" {
                revoked.lock().unwrap().push(call.token);
                return Box::pin(async {
                    crate::session::pr::ApiReply {
                        headers: Vec::new(),
                        status: 204,
                        body: json!({}),
                    }
                });
            }
            let token = minted.lock().unwrap().pop().expect("a token to mint");
            let expires = jiff::Timestamp::now() + jiff::SignedDuration::from_secs(660);
            Box::pin(async move {
                crate::session::pr::ApiReply {
                    headers: Vec::new(),
                    status: 201,
                    body: json!({ "token": token, "expires_at": expires.to_string() }),
                }
            })
        })
    };
    with_session(app_case(&key, api), |harness| {
        Box::pin(async move {
            harness.timers.advance(60_001);
            settle().await;

            harness.session.stop(EndReason::Shutdown).await;

            let mut revoked = revoked.lock().unwrap().clone();
            revoked.sort();
            assert_eq!(revoked, ["ghs_first_token", "ghs_second_token"]);
        })
    })
    .await;
}

/// The interface is told which model a session runs on as soon as it starts,
/// since the agent never names one, and a switch asked for during a turn
/// waits for it to end rather than being refused, then is shown too.
#[tokio::test(start_paused = true)]
async fn the_model_is_published_and_a_switch_during_a_turn_waits_for_it() {
    let case = SessionTestCase {
        config: Some(config_with(&json!({
            "agent": {
                "provider": "anthropic",
                "model": "claude-a",
                "providers": {
                    "anthropic": { "credential": "secret" },
                    "acme": { "credential": "secret" },
                },
                "aliases": { "muse": "acme/muse-lite:max" },
            },
        }))),
        available_models: vec![AvailableModel {
            provider: "acme".to_owned(),
            id: "muse-lite".to_owned(),
            default_level: None,
        }],
        ..SessionTestCase::default()
    };

    with_session(case, |harness| {
        Box::pin(async move {
            assert_eq!(
                harness.thread.usage().and_then(|usage| usage.model),
                Some("anthropic/claude-a".to_owned())
            );

            let before = harness.controls().written().len();
            harness
                .session
                .handle(message_from("!model muse", OWNER, "m2"))
                .await;
            settle().await;
            assert!(
                harness
                    .thread
                    .everything()
                    .contains("switching to `acme/muse-lite:max` once this turn ends"),
                "{}",
                harness.thread.everything()
            );
            assert!(
                !harness.controls().written()[before..]
                    .iter()
                    .any(|line| line.contains("set_config_option")),
                "nothing is switched under a running turn"
            );

            harness.controls().turn_end();
            settle().await;
            harness.controls().answer(&json!({}));
            settle().await;

            assert!(
                harness.controls().written()[before..]
                    .iter()
                    .any(|line| line.contains("session/set_config_option")),
                "the switch is sent once the turn ends"
            );
            assert_eq!(
                harness.thread.usage().and_then(|usage| usage.model),
                Some("acme/muse-lite:max".to_owned())
            );
        })
    })
    .await;
}

/// The note names a file as an unshown picture only when it was sent as one
/// and its bytes are none the model takes. A plain file, or a picture that
/// is shown, is just where it was saved.
#[test]
fn only_a_picture_that_is_not_shown_is_noted_as_one() {
    use crate::session::attachments::Taken;

    let taken = |path: &str, bytes: &[u8], declared: &str| Taken {
        path: path.to_owned(),
        bytes: bytes.to_vec(),
        content_type: Some(declared.to_owned()),
    };
    let note = super::attachment_note(&[
        taken(
            "attachments/photo.heic",
            b"\0\0\0\x18ftypheic",
            "image/heic",
        ),
        taken("attachments/notes.txt", b"plain words", "text/plain"),
        taken("attachments/shot.png", PNG, "image/png"),
    ]);

    let (saved, unshown) = note.split_once('\n').expect("a line for what is not shown");
    assert!(saved.contains("attachments/notes.txt") && saved.contains("attachments/shot.png"));
    assert!(unshown.contains("attachments/photo.heic"), "{unshown}");
    assert!(
        !unshown.contains("notes.txt") && !unshown.contains("shot.png"),
        "{unshown}"
    );

    let quiet =
        super::attachment_note(&[taken("attachments/notes.txt", b"plain words", "text/plain")]);
    assert!(!quiet.contains('\n'), "{quiet}");
}

/// A settled turn saves when the session started and what it has spent, and
/// a session resumed from that state reports both from before, not only from
/// when it came back.
#[tokio::test(start_paused = true)]
async fn a_resumed_session_keeps_its_start_and_totals() {
    with_session(SessionTestCase::default(), |harness| {
        Box::pin(async move {
            harness.controls().run_turn_saying("done");
            settle().await;

            let record = crate::session::record::record_dir(&harness.state_dir);
            let saved: Value = serde_json::from_str(
                &std::fs::read_to_string(std::path::Path::new(&record).join("status.json"))
                    .expect("the turn saved the status"),
            )
            .expect("the saved status is JSON");
            assert!(
                saved["startedAt"].as_i64().is_some_and(|at| at > 0),
                "{saved}"
            );
            assert_eq!(saved["usage"]["turns"], 1, "{saved}");
        })
    })
    .await;

    let case = SessionTestCase {
        start: false,
        resume_kage_session: Some("s-old".to_owned()),
        ..SessionTestCase::default()
    };
    with_session(case, |harness| {
        Box::pin(async move {
            let record = crate::session::record::prepare_record_dir(&harness.state_dir);
            std::fs::write(
                std::path::Path::new(&record).join("status.json"),
                json!({
                    "startedAt": 1_700_000_000_000_i64,
                    "usage": {
                        "input": 700, "output": 50, "cacheRead": 300, "cacheWrite": 0,
                        "totalTokens": 10_900, "cost": 0.5, "contextTokens": 3_300,
                        "contextWindow": 200_000, "turns": 4,
                    },
                })
                .to_string(),
            )
            .expect("a saved status is planted");
            std::fs::write(
                std::path::Path::new(&harness.state_dir).join("kage-session"),
                "s-old",
            )
            .expect("seeded recording");
            let starting = {
                let session = harness.session.clone();
                tokio::spawn(
                    async move { session.start(message_from("carry on", OWNER, "m1")).await },
                )
            };
            settle().await;
            harness.controls().shake_hands().await;
            let _ = starting.await.expect("start task joins");

            harness
                .session
                .handle(message_from("!status", OWNER, "m2"))
                .await;
            let card = harness
                .thread
                .reply_cards()
                .into_iter()
                .flatten()
                .next()
                .expect("a card");
            let cell = |name: &str| {
                card.fields
                    .iter()
                    .find(|field| field.name == name)
                    .map(|field| field.value.clone())
            };
            assert_eq!(cell("Started").as_deref(), Some("<t:1700000000:R>"));
            assert_eq!(cell("Tokens").as_deref(), Some("10.9k (30% cached)"));
            assert_eq!(cell("Cost").as_deref(), Some("$0.5000"));
        })
    })
    .await;
}
