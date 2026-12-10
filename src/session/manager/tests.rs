//! Tests for the session manager, ported from `manager_test.ts`.

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use tokio::sync::watch;

use super::{
    CreatedThread, Delivery, DetachedRequest, FoundView, MadeThread, ManagerOptions, NoStartPacing,
    SandboxPool, SessionManager, StartOutcome, StartPacer, Starter, ThreadFactory,
    opened_from_interface,
};
use crate::admission::scheduler::{Clock, Scheduler, Timer};
use crate::agent::client::AgentProcess;
use crate::config::live::LiveConfig;
use crate::config::schema::Config;
use crate::config::schema::SandboxBackend;
use crate::config::validate::validate_config;
use crate::log::{LogFields, Logger};
use crate::memory::handle::Memory;
use crate::memory::store::MemoryStore;
use crate::provider::discover::Catalog;
use crate::provider::models::AvailableModel;
use crate::provider::usage::SpentAccounts;
use crate::sandbox::backend::{
    CapabilityReport, Orphan, SandboxLaunch, SandboxLaunchError, SandboxUnavailableError,
};
use crate::sandbox::kage_providers::KageProviders;
use crate::sandbox::paths;
use crate::session::event::EndReason;
use crate::session::event::SessionEvent;
use crate::session::record::record_dir;
use crate::session::registry::{ThreadRecord, ThreadRegistry};
use crate::session::session::Unavailable;
use crate::session::session::{IncomingMessage, RunningBox, SessionHandle};
use crate::session::transcript::TRANSCRIPT_FILENAME;
use crate::session::views::{SessionView, ViewError};
use crate::storage::testing::{FakeProbe, pair, stat};
use crate::storage::{PAIR_RESERVE_BYTES, Plan, RootStat, SHARED_STATE_RESERVE_BYTES};

const OWNER: &str = "100000000000000001";

fn silent() -> Logger {
    Logger::new(LogFields::new(), Arc::new(|_level, _line| {}))
}

/// Waits until everything the test set going has run.
///
/// These tests run on a paused clock, which moves only once no task has
/// anything left to do, blocking work included. So this sleep ends when the
/// work has finished, however slow the host, rather than after a guess at how
/// long that takes.
async fn settle() {
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
}

/// An agent that answers its readiness call and then says nothing.
struct QuietAgent {
    queue: Mutex<std::collections::VecDeque<u8>>,
    written: Mutex<Vec<String>>,
    errors: Mutex<std::collections::VecDeque<u8>>,
    closed: Mutex<bool>,
    exit: watch::Receiver<Option<i32>>,
}

#[derive(Clone)]
struct QuietControls {
    fake: Arc<QuietAgent>,
    sender: Arc<Mutex<Option<watch::Sender<Option<i32>>>>>,
}

impl QuietAgent {
    fn new() -> (Arc<Self>, QuietControls) {
        let (exit_sender, exit_receiver) = watch::channel(None);
        let fake = Arc::new(Self {
            queue: Mutex::new(std::collections::VecDeque::new()),
            written: Mutex::new(Vec::new()),
            errors: Mutex::new(std::collections::VecDeque::new()),
            closed: Mutex::new(false),
            exit: exit_receiver.clone(),
        });
        let controls = QuietControls {
            fake: Arc::clone(&fake),
            sender: Arc::new(Mutex::new(Some(exit_sender))),
        };
        (fake, controls)
    }
}

impl QuietControls {
    fn send(&self, record: &serde_json::Value) {
        self.fake
            .queue
            .lock()
            .unwrap()
            .extend(format!("{record}\n").into_bytes());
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
        if let Some(sender) = self.sender.lock().unwrap().take() {
            let _ = sender.send(Some(code));
        }
    }
}

impl AgentProcess for QuietAgent {
    fn write(&self, bytes: &[u8]) -> std::io::Result<()> {
        let line = String::from_utf8_lossy(bytes).trim().to_owned();
        let parsed = serde_json::from_str::<Value>(&line).ok();
        let id = parsed
            .as_ref()
            .and_then(|parsed| parsed.get("id")?.as_u64());
        let method = parsed
            .as_ref()
            .and_then(|parsed| parsed.get("method")?.as_str())
            .unwrap_or_default()
            .to_owned();
        self.written.lock().unwrap().push(line);
        // Answers the daemon's requests the way the agent would: the
        // handshake opens one session, and commands succeed. A resume
        // reopens the recording it names. Answers the agent sends itself
        // carry no method and are left alone.
        let result = match method.as_str() {
            "initialize" => Some(json!({ "protocolVersion": 1 })),
            "session/new" => Some(json!({ "sessionId": "s-1" })),
            "session/resume" | "session/load" => Some(json!({
                "sessionId": parsed
                    .as_ref()
                    .and_then(|parsed| parsed.get("params"))
                    .and_then(|params| params.get("sessionId"))
                    .cloned()
                    .unwrap_or_else(|| json!("s-1")),
            })),
            "session/set_config_option" | "_kage/session/compact" => Some(json!({})),
            _ => None,
        };
        if let (Some(id), Some(result)) = (id, result) {
            self.queue.lock().unwrap().extend(
                json!({ "jsonrpc": "2.0", "id": id, "result": result })
                    .to_string()
                    .into_bytes(),
            );
            self.queue.lock().unwrap().push_back(b'\n');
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
                tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            }
        })
    }

    fn read_stderr<'a>(
        &'a self,
        buf: &'a mut [u8],
    ) -> Pin<Box<dyn Future<Output = std::io::Result<usize>> + Send + 'a>> {
        Box::pin(async move {
            let mut errors = self.errors.lock().unwrap();
            let count = errors.len().min(buf.len());
            if count > 0 {
                for (index, byte) in errors.drain(..count).enumerate() {
                    buf[index] = byte;
                }
            }
            Ok(count)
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

/// A sandbox whose launches are quiet agents the manager drives.
struct FakeSandbox {
    launched: Mutex<Vec<SandboxLaunch>>,
    agents: Mutex<Vec<(Arc<QuietAgent>, QuietControls)>>,
    orphans: Mutex<Vec<Orphan>>,
    removed: Mutex<Vec<String>>,
    gone: Mutex<Option<String>>,
}

impl FakeSandbox {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            launched: Mutex::new(Vec::new()),
            agents: Mutex::new(Vec::new()),
            orphans: Mutex::new(Vec::new()),
            removed: Mutex::new(Vec::new()),
            gone: Mutex::new(None),
        })
    }

    fn written(&self) -> String {
        self.agents
            .lock()
            .unwrap()
            .first()
            .map(|(agent, _)| agent.written.lock().unwrap().join("\n"))
            .unwrap_or_default()
    }

    /// Settles the newest agent's turn, the way a finished model would.
    ///
    /// The prompt's answer is what ends a turn, so the outstanding
    /// `session/prompt` is answered. An iteration end would only close one
    /// step of the agent's loop.
    fn settle_latest(&self) {
        let controls = self
            .agents
            .lock()
            .unwrap()
            .last()
            .map(|(_, controls)| controls.clone())
            .expect("no agent has been launched");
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
                "content": { "type": "text", "text": "done" } } },
        }));
        controls.send(&json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": { "sessionId": "s-1", "update": {
                "sessionUpdate": "usage_update",
                "used": 2, "size": 200_000, "cost": { "amount": 0 } } },
        }));
        let asked = self
            .written()
            .lines()
            .rev()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .find(|frame| frame.get("method").and_then(Value::as_str) == Some("session/prompt"))
            .and_then(|frame| frame["id"].as_u64());
        if let Some(id) = asked {
            controls.send(&json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": { "stopReason": "end_turn" },
            }));
        }
    }
}

impl SandboxPool for FakeSandbox {
    fn probe(
        &self,
    ) -> Pin<Box<dyn Future<Output = Result<CapabilityReport, SandboxUnavailableError>> + Send + '_>>
    {
        Box::pin(async move {
            Ok(CapabilityReport {
                backend: SandboxBackend::Bailey,
                gaps: Vec::new(),
                notes: Vec::new(),
                kage_providers: KageProviders::default(),
            })
        })
    }

