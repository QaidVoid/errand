//! Daemon wiring tests, ported from `daemon_test.ts`.

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::sync::watch;

use super::{
    Daemon, DaemonOptions, DrawImage, SlashCommand, SpeakText, StartError, create_sandbox,
    inert_settings, render_startup_report,
};
use crate::agent::client::AgentProcess;
use crate::chat::inbound::{InboundDecision, RawMessage};
use crate::chat::threads::ChatBudget;
use crate::config::live::LiveConfig;
use crate::config::schema::Config;
use crate::config::schema::RequestBudgetConfig;
use crate::config::schema::Role;
use crate::config::schema::SandboxBackend;
use crate::config::validate::validate_config;
use crate::log::{LogFields, LogLevel, Logger};
use crate::memory::handle::Memory;
use crate::memory::store::{MemoryStore, Scope};
use crate::provider::discover::Catalog;
use crate::provider::images::{Drawn, Endpoint as ImageEndpoint};
use crate::provider::models::AvailableModel;
use crate::provider::speech::{Endpoint as SpeechEndpoint, Spoken};
use crate::provider::usage::SpentAccounts;
use crate::sandbox::Backend;
use crate::sandbox::backend::{
    CapabilityReport, Orphan, SandboxLaunch, SandboxLaunchError, SandboxUnavailableError,
};
use crate::sandbox::kage_providers::{KageProviders, as_installed};
use crate::sandbox::paths;
use crate::session::event::Answer;
use crate::session::event::Card;
use crate::session::event::CardColor;
use crate::session::event::EndReason;
use crate::session::event::SessionEvent;
use crate::session::manager::{CreatedThread, FoundView, MadeThread, SandboxPool, ThreadFactory};
use crate::session::registry::ThreadRecord;
use crate::session::session::IncomingMessage;
use crate::session::session::RunningBox;
use crate::session::views::SessionView;
use crate::session::views::ViewError;
use crate::storage::Plan;
use crate::storage::testing::{FakeProbe, stat};

const OWNER: &str = "100000000000000001";

fn silent() -> Logger {
    Logger::new(LogFields::new(), Arc::new(|_level, _line| {}))
}

/// A head that carries a provider credential is refused before the daemon
/// builds any runtime. This covers both a credential in the file and one in
/// the environment under a name no configured provider declares: a head must
/// hold neither, whatever a configuration happens to name.
#[test]
fn a_head_with_an_unconfigured_credential_var_is_refused() {
    let config = validate_config(&serde_json::json!({
        "role": "head",
        "chat": { "token": "chat-token", "channelId": "c", "allowedUserIds": ["u"] },
        "agent": {
            "provider": "gateway",
            "providers": {
                "gateway": {
                    "baseUrl": "https://gateway.example/v1",
                    "models": [{ "id": "m" }],
                },
            },
        },
        "projectRoot": "/tmp/p",
        "stateDir": "/tmp/s",
    }))
    .expect("a head with no credential resolves");
    assert_eq!(config.role, Role::Head);

    let env = BTreeMap::from([("STRAY_API_KEY".to_owned(), "provider-secret".to_owned())]);
    let lines = Arc::new(Mutex::new(Vec::<String>::new()));
    let kept = Arc::clone(&lines);
    let log = Logger::new(
        LogFields::new(),
        Arc::new(move |_level, line| kept.lock().unwrap().push(line.to_owned())),
    );

    let exit = crate::serve::check_no_provider_credentials(&config, &env, &log)
        .expect_err("a head with a credential-looking variable is refused");

    assert_eq!(exit, crate::serve::Exit::Refused);
    let lines = lines.lock().unwrap();
    assert!(
        lines.iter().any(|line| line.contains("STRAY_API_KEY")),
        "{lines:?}"
    );
}

/// An agent that answers its readiness call and otherwise says nothing.
struct QuietAgent {
    /// Whether a prompt is left unanswered, so its turn runs until the
    /// session ends.
    holds_prompts: bool,
    queue: Mutex<std::collections::VecDeque<u8>>,
    closed: Mutex<bool>,
    exit: watch::Receiver<Option<i32>>,
}

#[derive(Clone)]
struct QuietControls {
    fake: Arc<QuietAgent>,
    sender: Arc<Mutex<Option<watch::Sender<Option<i32>>>>>,
}

impl QuietAgent {
    fn new(holds_prompts: bool) -> (Arc<Self>, QuietControls) {
        let (exit_sender, exit_receiver) = watch::channel(None);
        let fake = Arc::new(Self {
            holds_prompts,
            queue: Mutex::new(std::collections::VecDeque::new()),
            closed: Mutex::new(false),
            exit: exit_receiver.clone(),
        });
        (
            Arc::clone(&fake),
            QuietControls {
                fake,
                sender: Arc::new(Mutex::new(Some(exit_sender))),
            },
        )
    }
}

impl QuietControls {
    /// Sends a `session/update`, as the agent streams one.
    fn update(&self, update: &Value) {
        let frame = json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": { "sessionId": "s-1", "update": update },
        });
        let mut queue = self.fake.queue.lock().unwrap();
        queue.extend(frame.to_string().into_bytes());
        queue.push_back(b'\n');
    }

    /// A run the agent began by itself that starts a background agent,
    /// which outlives it.
    fn run_starting_a_background_agent(&self) {
        self.update(&json!({ "sessionUpdate": "_kage/run", "phase": "start" }));
        self.update(&json!({
            "sessionUpdate": "tool_call", "toolCallId": "a1", "title": "agent", "rawInput": {},
        }));
        self.update(&json!({
            "sessionUpdate": "tool_call_update", "toolCallId": "a1",
            "status": "in_progress", "rawInput": {},
        }));
        self.update(&json!({
            "sessionUpdate": "tool_call_update", "toolCallId": "a1", "status": "completed",
            "content": [{ "type": "content", "content": {
                "type": "text",
                "text": "<agent name=\"explore\" session=\"child-1\" state=\"started\">",
            }}],
        }));
        self.update(&json!({
            "sessionUpdate": "_kage/run", "phase": "end", "stopReason": "end_turn",
        }));
    }

    /// The run the background agent's result wakes the agent into.
    fn run_reading_the_background_result(&self) {
        self.update(&json!({ "sessionUpdate": "_kage/run", "phase": "start" }));
        self.update(&json!({
            "sessionUpdate": "user_message_chunk",
            "content": {
                "type": "text",
                "text": "<agent name=\"explore\" session=\"child-1\" state=\"completed\">\nfound it",
            },
        }));
        self.update(&json!({
            "sessionUpdate": "_kage/run", "phase": "end", "stopReason": "end_turn",
        }));
    }

    fn end(&self) {
        {
            let mut closed = self.fake.closed.lock().unwrap();
            if *closed {
                return;
            }
            *closed = true;
        }
        self.fake.queue.lock().unwrap().clear();
        if let Some(sender) = self.sender.lock().unwrap().take() {
            let _ = sender.send(Some(0));
        }
    }
}

impl AgentProcess for QuietAgent {
    fn write(&self, bytes: &[u8]) -> std::io::Result<()> {
        let parsed: serde_json::Value = serde_json::from_slice(bytes).expect("a written command");
        let id = parsed.get("id").and_then(Value::as_u64);
        let method = parsed
            .get("method")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        if let Some(id) = id {
            // Answers the daemon's requests the way the agent would. Answers
            // the agent sends itself carry no method and are left alone.
            let result = match method.as_str() {
                "initialize" => Some(json!({ "protocolVersion": 1 })),
                "session/new" => Some(json!({ "sessionId": "s-1" })),
                "session/resume" | "session/load" => Some(json!({
                    "sessionId": parsed
                        .get("params")
                        .and_then(|params| params.get("sessionId"))
                        .cloned()
                        .unwrap_or_else(|| json!("s-1")),
                })),
                "session/set_config_option" | "_kage/session/compact" => Some(json!({})),
                "session/prompt" if self.holds_prompts => None,
                _ if method.is_empty() => None,
                _ => Some(json!({})),
            };
            if let Some(result) = result {
                self.queue.lock().unwrap().extend(
                    json!({ "jsonrpc": "2.0", "id": id, "result": result })
                        .to_string()
                        .into_bytes(),
                );
                self.queue.lock().unwrap().push_back(b'\n');
            }
        }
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
        _buf: &'a mut [u8],
    ) -> Pin<Box<dyn Future<Output = std::io::Result<usize>> + Send + 'a>> {
        Box::pin(async { Ok(0) })
    }

    fn exited(&self) -> Pin<Box<dyn Future<Output = Option<i32>> + Send>> {
        let mut receiver = self.exit.clone();
        Box::pin(async move {
            let _ = receiver.changed().await;
            *receiver.borrow()
        })
    }
}

struct FakeSandbox {
    report: Mutex<Option<CapabilityReport>>,
    probe_fails: Mutex<bool>,
    /// Whether the agents launched from now on leave prompts unanswered.
    holds_prompts: Mutex<bool>,
    /// The paths each delete as the guest was asked for.
    removed_as_guest: Mutex<Vec<Vec<std::path::PathBuf>>>,
    /// Directories a delete as the guest makes writable again, standing in
    /// for files a guest's root wrote.
    guest_owned: Mutex<Vec<std::path::PathBuf>>,
    launched: Mutex<Vec<SandboxLaunch>>,
    agents: Mutex<Vec<QuietControls>>,
    orphans: Mutex<Vec<Orphan>>,
    removed: Mutex<Vec<String>>,
}

impl FakeSandbox {
    fn new(report: Option<CapabilityReport>, orphans: Vec<Orphan>) -> Arc<Self> {
        Arc::new(Self {
            report: Mutex::new(report),
            probe_fails: Mutex::new(false),
            holds_prompts: Mutex::new(false),
            removed_as_guest: Mutex::new(Vec::new()),
            guest_owned: Mutex::new(Vec::new()),
            launched: Mutex::new(Vec::new()),
            agents: Mutex::new(Vec::new()),
            orphans: Mutex::new(orphans),
            removed: Mutex::new(Vec::new()),
        })
    }
}

impl SandboxPool for FakeSandbox {
    fn probe(
        &self,
    ) -> Pin<Box<dyn Future<Output = Result<CapabilityReport, SandboxUnavailableError>> + Send + '_>>
    {
        if *self.probe_fails.lock().unwrap() {
            return Box::pin(async move {
                Err(SandboxUnavailableError {
                    backend: SandboxBackend::Bailey,
                    reasons: vec!["broken".to_owned()],
                })
            });
        }
        let report = self
            .report
            .lock()
            .unwrap()
            .clone()
            .unwrap_or(CapabilityReport {
                backend: SandboxBackend::Bailey,
                gaps: Vec::new(),
                notes: Vec::new(),
                kage_providers: KageProviders::default(),
            });
        Box::pin(async move { Ok(report) })
    }

    fn launch(
        self: Arc<Self>,
        launch: SandboxLaunch,
    ) -> Pin<Box<dyn Future<Output = Result<RunningBox, SandboxLaunchError>> + Send>> {
        Box::pin(async move {
            let (agent, controls) = QuietAgent::new(*self.holds_prompts.lock().unwrap());
            self.agents.lock().unwrap().push(controls.clone());
            self.launched.lock().unwrap().push(launch.clone());
            let project_path = launch.project_path.clone();
            Ok(RunningBox {
                process: agent,
                to_host_path: Arc::new(move |path: &str| {
                    paths::host_path_under("/workspace", &project_path, path)
                }),
                stop: Arc::new(move || {
                    controls.end();
                    Box::pin(async { false }) as Pin<Box<dyn Future<Output = bool> + Send>>
                }),
            })
        })
    }

    fn list_orphans(
        &self,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<Orphan>, SandboxLaunchError>> + Send + '_>> {
        Box::pin(async { Ok(self.orphans.lock().unwrap().clone()) })
    }

    fn remove_orphans<'a>(
        &'a self,
        names: &'a [String],
    ) -> Pin<Box<dyn Future<Output = usize> + Send + 'a>> {
        Box::pin(async move {
            self.removed.lock().unwrap().extend(names.iter().cloned());
            names.len()
        })
    }

    fn remove_as_guest<'a>(
        &'a self,
        paths: &'a [std::path::PathBuf],
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + 'a>> {
        use std::os::unix::fs::PermissionsExt;
        self.removed_as_guest.lock().unwrap().push(paths.to_vec());
        for dir in self.guest_owned.lock().unwrap().drain(..) {
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        // As the real guest does: each path is left, empty.
        for path in paths {
            for entry in std::fs::read_dir(path).into_iter().flatten().flatten() {
                let inside = entry.path();
                if inside.is_dir() {
                    std::fs::remove_dir_all(&inside).unwrap();
                } else {
                    std::fs::remove_file(&inside).unwrap();
                }
            }
        }
        Box::pin(async { Ok(()) })
    }
}

/// A thread factory that answers silently, recording what it made.
struct FakeThreads {
    created: Mutex<Vec<String>>,
    closed: Arc<Mutex<Vec<EndReason>>>,
    /// Replies and uploads posted into any thread, in order.
    posted: Arc<Mutex<Vec<SessionEvent>>>,
    next: Mutex<u32>,
}

impl ThreadFactory for FakeThreads {
    fn create(self: Arc<Self>, _message: IncomingMessage, name: String) -> MadeThread {
        Box::pin(async move {
            self.created.lock().unwrap().push(name);
            let id = format!("thread-{}", *self.next.lock().unwrap());
            *self.next.lock().unwrap() += 1;
            Ok(CreatedThread {
                id,
                view: self.quiet_view(),
            })
        })
    }

    fn open(self: Arc<Self>, name: String, _opener: String) -> MadeThread {
        Box::pin(async move {
            self.created.lock().unwrap().push(name);
            let id = format!("thread-{}", *self.next.lock().unwrap());
            *self.next.lock().unwrap() += 1;
            Ok(CreatedThread {
                id,
                view: self.quiet_view(),
            })
        })
    }

    fn port_for(self: Arc<Self>, _thread_id: String) -> FoundView {
        Box::pin(async move {
            Some(Arc::new(QuietView {
                closed: Arc::clone(&self.closed),
                posted: Arc::clone(&self.posted),
            }) as Arc<dyn SessionView>)
        })
    }

    fn release(&self, _thread_id: &str) {}
}

impl FakeThreads {
    fn quiet_view(&self) -> Arc<QuietView> {
        Arc::new(QuietView {
            closed: Arc::clone(&self.closed),
            posted: Arc::clone(&self.posted),
        })
    }
}

/// A view that records that its session ended, and what was posted to it.
struct QuietView {
    closed: Arc<Mutex<Vec<EndReason>>>,
    posted: Arc<Mutex<Vec<SessionEvent>>>,
}

impl SessionView for QuietView {
    fn observe<'a>(
        &'a self,
        event: &'a SessionEvent,
    ) -> Pin<Box<dyn Future<Output = Result<(), ViewError>> + Send + 'a>> {
        Box::pin(async move {
            match event {
                SessionEvent::Close { reason } => self.closed.lock().unwrap().push(*reason),
                SessionEvent::Reply { .. } | SessionEvent::Upload { .. } => {
                    self.posted.lock().unwrap().push(event.clone());
                }
                _ => {}
            }
            Ok(())
        })
    }
}

fn config_with(overrides: &serde_json::Value) -> Config {
    let mut base = json!({
        "chat": {
            "token": "a.token.value",
            "channelId": "chan",
            "allowedUserIds": [OWNER],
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
    validate_config(&base).expect("the test configuration is accepted")
}

fn raw(content: &str) -> RawMessage {
    RawMessage {
        id: "m1".to_owned(),
        author_id: OWNER.to_owned(),
        author_name: Some("amelia".to_owned()),
        author_is_bot: false,
        channel_id: "chan".to_owned(),
        parent_channel_id: None,
        content: content.to_owned(),
        attachments: Vec::new(),
    }
}

fn raw_with(content: &str, id: &str, author_id: &str) -> RawMessage {
    let mut sent = raw(content);
    sent.id = id.to_owned();
    sent.author_id = author_id.to_owned();
    sent
}

struct Harness {
    daemon: Daemon,
    threads: Arc<FakeThreads>,
    sandbox: Arc<FakeSandbox>,
    replies: Arc<Mutex<Vec<(String, Answer)>>>,
    /// Files posted to the channel: the name, the bytes, and the caption.
    files: PostedFiles,
    lines: Arc<Mutex<Vec<(LogLevel, String)>>>,
    /// The configuration in force, so a test can change it the way a change
    /// to the file does.
    config: LiveConfig,
    root: tempfile::TempDir,
}

impl Harness {
    /// Everything the daemon answered, run together.
    fn said(&self) -> String {
        self.replies
            .lock()
            .unwrap()
            .iter()
            .map(|(_, answer)| answer.clone().words())
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Every card the daemon answered with, in the order they were given.
    fn cards(&self) -> Vec<Card> {
        self.replies
            .lock()
            .unwrap()
            .iter()
            .filter_map(|(_, answer)| match answer {
                Answer::Text(_) => None,
                Answer::Card(card) => Some(card.clone()),
            })
            .collect()
    }

    /// Where each answer was aimed, in the order they were given.
    fn replied_in(&self) -> Vec<String> {
        self.replies
            .lock()
            .unwrap()
            .iter()
            .map(|(channel, _)| channel.clone())
            .collect()
    }
}

/// Builds the storage plan a daemon test runs with, from its temporary root.
type PlanFor = Arc<dyn Fn(&std::path::Path) -> Arc<Plan> + Send + Sync>;

struct DaemonCase {
    settings: Option<serde_json::Value>,
    storage: Option<PlanFor>,
    power_off: Option<super::PowerOff>,
    describe_usage: Option<super::DescribeUsage>,
    draw_image: Option<DrawImage>,
    speak_text: Option<SpeakText>,
    refresh_models: Option<super::RefreshModels>,
    report: Option<CapabilityReport>,
    orphans: Vec<Orphan>,
    start: bool,
    memory: Option<Arc<MemoryStore>>,
    catalog: Option<Catalog>,
    restart: Option<super::maintenance::Restarter>,
}

impl Default for DaemonCase {
    fn default() -> Self {
        Self {
            settings: None,
            storage: None,
            power_off: None,
            describe_usage: None,
            draw_image: None,
            speak_text: None,
            refresh_models: None,
            report: None,
            orphans: Vec::new(),
            start: true,
            memory: None,
            catalog: None,
            restart: None,
        }
    }
}

#[expect(
    clippy::too_many_lines,
    reason = "one fixture wires every injected transport the daemon needs"
)]
async fn with_daemon(
    case: DaemonCase,
    run: impl FnOnce(&Harness) -> Pin<Box<dyn Future<Output = ()> + '_>>,
) {
    let root = tempfile::tempdir().expect("a temp directory");
    let mut settings = json!({
        "projectRoot": root.path().join("projects").display().to_string(),
        "stateDir": root.path().join("state").display().to_string(),
    });
    if let Some(overrides) = case.settings.as_ref().and_then(|value| value.as_object()) {
        for (key, value) in overrides {
            settings[key.as_str()] = value.clone();
        }
    }
    let config = config_with(&settings);
    let threads = Arc::new(FakeThreads {
        created: Mutex::new(Vec::new()),
        closed: Arc::new(Mutex::new(Vec::new())),
        posted: Arc::new(Mutex::new(Vec::new())),
        next: Mutex::new(1),
    });
    let sandbox = FakeSandbox::new(case.report.clone(), case.orphans.clone());
    let replies = Arc::new(Mutex::new(Vec::new()));
    let files = Arc::new(Mutex::new(Vec::new()));
    let lines = Arc::new(Mutex::new(Vec::new()));

    let storage = case.storage.as_ref().map_or_else(
        || Arc::new(Plan::for_host(&config)),
        |build| build(root.path()),
    );
    let config = LiveConfig::new(config);
    let daemon = Daemon::new(DaemonOptions {
        config: config.clone(),
        deployment: "deployment-under-test".to_owned(),
        storage,
        sandbox: Arc::clone(&sandbox) as Arc<dyn SandboxPool>,
        threads: Arc::clone(&threads) as Arc<dyn ThreadFactory>,
        describe_images: None,
        log: {
            let lines = Arc::clone(&lines);
            Logger::new(
                LogFields::new(),
                Arc::new(move |level, line| {
                    lines.lock().unwrap().push((level, line.to_owned()));
                }),
            )
        },
        reply_in_channel: {
            let replies = Arc::clone(&replies);
            Arc::new(move |message: IncomingMessage, answer: Answer| {
                let replies = Arc::clone(&replies);
                Box::pin(async move {
                    replies.lock().unwrap().push((message.channel_id, answer));
                })
            })
        },
        reply_with_file: {
            let files = Arc::clone(&files);
            Arc::new(
                move |_message: IncomingMessage, name: String, bytes: Vec<u8>, caption: String| {
                    let files = Arc::clone(&files);
                    Box::pin(async move {
                        files.lock().unwrap().push((name, bytes, caption));
                        true
                    })
                },
            )
        },
        draw_image: case.draw_image.clone(),
        speak_text: case.speak_text.clone(),
        fetch_linked: None,
        memory: case.memory.clone().map(Memory::Local),
        power_off: case.power_off.clone(),
        describe_usage: case.describe_usage.clone(),
        refresh_models: case.refresh_models.clone(),
        public_url: None,
        catalog: case.catalog.clone().unwrap_or_default(),
        delegate_base_url: None,
        operator_ids: None,
        unavailable: None,
        spent_accounts: SpentAccounts::default(),
        provider429: crate::provider::usage::Provider429Counter::default(),
        restart: case.restart.clone(),
        chat_budget: Arc::new(ChatBudget::new(
            &config
                .get()
                .chat
                .as_ref()
                .map_or_else(RequestBudgetConfig::default, |chat| {
                    chat.request_budget.clone()
                }),
        )),
        node_name: None,
    });

    let harness = Harness {
        daemon,
        threads,
        sandbox,
        replies,
        files,
        lines,
        config: config.clone(),
        root,
    };

    if case.start {
        harness.daemon.start(None).await.expect("the daemon starts");
    }

    run(&harness).await;

    harness.daemon.shutdown().await;
}

fn created(threads: &FakeThreads) -> Vec<String> {
    threads.created.lock().unwrap().clone()
}

#[tokio::test]
async fn starting_reports_the_configuration_with_no_secret_in_it() {
    with_daemon(DaemonCase::default(), |harness| {
        Box::pin(async move {
            let logged = harness
                .lines
                .lock()
                .unwrap()
                .iter()
                .map(|(_, line)| line.clone())
                .collect::<Vec<_>>()
                .join("\n");

            assert!(harness.daemon.is_accepting());
            assert!(logged.contains("effective configuration"));
            assert!(!logged.contains("a.token.value"));
            assert!(logged.contains("[redacted]"));
        })
    })
    .await;
}

/// A crashed daemon must not leave agents running against a project.
#[tokio::test]
async fn nothing_is_acted_on_before_startup_has_finished() {
    with_daemon(
        DaemonCase {
            start: false,
            ..Default::default()
        },
        |harness| {
            Box::pin(async move {
                harness
                    .daemon
                    .handle(raw("go"), InboundDecision::Start)
                    .await;

                assert!(created(&harness.threads).is_empty());
                assert_eq!(
                    harness
                        .daemon
                        .run_command(&SlashCommand {
                            thread_id: Some("thread-1".to_owned()),
                            user_id: OWNER.to_owned(),
                            user_name: "amelia".to_owned(),
                            content: "!status".to_owned(),
                        })
                        .await,
                    "the daemon is still starting up"
                );
            })
        },
    )
    .await;
}

#[tokio::test]
async fn a_message_in_the_channel_starts_a_session_in_a_thread() {
    with_daemon(DaemonCase::default(), |harness| {
        Box::pin(async move {
            harness
                .daemon
                .handle(raw("fix the parser"), InboundDecision::Start)
                .await;

            assert_eq!(created(&harness.threads), ["fix the parser"]);
            assert_eq!(harness.daemon.sessions().sessions().len(), 1);
        })
    })
    .await;
}

/// The channel is where people talk; an aside there is not work to start.
#[tokio::test]
async fn an_aside_in_the_channel_starts_nothing_and_says_nothing() {
    with_daemon(DaemonCase::default(), |harness| {
        Box::pin(async move {
            harness
                .daemon
                .handle(raw("!!! anyone around?"), InboundDecision::Start)
                .await;

            assert!(created(&harness.threads).is_empty());
            assert!(harness.replies.lock().unwrap().is_empty());
        })
    })
    .await;
}

/// Opening a thread and a sandbox to print a list is not an answer.
#[tokio::test]
async fn help_in_the_channel_is_answered_without_starting_anything() {
    with_daemon(DaemonCase::default(), |harness| {
        Box::pin(async move {
            harness
                .daemon
                .handle(raw("!help"), InboundDecision::Start)
                .await;

            assert!(created(&harness.threads).is_empty());
            assert!(
                harness.replies.lock().unwrap()[0]
                    .1
                    .clone()
                    .words()
                    .contains("!steer")
            );
        })
    })
    .await;
}

#[tokio::test]
async fn a_command_needing_a_session_is_left_alone_in_the_channel() {
    with_daemon(DaemonCase::default(), |harness| {
        Box::pin(async move {
            harness
                .daemon
                .handle(raw("!ls src"), InboundDecision::Start)
                .await;
            harness
                .daemon
                .handle(
                    raw_with("!somebodyelses thing", "m2", OWNER),
                    InboundDecision::Start,
                )
                .await;

            assert!(created(&harness.threads).is_empty());
            assert!(harness.replies.lock().unwrap().is_empty());
        })
    })
    .await;
}

/// What a file posted to the channel is, as a test reads it: its name, its
/// bytes, and its caption.
type PostedFiles = Arc<Mutex<Vec<(String, Vec<u8>, String)>>>;

/// What a draw was asked for, and the drawer that answers it.
type Drawing = (Arc<Mutex<Vec<(String, String)>>>, DrawImage);

/// A PNG's signature, so a posted picture is bytes a channel shows.
const PNG: &[u8] = &[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0, 0, 0, 0];

/// Draws a fixed picture, recording what it was asked for.
fn drawing() -> Drawing {
    let asked = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&asked);
    let draw: DrawImage = Arc::new(move |endpoint: ImageEndpoint, prompt: String| {
        seen.lock().unwrap().push((endpoint.model.clone(), prompt));
        Box::pin(async move {
            Ok(Drawn {
                bytes: PNG.to_vec(),
                revised_prompt: None,
            }) as Result<Drawn, String>
        }) as Pin<Box<dyn Future<Output = Result<Drawn, String>> + Send>>
    });
    (asked, draw)
}

/// An image generation is drawn, not started: one request to the provider's
/// images endpoint, and the bytes posted to the channel as an upload.
fn image_case(image_gen: &str, draw: Option<DrawImage>) -> DaemonCase {
    DaemonCase {
        settings: Some(json!({
            "agent": {
                "provider": "anthropic",
                "providers": {
                    "anthropic": { "credentialName": "ANTHROPIC_API_KEY", "credential": "secret" },
                    "acme": {
                        "credentialName": "ACME_KEY",
                        "credential": "other",
                        "baseUrl": "https://images.example/v1",
                    },
                },
                "imageGen": image_gen,
            },
        })),
        draw_image: draw,
        ..Default::default()
    }
}

#[tokio::test]
async fn an_image_generation_in_the_channel_draws_and_posts_it() {
    let (asked, draw) = drawing();
    with_daemon(image_case("acme/pic:max", Some(draw)), |harness| {
        Box::pin(async move {
            harness
                .daemon
                .handle(raw("!gen-image a lighthouse"), InboundDecision::Start)
                .await;

            // No thread and no sandbox: a picture is one call.
            assert!(created(&harness.threads).is_empty());
            assert!(harness.sandbox.launched.lock().unwrap().is_empty());

            assert_eq!(
                asked.lock().unwrap().as_slice(),
                [("pic:max".to_owned(), "a lighthouse".to_owned())]
            );
            let files = harness.files.lock().unwrap();
            let (name, bytes, caption) = files.first().expect("a picture was posted");
            assert_eq!(name, "image.png");
            assert_eq!(bytes, PNG);
            assert!(caption.contains("pic:max"), "{caption}");
            assert!(harness.replies.lock().unwrap().is_empty());
        })
    })
    .await;
}

/// An effort asked for in the channel reaches the request too, as part of the
/// model id.
#[tokio::test]
async fn an_image_generation_in_the_channel_passes_the_effort_it_was_asked_for() {
    let (asked, draw) = drawing();
    with_daemon(image_case("acme/pic", Some(draw)), |harness| {
        Box::pin(async move {
            harness
                .daemon
                .handle(
                    raw("!gen-image --effort xhigh a lighthouse"),
                    InboundDecision::Start,
                )
                .await;

            assert_eq!(
                asked.lock().unwrap().as_slice(),
                [("pic:xhigh".to_owned(), "a lighthouse".to_owned())]
            );
            assert_eq!(harness.files.lock().unwrap().len(), 1);
        })
    })
    .await;
}

/// An effort nothing would understand is refused in the channel it was asked
/// in, rather than drawn at the default.
#[tokio::test]
async fn an_unknown_effort_in_the_channel_is_refused() {
    let (asked, draw) = drawing();
    with_daemon(image_case("acme/pic", Some(draw)), |harness| {
        Box::pin(async move {
            harness
                .daemon
                .handle(
                    raw("!gen-image --effort extreme a lighthouse"),
                    InboundDecision::Start,
                )
                .await;

            assert!(
                harness.said().contains("is not an effort"),
                "{}",
                harness.said()
            );
            assert!(asked.lock().unwrap().is_empty(), "nothing is drawn");
            assert!(harness.files.lock().unwrap().is_empty());
        })
    })
    .await;
}

/// A slash command's effort arrives as the same flag, and lands the same way.
#[tokio::test]
async fn a_slash_image_generation_passes_its_effort() {
    let (asked, draw) = drawing();
    with_daemon(image_case("acme/pic", Some(draw)), |harness| {
        Box::pin(async move {
            let answer = harness
                .daemon
                .run_command(&SlashCommand {
                    thread_id: None,
                    user_id: OWNER.to_owned(),
                    user_name: "amelia".to_owned(),
                    content: "!gen-image --effort low a lighthouse".to_owned(),
                })
                .await;

            assert!(answer.contains("the picture is in the channel"), "{answer}");
            assert_eq!(
                asked.lock().unwrap().as_slice(),
                [("pic:low".to_owned(), "a lighthouse".to_owned())]
            );
        })
    })
    .await;
}

/// Nothing is configured to draw with, and the command says so rather than
/// drawing with whatever the provider defaults to.
#[tokio::test]
async fn an_image_generation_in_the_channel_without_a_configured_model_says_so() {
    let (asked, draw) = drawing();
    with_daemon(
        DaemonCase {
            draw_image: Some(draw),
            ..Default::default()
        },
        |harness| {
            Box::pin(async move {
                harness
                    .daemon
                    .handle(raw("!gen-image a lighthouse"), InboundDecision::Start)
                    .await;

                assert!(created(&harness.threads).is_empty());
                assert!(harness.said().contains("no image model is configured"));
                assert!(asked.lock().unwrap().is_empty(), "nothing is drawn");
                assert!(harness.files.lock().unwrap().is_empty());
            })
        },
    )
    .await;
}

/// A provider with nowhere to send the call is refused before anything is
/// attempted against an empty URL.
#[tokio::test]
async fn an_image_generation_on_a_provider_without_an_endpoint_is_refused() {
    let (asked, draw) = drawing();
    with_daemon(
        DaemonCase {
            settings: Some(json!({
                "agent": {
                    "provider": "anthropic",
                    "providers": {
                        "anthropic": { "credential": "secret" },
                        "pictures": { "credential": "k" },
                    },
                    "imageGen": "pictures/pic",
                },
            })),
            draw_image: Some(draw),
            ..Default::default()
        },
        |harness| {
            Box::pin(async move {
                harness
                    .daemon
                    .handle(raw("!gen-image a lighthouse"), InboundDecision::Start)
                    .await;

                assert!(harness.said().contains("no endpoint is configured"));
                assert!(asked.lock().unwrap().is_empty(), "nothing is drawn");
            })
        },
    )
    .await;
}

/// A host that cannot draw says so rather than failing silently.
#[tokio::test]
async fn an_image_generation_on_a_host_that_cannot_draw_says_so() {
    with_daemon(image_case("acme/pic", None), |harness| {
        Box::pin(async move {
            harness
                .daemon
                .handle(raw("!gen-image a lighthouse"), InboundDecision::Start)
                .await;

            assert!(harness.said().contains("no way to draw"));
            assert!(harness.files.lock().unwrap().is_empty());
        })
    })
    .await;
}

/// A server that refuses is reported in the channel it was asked in, in its
/// own words.
#[tokio::test]
async fn a_refusal_to_draw_is_said_in_the_channel_where_it_was_asked() {
    with_daemon(
        DaemonCase {
            settings: Some(json!({
                "agent": {
                    "provider": "pictures",
                    "providers": {
                        "pictures": {
                            "credential": "k",
                            "baseUrl": "https://images.example/v1",
                        },
                    },
                    "imageGen": "pic",
                },
            })),
            draw_image: Some(Arc::new(|_: ImageEndpoint, _: String| {
                Box::pin(async move {
                    Err("pictures refused to draw it: no credit left".to_owned())
                        as Result<Drawn, String>
                }) as Pin<Box<dyn Future<Output = Result<Drawn, String>> + Send>>
            })),
            ..Default::default()
        },
        |harness| {
            Box::pin(async move {
                harness
                    .daemon
                    .handle(raw("!gen-image a lighthouse"), InboundDecision::Start)
                    .await;

                assert!(
                    harness.said().contains("no credit left"),
                    "{}",
                    harness.said()
                );
                assert!(harness.files.lock().unwrap().is_empty());
            })
        },
    )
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

/// A speech generation is read, not started: one request to the provider's
/// speech endpoint, and the bytes posted to the channel as an upload.
fn speech_case(speech_gen: &str, speak: Option<SpeakText>) -> DaemonCase {
    DaemonCase {
        settings: Some(json!({
            "agent": {
                "provider": "anthropic",
                "providers": {
                    "anthropic": { "credentialName": "ANTHROPIC_API_KEY", "credential": "secret" },
                    "gateway": {
                        "credentialName": "GATEWAY_KEY",
                        "credential": "other",
                        "baseUrl": "https://speech.example/v1",
                    },
                },
                "speechGen": speech_gen,
            },
        })),
        speak_text: speak,
        ..Default::default()
    }
}

#[tokio::test]
async fn a_speech_generation_in_the_channel_reads_and_posts_it() {
    let (asked, speak) = speaking();
    with_daemon(speech_case("gateway/tts", Some(speak)), |harness| {
        Box::pin(async move {
            harness
                .daemon
                .handle(
                    raw("!gen-speech --voice alloy hello there"),
                    InboundDecision::Start,
                )
                .await;

            // No thread and no sandbox: a clip is one call.
            assert!(created(&harness.threads).is_empty());
            assert!(harness.sandbox.launched.lock().unwrap().is_empty());

            assert_eq!(
                asked.lock().unwrap().as_slice(),
                [(
                    "tts".to_owned(),
                    "hello there".to_owned(),
                    Some("alloy".to_owned()),
                    None
                )]
            );
            let files = harness.files.lock().unwrap();
            let (name, bytes, caption) = files.first().expect("a clip was posted");
            assert_eq!(name, "clip.mp3");
            assert_eq!(bytes, READ_MP3);
            assert!(caption.starts_with("generated a clip, "), "{caption}");
            assert!(harness.replies.lock().unwrap().is_empty());
        })
    })
    .await;
}

/// Nothing is configured to read with, and the command says so rather than
/// reading with whatever the provider defaults to.
#[tokio::test]
async fn a_speech_generation_in_the_channel_without_a_configured_model_says_so() {
    let (asked, speak) = speaking();
    with_daemon(
        DaemonCase {
            speak_text: Some(speak),
            ..Default::default()
        },
        |harness| {
            Box::pin(async move {
                harness
                    .daemon
                    .handle(raw("!gen-speech hello there"), InboundDecision::Start)
                    .await;

                assert!(created(&harness.threads).is_empty());
                assert!(
                    harness
                        .said()
                        .contains("set `agent.speechGen` to a speech model"),
                    "{}",
                    harness.said()
                );
                assert!(asked.lock().unwrap().is_empty(), "nothing is read");
                assert!(harness.files.lock().unwrap().is_empty());
            })
        },
    )
    .await;
}

/// A host that cannot read says so rather than failing silently.
#[tokio::test]
async fn a_speech_generation_on_a_host_that_cannot_read_says_so() {
    with_daemon(speech_case("gateway/tts", None), |harness| {
        Box::pin(async move {
            harness
                .daemon
                .handle(raw("!gen-speech hello there"), InboundDecision::Start)
                .await;

            assert!(harness.said().contains("no way to read"));
            assert!(harness.files.lock().unwrap().is_empty());
        })
    })
    .await;
}

/// A server that refuses is reported in the channel it was asked in, in its
/// own words.
#[tokio::test]
async fn a_refusal_to_read_is_said_in_the_channel_where_it_was_asked() {
    with_daemon(
        DaemonCase {
            settings: Some(json!({
                "agent": {
                    "provider": "gateway",
                    "providers": {
                        "gateway": {
                            "credential": "k",
                            "baseUrl": "https://speech.example/v1",
                        },
                    },
                    "speechGen": "tts",
                },
            })),
            speak_text: Some(Arc::new(
                |_: SpeechEndpoint, _: String, _: Option<String>, _: Option<String>| {
                    Box::pin(async move {
                        Err("gateway refused to read it: no credit left".to_owned())
                            as Result<Spoken, String>
                    })
                        as Pin<Box<dyn Future<Output = Result<Spoken, String>> + Send>>
                },
            )),
            ..Default::default()
        },
        |harness| {
            Box::pin(async move {
                harness
                    .daemon
                    .handle(raw("!gen-speech hello there"), InboundDecision::Start)
                    .await;

                assert!(
                    harness.said().contains("no credit left"),
                    "{}",
                    harness.said()
                );
                assert!(harness.files.lock().unwrap().is_empty());
            })
        },
    )
    .await;
}

/// A slash command's voice arrives as the same flag, and lands the same way.
#[tokio::test]
async fn a_slash_speech_generation_reads_into_the_channel() {
    let (asked, speak) = speaking();
    with_daemon(speech_case("gateway/tts", Some(speak)), |harness| {
        Box::pin(async move {
            let answer = harness
                .daemon
                .run_command(&SlashCommand {
                    thread_id: None,
                    user_id: OWNER.to_owned(),
                    user_name: "amelia".to_owned(),
                    content: "!gen-speech --language en hello there".to_owned(),
                })
                .await;

            assert!(answer.contains("the clip is in the channel"), "{answer}");
            assert_eq!(
                asked.lock().unwrap().as_slice(),
                [(
                    "tts".to_owned(),
                    "hello there".to_owned(),
                    None,
                    Some("en".to_owned())
                )]
            );
            assert_eq!(harness.files.lock().unwrap().len(), 1);
        })
    })
    .await;
}

#[tokio::test]
async fn a_refusal_to_start_is_said_in_the_channel_where_it_was_asked() {
    with_daemon(DaemonCase::default(), |harness| {
        Box::pin(async move {
            harness
                .daemon
                .handle(raw("--model no-such-model go"), InboundDecision::Start)
                .await;

            let replies = harness.replies.lock().unwrap();
            assert!(
                replies[0].1.clone().words().contains("no-such-model"),
                "{:?}",
                replies[0].1.clone().words()
            );
        })
    })
    .await;
}

#[tokio::test]
async fn a_message_in_a_thread_reaches_its_session() {
    with_daemon(DaemonCase::default(), |harness| {
        Box::pin(async move {
            harness
                .daemon
                .handle(raw("go"), InboundDecision::Start)
                .await;

            let mut sent = raw("carry on");
            sent.id = "m2".to_owned();
            sent.channel_id = "thread-1".to_owned();
            sent.parent_channel_id = Some("chan".to_owned());
            harness
                .daemon
                .handle(
                    sent,
                    InboundDecision::Thread {
                        thread_id: "thread-1".to_owned(),
                    },
                )
                .await;

            assert!(harness.replies.lock().unwrap().is_empty());
        })
    })
    .await;
}

/// The agent's history outlives the sandbox, so a restart does not end it.
#[tokio::test]
async fn a_message_in_a_sleeping_thread_wakes_the_session() {
    with_daemon(DaemonCase::default(), |harness| {
        Box::pin(async move {
            harness
                .daemon
                .handle(raw("go"), InboundDecision::Start)
                .await;
            harness
                .daemon
                .sessions()
                .end_thread("thread-1", EndReason::Idle)
                .await;
            assert_eq!(harness.daemon.sessions().sessions().len(), 0);

            harness
                .daemon
                .handle(
                    raw_with("carry on", "m2", OWNER),
                    InboundDecision::Thread {
                        thread_id: "thread-1".to_owned(),
                    },
                )
                .await;

            assert_eq!(harness.daemon.sessions().sessions().len(), 1);
        })
    })
    .await;
}

#[tokio::test]
async fn a_message_in_a_thread_that_is_over_says_where_to_start_a_new_one() {
    with_daemon(DaemonCase::default(), |harness| {
        Box::pin(async move {
            harness
                .daemon
                .handle(raw("go"), InboundDecision::Start)
                .await;
            harness
                .daemon
                .sessions()
                .end_thread("thread-1", EndReason::Stopped)
                .await;

            harness
                .daemon
                .handle(
                    raw_with("hello?", "m2", OWNER),
                    InboundDecision::Thread {
                        thread_id: "thread-1".to_owned(),
                    },
                )
                .await;

            assert!(
                harness.replies.lock().unwrap()[0]
                    .1
                    .clone()
                    .words()
                    .contains("post in the channel to start a new one")
            );
        })
    })
    .await;
}

#[tokio::test]
async fn a_stopped_session_is_collected_after_retention_even_after_reloading_the_index() {
    with_daemon(
        DaemonCase {
            settings: Some(json!({ "retention": { "olderThan": "3d" } })),
            ..DaemonCase::default()
        },
        |harness| {
            Box::pin(async move {
                harness
                    .daemon
                    .handle(raw("go"), InboundDecision::Start)
                    .await;
                let session = harness.daemon.sessions().for_thread("thread-1").unwrap();
                let project = std::path::PathBuf::from(&session.project().path);
                let state =
                    std::path::Path::new(&harness.config.get().state_dir).join(session.id());
                let record_dir = crate::session::record::record_dir(&state.display().to_string());

                harness
                    .daemon
                    .sessions()
                    .end_thread("thread-1", EndReason::Stopped)
                    .await;
                harness.daemon.registry.lock().unwrap().load();

                assert!(!harness.daemon.sessions().can_resume("thread-1"));
                assert!(harness.daemon.sessions().resumable().is_empty());
                assert_eq!(harness.daemon.collect_cold().await.collected, 0);
                assert!(project.exists());
                assert!(state.exists());

                let mut record = harness
                    .daemon
                    .registry
                    .lock()
                    .unwrap()
                    .get("thread-1")
                    .expect("stopped session stays indexed for retention")
                    .clone();
                let old = std::time::SystemTime::now() - Duration::from_hours(96);
                record.updated_at = i64::try_from(
                    old.duration_since(std::time::UNIX_EPOCH)
                        .unwrap()
                        .as_millis(),
                )
                .unwrap();
                harness.daemon.registry.lock().unwrap().remember(record);
                let transcript =
                    crate::session::record::transcript_path(&state.display().to_string());
                std::fs::File::open(transcript)
                    .unwrap()
                    .set_times(std::fs::FileTimes::new().set_modified(old))
                    .unwrap();

                assert_eq!(harness.daemon.collect_cold().await.collected, 1);
                assert!(!state.exists());
                assert!(!std::path::Path::new(&record_dir).exists());
                assert!(!project.exists());
                assert!(
                    harness
                        .daemon
                        .registry
                        .lock()
                        .unwrap()
                        .get("thread-1")
                        .is_none()
                );
            })
        },
    )
    .await;
}

#[tokio::test]
async fn a_thread_archived_from_outside_ends_its_session() {
    with_daemon(DaemonCase::default(), |harness| {
        Box::pin(async move {
            harness
                .daemon
                .handle(raw("go"), InboundDecision::Start)
                .await;

            harness.daemon.thread_closed("thread-1").await;

            assert_eq!(harness.daemon.sessions().sessions().len(), 0);
        })
    })
    .await;
}

/// Whoever starts a thread owns it, and owning a thread is no reason to be
/// able to turn the computer off. The only list that counts is the daemon's
/// own.
#[tokio::test]
async fn nobody_powers_off_the_host_unless_the_daemons_own_list_says_so() {
    with_daemon(DaemonCase::default(), |harness| {
        Box::pin(async move {
            harness
                .daemon
                .handle(raw("!shutdown"), InboundDecision::Start)
                .await;

            assert!(
                harness.replies.lock().unwrap()[0]
                    .1
                    .clone()
                    .words()
                    .contains("nobody may power off this host")
            );
            assert!(created(&harness.threads).is_empty());
        })
    })
    .await;
}

#[tokio::test]
async fn an_account_not_on_the_shutdown_list_is_refused() {
    with_daemon(
        DaemonCase {
            settings: Some(json!({ "shutdown": { "allowedUserIds": [OWNER] } })),
            ..Default::default()
        },
        |harness| {
            Box::pin(async move {
                harness
                    .daemon
                    .handle(raw_with("!shutdown", "m1", "999"), InboundDecision::Start)
                    .await;

                assert!(
                    harness.replies.lock().unwrap()[0]
                        .1
                        .clone()
                        .words()
                        .contains("not on the list")
                );
            })
        },
    )
    .await;
}

#[tokio::test]
async fn an_account_on_the_list_powers_the_host_off() {
    with_daemon(
        DaemonCase {
            settings: Some(json!({ "shutdown": { "allowedUserIds": [OWNER] } })),
            power_off: Some(Arc::new(|| {
                Box::pin(async { None::<String> })
                    as Pin<Box<dyn Future<Output = Option<String>> + Send>>
            })),
            ..Default::default()
        },
        |harness| {
            Box::pin(async move {
                harness
                    .daemon
                    .handle(raw("!shutdown"), InboundDecision::Start)
                    .await;

                assert!(
                    harness.replies.lock().unwrap()[0]
                        .1
                        .clone()
                        .words()
                        .contains("powering off now")
                );
                let logged = harness
                    .lines
                    .lock()
                    .unwrap()
                    .iter()
                    .map(|(_, line)| line.clone())
                    .collect::<Vec<_>>()
                    .join("\n");
                assert!(logged.contains("powering off on request"));
            })
        },
    )
    .await;
}

#[tokio::test]
async fn a_power_off_that_fails_says_what_went_wrong() {
    with_daemon(
        DaemonCase {
            settings: Some(json!({ "shutdown": { "allowedUserIds": [OWNER] } })),
            power_off: Some(Arc::new(|| {
                Box::pin(async { Some("systemctl refused".to_owned()) })
                    as Pin<Box<dyn Future<Output = Option<String>> + Send>>
            })),
            ..Default::default()
        },
        |harness| {
            Box::pin(async move {
                harness
                    .daemon
                    .handle(raw("!shutdown"), InboundDecision::Start)
                    .await;

                assert!(
                    harness.replies.lock().unwrap()[0]
                        .1
                        .clone()
                        .words()
                        .contains("systemctl refused")
                );
            })
        },
    )
    .await;
}

/// Shutting down from inside a thread must not be a way around the list.
#[tokio::test]
async fn the_shutdown_list_governs_the_slash_command_too() {
    with_daemon(
        DaemonCase {
            settings: Some(json!({ "shutdown": { "allowedUserIds": [OWNER] } })),
            ..Default::default()
        },
        |harness| {
            Box::pin(async move {
                let answer = harness
                    .daemon
                    .run_command(&SlashCommand {
                        thread_id: Some("thread-1".to_owned()),
                        user_id: "999".to_owned(),
                        user_name: "somebody".to_owned(),
                        content: "!shutdown".to_owned(),
                    })
                    .await;

                assert!(answer.contains("not on the list"));
            })
        },
    )
    .await;
}

#[tokio::test]
async fn a_slash_command_runs_the_same_command_a_message_would() {
    with_daemon(DaemonCase::default(), |harness| {
        Box::pin(async move {
            harness
                .daemon
                .handle(raw("go"), InboundDecision::Start)
                .await;

            let answer = harness
                .daemon
                .run_command(&SlashCommand {
                    thread_id: Some("thread-1".to_owned()),
                    user_id: OWNER.to_owned(),
                    user_name: "amelia".to_owned(),
                    content: "!status".to_owned(),
                })
                .await;

            assert_eq!(answer, "ran !status");
        })
    })
    .await;
}

/// A help listing wants to go back to whoever asked, not into the channel.
#[tokio::test]
async fn a_slash_command_that_needs_no_session_answers_the_caller_directly() {
    with_daemon(DaemonCase::default(), |harness| {
        Box::pin(async move {
            let answer = harness
                .daemon
                .run_command(&SlashCommand {
                    thread_id: None,
                    user_id: OWNER.to_owned(),
                    user_name: "amelia".to_owned(),
                    content: "!help".to_owned(),
                })
                .await;

            assert!(answer.contains("!steer"));
            assert!(harness.replies.lock().unwrap().is_empty());
        })
    })
    .await;
}

#[tokio::test]
async fn a_slash_command_outside_a_thread_says_where_to_use_it() {
    with_daemon(DaemonCase::default(), |harness| {
        Box::pin(async move {
            let answer = harness
                .daemon
                .run_command(&SlashCommand {
                    thread_id: None,
                    user_id: OWNER.to_owned(),
                    user_name: "amelia".to_owned(),
                    content: "!ls".to_owned(),
                })
                .await;

            assert!(answer.contains("post in the channel to start one"));
        })
    })
    .await;
}

/// `/gen-image` is the exception to the thread rule: a picture needs no
/// session, so it is drawn and posted to the channel wherever it was typed.
#[tokio::test]
async fn a_slash_image_generation_outside_a_thread_draws_and_posts_it() {
    let (asked, draw) = drawing();
    with_daemon(image_case("acme/pic:max", Some(draw)), |harness| {
        Box::pin(async move {
            let answer = harness
                .daemon
                .run_command(&SlashCommand {
                    thread_id: None,
                    user_id: OWNER.to_owned(),
                    user_name: "amelia".to_owned(),
                    content: "!gen-image a lighthouse".to_owned(),
                })
                .await;

            assert!(answer.contains("the picture is in the channel"), "{answer}");
            assert!(created(&harness.threads).is_empty());
            assert_eq!(
                asked.lock().unwrap().as_slice(),
                [("pic:max".to_owned(), "a lighthouse".to_owned())]
            );
            assert_eq!(harness.files.lock().unwrap().len(), 1);
        })
    })
    .await;
}

/// A prompt with nothing in it draws nothing, and says what to type.
#[tokio::test]
async fn a_slash_image_generation_without_a_prompt_says_what_to_type() {
    let (asked, draw) = drawing();
    with_daemon(image_case("acme/pic:max", Some(draw)), |harness| {
        Box::pin(async move {
            let answer = harness
                .daemon
                .run_command(&SlashCommand {
                    thread_id: None,
                    user_id: OWNER.to_owned(),
                    user_name: "amelia".to_owned(),
                    content: "!gen-image".to_owned(),
                })
                .await;

            assert!(answer.contains("say what to generate"), "{answer}");
            assert!(created(&harness.threads).is_empty());
            assert!(asked.lock().unwrap().is_empty(), "nothing is drawn");
        })
    })
    .await;
}

#[tokio::test]
async fn a_slash_command_in_a_sleeping_thread_says_to_wake_it_first() {
    with_daemon(DaemonCase::default(), |harness| {
        Box::pin(async move {
            harness
                .daemon
                .handle(raw("go"), InboundDecision::Start)
                .await;
            harness
                .daemon
                .sessions()
                .end_thread("thread-1", EndReason::Idle)
                .await;

            let answer = harness
                .daemon
                .run_command(&SlashCommand {
                    thread_id: Some("thread-1".to_owned()),
                    user_id: OWNER.to_owned(),
                    user_name: "amelia".to_owned(),
                    content: "!ls".to_owned(),
                })
                .await;

            assert!(answer.contains("post a message in it to wake the session"));
        })
    })
    .await;
}

#[tokio::test]
async fn shutting_down_ends_every_session_and_stops_accepting() {
    with_daemon(DaemonCase::default(), |harness| {
        Box::pin(async move {
            harness
                .daemon
                .handle(raw("go"), InboundDecision::Start)
                .await;

            harness.daemon.shutdown().await;

            assert!(!harness.daemon.is_accepting());
            assert!(harness.daemon.sessions().sessions().is_empty());
            assert_eq!(
                *harness.threads.closed.lock().unwrap(),
                [EndReason::Shutdown]
            );
        })
    })
    .await;
}

/// Presenting a weaker boundary as a stronger one is worse than the weaker
/// boundary, because it removes the chance to decide about it.
#[test]
fn the_startup_report_always_states_what_cannot_be_enforced() {
    let lines = render_startup_report(
        &CapabilityReport {
            backend: SandboxBackend::Bailey,
            gaps: ["seccomp is unavailable".to_owned()].into_iter().collect(),
            notes: ["landlock v5".to_owned()].into_iter().collect(),
            kage_providers: KageProviders::default(),
        },
        &[],
        None,
        Role::Head,
    )
    .join("\n");

    assert!(lines.contains("sandbox backend: bailey"));
    assert!(lines.contains("landlock v5"));
    assert!(lines.contains("1 guarantee(s) cannot be enforced"));
    assert!(lines.contains("seccomp is unavailable"));
}

#[test]
fn a_backend_with_nothing_missing_says_so_plainly() {
    let lines = render_startup_report(
        &CapabilityReport {
            backend: SandboxBackend::Podman,
            gaps: Vec::new(),
            notes: Vec::new(),
            kage_providers: KageProviders::default(),
        },
        &[],
        None,
        Role::Head,
    )
    .join("\n");

    assert!(lines.contains("enforces every configured guarantee"));
}

/// Anyone who can post can run code, which is worth saying out loud.
#[test]
fn an_open_allowlist_is_reported_as_the_decision_it_is() {
    let config = config_with(&json!({
        "chat": {
            "token": "chat-token",
            "channelId": "c",
            "allowedUserIds": ["*"],
            "blockedUserIds": ["9"],
        },
    }));
    let lines = render_startup_report(
        &CapabilityReport {
            backend: SandboxBackend::Bailey,
            gaps: Vec::new(),
            notes: Vec::new(),
            kage_providers: KageProviders::default(),
        },
        &[],
        config.chat.as_ref(),
        config.role,
    )
    .join("\n");

    assert!(lines.contains("open to everyone who can post"));
    assert!(lines.contains("1 blocked"));
}

#[test]
fn startup_report_names_the_role() {
    let head = validate_config(&json!({
        "role": "head",
        "chat": { "token": "chat-token", "channelId": "c", "allowedUserIds": ["u"] },
        "agent": {
            "provider": "gateway",
            "providers": {
                "gateway": {
                    "baseUrl": "https://gateway.example/v1",
                    "models": [{ "id": "m" }],
                },
            },
        },
        "projectRoot": "/tmp/p",
        "stateDir": "/tmp/s",
    }))
    .expect("the test head configuration is accepted");
    assert_eq!(head.role, Role::Head);
    let head_lines = render_startup_report(
        &CapabilityReport {
            backend: SandboxBackend::Bailey,
            gaps: Vec::new(),
            notes: Vec::new(),
            kage_providers: KageProviders::default(),
        },
        &[],
        head.chat.as_ref(),
        head.role,
    );
    assert_eq!(head_lines.first().map(String::as_str), Some("ROLE: head"));

    let node = validate_config(&json!({
        "role": "node",
        "agent": {
            "provider": "gateway",
            "providers": {
                "gateway": {
                    "credentialName": "GATEWAY_API_KEY",
                    "credential": "provider-secret",
                    "models": [{ "id": "m" }],
                },
            },
        },
        "projectRoot": "/tmp/p",
        "stateDir": "/tmp/s",
    }))
    .expect("the test node configuration is accepted");
    assert_eq!(node.role, Role::Node);
    let node_lines = render_startup_report(
        &CapabilityReport {
            backend: SandboxBackend::Bailey,
            gaps: Vec::new(),
            notes: Vec::new(),
            kage_providers: KageProviders::default(),
        },
        &[],
        node.chat.as_ref(),
        node.role,
    );
    assert_eq!(node_lines.first().map(String::as_str), Some("ROLE: node"));

    let combined = config_with(&json!({}));
    assert_eq!(combined.role, Role::Combined);
    let combined_lines = render_startup_report(
        &CapabilityReport {
            backend: SandboxBackend::Bailey,
            gaps: Vec::new(),
            notes: Vec::new(),
            kage_providers: KageProviders::default(),
        },
        &[],
        combined.chat.as_ref(),
        combined.role,
    );
    assert_eq!(
        combined_lines.first().map(String::as_str),
        Some("ROLE: combined")
    );
}

#[test]
fn startup_report_names_budget() {
    let config = config_with(&json!({
        "chat": {
            "token": "chat-token",
            "channelId": "c",
            "allowedUserIds": ["1"],
            "requestBudget": {
                "rate": 40,
                "burst": 80,
                "startRate": 5,
            },
        },
    }));
    let lines = render_startup_report(
        &CapabilityReport {
            backend: SandboxBackend::Bailey,
            gaps: Vec::new(),
            notes: Vec::new(),
            kage_providers: KageProviders::default(),
        },
        &[],
        config.chat.as_ref(),
        config.role,
    )
    .join("\n");

    assert!(lines.contains("CHAT BUDGET: rate 40/s, burst 80, starts 5/s"));
    assert!(lines.contains("classes in release order: Post, Reaction, ActivityEdit, Typing"));
}

#[test]
fn startup_report_omits_budget_without_chat() {
    let lines = render_startup_report(
        &CapabilityReport {
            backend: SandboxBackend::Bailey,
            gaps: Vec::new(),
            notes: Vec::new(),
            kage_providers: KageProviders::default(),
        },
        &[],
        None,
        Role::Head,
    )
    .join("\n");

    assert!(!lines.contains("CHAT BUDGET"));
    assert!(!lines.contains("classes in release order"));
}

#[test]
fn a_setting_the_chosen_backend_ignores_is_reported_as_inert() {
    assert!(inert_settings(&config_with(&json!({}))).is_empty());
    assert_eq!(
        inert_settings(&config_with(&json!({
            "sandbox": { "image": "localhost/mine:v2" },
        }))),
        ["sandbox.image is set but only the podman backend uses it".to_owned()]
    );
    assert!(
        inert_settings(&config_with(&json!({
            "sandbox": { "backend": "podman", "image": "localhost/mine:v2" },
        })))
        .is_empty()
    );
}

/// A guarantee that cannot be met must not be started around silently.
#[tokio::test]
async fn a_gap_the_configuration_forbids_stops_the_daemon_starting() {
    with_daemon(
        DaemonCase {
            start: false,
            report: Some(CapabilityReport {
                backend: SandboxBackend::Bailey,
                gaps: ["no landlock here".to_owned()].into_iter().collect(),
                notes: Vec::new(),
                kage_providers: KageProviders::default(),
            }),
            ..Default::default()
        },
        |harness| {
            Box::pin(async move {
                assert!(matches!(
                    harness.daemon.start(None).await,
                    Err(StartError::EnforcementGap(_))
                ));
            })
        },
    )
    .await;
}

/// A sandbox owned by another deployment is left in place and stops the
/// daemon from starting, with the conflicting names in the refusal.
#[tokio::test]
async fn a_foreign_sandbox_refuses_the_daemon_start() {
    with_daemon(
        DaemonCase {
            start: false,
            orphans: vec![
                Orphan {
                    name: "errand-theirs".to_owned(),
                    deployment: Some("another-deployment".to_owned()),
                },
                Orphan {
                    name: "errand-mine".to_owned(),
                    deployment: Some("deployment-under-test".to_owned()),
                },
            ],
            ..Default::default()
        },
        |harness| {
            Box::pin(async move {
                let refused = harness
                    .daemon
                    .start(None)
                    .await
                    .expect_err("a foreign sandbox refuses the start");
                assert!(
                    matches!(refused, StartError::ForeignSandbox(_)),
                    "{refused}"
                );
                assert!(refused.to_string().contains("errand-theirs"), "{refused}");
                assert!(!harness.daemon.is_accepting());
                assert_eq!(
                    *harness.sandbox.removed.lock().unwrap(),
                    ["errand-mine".to_owned()]
                );
            })
        },
    )
    .await;
}

/// A provider the backend's kage would refuse stops the daemon starting,
/// naming it, rather than failing every session once it is serving.
#[tokio::test]
async fn a_provider_the_installed_kage_refuses_stops_the_daemon_starting() {
    with_daemon(
        DaemonCase {
            start: false,
            settings: Some(json!({
                "agent": {
                    "provider": "anthropic",
                    "providers": {
                        "anthropic": { "credential": "secret" },
                        "acp": { "credential": "other" },
                    },
                },
            })),
            report: Some(CapabilityReport {
                backend: SandboxBackend::Bailey,
                gaps: Vec::new(),
                notes: Vec::new(),
                kage_providers: as_installed(),
            }),
            ..Default::default()
        },
        |harness| {
            Box::pin(async move {
                let refused = harness.daemon.start(None).await.expect_err("refused");
                assert!(matches!(refused, StartError::Refused(_)), "{refused}");
                assert!(
                    refused.to_string().contains("agent.providers.acp"),
                    "{refused}"
                );
                assert!(!harness.daemon.is_accepting());
            })
        },
    )
    .await;
}

#[tokio::test]
async fn the_same_gap_is_allowed_when_the_configuration_allows_it() {
    with_daemon(
        DaemonCase {
            start: false,
            settings: Some(json!({ "sandbox": { "requireFullEnforcement": false } })),
            report: Some(CapabilityReport {
                backend: SandboxBackend::Bailey,
                gaps: ["no landlock here".to_owned()].into_iter().collect(),
                notes: Vec::new(),
                kage_providers: KageProviders::default(),
            }),
            ..Default::default()
        },
        |harness| {
            Box::pin(async move {
                harness
                    .daemon
                    .start(None)
                    .await
                    .expect("the gap is allowed");

                assert!(harness.daemon.is_accepting());
                let logged = harness
                    .lines
                    .lock()
                    .unwrap()
                    .iter()
                    .map(|(_, line)| line.clone())
                    .collect::<Vec<_>>()
                    .join("\n");
                assert!(logged.contains("no landlock here"));
            })
        },
    )
    .await;
}

/// About the account the host shares, so a session is not needed to ask.
/// A usage answer a test double hands back, as the card the daemon expects.
fn the_window(text: &str) -> Card {
    Card {
        color: CardColor::Ready,
        title: "usage windows".to_owned(),
        description: text.to_owned(),
        fields: Vec::new(),
        footer: None,
        pages: Vec::new(),
    }
}

#[tokio::test]
async fn the_usage_window_is_reported_wherever_it_is_asked_about() {
    with_daemon(
        DaemonCase {
            describe_usage: Some(Arc::new(|refresh| {
                Box::pin(async move {
                    if refresh {
                        the_window("read the window again")
                    } else {
                        the_window(
                            "58% of the provider's usage window is left, and it resets in 2 hours",
                        )
                    }
                })
            })),
            ..Default::default()
        },
        |harness| {
            Box::pin(async move {
                harness
                    .daemon
                    .handle(raw("!usage"), InboundDecision::Start)
                    .await;

                assert!(
                    harness.replies.lock().unwrap()[0]
                        .1
                        .clone()
                        .words()
                        .contains("58% of the provider's usage window is left")
                );
                assert!(created(&harness.threads).is_empty());
                assert_eq!(
                    harness
                        .daemon
                        .run_command(&SlashCommand {
                            thread_id: None,
                            user_id: OWNER.to_owned(),
                            user_name: "amelia".to_owned(),
                            content: "!usage".to_owned(),
                        })
                        .await,
                    harness.replies.lock().unwrap()[0].1.clone().words()
                );
            })
        },
    )
    .await;
}

#[tokio::test]
async fn an_operator_can_ask_the_window_again_before_it_expires() {
    with_daemon(
        DaemonCase {
            settings: Some(json!({
                "chat": {
                    "token": "a.token.value",
                    "channelId": "chan",
                    "allowedUserIds": [OWNER, "100000000000000002"],
                    "operatorUserIds": [OWNER],
                },
            })),
            describe_usage: Some(Arc::new(|refresh| {
                Box::pin(async move {
                    if refresh {
                        the_window("read from the provider again")
                    } else {
                        the_window("what was already held")
                    }
                })
            })),
            ..DaemonCase::default()
        },
        |harness| {
            Box::pin(async move {
                harness
                    .daemon
                    .handle(raw("!usage"), InboundDecision::Start)
                    .await;
                assert!(harness.said().contains("what was already held"));

                harness
                    .daemon
                    .handle(
                        raw_with("!usage refresh", "m2", OWNER),
                        InboundDecision::Start,
                    )
                    .await;
                assert!(harness.said().contains("read from the provider again"));
            })
        },
    )
    .await;
}

/// The reading is open to anyone; the asking is not, since every refresh is a
/// request to every provider.
#[tokio::test]
async fn a_permitted_account_that_is_not_an_operator_cannot_ask_the_window_again() {
    with_daemon(
        DaemonCase {
            settings: Some(json!({
                "chat": {
                    "token": "a.token.value",
                    "channelId": "chan",
                    "allowedUserIds": [OWNER, "100000000000000002"],
                    "operatorUserIds": [OWNER],
                },
            })),
            describe_usage: Some(Arc::new(|_| {
                let card = the_window("the window");
                Box::pin(async move { card })
            })),
            ..DaemonCase::default()
        },
        |harness| {
            Box::pin(async move {
                harness
                    .daemon
                    .handle(
                        raw_with("!usage refresh", "m2", "100000000000000002"),
                        InboundDecision::Start,
                    )
                    .await;

                assert!(harness.said().contains("only an operator"));
                assert!(!harness.said().contains("the window"));
            })
        },
    )
    .await;
}

/// A mistyped argument is refused rather than read as a refresh, so nobody
/// believes a window was re-read when it was not.
#[tokio::test]
async fn a_mistyped_refresh_is_refused_and_says_what_to_type() {
    with_daemon(
        DaemonCase {
            describe_usage: Some(Arc::new(|_| {
                let card = the_window("the window");
                Box::pin(async move { card })
            })),
            ..DaemonCase::default()
        },
        |harness| {
            Box::pin(async move {
                harness
                    .daemon
                    .handle(raw("!usage refreshes"), InboundDecision::Start)
                    .await;

                assert!(harness.said().contains("!usage refresh"));
                assert!(!harness.said().contains("the window"));
            })
        },
    )
    .await;
}

/// Which models exist is a property of the host, so asking in a channel
/// answers rather than starting a session and paying for a sandbox.
#[tokio::test]
async fn the_models_on_this_host_are_listed_without_starting_a_session() {
    with_daemon(
        DaemonCase {
            catalog: Some(Catalog::new(
                serde_json::Map::new(),
                vec![
                    AvailableModel {
                        provider: "zai".to_owned(),
                        id: "glm-5.3".to_owned(),
                        default_level: Some(":high".to_owned()),
                    },
                    AvailableModel {
                        provider: "openrouter".to_owned(),
                        id: "a".to_owned(),
                        default_level: None,
                    },
                ],
                BTreeMap::new(),
            )),
            ..Default::default()
        },
        |harness| {
            Box::pin(async move {
                harness
                    .daemon
                    .handle(raw("!model"), InboundDecision::Start)
                    .await;

                let said = harness.said();
                assert!(said.contains("**zai**\n- `glm-5.3:high`"), "{said}");
                assert!(said.contains("**openrouter**\n- `a`"), "{said}");
                assert!(created(&harness.threads).is_empty());
                // The listing is drawn as a card, whose body is the same
                // words minus the spacer the plain list carries.
                let cards = harness.cards();
                assert_eq!(cards.len(), 1);
                assert_eq!(cards[0].title, "models on this host");
                assert!(cards[0].description.contains("- `glm-5.3:high`"));
                assert!(cards[0].description.contains("- `a`"));
            })
        },
    )
    .await;
}

/// A session runs on one model at a time, so a name typed in a channel is
/// pointed at a thread rather than acted on with no session to change.
#[tokio::test]
async fn switching_a_model_in_a_channel_is_pointed_at_a_thread() {
    with_daemon(
        DaemonCase {
            catalog: Some(Catalog::new(
                serde_json::Map::new(),
                vec![AvailableModel {
                    provider: "zai".to_owned(),
                    id: "glm-5.3".to_owned(),
                    default_level: None,
                }],
                BTreeMap::new(),
            )),
            ..Default::default()
        },
        |harness| {
            Box::pin(async move {
                harness
                    .daemon
                    .handle(raw("!model glm-5.3"), InboundDecision::Start)
                    .await;

                assert!(harness.said().contains("inside a session thread"));
                assert!(created(&harness.threads).is_empty());
            })
        },
    )
    .await;
}

/// A host that lists nothing says so, rather than an empty list that reads as
/// a broken catalog.
#[tokio::test]
async fn a_host_with_no_models_says_so() {
    with_daemon(DaemonCase::default(), |harness| {
        Box::pin(async move {
            harness
                .daemon
                .handle(raw("!model"), InboundDecision::Start)
                .await;

            assert!(harness.said().contains("lists no models"));
            assert!(created(&harness.threads).is_empty());
        })
    })
    .await;
}

/// Inside a thread the session answers, because that is where a name is acted
/// on. The daemon listing there instead would cost the thread its own model.
#[tokio::test]
async fn in_a_thread_the_daemon_leaves_the_model_to_the_session() {
    with_daemon(
        DaemonCase {
            catalog: Some(Catalog::new(
                serde_json::Map::new(),
                vec![AvailableModel {
                    provider: "zai".to_owned(),
                    id: "glm-5.3".to_owned(),
                    default_level: None,
                }],
                BTreeMap::new(),
            )),
            ..Default::default()
        },
        |harness| {
            Box::pin(async move {
                let mut sent = raw("!model");
                sent.channel_id = "thread-1".to_owned();
                sent.parent_channel_id = Some("chan".to_owned());
                harness
                    .daemon
                    .handle(
                        sent,
                        InboundDecision::Thread {
                            thread_id: "thread-1".to_owned(),
                        },
                    )
                    .await;
                // Not answered here, so it falls through to the session, which
                // is what owns the model a thread runs on.
                assert!(
                    harness.said().is_empty(),
                    "the daemon answered in a thread: {}",
                    harness.said()
                );
                assert!(created(&harness.threads).is_empty());
            })
        },
    )
    .await;
}

#[tokio::test]
async fn a_provider_that_meters_nothing_says_so_rather_than_inventing_a_number() {
    with_daemon(DaemonCase::default(), |harness| {
        Box::pin(async move {
            harness
                .daemon
                .handle(raw("!usage"), InboundDecision::Start)
                .await;

            assert!(
                harness.replies.lock().unwrap()[0]
                    .1
                    .clone()
                    .words()
                    .contains("does not report a usage window")
            );
        })
    })
    .await;
}

/// Memory is about a person, not a session, so asking should not need a
/// thread.
#[tokio::test]
async fn facts_is_answered_in_the_channel_with_no_session_running() {
    let memory = Arc::new(MemoryStore::open(":memory:").expect("the store opens"));
    memory
        .remember(Scope::User, OWNER, "prefers jj over git", "earlier", 0)
        .unwrap();

    with_daemon(
        DaemonCase {
            memory: Some(Arc::clone(&memory)),
            ..Default::default()
        },
        |harness| {
            Box::pin(async move {
                harness
                    .daemon
                    .handle(raw("!facts"), InboundDecision::Start)
                    .await;

                assert!(harness.said().contains("prefers jj over git"));
                // Answered outright: no thread was opened and no session
                // started.
                assert!(created(&harness.threads).is_empty());
            })
        },
    )
    .await;
}

#[tokio::test]
async fn a_project_is_a_threads_own_so_the_channel_says_to_ask_there() {
    let memory = Arc::new(MemoryStore::open(":memory:").expect("the store opens"));
    with_daemon(
        DaemonCase {
            memory: Some(Arc::clone(&memory)),
            ..Default::default()
        },
        |harness| {
            Box::pin(async move {
                harness
                    .daemon
                    .handle(raw("!facts project"), InboundDecision::Start)
                    .await;
                assert!(harness.said().contains("ask in one"));
            })
        },
    )
    .await;
}

/// Owner means nothing in a channel, so forgetting there is the operator's.
#[tokio::test]
async fn forget_in_the_channel_is_refused_to_anyone_but_an_operator() {
    let memory = Arc::new(MemoryStore::open(":memory:").expect("the store opens"));
    memory
        .remember(Scope::User, OWNER, "prefers jj over git", "earlier", 0)
        .unwrap();

    with_daemon(
        DaemonCase {
            memory: Some(Arc::clone(&memory)),
            ..Default::default()
        },
        |harness| {
            Box::pin(async move {
                harness
                    .daemon
                    .handle(raw(&format!("!forget <@{OWNER}>")), InboundDecision::Start)
                    .await;

                assert!(harness.said().contains("only an operator"));
                assert_eq!(memory.facts_for(Scope::User, OWNER, 100).unwrap().len(), 1);
            })
        },
    )
    .await;
}

/// Inside a thread the session answers, because it knows the project.
#[tokio::test]
async fn in_a_thread_the_daemon_leaves_memory_to_the_session() {
    let memory = Arc::new(MemoryStore::open(":memory:").expect("the store opens"));
    memory
        .remember(Scope::User, OWNER, "prefers jj over git", "earlier", 0)
        .unwrap();

    with_daemon(
        DaemonCase {
            memory: Some(Arc::clone(&memory)),
            ..Default::default()
        },
        |harness| {
            Box::pin(async move {
                harness
                    .daemon
                    .handle(
                        raw("!facts"),
                        InboundDecision::Thread {
                            thread_id: "t1".to_owned(),
                        },
                    )
                    .await;
                // Not answered here, so it falls through to whatever the
                // thread holds.
                assert!(!harness.said().contains("prefers jj over git"));
            })
        },
    )
    .await;
}

/// Asking the providers again reaches every session, so it is an operator's,
/// and anybody else is told so without anything being asked.
#[tokio::test]
async fn only_an_operator_may_ask_the_providers_for_their_models_again() {
    let asked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counted = Arc::clone(&asked);
    let refresh: super::RefreshModels = Arc::new(move || {
        counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Box::pin(async {
            vec![crate::provider::discover::ProviderRefresh {
                provider: "gateway".to_owned(),
                result: crate::provider::discover::ProviderRefreshResult::Listed {
                    total: 2,
                    added: 0,
                    removed: 0,
                },
            }]
        })
    });
    let as_operator = json!({
        "chat": {
            "token": "chat-token",
            "channelId": "chan",
            "allowedUserIds": [OWNER],
            "operatorUserIds": [OWNER],
        },
    });

    for (settings, expected, calls) in [
        (None, "only an operator", 0),
        (Some(as_operator), "`gateway`: 2 models", 1),
    ] {
        asked.store(0, std::sync::atomic::Ordering::SeqCst);
        with_daemon(
            DaemonCase {
                settings,
                refresh_models: Some(Arc::clone(&refresh)),
                ..Default::default()
            },
            |harness| {
                Box::pin(async move {
                    harness
                        .daemon
                        .handle(raw("!models refresh"), InboundDecision::Start)
                        .await;
                    assert!(harness.said().contains(expected), "{}", harness.said());
                    assert!(created(&harness.threads).is_empty());
                })
            },
        )
        .await;
        assert_eq!(asked.load(std::sync::atomic::Ordering::SeqCst), calls);
    }
}

/// Somebody who is refused because they are not an operator becomes one by
/// the file being changed, without the daemon being restarted. The command
/// that was refused then works, which is the whole point.
#[tokio::test]
async fn a_change_to_the_file_reaches_a_decision_the_daemon_already_made() {
    let stranger = "100000000000000002";
    let asked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counted = Arc::clone(&asked);
    let refresh: super::RefreshModels = Arc::new(move || {
        counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Box::pin(async {
            vec![crate::provider::discover::ProviderRefresh {
                provider: "gateway".to_owned(),
                result: crate::provider::discover::ProviderRefreshResult::Listed {
                    total: 2,
                    added: 0,
                    removed: 0,
                },
            }]
        })
    });

    with_daemon(
        DaemonCase {
            settings: Some(json!({
                "chat": {
                    "token": "chat-token",
                    "channelId": "chan",
                    "allowedUserIds": [OWNER, stranger],
                },
            })),
            refresh_models: Some(Arc::clone(&refresh)),
            ..Default::default()
        },
        |harness| {
            Box::pin(async move {
                harness
                    .daemon
                    .handle(
                        raw_with("!models refresh", "m1", stranger),
                        InboundDecision::Start,
                    )
                    .await;
                assert!(harness.said().contains("only an operator"));

                // The file is edited to make them an operator.
                let mut edited = harness.config.get();
                edited
                    .chat
                    .as_mut()
                    .expect("the test configuration has chat")
                    .operator_user_ids = vec![stranger.to_owned()];
                assert!(harness.config.replace(edited), "the change was not applied");

                harness
                    .daemon
                    .handle(
                        raw_with("!models refresh", "m2", stranger),
                        InboundDecision::Start,
                    )
                    .await;
                assert!(
                    harness.said().contains("`gateway`: 2 models"),
                    "the same command was still refused after the change: {}",
                    harness.said()
                );
            })
        },
    )
    .await;
    assert_eq!(asked.load(std::sync::atomic::Ordering::SeqCst), 1);
}

/// A change that cannot be read is refused rather than applied, and the daemon
/// is still answering from what it had when the next command arrives.
#[tokio::test]
async fn a_change_that_cannot_be_read_leaves_the_daemon_answering_as_it_did() {
    with_daemon(
        DaemonCase {
            describe_usage: Some(Arc::new(|_| {
                let card = the_window("the window");
                Box::pin(async move { card })
            })),
            ..Default::default()
        },
        |harness| {
            Box::pin(async move {
                harness
                    .daemon
                    .handle(raw("!usage"), InboundDecision::Start)
                    .await;
                assert!(harness.said().contains("the window"));

                // What a half-written file resolves to.
                let broken = Err(crate::config::schema::ConfigError {
                    problems: vec!["not valid JSON or JSONC".to_owned()],
                });
                assert_eq!(
                    harness.config.reload(broken),
                    crate::config::live::Reloaded::Rejected(vec![
                        "not valid JSON or JSONC".to_owned()
                    ])
                );

                harness
                    .daemon
                    .handle(raw_with("!usage", "m2", OWNER), InboundDecision::Start)
                    .await;
                assert!(harness.said().contains("the window"));
            })
        },
    )
    .await;
}

#[tokio::test]
async fn an_operator_may_forget_from_the_channel_and_is_told_what_went() {
    let memory = Arc::new(MemoryStore::open(":memory:").expect("the store opens"));
    memory
        .remember(Scope::User, OWNER, "prefers jj over git", "earlier", 0)
        .unwrap();

    with_daemon(
        DaemonCase {
            memory: Some(Arc::clone(&memory)),
            settings: Some(json!({
                "chat": {
                    "token": "chat-token",
                    "channelId": "chan",
                    "allowedUserIds": [OWNER],
                    "operatorUserIds": [OWNER],
                },
            })),
            ..Default::default()
        },
        |harness| {
            Box::pin(async move {
                harness
                    .daemon
                    .handle(raw(&format!("!forget <@{OWNER}>")), InboundDecision::Start)
                    .await;

                assert!(harness.said().contains("forgot 1 fact about"));
                assert_eq!(memory.facts_for(Scope::User, OWNER, 100).unwrap().len(), 0);
            })
        },
    )
    .await;
}

/// The builder names the backend configuration asked for, never a fallback.
#[test]
fn create_sandbox_names_the_configured_backend() {
    let root = tempfile::tempdir().unwrap();
    let config = config_with(&json!({
        "projectRoot": root.path().join("projects").display().to_string(),
        "stateDir": root.path().join("state").display().to_string(),
    }));
    let storage = Arc::new(Plan::for_host(&config));
    let sandbox = create_sandbox(&config, silent(), None, BTreeMap::new(), storage);
    assert!(matches!(sandbox, Backend::Bailey(_)));

    let config = config_with(&json!({
        "projectRoot": root.path().join("projects").display().to_string(),
        "stateDir": root.path().join("state").display().to_string(),
        "sandbox": { "backend": "podman" },
    }));
    let storage = Arc::new(Plan::for_host(&config));
    let sandbox = create_sandbox(&config, silent(), None, BTreeMap::new(), storage);
    assert!(matches!(sandbox, Backend::Podman(_)));
}

/// A question asked in a thread is answered in that thread. Answering in the
/// channel says "this session has ended" to everybody except the person who
/// asked, somewhere the sentence makes no sense.
#[tokio::test]
async fn a_dead_thread_is_answered_in_the_thread_not_the_channel() {
    with_daemon(DaemonCase::default(), |harness| {
        Box::pin(async move {
            harness
                .daemon
                .handle(raw("go"), InboundDecision::Start)
                .await;
            harness
                .daemon
                .sessions()
                .end_thread("thread-1", EndReason::Stopped)
                .await;

            let mut sent = raw_with("still there?", "m2", OWNER);
            sent.channel_id = "thread-1".to_owned();
            sent.parent_channel_id = Some("chan".to_owned());
            harness
                .daemon
                .handle(
                    sent,
                    InboundDecision::Thread {
                        thread_id: "thread-1".to_owned(),
                    },
                )
                .await;

            assert!(
                harness
                    .said()
                    .contains("post in the channel to start a new one"),
                "got {}",
                harness.said()
            );
            assert_eq!(
                harness.replied_in(),
                ["thread-1"],
                "the answer belongs where it was asked"
            );
        })
    })
    .await;
}

/// `!usage` is answered wherever it was asked, thread included.
#[tokio::test]
async fn a_command_asked_in_a_thread_is_answered_there() {
    with_daemon(
        DaemonCase {
            describe_usage: Some(Arc::new(|_| {
                let card = the_window("58% of the provider's usage window is left");
                Box::pin(async move { card })
            })),
            ..DaemonCase::default()
        },
        |harness| {
            Box::pin(async move {
                harness
                    .daemon
                    .handle(raw("go"), InboundDecision::Start)
                    .await;

                let mut sent = raw_with("!usage", "m2", OWNER);
                sent.channel_id = "thread-1".to_owned();
                sent.parent_channel_id = Some("chan".to_owned());
                harness
                    .daemon
                    .handle(
                        sent,
                        InboundDecision::Thread {
                            thread_id: "thread-1".to_owned(),
                        },
                    )
                    .await;

                assert!(
                    harness
                        .said()
                        .contains("58% of the provider's usage window")
                );
                assert_eq!(harness.replied_in(), ["thread-1"]);
            })
        },
    )
    .await;
}

/// A configuration whose one operator is the owner, so maintenance may be
/// asked for.
fn operated() -> serde_json::Value {
    json!({
        "chat": {
            "token": "a.token.value",
            "channelId": "chan",
            "allowedUserIds": [OWNER, "100000000000000002"],
            "operatorUserIds": [OWNER],
        },
    })
}

/// A restarter into this test's own binary that counts how often it was
/// asked to restart, rather than restarting anything.
fn counting_restarter() -> (super::maintenance::Restarter, Arc<Mutex<usize>>) {
    let asked = Arc::new(Mutex::new(0));
    let counted = Arc::clone(&asked);
    let restarter = super::maintenance::Restarter::new(
        std::env::current_exe().expect("the test binary"),
        Arc::new(move || *counted.lock().unwrap() += 1),
    );
    (restarter, asked)
}

/// Maintenance acts on every session at once, so only an operator may ask,
/// and somebody else asking changes nothing.
#[tokio::test]
async fn only_an_operator_may_drain() {
    with_daemon(
        DaemonCase {
            settings: Some(operated()),
            ..DaemonCase::default()
        },
        |harness| {
            Box::pin(async move {
                harness
                    .daemon
                    .handle(
                        raw_with("!drain", "m1", "100000000000000002"),
                        InboundDecision::Start,
                    )
                    .await;
                assert!(harness.said().contains("only an operator"));

                harness
                    .daemon
                    .handle(raw_with("go", "m2", OWNER), InboundDecision::Start)
                    .await;
                assert_eq!(created(&harness.threads).len(), 1);
            })
        },
    )
    .await;
}

/// A drain turns new sessions away with a reason, says where it was asked
/// once nothing is running, and `!undrain` lets work start again.
#[tokio::test(start_paused = true)]
async fn a_drain_refuses_new_work_says_when_it_is_done_and_can_be_ended() {
    with_daemon(
        DaemonCase {
            settings: Some(operated()),
            ..DaemonCase::default()
        },
        |harness| {
            Box::pin(async move {
                harness
                    .daemon
                    .handle(raw("!drain"), InboundDecision::Start)
                    .await;
                assert_eq!(harness.cards()[0].title, "draining");

                harness
                    .daemon
                    .handle(raw_with("go", "m2", OWNER), InboundDecision::Start)
                    .await;
                assert!(created(&harness.threads).is_empty());
                assert!(harness.said().contains("paused for maintenance"));

                tokio::time::sleep(std::time::Duration::from_secs(3)).await;
                let titles: Vec<String> =
                    harness.cards().into_iter().map(|card| card.title).collect();
                assert!(titles.contains(&"drained".to_owned()), "{titles:?}");

                harness
                    .daemon
                    .handle(raw_with("!undrain", "m3", OWNER), InboundDecision::Start)
                    .await;
                harness
                    .daemon
                    .handle(raw_with("go", "m4", OWNER), InboundDecision::Start)
                    .await;
                assert_eq!(created(&harness.threads).len(), 1);
            })
        },
    )
    .await;
}

/// A background agent outlives the turn that started it, and a restart would
/// stop it, so a drain lists its thread and waits for it the way it waits
/// for a running turn.
#[tokio::test(start_paused = true)]
async fn a_drain_waits_for_a_background_agent_between_turns() {
    with_daemon(
        DaemonCase {
            settings: Some(operated()),
            ..DaemonCase::default()
        },
        |harness| {
            Box::pin(async move {
                harness
                    .daemon
                    .handle(raw("go"), InboundDecision::Start)
                    .await;
                let agent = harness.sandbox.agents.lock().unwrap()[0].clone();
                agent.run_starting_a_background_agent();
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                let session = harness.daemon.sessions().sessions()[0].id().to_owned();
                assert!(!harness.daemon.sessions().is_busy(&session));
                assert_eq!(harness.daemon.sessions().background_agents(&session), 1);

                harness
                    .daemon
                    .handle(raw_with("!drain", "m2", OWNER), InboundDecision::Start)
                    .await;
                let draining = harness.cards().last().cloned().unwrap();
                assert_eq!(draining.title, "draining");
                assert!(draining.description.contains("thread-1"), "{draining:?}");
                tokio::time::sleep(std::time::Duration::from_secs(3)).await;
                let titles: Vec<String> =
                    harness.cards().into_iter().map(|card| card.title).collect();
                assert!(!titles.contains(&"drained".to_owned()), "{titles:?}");

                agent.run_reading_the_background_result();
                tokio::time::sleep(std::time::Duration::from_secs(3)).await;
                assert_eq!(harness.daemon.sessions().background_agents(&session), 0);
                let titles: Vec<String> =
                    harness.cards().into_iter().map(|card| card.title).collect();
                assert!(titles.contains(&"drained".to_owned()), "{titles:?}");
            })
        },
    )
    .await;
}

/// A restart that does not wait stops a background agent at work between
/// turns, and notes its session to be continued like a cut-off turn.
#[tokio::test(start_paused = true)]
async fn a_restart_notes_a_session_whose_background_agent_it_stops() {
    let (restarter, asked) = counting_restarter();
    with_daemon(
        DaemonCase {
            settings: Some(operated()),
            restart: Some(restarter),
            ..DaemonCase::default()
        },
        |harness| {
            let asked = Arc::clone(&asked);
            Box::pin(async move {
                harness
                    .daemon
                    .handle(raw("go"), InboundDecision::Start)
                    .await;
                let agent = harness.sandbox.agents.lock().unwrap()[0].clone();
                agent.run_starting_a_background_agent();
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;

                harness
                    .daemon
                    .handle(
                        raw_with("!restart now", "m2", OWNER),
                        InboundDecision::Start,
                    )
                    .await;
                tokio::time::sleep(std::time::Duration::from_secs(3)).await;
                assert_eq!(*asked.lock().unwrap(), 1);
                assert!(
                    harness
                        .said()
                        .contains("1 session(s) cut off mid-work will be continued"),
                    "{}",
                    harness.said()
                );
            })
        },
    )
    .await;
}

/// A turn that would run for hours does not hold a restart up past its
/// wait: the restart happens, and the next start continues the turn in its
/// owner's name and says it is back where the restart was asked.
#[tokio::test(start_paused = true)]
async fn a_restart_cuts_off_a_running_turn_and_the_next_start_continues_it() {
    let (restarter, asked) = counting_restarter();
    with_daemon(
        DaemonCase {
            settings: Some(operated()),
            restart: Some(restarter),
            ..DaemonCase::default()
        },
        |harness| {
            let asked = Arc::clone(&asked);
            Box::pin(async move {
                *harness.sandbox.holds_prompts.lock().unwrap() = true;
                harness
                    .daemon
                    .handle(raw("go"), InboundDecision::Start)
                    .await;
                let session = harness.daemon.sessions().sessions()[0].id().to_owned();
                assert!(harness.daemon.sessions().is_busy(&session));

                harness
                    .daemon
                    .handle(
                        raw_with("!restart now", "m2", OWNER),
                        InboundDecision::Start,
                    )
                    .await;
                tokio::time::sleep(std::time::Duration::from_secs(3)).await;
                assert_eq!(*asked.lock().unwrap(), 1);
                assert!(
                    harness
                        .said()
                        .contains("1 session(s) cut off mid-work will be continued")
                );

                // What the restart does to the old daemon, and the fresh one
                // after it, which is not draining.
                harness
                    .daemon
                    .sessions()
                    .end_thread("thread-1", EndReason::Idle)
                    .await;
                harness
                    .daemon
                    .handle(raw_with("!undrain", "m3", OWNER), InboundDecision::Start)
                    .await;
                harness.replies.lock().unwrap().clear();
                harness.daemon.after_restart().await;

                let replied: Vec<(String, String)> = harness
                    .replied_in()
                    .into_iter()
                    .zip(harness.cards().into_iter().map(|card| card.title))
                    .collect();
                assert_eq!(
                    replied,
                    [
                        ("chan".to_owned(), "back".to_owned()),
                        (
                            "thread-1".to_owned(),
                            "restarted for maintenance".to_owned()
                        ),
                    ]
                );
                assert_eq!(harness.daemon.sessions().sessions().len(), 1);

                harness.daemon.after_restart().await;
                assert_eq!(harness.replied_in().len(), 2, "the note is acted on once");
            })
        },
    )
    .await;
}

/// Ends `thread`'s session and makes it look unused for four days, so a
/// sweep with `olderThan: 3d` collects it. Returns its state directory.
async fn age_session(harness: &Harness, thread: &str) -> std::path::PathBuf {
    let session = harness.daemon.sessions().for_thread(thread).unwrap();
    let state = std::path::Path::new(&harness.config.get().state_dir).join(session.id());
    harness
        .daemon
        .sessions()
        .end_thread(thread, EndReason::Stopped)
        .await;
    let old = std::time::SystemTime::now() - Duration::from_hours(96);
    let mut record = harness
        .daemon
        .registry
        .lock()
        .unwrap()
        .get(thread)
        .unwrap()
        .clone();
    record.updated_at = i64::try_from(
        old.duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis(),
    )
    .unwrap();
    harness.daemon.registry.lock().unwrap().remember(record);
    std::fs::File::open(crate::session::record::transcript_path(
        &state.display().to_string(),
    ))
    .unwrap()
    .set_times(std::fs::FileTimes::new().set_modified(old))
    .unwrap();
    state
}

/// What a guest's root wrote cannot be deleted by the daemon's uid. A sweep
/// that is refused asks the backend to empty it as the guest, then deletes
/// what is left, rather than keeping the session forever.
#[tokio::test]
async fn a_session_the_daemon_may_not_delete_is_emptied_as_the_guest_and_collected() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    with_daemon(
        DaemonCase {
            settings: Some(json!({ "retention": { "olderThan": "3d" } })),
            ..DaemonCase::default()
        },
        |harness| {
            Box::pin(async move {
                harness
                    .daemon
                    .handle(raw("go"), InboundDecision::Start)
                    .await;
                let state = age_session(harness, "thread-1").await;
                if std::fs::metadata(&state).unwrap().uid() == 0 {
                    // Root deletes through any permission, so nothing would
                    // be refused.
                    return;
                }
                let locked = state.join("tmp");
                std::fs::create_dir_all(locked.join(".X11-unix")).unwrap();
                std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o500)).unwrap();
                harness.sandbox.guest_owned.lock().unwrap().push(locked);
                let broker = std::path::PathBuf::from(format!("{}.broker", state.display()));
                std::fs::create_dir_all(&broker).unwrap();
                std::fs::write(broker.join("socket"), "x").unwrap();

                let collection = harness.daemon.collect_cold().await;

                assert_eq!(collection.collected, 1);
                assert!(collection.kept.is_empty());
                assert!(
                    collection.freed > 0,
                    "what it held before the guest emptied it"
                );
                assert!(!state.exists());
                let asked = harness.sandbox.removed_as_guest.lock().unwrap().clone();
                assert_eq!(asked.len(), 1);
                assert!(asked[0].contains(&state));
                assert!(
                    !asked[0].contains(&broker),
                    "the broker belongs to the daemon, not the guest"
                );
            })
        },
    )
    .await;
}