    fn launch(
        self: Arc<Self>,
        launch: SandboxLaunch,
    ) -> Pin<Box<dyn Future<Output = Result<RunningBox, SandboxLaunchError>> + Send>> {
        Box::pin(async move {
            let (agent, controls) = QuietAgent::new();
            if let Some(reason) = self.gone.lock().unwrap().clone() {
                agent
                    .errors
                    .lock()
                    .unwrap()
                    .extend(format!("{reason}\n").into_bytes());
                controls.end(1);
            }
            self.agents.lock().unwrap().push((agent, controls.clone()));
            self.launched.lock().unwrap().push(launch.clone());
            let project_path = launch.project_path.clone();
            Ok(RunningBox {
                process: controls.fake.clone(),
                to_host_path: Arc::new(move |path: &str| {
                    paths::host_path_under("/workspace", &project_path, path)
                }),
                stop: Arc::new(move || {
                    controls.end(0);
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
}

/// Threads a test can inspect: what was created, and what was let go.
struct FakeThreads {
    created: Mutex<Vec<String>>,
    released: Mutex<Vec<String>>,
    closed: Arc<Mutex<Vec<EndReason>>>,
    notices: Arc<Mutex<Vec<String>>>,
    refuse: Mutex<Option<String>>,
    refusal_hook: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
    next: Mutex<u32>,
}

impl FakeThreads {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            created: Mutex::new(Vec::new()),
            released: Mutex::new(Vec::new()),
            closed: Arc::new(Mutex::new(Vec::new())),
            notices: Arc::new(Mutex::new(Vec::new())),
            refuse: Mutex::new(None),
            refusal_hook: Mutex::new(None),
            next: Mutex::new(1),
        })
    }

    fn on_refusal(&self, hook: Option<Arc<dyn Fn() + Send + Sync>>) {
        *self.refusal_hook.lock().unwrap() = hook;
    }

    fn run_refusal_hook(&self) {
        let hook = self.refusal_hook.lock().unwrap().clone();
        if let Some(hook) = hook {
            hook();
        }
    }

    fn view(&self) -> Arc<QuietView> {
        Arc::new(QuietView {
            closed: Arc::clone(&self.closed),
            notices: Arc::clone(&self.notices),
        })
    }

    fn refuse_with(&self, why: Option<&str>) {
        *self.refuse.lock().unwrap() = why.map(str::to_owned);
    }

    fn made(&self) -> Vec<String> {
        self.created.lock().unwrap().clone()
    }
}

/// A thread view that keeps only what a manager test needs to look at.
struct QuietView {
    closed: Arc<Mutex<Vec<EndReason>>>,
    notices: Arc<Mutex<Vec<String>>>,
}

impl SessionView for QuietView {
    fn observe<'a>(
        &'a self,
        event: &'a SessionEvent,
    ) -> Pin<Box<dyn Future<Output = Result<(), ViewError>> + Send + 'a>> {
        Box::pin(async move {
            if let SessionEvent::Close { reason } = event {
                self.closed.lock().unwrap().push(*reason);
            }
            if let SessionEvent::Notice { text, .. } = event {
                self.notices.lock().unwrap().push(text.clone());
            }
            Ok(())
        })
    }
}

impl ThreadFactory for FakeThreads {
    fn create(self: Arc<Self>, _message: IncomingMessage, name: String) -> MadeThread {
        Box::pin(async move {
            if let Some(refuse) = self.refuse.lock().unwrap().clone() {
                self.run_refusal_hook();
                return Err(refuse);
            }
            self.created.lock().unwrap().push(name);
            let id = format!("thread-{}", *self.next.lock().unwrap());
            *self.next.lock().unwrap() += 1;
            Ok(CreatedThread {
                id,
                view: self.view(),
            })
        })
    }

    fn open(self: Arc<Self>, name: String, _opener: String) -> MadeThread {
        Box::pin(async move {
            if let Some(refuse) = self.refuse.lock().unwrap().clone() {
                self.run_refusal_hook();
                return Err(refuse);
            }
            self.created.lock().unwrap().push(name);
            let id = format!("thread-{}", *self.next.lock().unwrap());
            *self.next.lock().unwrap() += 1;
            Ok(CreatedThread {
                id,
                view: self.view(),
            })
        })
    }

    fn port_for(self: Arc<Self>, thread_id: String) -> FoundView {
        Box::pin(async move {
            if thread_id.starts_with("thread-") {
                return Some(self.view() as Arc<dyn SessionView>);
            }
            None
        })
    }

    fn release(&self, thread_id: &str) {
        self.released.lock().unwrap().push(thread_id.to_owned());
    }
}

/// A start pacer a test releases one start at a time.
///
/// Each caller takes a ticket and waits until the test advances `allowed`.
/// A start waiting here has not reached admission, so the scheduler's slot
/// count shows exactly how many starts have been let through.
struct FakeStartPacer {
    state: Arc<Mutex<PacerState>>,
    allowed_tx: tokio::sync::watch::Sender<usize>,
}

struct PacerState {
    waiting: usize,
    issued: usize,
    taken: usize,
}

impl FakeStartPacer {
    fn new() -> Self {
        let (allowed_tx, _) = tokio::sync::watch::channel(0);
        Self {
            state: Arc::new(Mutex::new(PacerState {
                waiting: 0,
                issued: 0,
                taken: 0,
            })),
            allowed_tx,
        }
    }

    /// How many starts have been let through admission.
    fn admitted(&self) -> usize {
        self.state.lock().unwrap().taken
    }

    /// How many starts are waiting for a slot.
    fn waiting(&self) -> usize {
        self.state.lock().unwrap().waiting
    }

    /// Lets one waiting start through.
    fn release_one(&self) {
        self.allowed_tx.send_modify(|allowed| *allowed += 1);
    }
}

impl StartPacer for FakeStartPacer {
    fn pace(&self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        let state = Arc::clone(&self.state);
        let mut allowed = self.allowed_tx.subscribe();
        Box::pin(async move {
            let ticket = {
                let mut state = state.lock().unwrap();
                let ticket = state.issued;
                state.issued += 1;
                state.waiting += 1;
                ticket
            };
            while *allowed.borrow() <= ticket {
                let _ = allowed.changed().await;
            }
            let mut state = state.lock().unwrap();
            state.taken += 1;
            state.waiting -= 1;
        })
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

fn message(content: &str, id: &str) -> IncomingMessage {
    IncomingMessage {
        id: id.to_owned(),
        author_id: OWNER.to_owned(),
        channel_id: String::new(),
        author_name: Some("amelia".to_owned()),
        content: content.to_owned(),
        attachments: Vec::new(),
        from_interface: false,
    }
}

struct Harness {
    manager: Arc<SessionManager>,
    sandbox: Arc<FakeSandbox>,
    threads: Arc<FakeThreads>,
    scheduler: Arc<Scheduler>,
    registry: Arc<Mutex<ThreadRegistry>>,
    spent_accounts: SpentAccounts,
    root: tempfile::TempDir,
}

fn config_with(root: &std::path::Path, overrides: &serde_json::Value) -> Config {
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
        "projectRoot": root.join("projects").display().to_string(),
        "stateDir": root.join("state").display().to_string(),
    });
    if let Some(overrides) = overrides.as_object() {
        for (key, value) in overrides {
            base[key.as_str()] = value.clone();
        }
    }
    validate_config(&base).expect("the test configuration is accepted")
}

async fn with_manager(run: impl FnOnce(&Harness) -> Pin<Box<dyn Future<Output = ()> + '_>>) {
    with_manager_options(&json!({}), None, run).await;
}

/// A manager that remembers, which is what puts a system prompt on a launch.
async fn with_remembering_manager(
    run: impl FnOnce(&Harness) -> Pin<Box<dyn Future<Output = ()> + '_>>,
) {
    with_everything(&json!({}), None, true, run).await;
}

async fn with_manager_options(
    overrides: &serde_json::Value,
    unavailable: Option<Unavailable>,
    run: impl FnOnce(&Harness) -> Pin<Box<dyn Future<Output = ()> + '_>>,
) {
    with_everything(overrides, unavailable, false, run).await;
}

async fn with_everything(
    overrides: &serde_json::Value,
    unavailable: Option<Unavailable>,
    remembering: bool,
    run: impl FnOnce(&Harness) -> Pin<Box<dyn Future<Output = ()> + '_>>,
) {
    with_models(overrides, unavailable, remembering, listed(), run).await;
}

/// The models the tests below name, as a host lists them.
///
/// A real daemon has a catalog built from the providers the configuration
/// defines, so a test that names a model is exercising the same lookup a real
/// one does. An empty list would say no model exists, and a name that matches
/// nothing is refused rather than passed on.
fn listed() -> Vec<AvailableModel> {
    [
        ("anthropic", "glm-5.3-air"),
        ("anthropic", "glm-5.3"),
        ("anthropic", "opus"),
        ("zai", "glm-5.3"),
        ("zai", "glm-5.3-flash"),
        ("openrouter", "glm-5.3-air"),
        ("muse", "muse-lite"),
        ("meta", "muse-spark-1.3-contributor"),
        ("meta", "muse"),
        ("meta", "one"),
        ("meta", "two"),
        ("anthropic", "other"),
        ("beta", "cheap"),
        ("beta", "glm-5.3-air"),
    ]
    .into_iter()
    .map(|(provider, id)| AvailableModel {
        provider: provider.to_owned(),
        id: id.to_owned(),
        default_level: None,
    })
    .collect()
}

async fn with_models(
    overrides: &serde_json::Value,
    unavailable: Option<Unavailable>,
    remembering: bool,
    available_models: Vec<AvailableModel>,
    run: impl FnOnce(&Harness) -> Pin<Box<dyn Future<Output = ()> + '_>>,
) {
    with_models_and_plan(
        |_root| overrides.clone(),
        unavailable,
        remembering,
        available_models,
        None::<fn(&std::path::Path, &Config) -> Arc<Plan>>,
        run,
    )
    .await;
}

async fn with_plan(
    overrides: impl FnOnce(&std::path::Path) -> serde_json::Value,
    stats: impl FnOnce(&std::path::Path) -> Vec<(String, RootStat)>,
    run: impl FnOnce(&Harness) -> Pin<Box<dyn Future<Output = ()> + '_>>,
) {
    with_models_and_plan(
        overrides,
        None,
        false,
        listed(),
        Some(move |root: &std::path::Path, settings: &Config| {
            let probe = stats(root)
                .into_iter()
                .fold(FakeProbe::new(), |probe, (path, stat)| {
                    probe.with(&path, stat)
                });
            let primary = pair(&settings.project_root, &settings.state_dir, true);
            let extra = settings.storage.as_ref().map_or_else(Vec::new, |storage| {
                storage
                    .roots
                    .iter()
                    .map(|root| pair(&root.project_root, &root.state_dir, false))
                    .collect()
            });
            Arc::new(Plan::from_pairs(primary, extra, Arc::new(probe)))
        }),
        run,
    )
    .await;
}

async fn with_models_and_plan<O, P>(
    overrides: O,
    unavailable: Option<Unavailable>,
    remembering: bool,
    available_models: Vec<AvailableModel>,
    plan: Option<P>,
    run: impl FnOnce(&Harness) -> Pin<Box<dyn Future<Output = ()> + '_>>,
) where
    O: FnOnce(&std::path::Path) -> serde_json::Value,
    P: FnOnce(&std::path::Path, &Config) -> Arc<Plan>,
{
    let root = tempfile::tempdir().expect("a temp directory");
    let settings = config_with(root.path(), &overrides(root.path()));
    let sandbox = FakeSandbox::new();
    let threads = FakeThreads::new();
    let registry = Arc::new(Mutex::new(ThreadRegistry::new(
        ThreadRegistry::path_for(root.path().display().to_string().as_str()),
        silent(),
    )));
    let scheduler = Scheduler::start(
        settings.limits.clone(),
        Arc::new(NoClock),
        5_000,
        300_000,
        750,
    );
    let id = Mutex::new(0);
    let catalog = Catalog::new(
        settings.agent.providers.clone(),
        available_models.clone(),
        settings.agent.aliases.clone(),
    );

    let storage = match plan {
        Some(build) => build(root.path(), &settings),
        None => Arc::new(Plan::for_host(&settings)),
    };
    let spent_accounts = SpentAccounts::default();
    let manager = Arc::new(SessionManager::new(ManagerOptions {
        config: LiveConfig::new(settings),
        storage,
        sandbox: Arc::clone(&sandbox) as Arc<dyn SandboxPool>,
        scheduler: Arc::clone(&scheduler),
        threads: Arc::clone(&threads) as Arc<dyn ThreadFactory>,
        registry: Arc::clone(&registry),
        deployment: "deployment-under-test".to_owned(),
        log: silent(),
        make_id: Some(Arc::new(move || {
            let mut id = id.lock().unwrap();
            *id += 1;
            format!("s{id}")
        })),
        unavailable,
        spent_accounts: spent_accounts.clone(),
        provider429: crate::provider::usage::Provider429Counter::default(),
        operator_ids: None,
        memory: remembering.then(|| {
            Memory::Local(Arc::new(
                MemoryStore::open(root.path().join("memory.db")).expect("the store opens"),
            ))
        }),
        describe_images: None,
        draw_image: None,
        speak_text: None,
        fetch_linked: None,
        public_url: None,
        catalog,
        delegate_base_url: None,
        now: Some(Arc::new(|| 1_000)),
        start_pacer: Arc::new(NoStartPacing),
        node_name: None,
    }));

    let harness = Harness {
        manager,
        sandbox,
        threads,
        scheduler,
        registry,
        spent_accounts,
        root,
    };

    run(&harness).await;

    harness.manager.shutdown().await;
}

/// A manager whose starts are spaced by `pacer`, for pacing tests.
async fn with_paced_manager(
    pacer: Arc<dyn StartPacer>,
    run: impl FnOnce(&Harness) -> Pin<Box<dyn Future<Output = ()> + '_>>,
) {
    let root = tempfile::tempdir().expect("a temp directory");
    let settings = config_with(root.path(), &json!({}));
    let storage = Arc::new(Plan::for_host(&settings));
    let sandbox = FakeSandbox::new();
    let threads = FakeThreads::new();
    let registry = Arc::new(Mutex::new(ThreadRegistry::new(
        ThreadRegistry::path_for(root.path().display().to_string().as_str()),
        silent(),
    )));
    let scheduler = Scheduler::start(
        settings.limits.clone(),
        Arc::new(NoClock),
        5_000,
        300_000,
        750,
    );
    let id = Mutex::new(0);
    let catalog = Catalog::new(
        settings.agent.providers.clone(),
        listed(),
        settings.agent.aliases.clone(),
    );
    let spent_accounts = SpentAccounts::default();
    let manager = Arc::new(SessionManager::new(ManagerOptions {
        config: LiveConfig::new(settings),
        storage,
        sandbox: Arc::clone(&sandbox) as Arc<dyn SandboxPool>,
        scheduler: Arc::clone(&scheduler),
        threads: Arc::clone(&threads) as Arc<dyn ThreadFactory>,
        registry: Arc::clone(&registry),
        deployment: "deployment-under-test".to_owned(),
        log: silent(),
        make_id: Some(Arc::new(move || {
            let mut id = id.lock().unwrap();
            *id += 1;
            format!("s{id}")
        })),
        unavailable: None,
        spent_accounts: spent_accounts.clone(),
        provider429: crate::provider::usage::Provider429Counter::default(),
        operator_ids: None,
        memory: None,
        describe_images: None,
        draw_image: None,
        speak_text: None,
        fetch_linked: None,
        public_url: None,
        catalog,
        delegate_base_url: None,
        now: Some(Arc::new(|| 1_000)),
        start_pacer: pacer,
        node_name: None,
    }));
    let harness = Harness {
        manager,
        sandbox,
        threads,
        scheduler,
        registry,
        spent_accounts,
        root,
    };
    run(&harness).await;
    harness.manager.shutdown().await;
}

fn started(outcome: &StartOutcome) -> &SessionHandle {
    outcome.session().expect("the session started")
}

fn refused_reason(outcome: &StartOutcome) -> String {
    outcome.refused_reason().to_owned()
}

#[tokio::test(start_paused = true)]
async fn every_launch_carries_the_deployment_id() {
    with_manager(|harness| {
        Box::pin(async move {
            harness.manager.start(message("go", "m1")).await;
            harness
                .manager
                .end_thread("thread-1", EndReason::Idle)
                .await;
            settle().await;
            harness
                .manager
                .resume("thread-1", message("carry on", "m2"))
                .await;

            let launched = harness.sandbox.launched.lock().unwrap();
            assert_eq!(launched.len(), 2);
            assert_eq!(launched[0].deployment, "deployment-under-test");
            assert_eq!(launched[1].deployment, "deployment-under-test");
        })
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn starting_a_session_creates_its_thread_project_and_state() {
    with_manager(|harness| {
        Box::pin(async move {
            let outcome = harness.manager.start(message("fix the parser", "m1")).await;

            assert!(outcome.is_started());
            assert_eq!(harness.threads.made(), ["fix the parser"]);
            assert!(harness.root.path().join("projects").join("s1").is_dir());
            assert_eq!(
                harness.sandbox.launched.lock().unwrap()[0].project_path,
                harness
                    .root
                    .path()
                    .join("projects")
                    .join("s1")
                    .display()
                    .to_string()
            );
            assert_eq!(
                harness
                    .registry
                    .lock()
                    .unwrap()
                    .get("thread-1")
                    .map(|record| record.project_name.clone()),
                Some("s1".to_owned())
            );
        })
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_start_on_an_extra_pair_keeps_everything_there() {
    with_plan(
        |root| {
            json!({
                "sandbox": { "disk": "0" },
                "storage": {
                    "roots": [{
                        "projectRoot": root.join("extra/projects").display().to_string(),
                        "stateDir": root.join("extra/state").display().to_string(),
                        "draining": false,
                    }],
                },
            })
        },
        |root| {
            vec![
                ("/".to_owned(), stat(1, 0)),
                (
                    root.join("projects").display().to_string(),
                    stat(10, PAIR_RESERVE_BYTES + 10),
                ),
                (
                    root.join("state").display().to_string(),
                    stat(10, SHARED_STATE_RESERVE_BYTES + 10),
                ),
                (
                    root.join("extra/projects").display().to_string(),
                    stat(2, PAIR_RESERVE_BYTES + 1000),
                ),
                (
                    root.join("extra/state").display().to_string(),
                    stat(2, PAIR_RESERVE_BYTES + 1000),
                ),
            ]
        },
        |harness| {
            Box::pin(async move {
                let outcome = harness.manager.start(message("go", "m1")).await;
                assert!(outcome.is_started());
                harness.sandbox.settle_latest();
                settle().await;

                let record = harness
                    .registry
                    .lock()
                    .unwrap()
                    .get("thread-1")
                    .cloned()
                    .expect("the session was recorded");
                let extra = harness.root.path().join("extra");
                assert_eq!(
                    record.state_dir,
                    extra.join("state").join("s1").display().to_string()
                );
                assert_eq!(
                    record.project_path,
                    extra.join("projects").join("s1").display().to_string()
                );
                assert_eq!(record.project_name, "s1");
                assert!(extra.join("state").join("s1").join("home").is_dir());
                assert!(extra.join("state").join("s1.record").is_dir());
                assert!(
                    extra
                        .join("state")
                        .join("s1.record")
                        .join(TRANSCRIPT_FILENAME)
                        .is_file()
                );
                assert!(extra.join("projects").join("s1").is_dir());
                assert!(!harness.root.path().join("projects").join("s1").exists());
                assert!(!harness.root.path().join("state").join("s1").exists());
                assert!(!harness.root.path().join("state").join("s1.record").exists());
            })
        },
    )
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_placement_refusal_creates_nothing_and_releases_the_slot() {
    with_plan(
        |root| {
            json!({
                "storage": {
                    "roots": [{
                        "projectRoot": root.join("extra/projects").display().to_string(),
                        "stateDir": root.join("extra/state").display().to_string(),
                        "draining": false,
                    }],
                },
            })
        },
        |root| {
            vec![
                ("/".to_owned(), stat(1, 0)),
                (root.join("projects").display().to_string(), stat(10, 0)),
                (root.join("state").display().to_string(), stat(10, 0)),
                (
                    root.join("extra/projects").display().to_string(),
                    stat(2, 0),
                ),
                (root.join("extra/state").display().to_string(), stat(2, 0)),
            ]
        },
        |harness| {
            Box::pin(async move {
                let outcome = harness.manager.start(message("go", "m1")).await;

                assert!(!outcome.is_started());
                assert!(refused_reason(&outcome).contains("no pair can take a session"));
                let extra = harness.root.path().join("extra");
                for path in [
                    harness.root.path().join("projects").join("s1"),
                    harness.root.path().join("state").join("s1"),
                    harness.root.path().join("state").join("s1.record"),
                    extra.join("projects").join("s1"),
                    extra.join("state").join("s1"),
                    extra.join("state").join("s1.record"),
                ] {
                    assert!(!path.exists(), "{} exists", path.display());
                }
                assert!(harness.threads.made().is_empty());
                assert!(harness.sandbox.launched.lock().unwrap().is_empty());
                assert_eq!(harness.scheduler.sessions(), 0);
            })
        },
    )
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_thread_failure_cleans_the_selected_pair_only() {
    with_plan(
        |root| {
            json!({
                "sandbox": { "disk": "0" },
                "storage": {
                    "roots": [{
                        "projectRoot": root.join("extra/projects").display().to_string(),
                        "stateDir": root.join("extra/state").display().to_string(),
                        "draining": false,
                    }],
                },
            })
        },
        |root| {
            vec![
                ("/".to_owned(), stat(1, 0)),
                (
                    root.join("projects").display().to_string(),
                    stat(10, PAIR_RESERVE_BYTES + 10),
                ),
                (
                    root.join("state").display().to_string(),
                    stat(10, SHARED_STATE_RESERVE_BYTES + 10),
                ),
                (
                    root.join("extra/projects").display().to_string(),
                    stat(2, PAIR_RESERVE_BYTES + 1000),
                ),
                (
                    root.join("extra/state").display().to_string(),
                    stat(2, PAIR_RESERVE_BYTES + 1000),
                ),
            ]
        },
        |harness| {
            Box::pin(async move {
                let extra = harness.root.path().join("extra");
                std::fs::create_dir_all(extra.join("state").join("s1.record"))
                    .expect("a record directory");
                harness.threads.refuse_with(Some("the channel is gone"));
                let outcome = harness.manager.start(message("go", "m1")).await;

                assert!(!outcome.is_started());
                assert!(!extra.join("state").join("s1").exists());
                assert!(!extra.join("state").join("s1.record").exists());
                assert!(!extra.join("projects").join("s1").exists());
                assert!(!harness.root.path().join("projects").join("s1").exists());
                assert!(!harness.root.path().join("state").join("s1").exists());
                assert!(!harness.root.path().join("state").join("s1.record").exists());
                assert_eq!(harness.scheduler.sessions(), 0);

                std::fs::create_dir_all(extra.join("projects").join("s2"))
                    .expect("a project directory");
                std::fs::write(extra.join("projects").join("s2").join("keep.txt"), "kept")
                    .expect("a file in the project");
                let second = harness.manager.start(message("go", "m2")).await;

                assert!(!second.is_started());
                assert!(extra.join("projects").join("s2").join("keep.txt").is_file());
                assert!(!extra.join("state").join("s2").exists());
                assert_eq!(harness.scheduler.sessions(), 0);

                let selected = extra.join("projects").join("s3");
                let keep = selected.join("keep.txt");
                let hook_keep = keep.clone();
                harness.threads.on_refusal(Some(Arc::new(move || {
                    std::fs::write(&hook_keep, "kept").expect("a file in the project");
                })));
                let third = harness.manager.start(message("go", "m3")).await;

                assert!(!third.is_started());
                assert!(keep.is_file());
                harness.threads.on_refusal(None);
                assert!(!extra.join("state").join("s3").exists());
                assert_eq!(harness.scheduler.sessions(), 0);

                // A project that was already there is kept even when empty,
                // because the session did not make it.
                std::fs::create_dir_all(extra.join("projects").join("s4"))
                    .expect("a project directory");
                let fourth = harness.manager.start(message("go", "m4")).await;

                assert!(!fourth.is_started());
                assert!(extra.join("projects").join("s4").is_dir());
                assert!(!extra.join("state").join("s4").exists());
                assert_eq!(harness.scheduler.sessions(), 0);
            })
        },
    )
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_zero_budget_still_passes_placement_with_the_reserve() {
    with_plan(
        |root| {
            json!({
                "sandbox": { "disk": "0" },
                "storage": {
                    "roots": [{
                        "projectRoot": root.join("extra/projects").display().to_string(),
                        "stateDir": root.join("extra/state").display().to_string(),
                        "draining": false,
                    }],
                },
            })
        },
        |root| {
            vec![
                ("/".to_owned(), stat(1, 0)),
                (
                    root.join("projects").display().to_string(),
                    stat(10, PAIR_RESERVE_BYTES - 1),
                ),
                (
                    root.join("state").display().to_string(),
                    stat(10, SHARED_STATE_RESERVE_BYTES + 10),
                ),
                (
                    root.join("extra/projects").display().to_string(),
                    stat(2, PAIR_RESERVE_BYTES),
                ),
                (
                    root.join("extra/state").display().to_string(),
                    stat(2, PAIR_RESERVE_BYTES),
                ),
            ]
        },
        |harness| {
            Box::pin(async move {
                let outcome = harness.manager.start(message("go", "m1")).await;

                assert!(outcome.is_started());
                assert_eq!(
                    harness.manager.state_dir_of("s1"),
                    Some(
                        harness
                            .root
                            .path()
                            .join("extra")
                            .join("state")
                            .join("s1")
                            .display()
                            .to_string()
                    )
                );
            })
        },
    )
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_draining_extra_is_not_selected() {
    with_plan(
        |root| {
            json!({
                "sandbox": { "disk": "0" },
                "storage": {
                    "roots": [{
                        "projectRoot": root.join("extra/projects").display().to_string(),
                        "stateDir": root.join("extra/state").display().to_string(),
                        "draining": true,
                    }],
                },
            })
        },
        |root| {
            vec![
                ("/".to_owned(), stat(1, 0)),
                (
                    root.join("projects").display().to_string(),
                    stat(10, PAIR_RESERVE_BYTES + 10),
                ),
                (
                    root.join("state").display().to_string(),
                    stat(10, SHARED_STATE_RESERVE_BYTES + 10),
                ),
                (
                    root.join("extra/projects").display().to_string(),
                    stat(2, PAIR_RESERVE_BYTES + 1000),
                ),
                (
                    root.join("extra/state").display().to_string(),
                    stat(2, PAIR_RESERVE_BYTES + 1000),
                ),
            ]
        },
        |harness| {
            Box::pin(async move {
                let outcome = harness.manager.start(message("go", "m1")).await;

                assert!(outcome.is_started());
                assert_eq!(
                    harness.manager.state_dir_of("s1"),
                    Some(
                        harness
                            .root
                            .path()
                            .join("state")
                            .join("s1")
                            .display()
                            .to_string()
                    )
                );
                assert!(harness.root.path().join("projects").join("s1").is_dir());
                assert!(
                    !harness
                        .root
                        .path()
                        .join("extra")
                        .join("projects")
                        .join("s1")
                        .exists()
                );
                assert!(
                    !harness
                        .root
                        .path()
                        .join("extra")
                        .join("state")
                        .join("s1")
                        .exists()
                );
            })
        },
    )
    .await;
}

/// A leading word and colon is part of what was asked, not a project name:
/// the agent is sent the whole message, and the session still works in a
/// directory of its own.
#[tokio::test(start_paused = true)]
async fn a_leading_name_and_colon_stays_in_the_prompt() {
    with_manager(|harness| {
        Box::pin(async move {
            let outcome = harness
                .manager
                .start(message("errand: fix the parser", "m1"))
                .await;
            settle().await;

            assert_eq!(started(&outcome).project().name, "s1");
            assert!(harness.sandbox.written().contains("errand: fix the parser"));
            assert!(!harness.root.path().join("projects").join("errand").exists());
        })
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn two_sessions_run_side_by_side_each_in_its_own_project() {
    with_manager(|harness| {
        Box::pin(async move {
            harness.manager.start(message("work", "m1")).await;
            let second = harness.manager.start(message("more work", "m2")).await;

            assert!(second.is_started());
            assert_eq!(harness.manager.sessions().len(), 2);
        })
    })
    .await;
}

/// A thread nobody can see would leave an agent running that nobody can stop.
#[tokio::test(start_paused = true)]
async fn no_thread_means_no_sandbox_and_the_slot_is_given_back() {
    with_manager(|harness| {
        Box::pin(async move {
            harness.threads.refuse_with(Some("the channel is gone"));

            let outcome = harness.manager.start(message("go", "m1")).await;

            assert!(!outcome.is_started());
            assert!(harness.sandbox.launched.lock().unwrap().is_empty());
            assert!(harness.manager.sessions().is_empty());
            // The slot came back, so the next start is not refused for want
            // of one.
            harness.threads.refuse_with(None);
            assert!(
                harness
                    .manager
                    .start(message("go", "m2"))
                    .await
                    .is_started()
            );
        })
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_spent_window_refuses_before_a_thread_or_a_sandbox_exists() {
    with_manager_options(
        &json!({}),
        Some(Arc::new(|_provider| {
            Box::pin(async { Some("come back at nine".to_owned()) })
                as Pin<Box<dyn Future<Output = Option<String>> + Send>>
        })),
        |harness| {
            Box::pin(async move {
                let outcome = harness.manager.start(message("go", "m1")).await;

                assert!(!outcome.is_started());
                assert!(refused_reason(&outcome).contains("come back at nine"));
                assert!(harness.threads.made().is_empty());
                assert!(harness.sandbox.launched.lock().unwrap().is_empty());
            })
        },
    )
    .await;
}

#[tokio::test(start_paused = true)]
async fn more_sessions_than_the_host_allows_are_refused_with_a_reason() {
    with_manager_options(
        &json!({ "limits": { "maxLiveSessions": 1 } }),
        None,
        |harness| {
            Box::pin(async move {
                harness.manager.start(message("one: work", "m1")).await;

                let second = harness.manager.start(message("two: work", "m2")).await;

                assert!(!second.is_started());
                assert!(refused_reason(&second).contains("session"));
            })
        },
    )
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_message_reaches_the_session_bound_to_its_thread_and_no_other() {
    with_manager(|harness| {
        Box::pin(async move {
            harness.manager.start(message("go", "m1")).await;

            assert!(
                harness
                    .manager
                    .deliver("thread-1", message("more", "m2"))
                    .await
            );
            assert!(
                !harness
                    .manager
                    .deliver("thread-404", message("more", "m3"))
                    .await
            );
        })
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_session_that_ends_lets_go_of_its_thread_and_can_be_resumed() {
    with_manager(|harness| {
        Box::pin(async move {
            harness.manager.start(message("go", "m1")).await;

            harness
                .manager
                .end_thread("thread-1", EndReason::Idle)
                .await;
            settle().await;

            assert!(harness.manager.for_thread("thread-1").is_none());
            assert!(harness.manager.is_finished_thread("thread-1"));
            assert_eq!(
                *harness.threads.released.lock().unwrap(),
                ["thread-1".to_owned()]
            );
            // Idling out is not being finished with: the history outlives the
            // sandbox.
            assert_eq!(
                harness
                    .registry
                    .lock()
                    .unwrap()
                    .get("thread-1")
                    .map(|record| record.session_id.clone()),
                Some("s1".to_owned())
            );
            assert!(harness.manager.can_resume("thread-1"));
            assert_eq!(harness.manager.resumable().len(), 1);
        })
    })
    .await;
}

/// Stopping is how somebody says they are finished with a thread.
#[tokio::test(start_paused = true)]
async fn a_session_that_was_stopped_is_not_offered_for_resuming() {
    with_manager(|harness| {
        Box::pin(async move {
            harness.manager.start(message("go", "m1")).await;

            harness
                .manager
                .end_thread("thread-1", EndReason::Stopped)
                .await;
            settle().await;

            harness.registry.lock().unwrap().load();
            assert!(
                harness
                    .registry
                    .lock()
                    .unwrap()
                    .get("thread-1")
                    .unwrap()
                    .stopped
            );
            assert!(!harness.manager.can_resume("thread-1"));
            assert!(harness.manager.resumable().is_empty());
            assert!(harness.manager.state_dir_of("s1").is_none());
            assert!(harness.manager.thread_id_for("s1").is_none());
            assert!(
                !harness
                    .manager
                    .resume("thread-1", message("carry on", "m2"))
                    .await
                    .is_started()
            );
            assert_eq!(
                harness
                    .manager
                    .deliver_to_session("s1", message("carry on", "m3"))
                    .await,
                Delivery::NoSuchSession
            );
            assert_eq!(harness.sandbox.launched.lock().unwrap().len(), 1);
        })
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn resuming_picks_the_thread_up_where_it_stopped() {
    with_manager(|harness| {
        Box::pin(async move {
            harness.manager.start(message("go", "m1")).await;
            harness
                .manager
                .end_thread("thread-1", EndReason::Idle)
                .await;
            settle().await;

            let outcome = harness
                .manager
                .resume("thread-1", message("carry on", "m2"))
                .await;

            assert!(outcome.is_started());
            assert_eq!(started(&outcome).id(), "s1");
            let launched = harness.sandbox.launched.lock().unwrap();
            assert!(launched[1].resume);
            assert_eq!(
                launched[1].state_dir,
                harness
                    .root
                    .path()
                    .join("state")
                    .join("s1")
                    .display()
                    .to_string()
            );
        })
    })
    .await;
}

/// A new exchange labelled with a number already used reads as the same one.
#[tokio::test(start_paused = true)]
async fn a_resumed_session_carries_on_the_turn_numbering() {
    with_manager(|harness| {
        Box::pin(async move {
            harness.manager.start(message("go", "m1")).await;
            harness
                .manager
                .end_thread("thread-1", EndReason::Idle)
                .await;
            settle().await;
            let state = harness
                .root
                .path()
                .join("state")
                .join("s1")
                .display()
                .to_string();
            let record = record_dir(state.as_str());
            let transcript = std::path::Path::new(&record).join(TRANSCRIPT_FILENAME);
            let written = std::fs::read_to_string(&transcript).unwrap();
            assert!(written.contains("\"turn\":1"));

            harness
                .manager
                .resume("thread-1", message("carry on", "m2"))
                .await;

            let after = std::fs::read_to_string(&transcript).unwrap();
            assert!(after.contains("\"turn\":2"));
        })
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_thread_this_daemon_never_saw_is_not_resumed() {
    with_manager(|harness| {
        Box::pin(async move {
            let outcome = harness
                .manager
                .resume("thread-404", message("carry on", "m1"))
                .await;

            assert!(!outcome.is_started());
            assert!(refused_reason(&outcome).contains("not one of mine to resume"));
        })
    })
    .await;
}

/// A thread a sweep holds is not reopened under it, and is again once the
/// sweep lets it go.
#[tokio::test(start_paused = true)]
async fn a_thread_held_by_a_sweep_is_not_resumed_until_it_is_let_go() {
    with_manager(|harness| {
        Box::pin(async move {
            harness.manager.start(message("go", "m1")).await;
            harness
                .manager
                .end_thread("thread-1", EndReason::Idle)
                .await;
            settle().await;

            let claim = harness.manager.claim_thread("thread-1").expect("claimed");
            assert!(harness.manager.claim_thread("thread-1").is_none());
            let outcome = harness
                .manager
                .resume("thread-1", message("carry on", "m2"))
                .await;
            assert!(refused_reason(&outcome).contains("being reopened or cleaned up"));

            drop(claim);
            let outcome = harness
                .manager
                .resume("thread-1", message("carry on", "m3"))
                .await;
            assert!(outcome.is_started());
        })
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_thread_that_already_has_a_session_is_not_resumed_on_top_of_it() {
    with_manager(|harness| {
        Box::pin(async move {
            harness.manager.start(message("go", "m1")).await;

            let outcome = harness
                .manager
                .resume("thread-1", message("again", "m2"))
                .await;

            assert!(!outcome.is_started());
            assert!(refused_reason(&outcome).contains("already has a live session"));
        })
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn an_unavailable_extra_root_refuses_a_resume() {
    with_plan(
        |root| {
            json!({
                "sandbox": { "disk": "0" },
                "storage": {
                    "roots": [{
                        "projectRoot": root.join("extra/projects").display().to_string(),
                        "stateDir": root.join("extra/state").display().to_string(),
                        "draining": false,
                    }],
                },
            })
        },
        |root| {
            vec![
                ("/".to_owned(), stat(1, 0)),
                (
                    root.join("projects").display().to_string(),
                    stat(10, PAIR_RESERVE_BYTES + 10),
                ),
                (
                    root.join("state").display().to_string(),
                    stat(10, SHARED_STATE_RESERVE_BYTES + 10),
                ),
            ]
        },
        |harness| {
            Box::pin(async move {
                harness.manager.start(message("go", "m1")).await;
                harness
                    .manager
                    .end_thread("thread-1", EndReason::Idle)
                    .await;
                settle().await;

                let extra = harness.root.path().join("extra");
                let state = extra.join("state").join("s1");
                let project = extra.join("projects").join("s1");
                let mut record = harness
                    .registry
                    .lock()
                    .unwrap()
                    .get("thread-1")
                    .cloned()
                    .expect("the session was recorded");
                record.state_dir = state.display().to_string();
                record.project_path = project.display().to_string();
                harness.registry.lock().unwrap().remember(record.clone());

                let outcome = harness
                    .manager
                    .resume("thread-1", message("carry on", "m2"))
                    .await;

                assert!(!outcome.is_started());
                let reason = refused_reason(&outcome);
                assert!(reason.contains("cannot resume s1"));
                assert!(reason.contains(&state.display().to_string()));
                assert!(reason.contains(&extra.join("state").display().to_string()));
                assert_eq!(harness.sandbox.launched.lock().unwrap().len(), 1);
                assert!(harness.manager.for_thread("thread-1").is_none());
                assert!(harness.root.path().join("state").join("s1").exists());
                assert!(!state.exists());
                assert!(!project.exists());
                assert_eq!(
                    harness.registry.lock().unwrap().get("thread-1").cloned(),
                    Some(record)
                );
                assert_eq!(harness.scheduler.sessions(), 0);

                let again = harness
                    .manager
                    .resume("thread-1", message("carry on", "m3"))
                    .await;
                assert!(!again.is_started());
                let again_reason = refused_reason(&again);
                assert_eq!(again_reason, reason);
                assert!(!again_reason.contains("being reopened"));
                assert_eq!(harness.scheduler.sessions(), 0);
            })
        },
    )
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_state_directory_outside_every_root_refuses_a_resume() {
    with_plan(
        |root| {
            json!({
                "sandbox": { "disk": "0" },
                "storage": {
                    "roots": [{
                        "projectRoot": root.join("extra/projects").display().to_string(),
                        "stateDir": root.join("extra/state").display().to_string(),
                        "draining": false,
                    }],
                },
            })
        },
        |root| {
            vec![
                ("/".to_owned(), stat(1, 0)),
                (
                    root.join("projects").display().to_string(),
                    stat(10, PAIR_RESERVE_BYTES + 1000),
                ),
                (
                    root.join("state").display().to_string(),
                    stat(10, SHARED_STATE_RESERVE_BYTES + 1000),
                ),
                (
                    root.join("extra/projects").display().to_string(),
                    stat(2, PAIR_RESERVE_BYTES + 10),
                ),
                (
                    root.join("extra/state").display().to_string(),
                    stat(2, PAIR_RESERVE_BYTES + 10),
                ),
            ]
        },
        |harness| {
            Box::pin(async move {
                let first = harness.manager.start(message("go", "m1")).await;
                assert!(first.is_started(), "{}", refused_reason(&first));
                harness
                    .manager
                    .end_thread("thread-1", EndReason::Idle)
                    .await;
                settle().await;

                let outside = harness.root.path().join("outside");
                let state = outside.join("s1");
                let project = outside.join("projects").join("s1");
                let mut record = harness
                    .registry
                    .lock()
                    .unwrap()
                    .get("thread-1")
                    .cloned()
                    .expect("the session was recorded");
                record.state_dir = state.display().to_string();
                record.project_path = project.display().to_string();
                harness.registry.lock().unwrap().remember(record);

                let outcome = harness
                    .manager
                    .resume("thread-1", message("carry on", "m2"))
                    .await;

                assert!(!outcome.is_started());
                let reason = refused_reason(&outcome);
                assert!(reason.contains("cannot resume s1"));
                assert!(reason.contains("not under any configured state root"));
                assert!(!state.exists());
                assert!(!project.exists());
                assert_eq!(harness.sandbox.launched.lock().unwrap().len(), 1);
                assert!(harness.root.path().join("state").join("s1").exists());
                assert_eq!(harness.scheduler.sessions(), 0);
            })
        },
    )
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_named_project_inside_a_state_root_refuses_a_resume() {
    with_plan(
        |root| {
            json!({
                "sandbox": { "disk": "0" },
                "storage": {
                    "roots": [{
                        "projectRoot": root.join("extra/projects").display().to_string(),
                        "stateDir": root.join("extra/state").display().to_string(),
                        "draining": false,
                    }],
                },
            })
        },
        |root| {
            vec![
                ("/".to_owned(), stat(1, 0)),
                (
                    root.join("projects").display().to_string(),
                    stat(10, PAIR_RESERVE_BYTES + 1000),
                ),
                (
                    root.join("state").display().to_string(),
                    stat(10, SHARED_STATE_RESERVE_BYTES + 1000),
                ),
                (
                    root.join("extra/projects").display().to_string(),
                    stat(2, PAIR_RESERVE_BYTES + 10),
                ),
                (
                    root.join("extra/state").display().to_string(),
                    stat(2, PAIR_RESERVE_BYTES + 10),
                ),
            ]
        },
        |harness| {
            Box::pin(async move {
                harness.manager.start(message("go", "m1")).await;
                harness
                    .manager
                    .end_thread("thread-1", EndReason::Idle)
                    .await;
                settle().await;

                let state = harness.root.path().join("state").join("s1");
                let mut record = harness
                    .registry
                    .lock()
                    .unwrap()
                    .get("thread-1")
                    .cloned()
                    .expect("the session was recorded");
                record.project_name = "named".to_owned();
                record.project_path = state.display().to_string();
                harness.registry.lock().unwrap().remember(record.clone());

                let outcome = harness
                    .manager
                    .resume("thread-1", message("carry on", "m2"))
                    .await;

                assert!(!outcome.is_started());
                let reason = refused_reason(&outcome);
                assert!(reason.contains("cannot resume s1"));
                assert!(reason.contains("inside a state root"));
                assert_eq!(harness.sandbox.launched.lock().unwrap().len(), 1);
                assert!(state.exists());
                assert!(harness.root.path().join("projects").join("s1").is_dir());
                assert_eq!(
                    harness.registry.lock().unwrap().get("thread-1").cloned(),
                    Some(record)
                );
                assert_eq!(harness.scheduler.sessions(), 0);
            })
        },
    )
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_named_project_under_an_unavailable_root_refuses_a_resume() {
    with_plan(
        |root| {
            json!({
                "sandbox": { "disk": "0" },
                "storage": {
                    "roots": [{
                        "projectRoot": root.join("extra/projects").display().to_string(),
                        "stateDir": root.join("extra/state").display().to_string(),
                        "draining": false,
                    }],
                },
            })
        },
        |root| {
            vec![
                ("/".to_owned(), stat(1, 0)),
                (
                    root.join("projects").display().to_string(),
                    stat(10, PAIR_RESERVE_BYTES + 10),
                ),
                (
                    root.join("state").display().to_string(),
                    stat(10, SHARED_STATE_RESERVE_BYTES + 10),
                ),
            ]
        },
        |harness| {
            Box::pin(async move {
                harness.manager.start(message("go", "m1")).await;
                harness
                    .manager
                    .end_thread("thread-1", EndReason::Idle)
                    .await;
                settle().await;

                let extra = harness.root.path().join("extra");
                let named = extra.join("projects").join("named");
                let mut record = harness
                    .registry
                    .lock()
                    .unwrap()
                    .get("thread-1")
                    .cloned()
                    .expect("the session was recorded");
                record.project_name = "named".to_owned();
                record.project_path = named.display().to_string();
                harness.registry.lock().unwrap().remember(record);

                let outcome = harness
                    .manager
                    .resume("thread-1", message("carry on", "m2"))
                    .await;

                assert!(!outcome.is_started());
                let reason = refused_reason(&outcome);
                assert!(reason.contains("cannot resume s1"));
                assert!(reason.contains(&named.display().to_string()));
                assert!(reason.contains(&extra.join("projects").display().to_string()));
                assert!(!named.exists());
                assert_eq!(harness.sandbox.launched.lock().unwrap().len(), 1);
                assert!(harness.root.path().join("state").join("s1").exists());
                assert_eq!(harness.scheduler.sessions(), 0);
            })
        },
    )
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_resume_from_an_extra_pair_keeps_everything_there() {
    with_plan(
        |root| {
            json!({
                "sandbox": { "disk": "0" },
                "storage": {
                    "roots": [{
                        "projectRoot": root.join("extra/projects").display().to_string(),
                        "stateDir": root.join("extra/state").display().to_string(),
                        "draining": false,
                    }],
                },
            })
        },
        |root| {
            vec![
                ("/".to_owned(), stat(1, 0)),
                (
                    root.join("projects").display().to_string(),
                    stat(10, PAIR_RESERVE_BYTES + 10),
                ),
                (
                    root.join("state").display().to_string(),
                    stat(10, SHARED_STATE_RESERVE_BYTES + 10),
                ),
                (
                    root.join("extra/projects").display().to_string(),
                    stat(2, PAIR_RESERVE_BYTES + 1000),
                ),
                (
                    root.join("extra/state").display().to_string(),
                    stat(2, PAIR_RESERVE_BYTES + 1000),
                ),
            ]
        },
        |harness| {
            Box::pin(async move {
                let started = harness.manager.start(message("go", "m1")).await;
                assert!(started.is_started());
                harness.sandbox.settle_latest();
                settle().await;

                let extra = harness.root.path().join("extra");
                let record = harness
                    .registry
                    .lock()
                    .unwrap()
                    .get("thread-1")
                    .cloned()
                    .expect("the session was recorded");
                assert_eq!(
                    record.state_dir,
                    extra.join("state").join("s1").display().to_string()
                );
                assert_eq!(
                    record.project_path,
                    extra.join("projects").join("s1").display().to_string()
                );

                harness
                    .manager
                    .end_thread("thread-1", EndReason::Idle)
                    .await;
                settle().await;

                let outcome = harness
                    .manager
                    .resume("thread-1", message("carry on", "m2"))
                    .await;

                assert!(outcome.is_started());
                let launched = harness.sandbox.launched.lock().unwrap();
                assert_eq!(launched.len(), 2);
                assert!(launched[1].resume);
                assert_eq!(
                    launched[1].state_dir,
                    extra.join("state").join("s1").display().to_string()
                );
                assert_eq!(
                    launched[1].project_path,
                    extra.join("projects").join("s1").display().to_string()
                );
                assert!(!harness.root.path().join("state").join("s1").exists());
                assert!(!harness.root.path().join("projects").join("s1").exists());
            })
        },
    )
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_resume_uses_the_resolved_project_path() {
    with_plan(
        |root| {
            json!({
                "sandbox": { "disk": "0" },
                "storage": {
                    "roots": [{
                        "projectRoot": root.join("extra/projects").display().to_string(),
                        "stateDir": root.join("extra/state").display().to_string(),
                        "draining": false,
                    }],
                },
            })
        },
        |root| {
            vec![
                ("/".to_owned(), stat(1, 0)),
                (
                    root.join("projects").display().to_string(),
                    stat(10, PAIR_RESERVE_BYTES + 10),
                ),
                (
                    root.join("state").display().to_string(),
                    stat(10, SHARED_STATE_RESERVE_BYTES + 10),
                ),
                (
                    root.join("extra/projects").display().to_string(),
                    stat(2, PAIR_RESERVE_BYTES + 1000),
                ),
                (
                    root.join("extra/state").display().to_string(),
                    stat(2, PAIR_RESERVE_BYTES + 1000),
                ),
            ]
        },
        |harness| {
            Box::pin(async move {
                let started = harness.manager.start(message("go", "m1")).await;
                assert!(started.is_started());
                harness.sandbox.settle_latest();
                settle().await;

                harness
                    .manager
                    .end_thread("thread-1", EndReason::Idle)
                    .await;
                settle().await;

                let extra = harness.root.path().join("extra");
                std::os::unix::fs::symlink(extra.join("projects"), extra.join("link"))
                    .expect("a symlink");

                let mut record = harness
                    .registry
                    .lock()
                    .unwrap()
                    .get("thread-1")
                    .cloned()
                    .expect("the session was recorded");
                record.project_path = extra.join("link").join("s1").display().to_string();
                harness.registry.lock().unwrap().remember(record);

                let outcome = harness
                    .manager
                    .resume("thread-1", message("carry on", "m2"))
                    .await;

                assert!(outcome.is_started());
                let launched = harness.sandbox.launched.lock().unwrap();
                assert_eq!(launched.len(), 2);
                assert!(launched[1].resume);
                assert_eq!(
                    launched[1].project_path,
                    extra.join("projects").join("s1").display().to_string()
                );
                assert_eq!(
                    launched[1].state_dir,
                    extra.join("state").join("s1").display().to_string()
                );
            })
        },
    )
    .await;
}

/// Somebody invited before a restart must not be silently withdrawn.
#[tokio::test(start_paused = true)]
async fn who_was_invited_survives_the_session_ending_and_coming_back() {
    with_manager(|harness| {
        Box::pin(async move {
            let started_session = harness
                .manager
                .start(message("go", "m1"))
                .await
                .session()
                .cloned();
            started_session
                .as_ref()
                .expect("a session")
                .handle(IncomingMessage {
                    id: "m2".to_owned(),
                    author_id: OWNER.to_owned(),
                    channel_id: String::new(),
                    author_name: None,
                    content: "!allow <@200000000000000002>".to_owned(),
                    attachments: Vec::new(),
                    from_interface: false,
                })
                .await;
            assert_eq!(
                harness
                    .registry
                    .lock()
                    .unwrap()
                    .get("thread-1")
                    .map(|record| record.guests.clone()),
                Some(vec!["200000000000000002".to_owned()])
            );

            harness
                .manager
                .end_thread("thread-1", EndReason::Idle)
                .await;
            settle().await;
            let resumed = harness
                .manager
                .resume("thread-1", message("carry on", "m3"))
                .await;

            let guests = match resumed.session() {
                Some(session) => session.guest_list().await,
                None => Vec::new(),
            };
            assert_eq!(guests, vec!["200000000000000002".to_owned()]);
        })
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_view_can_be_attached_to_a_live_session_and_detached_again() {
    with_manager(|harness| {
        Box::pin(async move {
            harness.manager.start(message("go", "m1")).await;
            let watcher = harness.threads.view() as Arc<dyn SessionView>;

            let attached = harness.manager.attach_view("s1", watcher.clone()).await;
            assert!(attached.is_some());
            assert!(
                harness
                    .manager
                    .attach_view("nobody", watcher)
                    .await
                    .is_none()
            );
            if let Some(attached) = attached {
                attached.detach();
            }
        })
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn the_thread_a_session_belongs_to_is_known_live_or_remembered() {
    with_manager(|harness| {
        Box::pin(async move {
            harness.manager.start(message("go", "m1")).await;
            assert_eq!(
                harness.manager.thread_id_for("s1"),
                Some("thread-1".to_owned())
            );

            harness
                .manager
                .end_thread("thread-1", EndReason::Idle)
                .await;
            settle().await;

            assert_eq!(
                harness.manager.thread_id_for("s1"),
                Some("thread-1".to_owned())
            );
            assert_eq!(harness.manager.thread_id_for("s404"), None);
        })
    })
    .await;
}

/// A sandbox another deployment owns is never removed, and is named so the
/// caller can refuse the start.
#[tokio::test(start_paused = true)]
async fn a_foreign_sandbox_is_left_alone_and_reported() {
    with_manager(|harness| {
        Box::pin(async move {
            *harness.sandbox.orphans.lock().unwrap() = vec![
                Orphan {
                    name: "errand-mine".to_owned(),
                    deployment: Some("deployment-under-test".to_owned()),
                },
                Orphan {
                    name: "errand-theirs".to_owned(),
                    deployment: Some("another-deployment".to_owned()),
                },
            ];

            let swept = harness.manager.sweep_orphans().await;
            assert_eq!(swept.removed, 1);
            assert_eq!(swept.foreign, ["errand-theirs"]);
            assert_eq!(
                *harness.sandbox.removed.lock().unwrap(),
                ["errand-mine".to_owned()]
            );
        })
    })
    .await;
}

/// A sandbox that carries no label predates labels and stays ours to sweep.
#[tokio::test(start_paused = true)]
async fn an_unlabelled_sandbox_counts_as_ours() {
    with_manager(|harness| {
        Box::pin(async move {
            *harness.sandbox.orphans.lock().unwrap() = vec![Orphan {
                name: "errand-old".to_owned(),
                deployment: None,
            }];

            let swept = harness.manager.sweep_orphans().await;
            assert_eq!(
                swept,
                super::SweepResult {
                    removed: 1,
                    foreign: Vec::new(),
                }
            );
            assert_eq!(
                *harness.sandbox.removed.lock().unwrap(),
                ["errand-old".to_owned()]
            );
        })
    })
    .await;
}

/// With no deployment id of its own, only an unlabeled sandbox is ours. A
/// labelled sandbox belongs to the deployment named on it, so it is reported
/// as foreign rather than removed.
#[tokio::test(start_paused = true)]
async fn a_manager_without_a_deployment_id_sweeps_only_unlabelled_sandboxes() {
    // The manager fixture always carries an id; rebuild one with an empty id.
    let root = tempfile::tempdir().expect("a temp directory");
    let settings = config_with(root.path(), &json!({}));
    let storage = Arc::new(Plan::for_host(&settings));
    let sandbox = FakeSandbox::new();
    *sandbox.orphans.lock().unwrap() = vec![
        Orphan {
            name: "errand-old".to_owned(),
            deployment: None,
        },
        Orphan {
            name: "errand-theirs".to_owned(),
            deployment: Some("some-deployment".to_owned()),
        },
    ];
    let threads = FakeThreads::new();
    let registry = Arc::new(Mutex::new(ThreadRegistry::new(
        ThreadRegistry::path_for(root.path().display().to_string().as_str()),
        silent(),
    )));
    let scheduler = Scheduler::start(
        settings.limits.clone(),
        Arc::new(crate::admission::scheduler::SystemClock::new(|_| {})),
        5_000,
        300_000,
        750,
    );
    let catalog = Catalog::new(
        settings.agent.providers.clone(),
        listed(),
        settings.agent.aliases.clone(),
    );
    let manager = SessionManager::new(ManagerOptions {
        config: LiveConfig::new(settings),
        storage,
        sandbox: Arc::clone(&sandbox) as Arc<dyn SandboxPool>,
        scheduler: Arc::clone(&scheduler),
        threads: threads as Arc<dyn ThreadFactory>,
        registry,
        deployment: String::new(),
        log: silent(),
        make_id: None,
        unavailable: None,
        spent_accounts: SpentAccounts::default(),
        provider429: crate::provider::usage::Provider429Counter::default(),
        operator_ids: None,
        memory: None,
        describe_images: None,
        draw_image: None,
        speak_text: None,
        fetch_linked: None,
        public_url: None,
        catalog,
        delegate_base_url: None,
        now: Some(Arc::new(|| 1_000)),
        start_pacer: Arc::new(NoStartPacing),
        node_name: None,
    });

    let swept = manager.sweep_orphans().await;
    assert_eq!(swept.foreign, ["errand-theirs"]);
    assert_eq!(swept.removed, 1);
    assert_eq!(*sandbox.removed.lock().unwrap(), ["errand-old".to_owned()]);
}

/// A backend that reports a gone process has its reason written as a notice
/// naming the session. The session is not ended for a resource limit or a
/// bare exit code, because it may be resumed once a sandbox is available.
#[tokio::test(start_paused = true)]
async fn a_gone_process_is_reported_with_its_reason_and_not_as_a_resource_limit() {
    with_manager(|harness| {
        Box::pin(async move {
            *harness.sandbox.gone.lock().unwrap() =
                Some("the sandbox process is gone: its host died".to_owned());

            harness.manager.start(message("go", "m1")).await;
            settle().await;

            let notices = harness.threads.notices.lock().unwrap().clone();
            let notice = notices
                .iter()
                .find(|text| text.contains("process is gone"))
                .expect("a notice naming the lost process");
            assert!(notice.contains("s1"), "{notice}");
            assert!(notice.contains("is lost"), "{notice}");
            assert!(notice.contains("its host died"), "{notice}");
            let closed = harness.threads.closed.lock().unwrap().clone();
            assert!(!closed.contains(&EndReason::ResourceLimit), "{closed:?}");
        })
    })
    .await;
}

/// A crashed daemon must not leave containers running against a project.
#[tokio::test(start_paused = true)]
async fn sandboxes_left_by_a_previous_run_are_swept_before_anything_starts() {
    with_manager(|harness| {
        Box::pin(async move {
            let owned = |name: &str| Orphan {
                name: name.to_owned(),
                deployment: None,
            };
            *harness.sandbox.orphans.lock().unwrap() =
                vec![owned("errand-old-1"), owned("errand-old-2")];

            assert_eq!(
                harness.manager.sweep_orphans().await,
                super::SweepResult {
                    removed: 2,
                    foreign: Vec::new(),
                }
            );
            assert_eq!(
                *harness.sandbox.removed.lock().unwrap(),
                ["errand-old-1".to_owned(), "errand-old-2".to_owned()]
            );
        })
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn shutting_down_ends_every_live_session() {
    with_manager(|harness| {
        Box::pin(async move {
            harness.manager.start(message("one: work", "m1")).await;
            harness.manager.start(message("two: work", "m2")).await;
            settle().await;

            harness.manager.shutdown().await;

            assert!(harness.manager.sessions().is_empty());
            assert_eq!(
                *harness.threads.closed.lock().unwrap(),
                [EndReason::Shutdown, EndReason::Shutdown]
            );
        })
    })
    .await;
}

/// A session begun at a keyboard is still announced where a phone will see it.
#[tokio::test(start_paused = true)]
async fn a_session_started_with_no_message_still_gets_a_thread() {
    with_manager(|harness| {
        Box::pin(async move {
            let outcome = harness
                .manager
                .start_detached(DetachedRequest {
                    prompt: "fix the parser".to_owned(),
                    owner_id: "web-interface".to_owned(),
                    owner_name: Some("the interface".to_owned()),
                })
                .await;

            assert!(outcome.is_started());
            assert_eq!(harness.threads.made(), ["fix the parser"]);
            assert_eq!(
                harness
                    .registry
                    .lock()
                    .unwrap()
                    .get("thread-1")
                    .map(|record| record.owner_id.clone()),
                Some("web-interface".to_owned())
            );
        })
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_session_started_at_a_keyboard_gets_a_project_of_its_own() {
    with_manager(|harness| {
        Box::pin(async move {
            let outcome = harness
                .manager
                .start_detached(DetachedRequest {
                    prompt: "have a look at this".to_owned(),
                    owner_id: "web-interface".to_owned(),
                    owner_name: None,
                })
                .await;

            assert_eq!(
                outcome
                    .session()
                    .map(|session| session.project().name.clone()),
                Some("s1".to_owned())
            );
        })
    })
    .await;
}

/// The browser knows sessions, not threads: a thread is one of the surfaces.
#[tokio::test(start_paused = true)]
async fn a_session_can_be_written_to_by_its_own_identifier() {
    with_manager(|harness| {
        Box::pin(async move {
            harness.manager.start(message("go", "m1")).await;

            assert_eq!(
                harness
                    .manager
                    .deliver_to_session("s1", message("more", "m2"))
                    .await,
                Delivery::Sent
            );
            assert_eq!(
                harness
                    .manager
                    .deliver_to_session("s404", message("more", "m3"))
                    .await,
                Delivery::NoSuchSession
            );
        })
    })
    .await;
}

/// Sending to a stopped session is asking for it back.
#[tokio::test(start_paused = true)]
async fn writing_to_a_session_that_stopped_picks_it_up_again() {
    with_manager(|harness| {
        Box::pin(async move {
            harness.manager.start(message("go", "m1")).await;
            harness
                .manager
                .end_thread("thread-1", EndReason::Idle)
                .await;
            settle().await;

            assert_eq!(
                harness
                    .manager
                    .deliver_to_session("s1", message("carry on", "m2"))
                    .await,
                Delivery::Sent
            );
            assert_eq!(harness.manager.sessions().len(), 1);
        })
    })
    .await;
}

/// The thread is how most people wake a session, so the same invitation
/// holds there as from the interface.
#[tokio::test(start_paused = true)]
async fn a_stranger_posting_in_a_stopped_thread_does_not_wake_it() {
    with_manager(|harness| {
        Box::pin(async move {
            harness.manager.start(message("go", "m1")).await;
            harness
                .manager
                .end_thread("thread-1", EndReason::Idle)
                .await;
            settle().await;

            let mut stranger = message("wake up", "m2");
            stranger.author_id = "999999999999999999".to_owned();
            let outcome = harness.manager.resume("thread-1", stranger).await;

            assert!(outcome.refused_reason().contains("has not invited you"));
            assert!(harness.manager.sessions().is_empty());
            assert!(harness.manager.can_resume("thread-1"));
        })
    })
    .await;
}

/// Waking a session gives it a sandbox and tells its owner's thread, so only
/// somebody who may take part in it can do that.
#[tokio::test(start_paused = true)]
async fn a_stranger_cannot_wake_somebody_elses_stopped_session() {
    with_manager(|harness| {
        Box::pin(async move {
            harness.manager.start(message("go", "m1")).await;
            harness
                .manager
                .end_thread("thread-1", EndReason::Idle)
                .await;
            settle().await;

            let mut stranger = message("wake up", "m2");
            stranger.author_id = "999999999999999999".to_owned();
            assert_eq!(
                harness.manager.deliver_to_session("s1", stranger).await,
                Delivery::NotInvited
            );
            assert!(harness.manager.sessions().is_empty());
        })
    })
    .await;
}

/// A name no provider here serves is refused, so a typo costs a message rather
/// than a sandbox and a turn that fails at the provider.
#[tokio::test(start_paused = true)]
async fn a_model_nothing_serves_is_refused_rather_than_turned_away_later() {
    with_manager(|harness| {
        Box::pin(async move {
            for asked in [
                "no-such-model",
                "anthropic/no-such-model",
                "no-such-provider/glm-5.3-air",
            ] {
                let outcome = harness
                    .manager
                    .start(message(&format!("--model {asked} go"), "m1"))
                    .await;

                let StartOutcome::Refused { reason } = outcome else {
                    panic!("`{asked}` was accepted, so it would fail at the provider");
                };
                assert!(
                    reason.contains("no provider here serves"),
                    "the refusal does not say what was wrong: {reason}"
                );
            }
            // No sandbox was started for any of them.
            assert!(harness.sandbox.launched.lock().unwrap().is_empty());
        })
    })
    .await;
}

/// A host that lists no models cannot confirm one, so a name is refused rather
/// than taken on trust. An empty list is not permission for anything.
#[tokio::test(start_paused = true)]
async fn a_host_that_lists_no_models_refuses_a_named_one() {
    with_models(&json!({}), None, false, Vec::new(), |harness| {
        Box::pin(async move {
            let outcome = harness
                .manager
                .start(message("--model glm-5.3-air go", "m1"))
                .await;

            assert!(matches!(outcome, StartOutcome::Refused { .. }));
            assert!(harness.sandbox.launched.lock().unwrap().is_empty());
        })
    })
    .await;
}

/// A name several providers serve is a name that exists, so refusing it must
/// not say it does not. The refusal names the providers, which is what turns
/// a dead end into a one word edit.
#[tokio::test(start_paused = true)]
async fn a_model_several_providers_serve_is_refused_by_name_not_by_absence() {
    with_models(
        &json!({
            "agent": {
                "provider": "muse",
                "providers": {
                    "muse": { "credentialName": "MUSE_API_KEY", "credential": "secret" },
                    "anthropic": { "credentialName": "ANTHROPIC_API_KEY", "credential": "secret" },
                    "beta": { "credentialName": "BETA_API_KEY", "credential": "secret" },
                },
            },
        }),
        None,
        false,
        listed(),
        |harness| {
            Box::pin(async move {
                let outcome = harness
                    .manager
                    .start(message("-m glm-5.3-air go", "m1"))
                    .await;

                let StartOutcome::Refused { reason } = outcome else {
                    panic!("an ambiguous name was accepted");
                };
                assert!(
                    reason.contains("more than one provider serves"),
                    "the refusal says the model is missing rather than shared: {reason}"
                );
                assert!(
                    reason.contains("anthropic/glm-5.3-air"),
                    "the refusal does not name a provider that serves it: {reason}"
                );
                assert!(
                    reason.contains("beta/glm-5.3-air"),
                    "the refusal does not name a provider that serves it: {reason}"
                );
                assert!(harness.sandbox.launched.lock().unwrap().is_empty());

                // The qualification the refusal asks for is one that works.
                harness
                    .manager
                    .start(message("-m anthropic/glm-5.3-air go", "m2"))
                    .await;
                let launched = harness.sandbox.launched.lock().unwrap()[0].clone();
                assert_eq!(launched.provider, "anthropic");
                assert_eq!(launched.model.as_deref(), Some("glm-5.3-air"));
            })
        },
    )
    .await;
}

/// By the time there is a thread to type `!model` in, the session has already
/// started on whichever model the configuration named.
#[tokio::test(start_paused = true)]
async fn the_opening_message_can_choose_the_model_the_session_starts_on() {
    with_manager(|harness| {
        Box::pin(async move {
            harness
                .manager
                .start(message("--model glm-5.3-air look at this", "m1"))
                .await;

            let launched = harness.sandbox.launched.lock().unwrap();
            assert_eq!(launched[0].model, Some("glm-5.3-air".to_owned()));
            // The provider is untouched, because the value named no known one.
            assert_eq!(launched[0].provider, "anthropic");
        })
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_known_provider_in_front_of_the_model_switches_provider_too() {
    with_manager_options(
        &json!({
            "agent": {
                "provider": "anthropic",
                "providers": {
                    "anthropic": { "credentialName": "ANTHROPIC_API_KEY", "credential": "secret" },
                    "meta": { "baseUrl": "https://api.meta.example/v1" },
                },
            },
        }),
        None,
        |harness| {
            Box::pin(async move {
                harness
                    .manager
                    .start(message(
                        "--model meta/muse-spark-1.3-contributor:max look at this",
                        "m1",
                    ))
                    .await;

                let launched = harness.sandbox.launched.lock().unwrap();
                assert_eq!(launched[0].provider, "meta");
                // The thinking level rides along on the model, for the agent
                // to read.
                assert_eq!(
                    launched[0].model,
                    Some("muse-spark-1.3-contributor:max".to_owned())
                );
            })
        },
    )
    .await;
}

/// A node starts on the model its head chose, unless the opening message
/// names one, which wins as it does in a combined daemon.
#[tokio::test(start_paused = true)]
async fn a_given_model_is_used_unless_the_message_names_one() {
    with_manager(|harness| {
        Box::pin(async move {
            let given = Some("anthropic/glm-5.3-air".to_owned());
            harness
                .manager
                .start_on(message("look at this", "m1"), given.clone())
                .await;
            harness
                .manager
                .start_on(message("--model glm-5.3 look at that", "m2"), given)
                .await;

            let launched = harness.sandbox.launched.lock().unwrap();
            assert_eq!(launched[0].model, Some("glm-5.3-air".to_owned()));
            assert_eq!(launched[1].model, Some("glm-5.3".to_owned()));
        })
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn the_flag_is_taken_off_the_prompt_the_agent_is_given() {
    with_manager(|harness| {
        Box::pin(async move {
            harness
                .manager
                .start(message("--model glm-5.3-air look at this", "m1"))
                .await;
            // Nothing of the flag survives into the work the session was
            // asked to do.
            assert_eq!(
                harness.manager.sessions()[0].project().prompt,
                "look at this"
            );
        })
    })
    .await;
}

/// Coming back on a different model is a change nobody asked for, and a quiet
/// one: the answers simply start reading differently.
#[tokio::test(start_paused = true)]
async fn a_resumed_thread_comes_back_on_the_model_it_was_started_with() {
    with_manager_options(
        &json!({
            "agent": {
                "provider": "anthropic",
                "providers": {
                    "anthropic": { "credentialName": "ANTHROPIC_API_KEY", "credential": "secret" },
                    "meta": { "baseUrl": "https://api.meta.example/v1" },
                },
            },
        }),
        None,
        |harness| {
            Box::pin(async move {
                harness
                    .manager
                    .start(message(
                        "--model meta/muse-spark-1.3-contributor:xhigh go",
                        "m1",
                    ))
                    .await;
                assert_eq!(harness.sandbox.launched.lock().unwrap()[0].provider, "meta");
                harness
                    .manager
                    .end_thread("thread-1", EndReason::Idle)
                    .await;
                settle().await;

                harness
                    .manager
                    .resume("thread-1", message("carry on", "m2"))
                    .await;

                let launched = harness.sandbox.launched.lock().unwrap();
                assert_eq!(launched[1].provider, "meta");
                assert_eq!(
                    launched[1].model,
                    Some("muse-spark-1.3-contributor:xhigh".to_owned())
                );
            })
        },
    )
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_thread_started_on_the_configured_model_still_resumes_on_it() {
    with_manager(|harness| {
        Box::pin(async move {
            harness.manager.start(message("go", "m1")).await;
            harness
                .manager
                .end_thread("thread-1", EndReason::Idle)
                .await;
            settle().await;

            harness
                .manager
                .resume("thread-1", message("carry on", "m2"))
                .await;

            // Nothing was chosen, so nothing is restored over the
            // configuration.
            assert_eq!(
                harness.sandbox.launched.lock().unwrap()[1].provider,
                "anthropic"
            );
        })
    })
    .await;
}

/// Typing the whole name every time is what a short one is for.
#[tokio::test(start_paused = true)]
async fn a_short_name_starts_the_session_on_the_model_it_stands_for() {
    with_manager_options(
        &json!({
            "agent": {
                "provider": "anthropic",
                "providers": {
                    "anthropic": { "credentialName": "ANTHROPIC_API_KEY", "credential": "secret" },
                    "meta": { "baseUrl": "https://api.meta.example/v1" },
                },
                "aliases": { "muse": "meta/muse-spark-1.3-contributor" },
            },
        }),
        None,
        |harness| {
            Box::pin(async move {
                harness
                    .manager
                    .start(message("--model muse:xhigh go", "m1"))
                    .await;

                let launched = harness.sandbox.launched.lock().unwrap();
                assert_eq!(launched[0].provider, "meta");
                assert_eq!(
                    launched[0].model,
                    Some("muse-spark-1.3-contributor:xhigh".to_owned())
                );
            })
        },
    )
    .await;
}

/// A turn that would not let go is not somebody saying they are done with the
/// thread, so what was being worked on is still there to pick up.
#[tokio::test(start_paused = true)]
async fn a_thread_force_stopped_for_not_answering_can_still_be_resumed() {
    with_manager(|harness| {
        Box::pin(async move {
            harness.manager.start(message("go", "m1")).await;

            harness
                .manager
                .end_thread("thread-1", EndReason::Unresponsive)
                .await;
            settle().await;

            // An unresponsive session stays resumable.
            assert!(harness.registry.lock().unwrap().get("thread-1").is_some());
            let outcome = harness
                .manager
                .resume("thread-1", message("carry on", "m2"))
                .await;
            assert!(outcome.is_started());
        })
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_deliberate_stop_still_ends_the_thread_for_good() {
    with_manager(|harness| {
        Box::pin(async move {
            harness.manager.start(message("go", "m1")).await;

            harness
                .manager
                .end_thread("thread-1", EndReason::Stopped)
                .await;
            settle().await;

            assert!(
                harness
                    .registry
                    .lock()
                    .unwrap()
                    .get("thread-1")
                    .unwrap()
                    .stopped
            );
            let outcome = harness
                .manager
                .resume("thread-1", message("carry on", "m2"))
                .await;
            assert!(!outcome.is_started());
        })
    })
    .await;
}

/// A thread that has been resumed can still be moved to another model, and
/// that has to be kept the same way a first run's is, or the move lasts only
/// until the next restart.
#[tokio::test(start_paused = true)]
async fn a_model_switch_inside_a_resumed_thread_is_remembered_too() {
    with_manager_options(
        &json!({
            "agent": {
                "provider": "anthropic",
                "providers": {
                    "anthropic": { "credentialName": "ANTHROPIC_API_KEY", "credential": "secret" },
                    "meta": { "baseUrl": "https://api.meta.example/v1" },
                },
            },
        }),
        None,
        |harness| {
            Box::pin(async move {
                harness
                    .manager
                    .start(message("--model meta/one go", "m1"))
                    .await;
                harness
                    .manager
                    .end_thread("thread-1", EndReason::Idle)
                    .await;
                settle().await;

                let resumed = harness
                    .manager
                    .resume("thread-1", message("carry on", "m2"))
                    .await;
                assert!(resumed.is_started());
                assert_eq!(
                    harness.sandbox.launched.lock().unwrap()[1].model,
                    Some("one".to_owned())
                );

                // Moved while resumed, the way `!model` does it.
                let session = started(&resumed);
                // The carry-on turn is still running; settle it, the way
                // the agent finishing would, before `!model` is accepted.
                harness.sandbox.settle_latest();
                settle().await;

                session.handle(message("!model two", "m9")).await;
                settle().await;

                assert_eq!(
                    harness
                        .registry
                        .lock()
                        .unwrap()
                        .get("thread-1")
                        .and_then(|record| record.model.clone()),
                    Some("two".to_owned())
                );
                harness
                    .manager
                    .end_thread("thread-1", EndReason::Idle)
                    .await;
                settle().await;

                // And the next resume comes back on it, not on what it
                // started with.
                harness
                    .manager
                    .resume("thread-1", message("again", "m3"))
                    .await;
                assert_eq!(
                    harness.sandbox.launched.lock().unwrap()[2].model,
                    Some("two".to_owned())
                );
            })
        },
    )
    .await;
}

/// Hitting the limit on the configured provider must not take the others with
/// it. The window that matters is the one the prompt would actually be
/// charged to, which the opening message may name with `-m`.
#[tokio::test(start_paused = true)]
async fn a_spent_default_provider_does_not_refuse_another_provider() {
    with_manager_options(
        &json!({
            "agent": {
                "provider": "anthropic",
                "providers": {
                    "anthropic": { "credentialName": "ANTHROPIC_API_KEY", "credential": "secret" },
                    "meta": { "baseUrl": "https://api.meta.example/v1" },
                },
            },
        }),
        Some(Arc::new(|provider: &str| {
            let known = provider.to_owned();
            Box::pin(async move {
                (known == "anthropic").then(|| "anthropic's usage window is spent".to_owned())
            }) as Pin<Box<dyn Future<Output = Option<String>> + Send>>
        })),
        |harness| {
            Box::pin(async move {
                // Only the configured provider is out of window.
                let started_session = harness
                    .manager
                    .start(message("-m meta/muse explain yourself", "m1"))
                    .await;
                assert!(started_session.is_started());
                assert_eq!(harness.sandbox.launched.lock().unwrap()[0].provider, "meta");
            })
        },
    )
    .await;
}

/// A view that keeps every notice it is shown.
struct Noticed(Mutex<Vec<String>>);

impl SessionView for Noticed {
    fn observe<'a>(
        &'a self,
        event: &'a SessionEvent,
    ) -> Pin<Box<dyn Future<Output = Result<(), ViewError>> + Send + 'a>> {
        if let SessionEvent::Notice { text, .. } = event {
            self.0.lock().unwrap().push(text.clone());
        }
        Box::pin(async { Ok(()) })
    }
}

/// A spent window starts the session on the first fallback with room rather
/// than turning the work away, and the thread is told why; with every
/// fallback spent too, it is turned away as before.
#[tokio::test(start_paused = true)]
async fn a_spent_window_falls_back_to_the_first_model_with_room() {
    let overrides = |fallback: serde_json::Value| {
        json!({
            "agent": {
                "provider": "anthropic",
                "providers": {
                    "anthropic": { "credentialName": "ANTHROPIC_API_KEY", "credential": "secret" },
                    "meta": { "baseUrl": "https://api.meta.example/v1" },
                },
                "fallback": fallback,
            },
        })
    };
    let spent_anthropic: Unavailable = Arc::new(|provider: &str| {
        let known = provider.to_owned();
        Box::pin(async move {
            (known == "anthropic").then(|| "anthropic's usage window is spent".to_owned())
        }) as Pin<Box<dyn Future<Output = Option<String>> + Send>>
    });

    with_manager_options(
        &overrides(json!(["anthropic/other", "meta/muse"])),
        Some(Arc::clone(&spent_anthropic)),
        |harness| {
            Box::pin(async move {
                let started = harness.manager.start(message("just go", "m1")).await;
                let session = started.session().expect("started on the fallback").clone();
                let launched = harness.sandbox.launched.lock().unwrap()[0].clone();
                assert_eq!(launched.provider, "meta");
                assert_eq!(launched.model.as_deref(), Some("muse"));

                let noticed = Arc::new(Noticed(Mutex::new(Vec::new())));
                assert!(
                    harness
                        .manager
                        .attach_view(session.id(), Arc::clone(&noticed) as Arc<dyn SessionView>)
                        .await
                        .is_some()
                );
                let noticed = noticed.0.lock().unwrap().join("\n");
                assert!(
                    noticed.contains("`anthropic` has spent its usage window, so this session runs on `meta/muse` instead"),
                    "{noticed}"
                );
            })
        },
    )
    .await;

    with_manager_options(
        &overrides(json!(["anthropic/other"])),
        Some(spent_anthropic),
        |harness| {
            Box::pin(async move {
                let refused = harness.manager.start(message("just go", "m1")).await;
                assert!(refused_reason(&refused).contains("usage window is spent"));
            })
        },
    )
    .await;
}

/// A spent account sends a new session to the configured fallback, as a
/// spent usage window does. With no fallback it is refused with the
/// provider's own message, before a sandbox starts.
#[tokio::test(start_paused = true)]
async fn a_spent_account_falls_back_or_refuses() {
    let overrides = json!({
        "agent": {
            "provider": "anthropic",
            "providers": {
                "anthropic": { "credentialName": "ANTHROPIC_API_KEY", "credential": "secret" },
                "meta": { "baseUrl": "https://api.meta.example/v1" },
            },
            "fallback": ["meta/muse"],
        },
    });
    let refusal = "anthropic has spent its budget, so this prompt cannot run; check billing. resets in 2 hours";

    with_manager_options(&overrides, None, |harness| {
        Box::pin(async move {
            harness.spent_accounts.mark("anthropic", refusal.to_owned());

            let started = harness.manager.start(message("just go", "m1")).await;
            assert!(
                started.is_started(),
                "the fallback was not used: {}",
                refused_reason(&started)
            );
            let launched = harness.sandbox.launched.lock().unwrap()[0].clone();
            assert_eq!(launched.provider, "meta");
            assert_eq!(launched.model.as_deref(), Some("muse"));
        })
    })
    .await;

    let mut alone = overrides.clone();
    alone["agent"]["fallback"] = json!([]);
    with_manager_options(&alone, None, |harness| {
        Box::pin(async move {
            harness.spent_accounts.mark("anthropic", refusal.to_owned());

            let outcome = harness.manager.start(message("just go", "m1")).await;
            assert_eq!(refused_reason(&outcome), refusal);
            assert!(harness.sandbox.launched.lock().unwrap().is_empty());
        })
    })
    .await;
}

/// A resumed session refuses on a spent provider with the stored message,
/// before a view or a sandbox is opened, just as a first start does. A
/// different provider still resumes, since the spent account names one.
#[tokio::test(start_paused = true)]
async fn a_spent_account_refuses_a_resume_without_opening_a_sandbox() {
    with_manager(|harness| {
        Box::pin(async move {
            harness.manager.start(message("go", "m1")).await;
            harness
                .manager
                .end_thread("thread-1", EndReason::Idle)
                .await;
            settle().await;

            let refusal = "anthropic has spent its budget; check billing";
            harness.spent_accounts.mark("anthropic", refusal.to_owned());

            let outcome = harness
                .manager
                .resume("thread-1", message("carry on", "m2"))
                .await;
            assert!(!outcome.is_started());
            assert_eq!(refused_reason(&outcome), refusal);
            assert_eq!(harness.sandbox.launched.lock().unwrap().len(), 1);
            assert!(!harness.threads.made().is_empty());
        })
    })
    .await;
}

/// A fallback naming a model more than one provider serves names no model, so
/// it is passed over like one nothing serves rather than guessed at, and the
/// next fallback is the one the session starts on.
#[tokio::test(start_paused = true)]
async fn a_fallback_naming_a_shared_id_is_passed_over() {
    with_models(
        &json!({
            "agent": {
                "provider": "muse",
                "providers": {
                    "muse": { "credentialName": "MUSE_API_KEY", "credential": "secret" },
                    "anthropic": { "credentialName": "ANTHROPIC_API_KEY", "credential": "secret" },
                    "beta": { "credentialName": "BETA_API_KEY", "credential": "secret" },
                },
                "fallback": ["glm-5.3-air", "anthropic/glm-5.3-air"],
            },
        }),
        Some(Arc::new(|provider: &str| {
            let known = provider.to_owned();
            Box::pin(
                async move { (known == "muse").then(|| "muse's usage window is spent".to_owned()) },
            ) as Pin<Box<dyn Future<Output = Option<String>> + Send>>
        })),
        false,
        listed(),
        |harness| {
            Box::pin(async move {
                let outcome = harness.manager.start(message("just go", "m1")).await;
                assert!(
                    outcome.is_started(),
                    "an ambiguous fallback turned the session away: {}",
                    refused_reason(&outcome)
                );
                let launched = harness.sandbox.launched.lock().unwrap()[0].clone();
                assert_eq!(launched.provider, "anthropic");
                assert_eq!(launched.model.as_deref(), Some("glm-5.3-air"));
            })
        },
    )
    .await;
}

/// And the configured one is still refused when it is the one being used.
#[tokio::test(start_paused = true)]
async fn a_spent_provider_still_refuses_a_prompt_that_would_use_it() {
    with_manager_options(
        &json!({
            "agent": {
                "provider": "anthropic",
                "providers": {
                    "anthropic": { "credentialName": "ANTHROPIC_API_KEY", "credential": "secret" },
                    "meta": { "baseUrl": "https://api.meta.example/v1" },
                },
            },
        }),
        Some(Arc::new(|provider: &str| {
            let known = provider.to_owned();
            Box::pin(async move {
                (known == "anthropic").then(|| "anthropic's usage window is spent".to_owned())
            }) as Pin<Box<dyn Future<Output = Option<String>> + Send>>
        })),
        |harness| {
            Box::pin(async move {
                let refused = harness.manager.start(message("just go", "m1")).await;
                assert!(!refused.is_started());
                assert!(refused_reason(&refused).contains("usage window is spent"));
            })
        },
    )
    .await;
}

/// A thread that ran on a provider since renamed or removed comes back on the
/// configured model rather than dying on every resume, and forgets the old
/// one, so the next resume does not try it again.
#[tokio::test(start_paused = true)]
async fn a_thread_whose_provider_is_gone_resumes_on_the_configured_model() {
    with_manager_options(
        &json!({
            "agent": {
                "provider": "anthropic",
                "providers": {
                    "anthropic": { "credentialName": "ANTHROPIC_API_KEY", "credential": "secret" },
                    "meta": { "baseUrl": "https://api.meta.example/v1" },
                },
            },
        }),
        None,
        |harness| {
            Box::pin(async move {
                harness
                    .manager
                    .start(message("--model meta/one go", "m1"))
                    .await;
                harness
                    .manager
                    .end_thread("thread-1", EndReason::Idle)
                    .await;
                settle().await;
                {
                    let mut registry = harness.registry.lock().unwrap();
                    let mut renamed = registry.get("thread-1").expect("remembered").clone();
                    renamed.provider = Some("acme".to_owned());
                    renamed.model = Some("muse-spark-1.3-contributor:max".to_owned());
                    registry.remember(renamed);
                }

                let resumed = harness
                    .manager
                    .resume("thread-1", message("carry on", "m2"))
                    .await;

                assert!(resumed.is_started());
                let launched = harness.sandbox.launched.lock().unwrap()[1].clone();
                assert_eq!(launched.provider, "anthropic");
                assert_eq!(launched.model, None);
                let registry = harness.registry.lock().unwrap();
                let record = registry.get("thread-1").expect("remembered");
                assert_eq!(
                    (record.provider.as_deref(), record.model.as_deref()),
                    (None, None)
                );
            })
        },
    )
    .await;
}

/// A message deleted after its session ended is reconciled where it lies, and
/// no session is started for it.
#[tokio::test(start_paused = true)]
async fn an_ended_session_is_not_restarted_for_a_withdrawal() {
    with_manager(|harness| {
        Box::pin(async move {
            harness.manager.start(message("go", "m1")).await;
            settle().await;
            harness
                .manager
                .end_thread("thread-1", EndReason::Idle)
                .await;
            settle().await;
            assert!(harness.manager.sessions().is_empty());
            let launches_before = harness.sandbox.launched.lock().unwrap().len();

            // The live session recorded the opening prompt under its chat id.
            assert!(
                harness.manager.withdraw("m1", "thread-1").await,
                "the record held a copy of that message"
            );

            // Nothing was restarted for it: one launch, and the record was
            // reconciled in place.
            assert_eq!(
                harness.sandbox.launched.lock().unwrap().len(),
                launches_before
            );
            let record = record_dir(
                &harness
                    .root
                    .path()
                    .join("state")
                    .join("s1")
                    .display()
                    .to_string(),
            );
            let transcript =
                std::fs::read_to_string(std::path::Path::new(&record).join("transcript.jsonl"))
                    .unwrap();
            assert!(transcript.contains(r#""withdrawn":true"#));
        })
    })
    .await;
}

/// A session that ended can still be replayed from its log, so a head that
/// was away when it ended sees how it ended.
#[tokio::test(start_paused = true)]
async fn an_ended_session_still_replays_from_its_log() {
    with_manager(|harness| {
        Box::pin(async move {
            harness.manager.start(message("go", "m1")).await;
            settle().await;
            let live = harness.manager.records_from("thread-1", 1);
            harness
                .manager
                .end_thread("thread-1", EndReason::Idle)
                .await;
            settle().await;
            assert!(harness.manager.sessions().is_empty());

            let ended = harness.manager.records_from("thread-1", 1);

            assert!(!live.is_empty());
            assert!(ended.len() > live.len(), "{ended:?}");
            assert_eq!(ended[..live.len()], live[..]);
            assert!(harness.manager.records_from("thread-404", 1).is_empty());
        })
    })
    .await;
}

/// A message nobody here sent withdraws nothing anywhere.
#[tokio::test(start_paused = true)]
async fn a_withdrawal_nobody_holds_reports_nothing() {
    with_manager(|harness| {
        Box::pin(async move {
            harness.manager.start(message("go", "m1")).await;
            // Let the opening turn settle, so a withdrawal is applied at once
            // rather than held by a turn in progress.
            harness.sandbox.settle_latest();
            settle().await;

            assert!(!harness.manager.withdraw("not-a-message", "thread-1").await);
            assert!(!harness.manager.withdraw("m1", "thread-404").await);
        })
    })
    .await;
}

/// The notes files already exist on a resume, and treating that as a failure
/// loses the whole system prompt with it: the house rules, the memory block,
/// the attribution instructions and the delegate instructions all vanish.
#[tokio::test(start_paused = true)]
async fn a_resumed_session_is_still_given_its_system_prompt() {
    with_remembering_manager(|harness| {
        Box::pin(async move {
            harness.manager.start(message("go", "m1")).await;
            settle().await;
            let first = harness.sandbox.launched.lock().unwrap()[0]
                .system_prompt_path
                .clone();
            assert!(first.is_some(), "the first launch has one");

            harness
                .manager
                .end_thread("thread-1", EndReason::Idle)
                .await;
            settle().await;
            harness
                .manager
                .resume("thread-1", message("carry on", "m2"))
                .await;
            settle().await;

            let launched = harness.sandbox.launched.lock().unwrap();
            let resumed = launched.last().expect("a second launch");
            assert_eq!(
                resumed.system_prompt_path, first,
                "a resumed session keeps the system prompt it was started with"
            );
        })
    })
    .await;
}

/// A model named without a provider in the opening message is launched under
/// the provider that serves it, not the default one, so it does not reach the
/// wrong endpoint.
#[tokio::test(start_paused = true)]
async fn a_bare_model_from_another_provider_launches_under_that_provider() {
    let models = vec![AvailableModel {
        provider: "other".to_owned(),
        id: "free-fast".to_owned(),
        default_level: None,
    }];
    with_models(
        &json!({
            "agent": {
                "provider": "anthropic",
                "providers": {
                    "anthropic": { "credential": "secret" },
                    "other": { "extension": true, "models": [{ "id": "free-fast" }] },
                },
            },
        }),
        None,
        false,
        models,
        |harness| {
            Box::pin(async move {
                let outcome = harness
                    .manager
                    .start(message("-m free-fast do it", "m1"))
                    .await;
                started(&outcome);
                let launched = harness.sandbox.launched.lock().unwrap();
                assert_eq!(
                    launched[0].provider, "other",
                    "launched under the serving provider"
                );
                assert_eq!(launched[0].model.as_deref(), Some("free-fast"));
            })
        },
    )
    .await;
}

/// What a live session came to hold is scrubbed from what the web shows of
/// its files, and once it ends the configured secrets still are.
#[tokio::test(start_paused = true)]
async fn a_surface_showing_a_sessions_files_scrubs_what_the_session_holds() {
    with_manager(|harness| {
        Box::pin(async move {
            let outcome = harness.manager.start(message("go", "m1")).await;
            let id = started(&outcome).id().to_owned();
            harness
                .manager
                .state
                .scrubbers
                .lock()
                .unwrap()
                .get(&id)
                .expect("the session's door")
                .add_secret("ghs_minted_for_the_session".to_owned());

            assert!(
                harness
                    .manager
                    .secrets_for(&id)
                    .contains(&"ghs_minted_for_the_session".to_owned())
            );

            harness
                .manager
                .end_thread("thread-1", EndReason::Idle)
                .await;
            settle().await;
            assert!(
                !harness
                    .manager
                    .secrets_for(&id)
                    .contains(&"ghs_minted_for_the_session".to_owned())
            );
        })
    })
    .await;
}

/// The channel is told who started a session from the interface and where to
/// follow it, when the interface is reachable from outside, and only who and
/// what it is about when not.
#[test]
fn a_session_opened_from_the_interface_names_its_starter_and_links_to_it() {
    let starter = Starter {
        id: "100000000000000001",
        name: Some("amelia"),
    };
    assert_eq!(
        opened_from_interface(
            &starter,
            "fix the build",
            Some("https://errand.example/"),
            "abc123"
        ),
        "<@100000000000000001> started a session from the interface: fix the build\n\
         https://errand.example/?session=abc123"
    );
    assert_eq!(
        opened_from_interface(&starter, "fix the build", None, "abc123"),
        "<@100000000000000001> started a session from the interface: fix the build"
    );
}

/// A starter the channel cannot mention is named instead, with nothing in
/// the name able to ping anyone.
#[test]
fn a_starter_the_channel_cannot_mention_is_named() {
    let starter = Starter {
        id: "github:amelia",
        name: Some("<@111> amelia"),
    };
    assert_eq!(
        opened_from_interface(&starter, "fix the build", None, "abc123"),
        "**111> amelia** started a session from the interface: fix the build"
    );
}

/// The subagents' model is named on the opening message beside the
/// session's, resolved the same way, handed to the sandbox, and remembered
/// so a resume keeps it.
#[tokio::test(start_paused = true)]
async fn the_opening_message_can_choose_the_subagents_model() {
    with_manager(|harness| {
        Box::pin(async move {
            harness
                .manager
                .start(message(
                    "-m glm-5.3-air -sm glm-5.3-air:low look at this",
                    "m1",
                ))
                .await;

            let launched = harness.sandbox.launched.lock().unwrap();
            assert_eq!(launched[0].model, Some("glm-5.3-air".to_owned()));
            assert_eq!(
                launched[0].subagent_model,
                Some("anthropic/glm-5.3-air:low".to_owned())
            );
            let record = harness
                .registry
                .lock()
                .unwrap()
                .get("thread-1")
                .cloned()
                .expect("the thread is remembered");
            assert_eq!(
                record.subagent,
                Some("anthropic/glm-5.3-air:low".to_owned())
            );
        })
    })
    .await;
}

/// A subagent model nothing serves is refused before a sandbox starts, the
/// same as the session's own.
#[tokio::test(start_paused = true)]
async fn a_subagent_model_nothing_serves_is_refused() {
    with_manager(|harness| {
        Box::pin(async move {
            let outcome = harness
                .manager
                .start(message("-sm no-such-model go", "m1"))
                .await;

            let StartOutcome::Refused { reason } = outcome else {
                panic!("an unknown subagent model was accepted");
            };
            assert!(
                reason.contains("subagent model called `no-such-model`"),
                "{reason}"
            );
            assert!(harness.sandbox.launched.lock().unwrap().is_empty());
        })
    })
    .await;
}

/// A short name works for the subagents' model as it does for the session's,
/// with a level on it read the same way.
#[tokio::test(start_paused = true)]
async fn a_short_name_names_the_subagents_model_too() {
    with_manager_options(
        &json!({
            "agent": {
                "provider": "anthropic",
                "providers": {
                    "anthropic": { "credentialName": "ANTHROPIC_API_KEY", "credential": "secret" },
                    "meta": { "baseUrl": "https://api.meta.example/v1" },
                },
                "aliases": { "muse": "meta/muse-spark-1.3-contributor" },
            },
        }),
        None,
        |harness| {
            Box::pin(async move {
                let outcome = harness
                    .manager
                    .start(message("-sm muse:low go", "m1"))
                    .await;
                if let StartOutcome::Refused { reason } = outcome {
                    panic!("the alias was refused: {reason}");
                }

                let launched = harness.sandbox.launched.lock().unwrap();
                assert_eq!(
                    launched[0].subagent_model,
                    Some("meta/muse-spark-1.3-contributor:low".to_owned())
                );
            })
        },
    )
    .await;
}

/// A burst of starts is spread over time, and none of the waiting starts
/// holds an admission slot.
#[tokio::test(start_paused = true)]
async fn a_burst_of_starts_is_spaced_without_holding_an_admission_slot() {
    let pacer = Arc::new(FakeStartPacer::new());
    with_paced_manager(pacer.clone(), |harness| {
        Box::pin(async move {
            let starts: Vec<_> = (0..4)
                .map(|n| {
                    let manager = Arc::clone(&harness.manager);
                    tokio::spawn(async move {
                        manager
                            .start(message(&format!("work {n}"), &format!("m{n}")))
                            .await
                            .is_started()
                    })
                })
                .collect();
            settle().await;

            // All four are waiting on the pacer. None has reached admission,
            // so no slot and no thread exists yet.
            assert_eq!(pacer.waiting(), 4);
            assert_eq!(harness.scheduler.sessions(), 0);
            assert!(harness.threads.made().is_empty());

            // Each start that is let through takes exactly one slot. The
            // others keep waiting without holding one.
            for admitted in 1..=4 {
                pacer.release_one();
                settle().await;
                assert_eq!(pacer.admitted(), admitted);
                assert_eq!(harness.scheduler.sessions(), admitted);
                assert_eq!(harness.threads.made().len(), admitted);
            }
            assert_eq!(pacer.waiting(), 0);

            for task in starts {
                assert!(task.await.expect("the start task finished"));
            }
            assert_eq!(harness.manager.sessions().len(), 4);
        })
    })
    .await;
}

/// A burst of thread wakes is paced before any of them takes a slot.
#[tokio::test(start_paused = true)]
async fn a_burst_of_resumes_is_spaced_without_holding_an_admission_slot() {
    let pacer = Arc::new(FakeStartPacer::new());
    with_paced_manager(pacer.clone(), |harness| {
        Box::pin(async move {
            for n in 0..4 {
                let id = format!("thread-{}", n + 1);
                let session = format!("s{}", n + 1);
                let project = harness.root.path().join("projects").join(&session);
                std::fs::create_dir_all(&project).expect("a project directory");
                std::fs::create_dir_all(harness.root.path().join("state").join(&session))
                    .expect("a state directory");
                harness.registry.lock().unwrap().remember(ThreadRecord {
                    thread_id: id.clone(),
                    owner_id: OWNER.to_owned(),
                    guests: Vec::new(),
                    session_id: session.clone(),
                    project_path: harness
                        .root
                        .path()
                        .join("projects")
                        .join(&session)
                        .display()
                        .to_string(),
                    project_name: session.clone(),
                    state_dir: harness
                        .root
                        .path()
                        .join("state")
                        .join(&session)
                        .display()
                        .to_string(),
                    provider: None,
                    model: None,
                    subagent: None,
                    stopped: false,
                    updated_at: 1_000,
                });
            }

            let resumes: Vec<_> = (0..4)
                .map(|n| {
                    let manager = Arc::clone(&harness.manager);
                    let id = format!("thread-{}", n + 1);
                    tokio::spawn(async move {
                        manager
                            .resume(&id, message(&format!("wake {n}"), &format!("m{n}")))
                            .await
                            .is_started()
                    })
                })
                .collect();
            settle().await;

            assert_eq!(pacer.waiting(), 4);
            assert_eq!(harness.scheduler.sessions(), 0);

            for admitted in 1..=4 {
                pacer.release_one();
                settle().await;
                assert_eq!(pacer.admitted(), admitted);
            }
            assert_eq!(pacer.waiting(), 0);

            for task in resumes {
                assert!(task.await.expect("the resume task finished"));
            }
        })
    })
    .await;
}

/// A live withdrawal is an operation on the session's log, not a silent
/// rewrite. The transcript is patched through the same owner, and a line
/// appended after the withdrawal still has its place in the stream.
#[tokio::test(start_paused = true)]
async fn a_live_withdrawal_is_a_log_operation() {
    with_manager(|harness| {
        Box::pin(async move {
            harness.manager.start(message("go", "m1")).await;
            settle().await;

            assert!(harness.manager.withdraw("m1", "thread-1").await);
            settle().await;

            let record = record_dir(
                &harness
                    .root
                    .path()
                    .join("state")
                    .join("s1")
                    .display()
                    .to_string(),
            );
            let records = crate::session::event_log::EventLog::new(
                Box::new(crate::session::event_log::RealFiles::new(&record)),
                None,
            )
            .from_seq(1);
            let withdrawals = records
                .iter()
                .filter(|record| {
                    matches!(
                        &record.entry,
                        crate::session::event_log::Recorded::Withdraw { message_id }
                            if message_id == "m1"
                    )
                })
                .count();
            assert_eq!(withdrawals, 1, "the withdrawal is in the log");

            let transcript =
                std::fs::read_to_string(std::path::Path::new(&record).join("transcript.jsonl"))
                    .expect("the transcript");
            assert!(transcript.contains(r#""withdrawn":true"#));
            assert!(!transcript.contains("\"text\":\"go\""));
        })
    })
    .await;
}