/// `!gc` is the same sweep, asked for now, and only by an operator.
/// `!gc status` names what it would take and leaves it in place.
#[tokio::test]
async fn only_an_operator_may_collect_and_is_told_what_was_collected() {
    let mut settings = operated();
    settings["retention"] = json!({ "olderThan": "3d" });
    with_daemon(
        DaemonCase {
            settings: Some(settings),
            ..DaemonCase::default()
        },
        |harness| {
            Box::pin(async move {
                harness
                    .daemon
                    .handle(raw("go"), InboundDecision::Start)
                    .await;
                age_session(harness, "thread-1").await;

                harness
                    .daemon
                    .handle(
                        raw_with("!gc", "m2", "100000000000000002"),
                        InboundDecision::Start,
                    )
                    .await;
                assert!(harness.said().contains("only an operator"));

                harness
                    .daemon
                    .handle(raw_with("!gc status", "m5", OWNER), InboundDecision::Start)
                    .await;
                let preview = harness.cards().pop().expect("a preview card");
                assert_eq!(preview.title, "would collect");
                assert!(
                    preview.description.contains("<#thread-1>"),
                    "{}",
                    preview.description
                );
                assert_eq!(preview.fields[0].value, "1");
                assert_eq!(preview.fields[2].value, "3d");

                harness
                    .daemon
                    .handle(
                        raw_with("!gc everything", "m6", OWNER),
                        InboundDecision::Start,
                    )
                    .await;
                let refused = harness.cards().pop().unwrap();
                assert_eq!(refused.color, CardColor::Refused);
                assert!(refused.description.contains("not `everything`"));

                harness
                    .daemon
                    .handle(raw_with("!gc", "m3", OWNER), InboundDecision::Start)
                    .await;
                let card = harness.cards().pop().expect("a card");
                assert_eq!(card.title, "collected");
                assert_eq!(card.fields[0].value, "1");

                harness
                    .daemon
                    .handle(raw_with("!gc", "m4", OWNER), InboundDecision::Start)
                    .await;
                assert_eq!(harness.cards().pop().unwrap().title, "nothing to collect");
            })
        },
    )
    .await;
}

/// `!status` in the channel describes the host. In a thread it is the
/// session's to answer about itself.
#[tokio::test]
async fn status_in_the_channel_describes_the_host_and_in_a_thread_is_left_to_the_session() {
    with_daemon(DaemonCase::default(), |harness| {
        Box::pin(async move {
            *harness.sandbox.holds_prompts.lock().unwrap() = true;
            harness
                .daemon
                .handle(raw("go"), InboundDecision::Start)
                .await;

            harness
                .daemon
                .handle(raw_with("!status", "m2", OWNER), InboundDecision::Start)
                .await;
            let card = harness.cards().pop().expect("a card");
            assert_eq!(card.title, "host status");
            assert!(
                card.description.contains("<#thread-1>"),
                "{}",
                card.description
            );
            assert_eq!(card.fields[0].name, "Turns");
            assert_eq!(card.fields[0].value, "1 of 2");
            let sandbox = card.fields.iter().find(|field| field.name == "Sandbox");
            assert!(sandbox.is_some(), "{:?}", card.fields);
            let errand = card.fields.iter().find(|field| field.name == "errand");
            assert_eq!(
                errand.map(|field| field.value.as_str()),
                Some(concat!("`", env!("ERRAND_VERSION"), "`"))
            );

            harness.replies.lock().unwrap().clear();
            harness
                .daemon
                .handle(
                    raw_with("!status", "m3", OWNER),
                    InboundDecision::Thread {
                        thread_id: "thread-1".to_owned(),
                    },
                )
                .await;
            assert!(harness.cards().is_empty());
        })
    })
    .await;
}

/// Reading the project needs nothing running, so `!ls`, `!cat` and `!file`
/// in a thread whose session has ended are answered from disk without waking
/// it, even while the bot drains. Anything else there is still refused.
#[tokio::test]
async fn a_read_in_a_sleeping_thread_is_answered_without_waking_it() {
    with_daemon(DaemonCase::default(), |harness| {
        Box::pin(async move {
            harness
                .daemon
                .handle(raw("go"), InboundDecision::Start)
                .await;
            let project = harness
                .daemon
                .registry
                .lock()
                .unwrap()
                .get("thread-1")
                .map(|record| record.project_path.clone())
                .expect("the thread is remembered");
            std::fs::write(std::path::Path::new(&project).join("notes.txt"), "kept on disk")
                .expect("a project file is written");
            harness
                .daemon
                .sessions()
                .end_thread("thread-1", EndReason::Idle)
                .await;
            harness.daemon.scheduler.set_draining(true);
            let launched = harness.sandbox.launched.lock().unwrap().len();
            let in_thread = || InboundDecision::Thread {
                thread_id: "thread-1".to_owned(),
            };

            for (asked, id) in [("!ls", "m2"), ("!cat notes.txt", "m3"), ("!file notes.txt", "m4")] {
                harness
                    .daemon
                    .handle(raw_with(asked, id, OWNER), in_thread())
                    .await;
            }
            harness
                .daemon
                .handle(raw_with("carry on", "m5", OWNER), in_thread())
                .await;

            assert_eq!(harness.daemon.sessions().sessions().len(), 0);
            assert_eq!(harness.sandbox.launched.lock().unwrap().len(), launched);
            let posted = harness.threads.posted.lock().unwrap().clone();
            assert!(
                matches!(&posted[0], SessionEvent::Reply { text, .. } if text.contains("notes.txt")),
                "{posted:?}"
            );
            assert!(
                matches!(&posted[1], SessionEvent::Reply { text, .. } if text.contains("kept on disk")),
                "{posted:?}"
            );
            assert!(
                matches!(&posted[2], SessionEvent::Upload { name, bytes, .. }
                    if name == "notes.txt" && bytes == b"kept on disk"),
                "{posted:?}"
            );
            assert!(harness.said().contains("paused for maintenance"), "{}", harness.said());
        })
    })
    .await;
}

/// A plan whose primary pair is `root`'s state and projects, plus the named
/// extra pairs. An unavailable extra has no probe answer, so it cannot be
/// judged.
fn plan_with_extra_pairs(root: &std::path::Path, extras: &[(&str, bool)]) -> Arc<Plan> {
    let primary = crate::storage::Pair {
        project_root: root.join("projects").display().to_string(),
        state_dir: root.join("state").display().to_string(),
        primary: true,
    };
    let mut probe = FakeProbe::new()
        .with("/", stat(1, 1_000_000_000))
        .with(&primary.state_dir, stat(1, 1_000_000_000))
        .with(&primary.project_root, stat(1, 1_000_000_000));
    let mut pairs = Vec::new();
    for (name, available) in extras {
        let state = root.join(format!("{name}-state")).display().to_string();
        let project = root.join(format!("{name}-projects")).display().to_string();
        if *available {
            probe = probe
                .with(&state, stat(2, 1_000_000_000))
                .with(&project, stat(2, 1_000_000_000));
        }
        pairs.push(crate::storage::Pair {
            project_root: project,
            state_dir: state,
            primary: false,
        });
    }
    Arc::new(Plan::from_pairs(primary, pairs, Arc::new(probe)))
}

/// A plan that fills the primary project root and leaves the extra pair with
/// room, so a new session is placed there.
fn plan_placing_on_extra(root: &std::path::Path) -> Arc<Plan> {
    let primary = crate::storage::Pair {
        project_root: root.join("projects").display().to_string(),
        state_dir: root.join("state").display().to_string(),
        primary: true,
    };
    let state = root.join("extra-state").display().to_string();
    let project = root.join("extra-projects").display().to_string();
    let probe = FakeProbe::new()
        .with("/", stat(1, 1_000_000_000))
        .with(&primary.state_dir, stat(1, 1_000_000_000))
        .with(&primary.project_root, stat(1, 0))
        .with(&state, stat(2, 10_000_000_000))
        .with(&project, stat(2, 10_000_000_000));
    Arc::new(Plan::from_pairs(
        primary,
        vec![crate::storage::Pair {
            project_root: project,
            state_dir: state,
            primary: false,
        }],
        Arc::new(probe),
    ))
}

/// Makes a directory that holds something, so a sweep has a file to remove.
fn hold(path: &std::path::Path) {
    std::fs::create_dir_all(path).unwrap();
    std::fs::write(path.join("held"), "x").unwrap();
}

/// A record for an unnamed session, unused for four days.
fn aged_record(
    thread_id: &str,
    session_id: &str,
    state_dir: &std::path::Path,
    project: &std::path::Path,
) -> ThreadRecord {
    let old = std::time::SystemTime::now() - Duration::from_hours(96);
    ThreadRecord {
        thread_id: thread_id.to_owned(),
        session_id: session_id.to_owned(),
        state_dir: state_dir.display().to_string(),
        project_name: session_id.to_owned(),
        project_path: project.display().to_string(),
        owner_id: OWNER.to_owned(),
        guests: Vec::new(),
        provider: None,
        model: None,
        subagent: None,
        stopped: true,
        updated_at: i64::try_from(
            old.duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_millis(),
        )
        .unwrap(),
    }
}

/// The warning lines a daemon test's logger has captured.
fn warned_lines(lines: &Arc<Mutex<Vec<(LogLevel, String)>>>) -> Vec<String> {
    lines
        .lock()
        .unwrap()
        .iter()
        .filter(|(level, _)| *level == LogLevel::Warn)
        .map(|(_, line)| line.clone())
        .collect()
}

/// Asserts the skipped record and the unavailable-root summary were warned.
fn assert_unavailable_skip_warned(
    lines: &Arc<Mutex<Vec<(LogLevel, String)>>>,
    state: &std::path::Path,
) {
    let warned = warned_lines(lines);
    assert!(
        warned.iter().any(|line| line.contains("thread-skip")
            && line.contains("skip1")
            && line.contains(&state.display().to_string())
            && line.contains("no stat for")),
        "{warned:?}"
    );
    assert!(
        warned
            .iter()
            .any(|line| line.contains("cold records were skipped") && line.contains("skipped=1")),
        "{warned:?}"
    );
}

/// A cold session on an extra pair is collected there, with its record and
/// its own project.
#[tokio::test]
async fn a_cold_session_on_an_extra_pair_is_collected() {
    with_daemon(
        DaemonCase {
            settings: Some(json!({ "retention": { "olderThan": "3d" } })),
            storage: Some(Arc::new(|root: &std::path::Path| {
                plan_with_extra_pairs(root, &[("extra", true)])
            })),
            ..DaemonCase::default()
        },
        |harness| {
            Box::pin(async move {
                let root = harness.root.path();
                let state = root.join("extra-state").join("cold2");
                let record_dir = root.join("extra-state").join("cold2.record");
                let project = root.join("extra-projects").join("cold2");
                for path in [&state, &record_dir, &project] {
                    hold(path);
                }
                harness
                    .daemon
                    .registry
                    .lock()
                    .unwrap()
                    .remember(aged_record("thread-extra-cold", "cold2", &state, &project));

                let collection = harness.daemon.collect_cold().await;

                assert_eq!(collection.collected, 1);
                for path in [&state, &record_dir, &project] {
                    assert!(!path.exists(), "{}", path.display());
                }
                assert!(
                    harness
                        .daemon
                        .registry
                        .lock()
                        .unwrap()
                        .get("thread-extra-cold")
                        .is_none()
                );
            })
        },
    )
    .await;
}

/// A live session placed on an extra pair is not cold, so its project stays
/// even when a record names it and looks old.
#[tokio::test]
async fn a_live_session_in_an_extra_pair_keeps_its_project() {
    with_daemon(
        DaemonCase {
            settings: Some(json!({ "retention": { "olderThan": "3d" } })),
            storage: Some(Arc::new(plan_placing_on_extra)),
            ..DaemonCase::default()
        },
        |harness| {
            Box::pin(async move {
                let root = harness.root.path();
                std::fs::create_dir_all(root.join("extra-state")).unwrap();
                std::fs::create_dir_all(root.join("extra-projects")).unwrap();
                harness.config.replace(config_with(&json!({
                    "projectRoot": root.join("projects").display().to_string(),
                    "stateDir": root.join("state").display().to_string(),
                    "retention": { "olderThan": "3d" },
                    "storage": {
                        "roots": [{
                            "projectRoot": root.join("extra-projects").display().to_string(),
                            "stateDir": root.join("extra-state").display().to_string(),
                        }],
                    },
                })));
                harness
                    .daemon
                    .handle(raw("go"), InboundDecision::Start)
                    .await;
                let session = harness
                    .daemon
                    .sessions()
                    .for_thread("thread-1")
                    .expect("a session started");
                let id = session.id().to_owned();
                let project = std::path::PathBuf::from(&session.project().path);
                assert!(
                    project.starts_with(root.join("extra-projects")),
                    "{}",
                    project.display()
                );
                let state = root.join("extra-state").join(&id);
                harness
                    .daemon
                    .registry
                    .lock()
                    .unwrap()
                    .remember(aged_record("thread-cold", &id, &state, &project));
                while harness.daemon.sessions().is_busy(&id) {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
                let old = std::time::SystemTime::now() - Duration::from_hours(96);
                std::fs::File::open(crate::session::record::transcript_path(
                    &state.display().to_string(),
                ))
                .unwrap()
                .set_times(std::fs::FileTimes::new().set_modified(old))
                .unwrap();

                assert!(harness.daemon.preview_cold().await.is_empty());
                let collection = harness.daemon.collect_cold().await;

                assert_eq!(collection.collected, 0);
                assert!(project.exists());
                assert!(state.exists());
                assert!(
                    harness
                        .daemon
                        .registry
                        .lock()
                        .unwrap()
                        .get("thread-cold")
                        .is_some()
                );
            })
        },
    )
    .await;
}

/// A record on an unavailable extra root is reported and left in the index,
/// and never appears in the preview.
#[tokio::test]
async fn an_unavailable_extra_root_is_skipped_and_its_record_stays() {
    with_daemon(
        DaemonCase {
            settings: Some(json!({ "retention": { "olderThan": "3d" } })),
            storage: Some(Arc::new(|root: &std::path::Path| {
                plan_with_extra_pairs(root, &[("extra", false)])
            })),
            ..DaemonCase::default()
        },
        |harness| {
            Box::pin(async move {
                let root = harness.root.path();
                let state = root.join("extra-state").join("skip1");
                let record_dir = root.join("extra-state").join("skip1.record");
                let project = root.join("extra-projects").join("skip1");
                for path in [&state, &record_dir, &project] {
                    hold(path);
                }
                harness
                    .daemon
                    .registry
                    .lock()
                    .unwrap()
                    .remember(aged_record("thread-skip", "skip1", &state, &project));

                assert!(harness.daemon.preview_cold().await.is_empty());
                assert_unavailable_skip_warned(&harness.lines, &state);
                harness.lines.lock().unwrap().clear();
                let collection = harness.daemon.collect_cold().await;

                assert_eq!(collection.collected, 0);
                assert!(state.exists());
                assert!(record_dir.exists());
                assert!(project.exists());
                assert!(
                    harness
                        .daemon
                        .registry
                        .lock()
                        .unwrap()
                        .get("thread-skip")
                        .is_some()
                );
                assert_unavailable_skip_warned(&harness.lines, &state);
            })
        },
    )
    .await;
}

/// A record whose root cannot be resolved because it is not a directory is
/// counted as skipped for an unavailable root.
#[tokio::test]
async fn a_record_under_an_unresolvable_root_is_counted_as_unavailable() {
    with_daemon(
        DaemonCase {
            settings: Some(json!({ "retention": { "olderThan": "3d" } })),
            storage: Some(Arc::new(|root: &std::path::Path| {
                plan_with_extra_pairs(root, &[("extra", false)])
            })),
            ..DaemonCase::default()
        },
        |harness| {
            Box::pin(async move {
                let root = harness.root.path();
                let state = root.join("extra-state").join("skip2");
                let project = root.join("extra-projects").join("skip2");
                std::fs::write(root.join("extra-state"), "not a directory").unwrap();
                harness
                    .daemon
                    .registry
                    .lock()
                    .unwrap()
                    .remember(aged_record("thread-skip", "skip2", &state, &project));

                let collection = harness.daemon.collect_cold().await;

                assert_eq!(collection.collected, 0);
                let warned = warned_lines(&harness.lines);
                assert!(
                    warned.iter().any(
                        |line| line.contains("skip2") && line.contains("could not be resolved")
                    ),
                    "{warned:?}"
                );
                assert!(
                    warned
                        .iter()
                        .any(|line| line.contains("cold records were skipped")
                            && line.contains("skipped=1")),
                    "{warned:?}"
                );
                assert!(
                    harness
                        .daemon
                        .registry
                        .lock()
                        .unwrap()
                        .get("thread-skip")
                        .is_some()
                );
            })
        },
    )
    .await;
}

/// A sweep with a working primary and an unavailable extra collects the
/// primary and leaves the extra record and its files alone.
#[tokio::test]
async fn a_mixed_sweep_collects_the_primary_and_skips_the_unavailable_extra() {
    with_daemon(
        DaemonCase {
            settings: Some(json!({ "retention": { "olderThan": "3d" } })),
            storage: Some(Arc::new(|root: &std::path::Path| {
                plan_with_extra_pairs(root, &[("extra", false)])
            })),
            ..DaemonCase::default()
        },
        |harness| {
            Box::pin(async move {
                let root = harness.root.path();
                let primary_state = root.join("state").join("primary1");
                let primary_record = root.join("state").join("primary1.record");
                let primary_project = root.join("projects").join("primary1");
                let extra_state = root.join("extra-state").join("extra1");
                let extra_record = root.join("extra-state").join("extra1.record");
                let extra_project = root.join("extra-projects").join("extra1");
                for path in [
                    &primary_state,
                    &primary_record,
                    &primary_project,
                    &extra_state,
                    &extra_record,
                    &extra_project,
                ] {
                    hold(path);
                }
                {
                    let mut registry = harness.daemon.registry.lock().unwrap();
                    registry.remember(aged_record(
                        "thread-primary",
                        "primary1",
                        &primary_state,
                        &primary_project,
                    ));
                    registry.remember(aged_record(
                        "thread-extra",
                        "extra1",
                        &extra_state,
                        &extra_project,
                    ));
                }

                let collection = harness.daemon.collect_cold().await;

                assert_eq!(collection.collected, 1);
                for path in [&primary_state, &primary_record, &primary_project] {
                    assert!(!path.exists(), "{}", path.display());
                }
                for path in [&extra_state, &extra_record, &extra_project] {
                    assert!(path.exists(), "{}", path.display());
                }
                let registry = harness.daemon.registry.lock().unwrap();
                assert!(registry.get("thread-primary").is_none());
                assert!(registry.get("thread-extra").is_some());
            })
        },
    )
    .await;
}

/// A record skipped for an unusable id is reported with its own reason, not
/// as an unavailable root, and stays in the index.
#[tokio::test]
async fn a_record_with_an_implausible_id_is_not_reported_as_an_unavailable_root() {
    with_daemon(
        DaemonCase {
            settings: Some(json!({ "retention": { "olderThan": "3d" } })),
            ..DaemonCase::default()
        },
        |harness| {
            Box::pin(async move {
                let root = harness.root.path();
                let state = root.join("state").join("bad id");
                let record_dir = root.join("state").join("bad id.record");
                let project = root.join("projects").join("bad id");
                for path in [&state, &record_dir, &project] {
                    hold(path);
                }
                harness
                    .daemon
                    .registry
                    .lock()
                    .unwrap()
                    .remember(aged_record("thread-bad", "bad id", &state, &project));

                let collection = harness.daemon.collect_cold().await;

                assert_eq!(collection.collected, 0);
                assert!(state.exists());
                let warned = warned_lines(&harness.lines);
                assert!(
                    warned.iter().any(
                        |line| line.contains("bad id") && line.contains("not a plausible name")
                    ),
                    "{warned:?}"
                );
                assert!(
                    !warned
                        .iter()
                        .any(|line| line.contains("because their root was unavailable")),
                    "{warned:?}"
                );
                assert!(
                    harness
                        .daemon
                        .registry
                        .lock()
                        .unwrap()
                        .get("thread-bad")
                        .is_some()
                );
            })
        },
    )
    .await;
}

/// A cold session whose state directory is already gone is logged path by
/// path and still forgotten, so the index does not keep it forever.
#[tokio::test]
async fn a_cold_session_with_an_absent_state_directory_is_logged_and_forgotten() {
    with_daemon(
        DaemonCase {
            settings: Some(json!({ "retention": { "olderThan": "3d" } })),
            ..DaemonCase::default()
        },
        |harness| {
            Box::pin(async move {
                let root = harness.root.path();
                let state = root.join("state").join("gone1");
                let record_dir = root.join("state").join("gone1.record");
                let project = root.join("projects").join("gone1");
                hold(&record_dir);
                hold(&project);
                harness
                    .daemon
                    .registry
                    .lock()
                    .unwrap()
                    .remember(aged_record("thread-gone", "gone1", &state, &project));

                let collection = harness.daemon.collect_cold().await;

                assert_eq!(collection.collected, 1);
                assert!(
                    harness
                        .daemon
                        .registry
                        .lock()
                        .unwrap()
                        .get("thread-gone")
                        .is_none()
                );
                let warned = warned_lines(&harness.lines);
                let missing: Vec<&String> = warned
                    .iter()
                    .filter(|line| line.contains("is missing a path"))
                    .collect();
                assert_eq!(missing.len(), 1, "{missing:?}");
                assert!(
                    missing[0].contains(&state.display().to_string()),
                    "{missing:?}"
                );
                for path in [&record_dir, &project] {
                    assert!(
                        !missing
                            .iter()
                            .any(|line| line.contains(&path.display().to_string())),
                        "{}: {missing:?}",
                        path.display()
                    );
                }
                assert!(!missing.iter().any(|line| line.contains(".broker")));
            })
        },
    )
    .await;
}

/// A picture a head relays is drawn here and handed back as a file, since
/// the head has no provider to draw with and posts it itself.
#[tokio::test]
async fn a_picture_the_head_relays_comes_back_as_a_file() {
    let (asked, draw) = drawing();
    with_daemon(image_case("acme/pic", Some(draw)), |harness| {
        Box::pin(async move {
            let relayed = harness
                .daemon
                .answer_for_head(IncomingMessage {
                    id: "m1".to_owned(),
                    author_id: OWNER.to_owned(),
                    channel_id: String::new(),
                    author_name: None,
                    content: "!gen-image a lighthouse".to_owned(),
                    attachments: Vec::new(),
                    from_interface: false,
                })
                .await;

            let crate::node::protocol::Relayed::File { bytes, .. } = relayed else {
                panic!("a drawn picture comes back as a file: {relayed:?}");
            };
            assert_eq!(bytes, PNG.to_vec());
            assert_eq!(asked.lock().unwrap().len(), 1);
            assert!(
                harness.files.lock().unwrap().is_empty(),
                "the head posts it"
            );
        })
    })
    .await;
}
