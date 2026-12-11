//! Tests for the head's dispatch over scripted in-memory nodes.

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use super::{Head, HeadOptions};
use crate::chat::inbound::{InboundDecision, RawMessage};
use crate::config::live::LiveConfig;
use crate::config::schema::{FleetConfig, LimitsConfig, NodeConfig};
use crate::config::validate::validate_config;
use crate::daemon::SlashCommand;
use crate::fleet::placement::{Channel, ConfiguredNode, Dial, FrameReader, FrameWriter, Placer};
use crate::fleet::registry::NodeRegistry;
use crate::log::{LogFields, Logger};
use crate::memory::handle::{MemoryAnswer, MemoryAsk};
use crate::memory::store::{MemoryStore, Scope};
use crate::node::protocol::Relayed;
use crate::node::protocol::{EndCause, FRAME_VERSION, Frame, ModelsRefresh, RejectReason};
use crate::provider::discover::{ProviderRefresh, ProviderRefreshResult};
use crate::session::event::{Answer, Card, CardColor, EndReason, SessionEvent};
use crate::session::manager::{CreatedThread, FoundView, MadeThread, ThreadFactory};
use crate::session::session::IncomingMessage;
use crate::session::views::{SessionView, ViewError};
use serde_json::json;

fn silent() -> Logger {
    Logger::new(LogFields::new(), Arc::new(|_level, _line| {}))
}

fn limits(sessions: u32) -> LimitsConfig {
    LimitsConfig {
        max_concurrent_turns: sessions,
        max_live_sessions: sessions,
        max_queue_length: sessions,
        max_queue_wait_ms: 1_000,
        allowed_attachment_hosts: Vec::new(),
    }
}

/// A valid configuration whose operator is the author every scripted
/// message carries.
fn config() -> LiveConfig {
    LiveConfig::new(
        validate_config(&json!({
            "chat": {
                "token": "a.token.value",
                "channelId": "chan",
                "allowedUserIds": ["owner"],
                "operatorUserIds": ["owner"],
            },
            "agent": {
                "provider": "zai",
                "providers": { "zai": { "credential": "a-credential" } },
            },
            "projectRoot": "/tmp/p",
            "stateDir": "/tmp/s",
        }))
        .expect("the test configuration is accepted"),
    )
}

fn fleet(nodes: &[(&str, u32)]) -> FleetConfig {
    FleetConfig {
        epoch: 1,
        nodes: nodes
            .iter()
            .map(|(name, sessions)| NodeConfig {
                name: (*name).to_owned(),
                address: format!("ssh://{name}.example"),
                identity_file: "/state/id_ed25519".to_owned(),
                limits: limits(*sessions),
            })
            .collect(),
    }
}

/// How a scripted node answers.
#[derive(Clone, Copy)]
enum Script {
    Admit,
    Refuse(RejectReason),
    /// Refuses in the session manager's own words.
    RefuseSaying(&'static str),
    Silent,
    /// Takes the start, then drops the link before answering.
    Vanish,
    /// Never answers the link's `Hello`.
    Mute,
    Unreachable,
    OtherVersion,
}

/// A fleet of in-memory nodes that answer by script and record every frame.
#[derive(Default)]
struct Nodes {
    scripts: Mutex<BTreeMap<String, Script>>,
    dialed: Mutex<Vec<String>>,
    received: Mutex<Vec<(String, Frame)>>,
    feeds: Mutex<BTreeMap<String, mpsc::Sender<Result<Frame, String>>>>,
    stopped: Mutex<Vec<String>>,
}

impl Nodes {
    fn with(scripts: &[(&str, Script)]) -> Arc<Self> {
        let nodes = Self::default();
        *nodes.scripts.lock().expect("the script lock") = scripts
            .iter()
            .map(|(name, script)| ((*name).to_owned(), *script))
            .collect();
        Arc::new(nodes)
    }

    fn script(&self, node: &str) -> Script {
        self.scripts
            .lock()
            .expect("the script lock")
            .get(node)
            .copied()
            .unwrap_or(Script::Admit)
    }

    /// Sends a frame to the head as if the named node had written it.
    fn push(&self, node: &str, frame: Frame) {
        let feeds = self.feeds.lock().expect("the feed lock");
        let _ = feeds
            .get(node)
            .expect("the node was dialled")
            .send(Ok(frame));
    }

    /// Ends the named node's link as a dropped connection would.
    fn cut(&self, node: &str) {
        let feeds = self.feeds.lock().expect("the feed lock");
        let _ = feeds
            .get(node)
            .expect("the node was dialled")
            .send(Err("the channel closed".to_owned()));
    }

    fn received(&self, node: &str) -> Vec<Frame> {
        self.received
            .lock()
            .expect("the received lock")
            .iter()
            .filter(|(name, _)| name == node)
            .map(|(_, frame)| frame.clone())
            .collect()
    }

    fn dialed(&self) -> Vec<String> {
        self.dialed.lock().expect("the dialed lock").clone()
    }
}

struct FakeDial(Arc<Nodes>);

struct FakeWriter {
    node: String,
    nodes: Arc<Nodes>,
    feed: mpsc::Sender<Result<Frame, String>>,
}

impl FrameWriter for FakeWriter {
    fn write(&mut self, frame: &Frame) -> Result<(), String> {
        self.nodes
            .received
            .lock()
            .expect("the received lock")
            .push((self.node.clone(), frame.clone()));
        let script = self.nodes.script(&self.node);
        let answer = match (frame, script) {
            (Frame::Hello { .. }, Script::Mute) => None,
            (Frame::Hello { .. }, Script::OtherVersion) => Some(Frame::Hello {
                version: FRAME_VERSION + 1,
                applied_seq: BTreeMap::new(),
                node: String::new(),
            }),
            (Frame::Hello { .. }, _) => Some(Frame::Hello {
                version: FRAME_VERSION,
                applied_seq: BTreeMap::new(),
                node: String::new(),
            }),
            (Frame::Start { thread_id, .. }, Script::Admit) => Some(Frame::Started {
                version: FRAME_VERSION,
                thread_id: thread_id.clone(),
            }),
            (Frame::Start { thread_id, .. }, Script::Refuse(reason)) => Some(Frame::Rejected {
                version: FRAME_VERSION,
                thread_id: thread_id.clone(),
                reason,
                detail: None,
            }),
            (Frame::Start { thread_id, .. }, Script::RefuseSaying(words)) => {
                Some(Frame::Rejected {
                    version: FRAME_VERSION,
                    thread_id: thread_id.clone(),
                    reason: RejectReason::Refused,
                    detail: Some(words.to_owned()),
                })
            }
            _ => None,
        };
        if let Some(answer) = answer {
            let _ = self.feed.send(Ok(answer));
        }
        if matches!((frame, script), (Frame::Start { .. }, Script::Vanish)) {
            let _ = self.feed.send(Err("the channel closed".to_owned()));
        }
        Ok(())
    }
}

struct FakeReader(mpsc::Receiver<Result<Frame, String>>);

impl FrameReader for FakeReader {
    fn read(&mut self) -> Result<Frame, String> {
        self.0
            .recv()
            .unwrap_or_else(|_| Err("the channel closed".to_owned()))
    }
}

impl Dial for FakeDial {
    fn dial(&self, node: &ConfiguredNode) -> Result<Channel, String> {
        let nodes = &self.0;
        nodes
            .dialed
            .lock()
            .expect("the dialed lock")
            .push(node.name.clone());
        if matches!(nodes.script(&node.name), Script::Unreachable) {
            return Err("connection refused".to_owned());
        }
        let (feed, reading) = mpsc::channel();
        nodes
            .feeds
            .lock()
            .expect("the feed lock")
            .insert(node.name.clone(), feed.clone());
        let stop = {
            let nodes = Arc::clone(nodes);
            let feed = feed.clone();
            let name = node.name.clone();
            Arc::new(move || {
                nodes
                    .stopped
                    .lock()
                    .expect("the stopped lock")
                    .push(name.clone());
                let _ = feed.send(Err("the channel was stopped".to_owned()));
            })
        };
        Ok(Channel {
            stop,
            writer: Box::new(FakeWriter {
                node: node.name.clone(),
                nodes: Arc::clone(nodes),
                feed,
            }),
            reader: Box::new(FakeReader(reading)),
        })
    }
}

/// A view that records what it was shown, and like a real one drops
/// everything after its session closes.
#[derive(Default)]
struct FakeView {
    seen: Mutex<Vec<SessionEvent>>,
    hold: Option<Arc<tokio::sync::Semaphore>>,
    /// A post with these words is never finished, like a chat call that
    /// does not answer.
    stall_on: Mutex<Option<String>>,
    /// While set, what the view was shown has not reached the thread, as if
    /// its posts were still queued.
    withheld: Mutex<Option<Arc<tokio::sync::Notify>>>,
}

impl FakeView {
    fn seen(&self) -> Vec<SessionEvent> {
        self.seen.lock().expect("the seen lock").clone()
    }

    fn is_closed(&self) -> bool {
        self.seen()
            .iter()
            .any(|event| matches!(event, SessionEvent::Close { .. }))
    }

    fn stall_on(&self, text: &str) {
        *self.stall_on.lock().expect("the stall lock") = Some(text.to_owned());
    }

    /// Holds back delivery of everything shown from now until released.
    fn withhold(&self) -> Arc<tokio::sync::Notify> {
        let release = Arc::new(tokio::sync::Notify::new());
        *self.withheld.lock().expect("the withheld lock") = Some(Arc::clone(&release));
        release
    }
}

impl SessionView for FakeView {
    fn observe<'a>(
        &'a self,
        event: &'a SessionEvent,
    ) -> Pin<Box<dyn Future<Output = Result<(), ViewError>> + Send + 'a>> {
        if self.is_closed() {
            return Box::pin(async { Ok(()) });
        }
        let hold = self.hold.clone();
        let stalls = matches!(
            (event, self.stall_on.lock().expect("the stall lock").as_deref()),
            (SessionEvent::Post { text, .. }, Some(stall)) if text == stall
        );
        Box::pin(async move {
            if let Some(hold) = hold {
                hold.acquire().await.expect("the hold stays open").forget();
            }
            self.seen.lock().expect("the seen lock").push(event.clone());
            if stalls {
                std::future::pending::<()>().await;
            }
            Ok(())
        })
    }

    fn delivered(&self) -> Pin<Box<dyn Future<Output = ()> + Send + 'static>> {
        let withheld = self.withheld.lock().expect("the withheld lock").clone();
        Box::pin(async move {
            if let Some(release) = withheld {
                release.notified().await;
            }
        })
    }
}

/// A thread factory that names each thread after the message that opened
/// it, and keeps the view it gave each one. A thread is ported to its kept
/// view until that view closes, and to a fresh one after.
#[derive(Default)]
struct FakeThreads {
    views: Mutex<BTreeMap<String, Arc<FakeView>>>,
    hold: Option<Arc<tokio::sync::Semaphore>>,
    ported: Mutex<Vec<String>>,
    /// While set, making a thread fails, as when chat refuses.
    failing: Mutex<bool>,
    /// While set, making a thread waits for this to be notified.
    held: Mutex<Option<Arc<tokio::sync::Notify>>>,
}

impl FakeThreads {
    fn view(&self, thread: &str) -> Arc<FakeView> {
        Arc::clone(
            self.views
                .lock()
                .expect("the views lock")
                .get(thread)
                .expect("the thread was made"),
        )
    }
}

impl ThreadFactory for FakeThreads {
    fn create(self: Arc<Self>, message: IncomingMessage, _name: String) -> MadeThread {
        Box::pin(async move {
            let held = self.held.lock().expect("the held lock").clone();
            if let Some(release) = held {
                release.notified().await;
            }
            if *self.failing.lock().expect("the failing lock") {
                return Err("chat refused the thread".to_owned());
            }
            let view = Arc::new(FakeView {
                hold: self.hold.clone(),
                ..FakeView::default()
            });
            let id = format!("thread-{}", message.id);
            self.views
                .lock()
                .expect("the views lock")
                .insert(id.clone(), Arc::clone(&view));
            Ok(CreatedThread {
                id,
                view: view as Arc<dyn SessionView>,
            })
        })
    }

    fn id_for(&self, message: &IncomingMessage) -> Option<String> {
        Some(format!("thread-{}", message.id))
    }

    fn open(self: Arc<Self>, _name: String, _opener: String) -> MadeThread {
        Box::pin(async { Err("not used".to_owned()) })
    }

    fn port_for(self: Arc<Self>, thread_id: String) -> FoundView {
        self.ported
            .lock()
            .expect("the ported lock")
            .push(thread_id.clone());
        let mut views = self.views.lock().expect("the views lock");
        let view = views.get_mut(&thread_id).map(|view| {
            if view.is_closed() {
                *view = Arc::new(FakeView::default());
            }
            Arc::clone(view) as Arc<dyn SessionView>
        });
        Box::pin(async move { view })
    }
}

/// A head over scripted nodes, with what it made and said kept for checks.
/// Files posted to the channel, by name and bytes.
type Posted = Arc<Mutex<Vec<(String, Vec<u8>)>>>;

struct Harness {
    head: Head,
    nodes: Arc<Nodes>,
    threads: Arc<FakeThreads>,
    replies: Arc<Mutex<Vec<String>>>,
    cards: Arc<Mutex<Vec<Card>>>,
    files: Posted,
    state: Arc<tempfile::TempDir>,
}

fn harness(fleet: &FleetConfig, nodes: Arc<Nodes>) -> Harness {
    let state = Arc::new(tempfile::tempdir().expect("a temporary directory"));
    harness_over(fleet, nodes, Arc::new(FakeThreads::default()), state)
}

/// A head over an existing state directory and chat, as a restarted head is.
fn harness_over(
    fleet: &FleetConfig,
    nodes: Arc<Nodes>,
    threads: Arc<FakeThreads>,
    state: Arc<tempfile::TempDir>,
) -> Harness {
    let mut registry = NodeRegistry::new(
        &state.path().display().to_string(),
        Some(fleet),
        Box::new(crate::fleet::registry::disk::Disk),
        Arc::new(crate::fleet::registry::SystemClock),
        silent(),
    );
    registry.load();
    let replies = Arc::new(Mutex::new(Vec::new()));
    let cards = Arc::new(Mutex::new(Vec::new()));
    let files: Posted = Arc::default();
    let kept = Arc::clone(&replies);
    let drawn = Arc::clone(&cards);
    let posted = Arc::clone(&files);
    let head = Head::new(HeadOptions {
        config: config(),
        placer: Arc::new(Placer::new(Some(fleet))),
        dial: Arc::new(FakeDial(Arc::clone(&nodes))),
        threads: Arc::clone(&threads) as Arc<dyn ThreadFactory>,
        reply_in_channel: Arc::new(move |_, answer: Answer| {
            if let Answer::Card(card) = &answer {
                drawn.lock().expect("the card lock").push(card.clone());
            }
            kept.lock().expect("the reply lock").push(answer.words());
            Box::pin(async {})
        }),
        reply_with_file: Arc::new(move |_, name: String, bytes: Vec<u8>, _| {
            posted.lock().expect("the file lock").push((name, bytes));
            Box::pin(async { true })
        }),
        registry: Arc::new(Mutex::new(registry)),
        provider: "acme".to_owned(),
        model: "muse-lite".to_owned(),
        answer_timeout: Duration::from_millis(200),
        redial_first: Duration::from_millis(10),
        link_timeout: Duration::from_millis(200),
        heartbeat_every: Duration::from_millis(20),
        memory: Arc::new(MemoryStore::open(":memory:").expect("a memory store")),
        command_timeout: Duration::from_secs(5),
        log: silent(),
    });
    Harness {
        head,
        nodes,
        threads,
        replies,
        cards,
        files,
        state,
    }
}

impl Harness {
    async fn start(&self, id: &str) {
        self.head
            .handle(raw(id, "fix the tests"), InboundDecision::Start)
            .await;
    }

    async fn say(&self, thread: &str, id: &str, content: &str) {
        self.head
            .handle(
                raw(id, content),
                InboundDecision::Thread {
                    thread_id: thread.to_owned(),
                },
            )
            .await;
    }

    fn replies(&self) -> Vec<String> {
        self.replies.lock().expect("the reply lock").clone()
    }

    fn cards(&self) -> Vec<Card> {
        self.cards.lock().expect("the card lock").clone()
    }
}

fn raw(id: &str, content: &str) -> RawMessage {
    raw_as("owner", id, content)
}

fn raw_as(author_id: &str, id: &str, content: &str) -> RawMessage {
    RawMessage {
        id: id.to_owned(),
        author_id: author_id.to_owned(),
        author_name: Some("OctoCat".to_owned()),
        author_is_bot: false,
        channel_id: "channel".to_owned(),
        parent_channel_id: None,
        content: content.to_owned(),
        attachments: Vec::new(),
    }
}

fn post(text: &str) -> SessionEvent {
    SessionEvent::Post {
        text: text.to_owned(),
        card: None,
    }
}

fn event(thread: &str, seq: u64, text: &str) -> Frame {
    Frame::Event {
        version: FRAME_VERSION,
        thread_id: thread.to_owned(),
        seq,
        event: post(text),
    }
}

fn starts(frames: &[Frame]) -> Vec<String> {
    frames
        .iter()
        .filter_map(|frame| match frame {
            Frame::Start { thread_id, .. } => Some(thread_id.clone()),
            _ => None,
        })
        .collect()
}

fn ends(frames: &[Frame]) -> Vec<(String, EndCause)> {
    frames
        .iter()
        .filter_map(|frame| match frame {
            Frame::End {
                thread_id, reason, ..
            } => Some((thread_id.clone(), *reason)),
            _ => None,
        })
        .collect()
}

fn posts(view: &FakeView) -> Vec<String> {
    view.seen()
        .into_iter()
        .filter_map(|event| match event {
            SessionEvent::Post { text, .. } => Some(text),
            _ => None,
        })
        .collect()
}

fn notices(view: &FakeView) -> Vec<String> {
    view.seen()
        .into_iter()
        .filter_map(|event| match event {
            SessionEvent::Notice { text, .. } => Some(text),
            _ => None,
        })
        .collect()
}

/// Waits until a condition holds, since a reader task applies frames on
/// its own time.
async fn eventually(what: &str, check: impl Fn() -> bool) {
    for _ in 0..200 {
        if check() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("{what} did not happen");
}

#[tokio::test]
async fn a_channel_message_places_a_session_after_saying_hello() {
    let fleet = fleet(&[("build-1", 2)]);
    let harness = harness(&fleet, Nodes::with(&[]));

    harness.start("m-1").await;

    let frames = harness.nodes.received("build-1");
    assert!(matches!(frames[0], Frame::Hello { .. }), "{frames:?}");
    let Frame::Start {
        thread_id, spec, ..
    } = &frames[1]
    else {
        panic!("the start follows the Hello: {frames:?}");
    };
    assert_eq!(thread_id, "thread-m-1");
    assert_eq!(spec.provider, "acme");
    assert_eq!(spec.initial_prompt, "fix the tests");
    assert!(harness.replies().is_empty(), "{:?}", harness.replies());
}

#[tokio::test]
async fn two_sessions_on_one_node_share_one_link() {
    let fleet = fleet(&[("build-1", 2)]);
    let harness = harness(&fleet, Nodes::with(&[]));

    harness.start("m-1").await;
    harness.start("m-2").await;

    assert_eq!(harness.nodes.dialed(), ["build-1"]);
    assert_eq!(
        starts(&harness.nodes.received("build-1")),
        ["thread-m-1", "thread-m-2"]
    );
}

/// Events from one link reach only the thread they name, each once, and an
/// event for a thread the head does not place there is dropped.
#[tokio::test]
async fn each_thread_sees_only_its_own_events_once() {
    let fleet = fleet(&[("build-1", 2)]);
    let harness = harness(&fleet, Nodes::with(&[]));
    harness.start("m-1").await;
    harness.start("m-2").await;

    harness
        .nodes
        .push("build-1", event("thread-m-2", 1, "two-a"));
    harness
        .nodes
        .push("build-1", event("thread-m-1", 1, "one-a"));
    harness
        .nodes
        .push("build-1", event("thread-m-1", 1, "one-a"));
    harness
        .nodes
        .push("build-1", event("thread-elsewhere", 1, "stray"));
    harness
        .nodes
        .push("build-1", event("thread-m-2", 2, "two-b"));

    let first = harness.threads.view("thread-m-1");
    let second = harness.threads.view("thread-m-2");
    eventually("both threads see their events", || {
        posts(&second).len() == 2 && posts(&first).len() == 1
    })
    .await;
    assert_eq!(posts(&first), ["one-a"]);
    assert_eq!(posts(&second), ["two-a", "two-b"]);
}

#[tokio::test]
async fn a_refusal_tries_the_next_node_and_the_last_reason_is_reported() {
    let fleet = fleet(&[("build-1", 2), ("build-2", 2)]);
    let nodes = Nodes::with(&[
        ("build-1", Script::Refuse(RejectReason::UnknownProvider)),
        ("build-2", Script::Refuse(RejectReason::NonProxyEgress)),
    ]);
    let harness = harness(&fleet, nodes);

    harness.start("m-1").await;

    assert_eq!(harness.nodes.dialed(), ["build-1", "build-2"]);
    let replies = harness.replies();
    assert_eq!(replies.len(), 1);
    assert!(replies[0].contains("build-2"), "{replies:?}");
    assert!(replies[0].contains("egress proxy"), "{replies:?}");
}

/// A node that refuses in words has those words reach the person, rather
/// than the name of its reason.
#[tokio::test]
async fn a_refusal_in_words_is_reported_in_them() {
    let fleet = fleet(&[("build-1", 2)]);
    let nodes = Nodes::with(&[(
        "build-1",
        Script::RefuseSaying("`acme` has spent its usage window"),
    )]);
    let harness = harness(&fleet, nodes);

    harness.start("m-1").await;

    let replies = harness.replies();
    assert_eq!(replies.len(), 1, "{replies:?}");
    assert!(
        replies[0].contains("`acme` has spent its usage window"),
        "{replies:?}"
    );
    assert!(!replies[0].contains("Refused"), "{replies:?}");
    assert!(
        harness
            .threads
            .views
            .lock()
            .expect("the views lock")
            .is_empty(),
        "a refused start makes no thread"
    );
}

/// A session a node admitted is ended there when its thread cannot be
/// made, and its slot is free for the next start.
#[tokio::test]
async fn a_thread_that_cannot_be_made_ends_its_admitted_session() {
    let fleet = fleet(&[("build-1", 1)]);
    let harness = harness(&fleet, Nodes::with(&[]));
    *harness.threads.failing.lock().expect("the failing lock") = true;

    harness.start("m-1").await;

    let frames = harness.nodes.received("build-1");
    assert_eq!(starts(&frames), ["thread-m-1"]);
    assert_eq!(
        ends(&frames),
        [("thread-m-1".to_owned(), EndCause::Stopped)]
    );
    assert_eq!(
        harness.replies(),
        ["no session was started: chat refused the thread"]
    );
    assert!(!harness.head.places("thread-m-1"));

    *harness.threads.failing.lock().expect("the failing lock") = false;
    harness.start("m-2").await;
    assert_eq!(
        starts(&harness.nodes.received("build-1")),
        ["thread-m-1", "thread-m-2"]
    );
    assert!(harness.head.places("thread-m-2"));
}

/// What a session says before its thread exists waits for the thread,
/// rather than being lost or posted nowhere.
#[tokio::test]
async fn events_before_the_thread_exists_wait_for_it() {
    let fleet = fleet(&[("build-1", 2)]);
    let harness = harness(&fleet, Nodes::with(&[]));
    let release = Arc::new(tokio::sync::Notify::new());
    *harness.threads.held.lock().expect("the held lock") = Some(Arc::clone(&release));

    tokio::join!(harness.start("m-1"), async {
        eventually("the start is admitted", || {
            !starts(&harness.nodes.received("build-1")).is_empty()
        })
        .await;
        harness
            .nodes
            .push("build-1", event("thread-m-1", 1, "early"));
        eventually("the early event is received", || {
            harness
                .head
                .shared
                .lock()
                .threads
                .get("thread-m-1")
                .is_some_and(|placed| placed.applied == 1)
        })
        .await;
        release.notify_one();
    });

    let view = harness.threads.view("thread-m-1");
    eventually("the early event is shown", || posts(&view) == ["early"]).await;
}

/// A start naming a model no node serves is refused before any thread is
/// made for it, once every node has said what it serves. Aliases and
/// thinking levels are read the way a node reads them.
#[tokio::test]
async fn a_model_no_node_serves_is_refused_before_a_thread() {
    let fleet = fleet(&[("build-1", 2)]);
    let harness = harness(&fleet, Nodes::with(&[]));
    let begin = |id: &'static str, content: &'static str| {
        harness
            .head
            .handle(raw(id, content), InboundDecision::Start)
    };
    begin("m-1", "-m ghost fix the tests").await;
    assert!(
        harness.replies().is_empty(),
        "a node not heard from yet decides for itself: {:?}",
        harness.replies()
    );
    harness.nodes.push(
        "build-1",
        Frame::Heartbeat {
            version: FRAME_VERSION,
            node: "build-1".to_owned(),
            sessions: 1,
            queue: 0,
            events_behind: 0,
            provider_429: 0,
            limits: crate::node::protocol::Limits {
                max_concurrent_turns: 2,
                max_live_sessions: 2,
                max_queue_length: 4,
            },
            models: vec![crate::node::protocol::ServedModel {
                provider: "acme".to_owned(),
                id: "muse-lite".to_owned(),
            }],
            aliases: BTreeMap::from([("muse".to_owned(), "acme/muse-lite".to_owned())]),
            usage: Vec::new(),
            refresh: None,
        },
    );
    eventually("the report is kept", || {
        harness.head.shared.lock().reports.contains_key("build-1")
    })
    .await;

    begin("m-2", "-m ghost fix the tests").await;
    begin("m-3", "-m acme/muse-lite -sm phantom:max fix the tests").await;
    begin("m-4", "-m muse:max -sm acme/muse-lite fix the tests").await;

    assert_eq!(
        harness.replies(),
        [
            "no session was started: no node serves a model called `ghost`; say `!model` \
             to see what does",
            "no session was started: no node serves a subagent model called \
             `phantom:max`; say `!model` to see what does",
        ]
    );
    let made: Vec<String> = harness
        .threads
        .views
        .lock()
        .expect("the views lock")
        .keys()
        .cloned()
        .collect();
    assert_eq!(made, ["thread-m-1", "thread-m-4"]);
    assert_eq!(
        starts(&harness.nodes.received("build-1")),
        ["thread-m-1", "thread-m-4"]
    );
}

/// A refused start gives its slot back, so the node's one slot is still
/// there for the next start.
#[tokio::test]
async fn a_refusal_returns_its_capacity() {
    let fleet = fleet(&[("build-1", 1)]);
    let nodes = Nodes::with(&[("build-1", Script::Refuse(RejectReason::Refused))]);
    let harness = harness(&fleet, Arc::clone(&nodes));
    harness.start("m-1").await;

    nodes
        .scripts
        .lock()
        .expect("the script lock")
        .insert("build-1".to_owned(), Script::Admit);
    harness.start("m-2").await;
    harness.start("m-3").await;

    assert_eq!(
        starts(&harness.nodes.received("build-1")),
        ["thread-m-1", "thread-m-2"],
        "the full node is not asked again"
    );
    let replies = harness.replies();
    assert!(
        replies
            .last()
            .is_some_and(|said| said.contains("no room for another session")),
        "{replies:?}"
    );
}

/// A node that never answers is told to end the thread, the thread is told
/// why it waited, and the next node takes the session.
#[tokio::test]
async fn a_node_that_does_not_answer_is_ended_and_the_next_is_tried() {
    let fleet = fleet(&[("build-1", 2), ("build-2", 2)]);
    let nodes = Nodes::with(&[("build-1", Script::Silent)]);
    let harness = harness(&fleet, nodes);

    harness.start("m-1").await;

    assert_eq!(
        ends(&harness.nodes.received("build-1")),
        [("thread-m-1".to_owned(), EndCause::Stopped)]
    );
    assert_eq!(starts(&harness.nodes.received("build-2")), ["thread-m-1"]);
    let said = notices(&harness.threads.view("thread-m-1"));
    assert!(said.iter().any(|text| text.contains("build-1")), "{said:?}");
    assert!(harness.replies().is_empty());
}

/// A node given up on that answers late cannot answer for the node asked
/// after it, which never answered at all.
#[tokio::test]
async fn a_late_answer_from_another_node_is_not_taken() {
    let fleet = fleet(&[("build-1", 2), ("build-2", 2)]);
    let nodes = Nodes::with(&[("build-1", Script::Silent), ("build-2", Script::Silent)]);
    let harness = harness(&fleet, Arc::clone(&nodes));

    let late = {
        let nodes = Arc::clone(&nodes);
        tokio::spawn(async move {
            eventually("the second node is asked", || {
                !starts(&nodes.received("build-2")).is_empty()
            })
            .await;
            nodes.push(
                "build-1",
                Frame::Started {
                    version: FRAME_VERSION,
                    thread_id: "thread-m-1".to_owned(),
                },
            );
        })
    };
    harness.start("m-1").await;
    late.await.expect("the late answer is sent");

    assert_eq!(harness.replies().len(), 1, "{:?}", harness.replies());
    assert!(!harness.head.places("thread-m-1"));
}

/// A link that drops after the start went out leaves the thread on that
/// node, since it may have started there, and no other node is asked.
#[tokio::test]
async fn a_start_whose_answer_was_lost_stays_on_its_node() {
    let fleet = fleet(&[("build-1", 2), ("build-2", 2)]);
    let nodes = Nodes::with(&[("build-1", Script::Vanish)]);
    let harness = harness(&fleet, Arc::clone(&nodes));

    harness.start("m-1").await;

    assert!(
        nodes.received("build-2").is_empty(),
        "no second node is asked"
    );
    assert!(harness.head.places("thread-m-1"));
    assert!(harness.replies().is_empty(), "{:?}", harness.replies());
    let said = notices(&harness.threads.view("thread-m-1"));
    assert!(
        said.iter().any(|text| text.contains("stays on build-1")),
        "{said:?}"
    );
}

/// A start still waiting for its answer is kept on disk, so a head that
/// dies meanwhile still knows which node may be running it.
#[tokio::test]
async fn a_waiting_start_is_kept_on_disk() {
    let fleet = fleet(&[("build-1", 2)]);
    let nodes = Nodes::with(&[("build-1", Script::Silent)]);
    let harness = Arc::new(harness(&fleet, nodes));
    let starting = {
        let harness = Arc::clone(&harness);
        tokio::spawn(async move { harness.start("m-1").await })
    };

    eventually("the waiting start is kept", || {
        harness
            .head
            .shared
            .options
            .registry
            .lock()
            .expect("the registry lock")
            .placements()
            .contains_key("thread-m-1")
    })
    .await;
    starting.await.expect("the start finishes");
}

/// A node that takes the connection but never says `Hello` has its link
/// stopped, and the next node takes the session.
#[tokio::test]
async fn a_node_that_never_says_hello_is_stopped_and_passed_over() {
    let fleet = fleet(&[("build-1", 2), ("build-2", 2)]);
    let nodes = Nodes::with(&[("build-1", Script::Mute)]);
    let harness = harness(&fleet, Arc::clone(&nodes));

    harness.start("m-1").await;

    assert_eq!(
        *nodes.stopped.lock().expect("the stopped lock"),
        ["build-1"]
    );
    assert_eq!(starts(&nodes.received("build-2")), ["thread-m-1"]);
    assert!(harness.replies().is_empty(), "{:?}", harness.replies());
}

/// A dial to a node that hangs does not hold up a dial to another node.
#[tokio::test]
async fn a_hanging_dial_holds_up_only_its_own_node() {
    let fleet = fleet(&[("build-1", 2), ("build-2", 2)]);
    let nodes = Nodes::with(&[("build-1", Script::Refuse(RejectReason::Refused))]);
    let harness = Arc::new(harness(&fleet, Arc::clone(&nodes)));
    harness.start("m-1").await;
    assert!(harness.head.places("thread-m-1"));
    nodes.cut("build-2");
    tokio::time::sleep(Duration::from_millis(5)).await;
    nodes
        .scripts
        .lock()
        .expect("the script lock")
        .insert("build-1".to_owned(), Script::Mute);

    let hanging = {
        let harness = Arc::clone(&harness);
        tokio::spawn(async move { harness.start("m-2").await })
    };
    tokio::time::sleep(Duration::from_millis(20)).await;
    let began = std::time::Instant::now();
    harness.say("thread-m-1", "m-3", "again").await;

    assert!(
        began.elapsed() < Duration::from_millis(150),
        "the second node's dial waited {:?}",
        began.elapsed()
    );
    hanging.await.expect("the hanging start finishes");
}

#[tokio::test]
async fn an_unreachable_node_is_passed_over() {
    let fleet = fleet(&[("build-1", 2), ("build-2", 2)]);
    let nodes = Nodes::with(&[("build-1", Script::Unreachable)]);
    let harness = harness(&fleet, nodes);

    harness.start("m-1").await;

    assert_eq!(starts(&harness.nodes.received("build-2")), ["thread-m-1"]);
    assert!(harness.replies().is_empty());
}

#[tokio::test]
async fn a_node_on_another_frame_version_is_refused_with_both_versions() {
    let fleet = fleet(&[("build-1", 2)]);
    let nodes = Nodes::with(&[("build-1", Script::OtherVersion)]);
    let harness = harness(&fleet, nodes);

    harness.start("m-1").await;

    let replies = harness.replies();
    assert_eq!(replies.len(), 1);
    assert!(
        replies[0].contains(&format!("version {}", FRAME_VERSION + 1)),
        "{replies:?}"
    );
    assert!(
        replies[0].contains(&format!("speaks {FRAME_VERSION}")),
        "{replies:?}"
    );
}

#[tokio::test]
async fn a_thread_message_is_delivered_over_the_nodes_link() {
    let fleet = fleet(&[("build-1", 2)]);
    let harness = harness(&fleet, Nodes::with(&[]));
    harness.start("m-1").await;

    harness.say("thread-m-1", "m-2", "again").await;

    let delivered: Vec<_> = harness
        .nodes
        .received("build-1")
        .into_iter()
        .filter_map(|frame| match frame {
            Frame::Deliver {
                thread_id, message, ..
            } => Some((thread_id, message.content)),
            _ => None,
        })
        .collect();
    assert_eq!(delivered, [("thread-m-1".to_owned(), "again".to_owned())]);
}

/// A thread the head never placed is not its conversation: a message there
/// gets no reply and no frame, and a command is answered as if asked in
/// the channel.
#[tokio::test]
async fn a_thread_with_no_session_is_left_alone() {
    let fleet = fleet(&[("build-1", 2)]);
    let harness = harness(&fleet, Nodes::with(&[]));

    harness.say("thread-other", "m-9", "hello").await;

    assert!(harness.replies().is_empty());
    assert!(harness.nodes.received("build-1").is_empty());

    let status = harness
        .head
        .run_command(&SlashCommand {
            thread_id: Some("thread-other".to_owned()),
            user_id: "owner".to_owned(),
            user_name: "OctoCat".to_owned(),
            content: "!status".to_owned(),
        })
        .await;
    assert!(status.contains("build-1"), "{status}");
}

/// A link that drops is dialled again on the next message, and the new
/// `Hello` names what the head already showed, so the node replays nothing
/// twice.
#[tokio::test]
async fn a_lost_link_is_redialled_with_what_was_applied() {
    let fleet = fleet(&[("build-1", 2)]);
    let harness = harness(&fleet, Nodes::with(&[]));
    harness.start("m-1").await;
    harness
        .nodes
        .push("build-1", event("thread-m-1", 3, "seen"));
    let view = harness.threads.view("thread-m-1");
    eventually("the event is shown", || posts(&view).len() == 1).await;

    harness.nodes.cut("build-1");
    tokio::time::sleep(Duration::from_millis(20)).await;
    harness.say("thread-m-1", "m-2", "again").await;

    assert_eq!(harness.nodes.dialed(), ["build-1", "build-1"]);
    let hellos: Vec<_> = harness
        .nodes
        .received("build-1")
        .into_iter()
        .filter_map(|frame| match frame {
            Frame::Hello { applied_seq, .. } => Some(applied_seq),
            _ => None,
        })
        .collect();
    assert_eq!(
        hellos.last(),
        Some(&BTreeMap::from([("thread-m-1".to_owned(), 3)]))
    );
}

/// A dropped link is redialled without waiting for a message, and nothing
/// is posted to the node's threads about it.
#[tokio::test]
async fn a_lost_link_is_redialled_in_the_background() {
    let fleet = fleet(&[("build-1", 2)]);
    let harness = harness(&fleet, Nodes::with(&[]));
    harness.start("m-1").await;

    harness.nodes.cut("build-1");

    eventually("the node is dialled again", || {
        harness.nodes.dialed().len() == 2
    })
    .await;
    eventually("the node is linked again", || {
        harness.head.shared.lock().links.contains_key("build-1")
    })
    .await;
    let view = harness.threads.view("thread-m-1");
    assert!(
        notices(&view).is_empty(),
        "a thread is not told, so an idle one is not reopened: {:?}",
        notices(&view)
    );
}

/// While a node cannot be reached the head keeps trying, and the node is
/// marked lost in the registry for fleet status.
#[tokio::test]
async fn an_unreachable_node_is_retried_and_marked_lost() {
    let fleet = fleet(&[("build-1", 2)]);
    let nodes = Nodes::with(&[]);
    let harness = harness(&fleet, Arc::clone(&nodes));
    harness.start("m-1").await;
    harness.nodes.push(
        "build-1",
        Frame::Heartbeat {
            version: FRAME_VERSION,
            node: "build-1".to_owned(),
            sessions: 1,
            queue: 0,
            events_behind: 0,
            provider_429: 0,
            limits: crate::node::protocol::Limits {
                max_concurrent_turns: 2,
                max_live_sessions: 2,
                max_queue_length: 2,
            },
            models: Vec::new(),
            aliases: BTreeMap::new(),
            usage: Vec::new(),
            refresh: None,
        },
    );
    tokio::time::sleep(Duration::from_millis(20)).await;

    nodes
        .scripts
        .lock()
        .expect("the script lock")
        .insert("build-1".to_owned(), Script::Unreachable);
    harness.nodes.cut("build-1");

    eventually("the head tries twice more", || {
        harness.nodes.dialed().len() >= 3
    })
    .await;
    let lost = harness
        .head
        .shared
        .options
        .registry
        .lock()
        .expect("the registry lock")
        .nodes()
        .iter()
        .any(|status| status.name == "build-1" && status.lost);
    assert!(lost, "the node is marked lost");
}

/// A head that restarts picks up both threads it placed: messages reach
/// their sessions, and the node is told how far each thread was shown so
/// nothing is shown twice.
#[tokio::test]
async fn a_restarted_head_keeps_its_threads_working() {
    let fleet = fleet(&[("build-1", 2)]);
    let first = harness(&fleet, Nodes::with(&[]));
    first.start("m-1").await;
    first.start("m-2").await;
    first.nodes.push("build-1", event("thread-m-1", 4, "one"));
    first.nodes.push("build-1", event("thread-m-2", 9, "two"));
    let view = first.threads.view("thread-m-2");
    eventually("both events are shown", || posts(&view).len() == 1).await;
    eventually("the first event is shown", || {
        posts(&first.threads.view("thread-m-1")).len() == 1
    })
    .await;
    first.head.shutdown().await;

    let nodes = Nodes::with(&[]);
    let second = harness_over(
        &fleet,
        Arc::clone(&nodes),
        Arc::clone(&first.threads),
        Arc::clone(&first.state),
    );
    second.head.resume();
    second.say("thread-m-1", "m-3", "again").await;
    second.say("thread-m-2", "m-4", "and again").await;
    second.nodes.push("build-1", event("thread-m-2", 9, "two"));
    second
        .nodes
        .push("build-1", event("thread-m-2", 10, "three"));
    eventually("the new event is shown", || posts(&view).len() == 2).await;

    let frames = nodes.received("build-1");
    let Some(Frame::Hello { applied_seq, .. }) = frames.first() else {
        panic!("the link opens with a Hello: {frames:?}");
    };
    assert_eq!(
        applied_seq,
        &BTreeMap::from([("thread-m-1".to_owned(), 4), ("thread-m-2".to_owned(), 9)])
    );
    let delivered = frames
        .iter()
        .filter(|frame| matches!(frame, Frame::Deliver { .. }))
        .count();
    assert_eq!(delivered, 2);
    assert!(starts(&frames).is_empty(), "nothing is started again");
    assert_eq!(posts(&view), ["two", "three"]);
    assert!(second.replies().is_empty(), "{:?}", second.replies());
}

/// A restarted head reaches for a kept thread only once it has something
/// to show there, since reaching for an archived thread reopens it.
#[tokio::test]
async fn a_restarted_head_reaches_a_thread_only_to_show_it_something() {
    let fleet = fleet(&[("build-1", 2)]);
    let first = harness(&fleet, Nodes::with(&[]));
    first.start("m-1").await;
    first.start("m-2").await;
    first.head.shutdown().await;

    let nodes = Nodes::with(&[]);
    let second = harness_over(
        &fleet,
        Arc::clone(&nodes),
        Arc::clone(&first.threads),
        Arc::clone(&first.state),
    );
    second.head.resume();
    second.say("thread-m-1", "m-3", "again").await;
    let ported = || {
        first
            .threads
            .ported
            .lock()
            .expect("the ported lock")
            .clone()
    };
    assert!(ported().is_empty(), "{:?}", ported());

    second
        .nodes
        .push("build-1", event("thread-m-1", 1, "shown"));
    eventually("the event is shown", || {
        posts(&first.threads.view("thread-m-1")) == ["shown"]
    })
    .await;
    assert_eq!(ported(), ["thread-m-1"]);
}

/// A session resumed in the thread it closed in is shown in a fresh view,
/// since the closed one drops whatever it is given.
#[tokio::test]
async fn a_resumed_session_is_shown_after_its_close() {
    let fleet = fleet(&[("build-1", 2)]);
    let harness = harness(&fleet, Nodes::with(&[]));
    harness.start("m-1").await;
    let closed = harness.threads.view("thread-m-1");
    harness
        .nodes
        .push("build-1", event("thread-m-1", 1, "before"));
    harness.nodes.push(
        "build-1",
        Frame::Event {
            version: FRAME_VERSION,
            thread_id: "thread-m-1".to_owned(),
            seq: 2,
            event: SessionEvent::Close {
                reason: EndReason::Idle,
            },
        },
    );
    harness
        .nodes
        .push("build-1", event("thread-m-1", 3, "after"));
    eventually("the resumed session is shown", || {
        posts(&harness.threads.view("thread-m-1")) == ["after"]
    })
    .await;
    assert_eq!(posts(&closed), ["before"]);
}

/// A session that idles out gives its slot back and keeps its thread, and
/// takes the slot again once it is resumed.
#[tokio::test]
async fn a_closed_session_frees_its_slot_until_it_resumes() {
    let fleet = fleet(&[("build-1", 1)]);
    let harness = harness(&fleet, Nodes::with(&[]));
    harness.start("m-1").await;
    harness.nodes.push(
        "build-1",
        Frame::Event {
            version: FRAME_VERSION,
            thread_id: "thread-m-1".to_owned(),
            seq: 1,
            event: SessionEvent::Close {
                reason: EndReason::Idle,
            },
        },
    );
    let closed = harness.threads.view("thread-m-1");
    eventually("the close is shown", || closed.is_closed()).await;
    harness.start("m-2").await;
    assert!(
        harness.head.places("thread-m-1"),
        "the thread keeps its node"
    );
    assert_eq!(
        starts(&harness.nodes.received("build-1")),
        ["thread-m-1", "thread-m-2"]
    );

    harness.head.thread_closed("thread-m-2").await;
    harness
        .nodes
        .push("build-1", event("thread-m-1", 2, "resumed"));
    eventually("the resumed session is shown", || {
        posts(&harness.threads.view("thread-m-1")) == ["resumed"]
    })
    .await;
    harness.start("m-3").await;
    assert_eq!(
        starts(&harness.nodes.received("build-1")),
        ["thread-m-1", "thread-m-2"],
        "the resumed session holds the only slot"
    );
}

/// A restarted head holds no slot for the threads it kept, since most of
/// their sessions have idled out.
#[tokio::test]
async fn a_restarted_head_holds_no_slot_for_kept_threads() {
    let fleet = fleet(&[("build-1", 1)]);
    let first = harness(&fleet, Nodes::with(&[]));
    first.start("m-1").await;
    first.head.shutdown().await;

    let second = harness_over(
        &fleet,
        Nodes::with(&[]),
        Arc::clone(&first.threads),
        Arc::clone(&first.state),
    );
    second.head.resume();
    second.start("m-2").await;
    assert!(second.head.places("thread-m-1"));
    assert_eq!(starts(&second.nodes.received("build-1")), ["thread-m-2"]);
}

/// The head asks its nodes for heartbeats on its own, and keeps how far
/// each thread was shown on disk without waiting to stop.
#[tokio::test]
async fn heartbeats_are_asked_for_and_placements_are_kept() {
    let fleet = fleet(&[("build-1", 2)]);
    let harness = harness(&fleet, Nodes::with(&[]));
    harness.head.resume();
    harness.start("m-1").await;
    harness
        .nodes
        .push("build-1", event("thread-m-1", 5, "seen"));

    eventually("a heartbeat is asked for", || {
        harness
            .nodes
            .received("build-1")
            .iter()
            .any(|frame| matches!(frame, Frame::Heartbeat { .. }))
    })
    .await;
    let kept = || {
        harness
            .head
            .shared
            .options
            .registry
            .lock()
            .expect("the registry lock")
            .placements()
            .get("thread-m-1")
            .map(|placement| (placement.node.clone(), placement.applied))
    };
    eventually("the shown sequence is kept", || {
        kept() == Some(("build-1".to_owned(), 5))
    })
    .await;
}

fn channel(content: &str) -> SlashCommand {
    SlashCommand {
        thread_id: None,
        user_id: "owner".to_owned(),
        user_name: "OctoCat".to_owned(),
        content: content.to_owned(),
    }
}

/// A command typed in the channel is answered from what the nodes last
/// reported, without asking a node.
#[tokio::test]
async fn channel_commands_are_answered_from_node_reports() {
    let fleet = fleet(&[("build-1", 2), ("build-2", 2)]);
    let harness = harness(&fleet, Nodes::with(&[]));
    assert!(
        harness
            .head
            .run_command(&channel("!model"))
            .await
            .contains("no node has reported")
    );

    harness.start("m-1").await;
    harness.nodes.push(
        "build-1",
        Frame::Heartbeat {
            version: FRAME_VERSION,
            node: "anything".to_owned(),
            sessions: 1,
            queue: 3,
            events_behind: 0,
            provider_429: 0,
            limits: crate::node::protocol::Limits {
                max_concurrent_turns: 2,
                max_live_sessions: 2,
                max_queue_length: 4,
            },
            models: vec![crate::node::protocol::ServedModel {
                provider: "acme".to_owned(),
                id: "muse-lite".to_owned(),
            }],
            aliases: BTreeMap::from([("muse".to_owned(), "acme/muse-lite".to_owned())]),
            usage: vec![crate::node::protocol::UsageWindow {
                provider: "acme".to_owned(),
                percentage: Some(40.0),
                resets_at: None,
            }],
            refresh: None,
        },
    );
    eventually("the report is kept", || {
        harness.head.shared.lock().reports.contains_key("build-1")
    })
    .await;

    let models = harness.head.run_command(&channel("!model")).await;
    assert!(models.contains("muse-lite"), "{models}");
    assert!(models.contains("`muse`"), "{models}");
    let usage = harness.head.run_command(&channel("!usage")).await;
    assert!(usage.contains("acme"), "{usage}");
    let status = harness.head.run_command(&channel("!status")).await;
    assert!(
        status.contains("build-1: up, 1/2 sessions, 3 waiting"),
        "{status}"
    );
    assert!(status.contains("build-2: not heard from yet"), "{status}");
    let help = harness.head.run_command(&channel("!help")).await;
    assert!(!help.is_empty());
    let other = harness.head.run_command(&channel("!stop")).await;
    assert!(other.contains("inside a session thread"), "{other}");
    assert_eq!(
        starts(&harness.nodes.received("build-2")),
        Vec::<String>::new()
    );
}

/// `!models refresh` is the one channel command that reaches the nodes,
/// since each keeps its own catalog; a node that cannot be dialled is
/// named in the answer rather than silently skipped, and what each
/// provider gained and lost arrives on the node's next heartbeat as a
/// card in the channel.
#[tokio::test]
async fn models_refresh_reaches_every_node() {
    let fleet = fleet(&[("build-1", 2), ("build-2", 2)]);
    let harness = harness(&fleet, Nodes::with(&[("build-2", Script::Unreachable)]));

    harness
        .head
        .handle(raw("m-1", "!models refresh"), InboundDecision::Start)
        .await;

    let refreshed = |node: &str| {
        harness
            .nodes
            .received(node)
            .iter()
            .any(|frame| matches!(frame, Frame::RefreshModels { .. }))
    };
    assert!(refreshed("build-1"));
    assert!(!refreshed("build-2"));
    let said = harness.replies();
    assert!(
        said.iter().any(|reply| reply.contains("asked 1 node")),
        "{said:?}"
    );
    assert!(
        said.iter()
            .any(|reply| reply.contains("could not reach build-2")),
        "{said:?}"
    );

    let nonce = {
        let state = harness.head.shared.lock();
        *state
            .refreshes
            .keys()
            .next()
            .expect("one ask is waiting for its report")
    };
    harness.nodes.push(
        "build-1",
        Frame::Heartbeat {
            version: FRAME_VERSION,
            node: "build-1".to_owned(),
            sessions: 0,
            queue: 0,
            events_behind: 0,
            provider_429: 0,
            limits: crate::node::protocol::Limits {
                max_concurrent_turns: 2,
                max_live_sessions: 2,
                max_queue_length: 4,
            },
            models: Vec::new(),
            aliases: BTreeMap::new(),
            usage: Vec::new(),
            refresh: Some(ModelsRefresh {
                nonce,
                providers: vec![ProviderRefresh {
                    provider: "acme".to_owned(),
                    result: ProviderRefreshResult::Listed {
                        total: 3,
                        added: 1,
                        removed: 0,
                    },
                }],
            }),
        },
    );

    eventually("the card is posted", || !harness.cards().is_empty()).await;
    let card = &harness.cards()[0];
    assert_eq!(card.title, "models refreshed");
    assert!(
        card.description.contains("`acme`: 3 models (+1 added)"),
        "{}",
        card.description
    );
    assert!(card.description.contains("build-2:\ndid not answer"));
    assert!(matches!(card.color, CardColor::Warning));
}

/// Asking the providers again is an operator's, and `!models` alone only
/// points at the refresh rather than asking.
#[tokio::test]
async fn models_refresh_is_an_operators_ask() {
    let fleet = fleet(&[("build-1", 2)]);
    let harness = harness(&fleet, Nodes::with(&[]));

    harness
        .head
        .handle(
            raw_as("stranger", "m-1", "!models refresh"),
            InboundDecision::Start,
        )
        .await;
    assert!(
        harness
            .replies()
            .iter()
            .any(|reply| reply.contains("only an operator")),
        "{:?}",
        harness.replies()
    );
    assert!(harness.nodes.dialed().is_empty());

    harness
        .head
        .handle(raw("m-2", "!models"), InboundDecision::Start)
        .await;
    assert!(
        harness
            .replies()
            .iter()
            .any(|reply| reply.contains("!models refresh")),
        "{:?}",
        harness.replies()
    );
    assert!(harness.nodes.dialed().is_empty());
}

#[tokio::test]
async fn closing_a_thread_ends_its_session_and_frees_its_slot() {
    let fleet = fleet(&[("build-1", 1)]);
    let harness = harness(&fleet, Nodes::with(&[]));
    harness.start("m-1").await;
    assert!(
        harness.head.places("thread-m-1"),
        "the forge sees the thread answered"
    );

    harness.head.thread_closed("thread-m-1").await;
    assert!(!harness.head.places("thread-m-1"));
    harness.start("m-2").await;

    let frames = harness.nodes.received("build-1");
    assert_eq!(
        ends(&frames),
        [("thread-m-1".to_owned(), EndCause::ThreadArchived)]
    );
    assert_eq!(starts(&frames), ["thread-m-1", "thread-m-2"]);
}

#[tokio::test]
async fn a_stop_command_ends_the_threads_session() {
    let fleet = fleet(&[("build-1", 2)]);
    let harness = harness(&fleet, Nodes::with(&[]));
    harness.start("m-1").await;

    let answer = harness
        .head
        .run_command(&SlashCommand {
            thread_id: Some("thread-m-1".to_owned()),
            user_id: "owner".to_owned(),
            user_name: "OctoCat".to_owned(),
            content: "!stop".to_owned(),
        })
        .await;

    assert!(answer.contains("stopped"));
    assert_eq!(
        ends(&harness.nodes.received("build-1")),
        [("thread-m-1".to_owned(), EndCause::Stopped)]
    );
}

/// A stop that cannot reach the node says so, and the thread is kept,
/// since its session is still running there.
#[tokio::test]
async fn a_stop_that_cannot_reach_the_node_says_so() {
    let fleet = fleet(&[("build-1", 2)]);
    let harness = harness(&fleet, Nodes::with(&[]));
    harness.start("m-1").await;
    harness
        .nodes
        .scripts
        .lock()
        .expect("the script lock")
        .insert("build-1".to_owned(), Script::Unreachable);
    harness.nodes.cut("build-1");
    tokio::time::sleep(Duration::from_millis(5)).await;

    let answer = harness
        .head
        .run_command(&SlashCommand {
            thread_id: Some("thread-m-1".to_owned()),
            user_id: "owner".to_owned(),
            user_name: "OctoCat".to_owned(),
            content: "!stop".to_owned(),
        })
        .await;

    assert!(answer.contains("still running"), "{answer}");
    assert!(harness.head.places("thread-m-1"));
}

/// A head that stops closes its links and ends nothing: the node's
/// sessions keep running for the next head.
#[tokio::test]
async fn a_head_shutdown_ends_no_session() {
    let fleet = fleet(&[("build-1", 2)]);
    let harness = harness(&fleet, Nodes::with(&[]));
    harness.start("m-1").await;

    harness.head.shutdown().await;

    let frames = harness.nodes.received("build-1");
    assert!(ends(&frames).is_empty(), "{frames:?}");
    assert!(matches!(frames.last(), Some(Frame::Shutdown { .. })));
}

/// An event that arrives while the head is stopping is not shown, so the
/// sequence it writes for the next head is the last one actually shown.
#[tokio::test]
async fn a_stopping_head_shows_nothing_it_did_not_keep() {
    let fleet = fleet(&[("build-1", 2)]);
    let harness = harness(&fleet, Nodes::with(&[]));
    harness.start("m-1").await;
    harness
        .nodes
        .push("build-1", event("thread-m-1", 1, "kept"));
    let view = harness.threads.view("thread-m-1");
    eventually("the first event is shown", || posts(&view).len() == 1).await;

    harness.head.shutdown().await;
    harness
        .nodes
        .push("build-1", event("thread-m-1", 2, "late"));
    tokio::time::sleep(Duration::from_millis(30)).await;

    assert_eq!(posts(&view), ["kept"]);
    let applied = harness
        .head
        .shared
        .options
        .registry
        .lock()
        .expect("the registry lock")
        .placements()["thread-m-1"]
        .applied;
    assert_eq!(applied, 1);
}

/// A command, an aside or another bot's command in the channel opens no
/// session: only work does.
#[tokio::test]
async fn only_work_in_the_channel_starts_a_session() {
    let fleet = fleet(&[("build-1", 2)]);
    let harness = harness(&fleet, Nodes::with(&[]));

    for content in [
        "!usage",
        "!status",
        "!help",
        "!compact",
        "!play song",
        "!!! aside",
    ] {
        harness
            .head
            .handle(raw("m-1", content), InboundDecision::Start)
            .await;
    }

    assert!(
        harness.nodes.dialed().is_empty(),
        "{:?}",
        harness.nodes.dialed()
    );
    let replies = harness.replies();
    assert_eq!(
        replies.len(),
        4,
        "only this system's commands are answered: {replies:?}"
    );
    assert!(replies[0].contains("usage window"), "{replies:?}");
    assert!(
        replies[3].contains("inside a session thread"),
        "{replies:?}"
    );
}

/// A thread whose chat view falls behind drops what does not fit rather
/// than hold up the link, and once there is room it says how many of its
/// durable events it lost. Dropped live events are not worth a notice.
#[test]
fn a_thread_that_falls_behind_drops_and_then_says_so() {
    let (events, mut received) = tokio::sync::mpsc::channel(super::THREAD_BACKLOG);
    let mut placed = super::Placed {
        node: "build-1".to_owned(),
        events,
        applied: 0,
        shown: Arc::default(),
        reservation: None,
        behind: None,
    };
    for n in 0..super::THREAD_BACKLOG {
        placed.show(Some(n as u64), post(&n.to_string()), "thread-1", &silent());
    }
    placed.show(None, post("lost"), "thread-1", &silent());
    placed.show(
        None,
        SessionEvent::Busy { busy: true },
        "thread-1",
        &silent(),
    );
    for _ in 0..3 {
        received.try_recv().expect("a queued event");
    }

    placed.show(None, post("after"), "thread-1", &silent());

    let mut tail = Vec::new();
    while let Ok((_, event)) = received.try_recv() {
        tail.push(event);
    }
    let SessionEvent::Notice { text, .. } = &tail[tail.len() - 2] else {
        panic!("the thread is told before the next event: {tail:?}");
    };
    assert!(text.starts_with("1 event was not shown"), "{text}");
    assert!(matches!(&tail[tail.len() - 1], SessionEvent::Post { text, .. } if text == "after"));
    assert!(placed.behind.is_none());
}

/// What a head writes down is what its threads have shown, not what it has
/// taken from the node. A head that stops with events still waiting for a
/// slow chat view leaves them to be replayed, rather than lost.
#[tokio::test]
async fn only_what_was_shown_is_written_as_applied() {
    let fleet = fleet(&[("build-1", 2)]);
    let state = Arc::new(tempfile::tempdir().expect("a temporary directory"));
    let hold = Arc::new(tokio::sync::Semaphore::new(0));
    let threads = Arc::new(FakeThreads {
        hold: Some(Arc::clone(&hold)),
        ..FakeThreads::default()
    });
    let harness = harness_over(&fleet, Nodes::with(&[]), threads, state);
    harness.start("m-1").await;
    for seq in 1..=3 {
        harness
            .nodes
            .push("build-1", event("thread-m-1", seq, "waiting"));
    }
    hold.add_permits(1);
    let view = harness.threads.view("thread-m-1");
    eventually("one event is shown", || posts(&view).len() == 1).await;

    harness.head.shutdown().await;

    let applied = harness
        .head
        .shared
        .options
        .registry
        .lock()
        .expect("the registry lock")
        .placements()["thread-m-1"]
        .applied;
    assert_eq!(applied, 1);
}

/// What a thread received but never finished showing is not kept as shown,
/// so a restarted head has the node replay it rather than losing it.
#[tokio::test]
async fn a_restarted_head_replays_what_a_stuck_thread_never_showed() {
    let fleet = fleet(&[("build-1", 2)]);
    let first = harness(&fleet, Nodes::with(&[]));
    first.start("m-1").await;
    let view = first.threads.view("thread-m-1");
    view.stall_on("stuck");
    first.nodes.push("build-1", event("thread-m-1", 1, "shown"));
    first.nodes.push("build-1", event("thread-m-1", 2, "stuck"));
    first
        .nodes
        .push("build-1", event("thread-m-1", 3, "behind"));
    eventually("the stuck event is reached", || posts(&view).len() == 2).await;
    eventually("every event is received", || {
        first
            .head
            .shared
            .lock()
            .threads
            .get("thread-m-1")
            .is_some_and(|placed| placed.applied == 3)
    })
    .await;
    first.head.shutdown().await;

    let kept = first
        .head
        .shared
        .options
        .registry
        .lock()
        .expect("the registry lock")
        .placements()["thread-m-1"]
        .applied;
    assert_eq!(kept, 1, "only what was finished is kept as shown");

    let nodes = Nodes::with(&[]);
    let second = harness_over(
        &fleet,
        Arc::clone(&nodes),
        Arc::clone(&first.threads),
        Arc::clone(&first.state),
    );
    view.stall_on("nothing stalls now");
    second.head.resume();
    second.say("thread-m-1", "m-2", "again").await;
    let frames = nodes.received("build-1");
    let Some(Frame::Hello { applied_seq, .. }) = frames.first() else {
        panic!("the link opens with a Hello: {frames:?}");
    };
    assert_eq!(applied_seq, &BTreeMap::from([("thread-m-1".to_owned(), 1)]));

    second
        .nodes
        .push("build-1", event("thread-m-1", 2, "stuck"));
    second
        .nodes
        .push("build-1", event("thread-m-1", 3, "behind"));
    eventually("the replay is shown", || posts(&view).len() == 4).await;
    assert_eq!(posts(&view), ["shown", "stuck", "stuck", "behind"]);
}

/// An event is kept as shown only once what its view did for it reached
/// the thread, and a slow delivery does not hold up the events behind it.
#[tokio::test]
async fn an_event_counts_as_shown_once_it_is_delivered() {
    let fleet = fleet(&[("build-1", 2)]);
    let harness = harness(&fleet, Nodes::with(&[]));
    harness.start("m-1").await;
    let view = harness.threads.view("thread-m-1");
    let release = view.withhold();
    harness
        .nodes
        .push("build-1", event("thread-m-1", 1, "queued"));
    harness
        .nodes
        .push("build-1", event("thread-m-1", 2, "behind"));
    eventually("both events are shown", || posts(&view).len() == 2).await;
    let shown = || {
        harness.head.shared.lock().threads["thread-m-1"]
            .shown
            .load(std::sync::atomic::Ordering::SeqCst)
    };
    assert_eq!(shown(), 0, "nothing has reached the thread yet");

    release.notify_one();
    eventually("the first delivery completes", || shown() == 1).await;
    release.notify_one();
    eventually("the second delivery completes", || shown() == 2).await;
}

/// A node's heartbeat is recorded with the head's own count of what it
/// received from that node and has not yet delivered, whatever the node
/// itself reports.
#[tokio::test]
async fn a_heartbeat_records_what_the_head_has_not_delivered() {
    let fleet = fleet(&[("build-1", 2)]);
    let harness = harness(&fleet, Nodes::with(&[]));
    harness.start("m-1").await;
    let view = harness.threads.view("thread-m-1");
    let release = view.withhold();
    harness.nodes.push("build-1", event("thread-m-1", 1, "one"));
    harness.nodes.push("build-1", event("thread-m-1", 2, "two"));
    eventually("both events are shown", || posts(&view).len() == 2).await;
    let unshown = || {
        harness
            .head
            .shared
            .options
            .registry
            .lock()
            .expect("the registry lock")
            .nodes()
            .into_iter()
            .find(|status| status.name == "build-1")
            .map(|status| status.unshown)
    };
    let heartbeat = |events_behind| Frame::Heartbeat {
        version: FRAME_VERSION,
        node: "build-1".to_owned(),
        sessions: 1,
        queue: 0,
        events_behind,
        provider_429: 0,
        limits: crate::node::protocol::Limits {
            max_concurrent_turns: 2,
            max_live_sessions: 2,
            max_queue_length: 2,
        },
        models: Vec::new(),
        aliases: BTreeMap::new(),
        usage: Vec::new(),
        refresh: None,
    };

    harness.nodes.push("build-1", heartbeat(999));
    eventually("the undelivered events are counted", || {
        unshown() == Some(2)
    })
    .await;

    release.notify_one();
    release.notify_one();
    eventually("both are delivered", || {
        harness.head.shared.lock().threads["thread-m-1"]
            .shown
            .load(std::sync::atomic::Ordering::SeqCst)
            == 2
    })
    .await;
    harness.nodes.push("build-1", heartbeat(999));
    eventually("nothing is left unshown", || unshown() == Some(0)).await;
}

#[tokio::test]
async fn a_fleet_with_no_nodes_refuses_a_start() {
    let fleet = fleet(&[]);
    let harness = harness(&fleet, Nodes::with(&[]));

    harness.start("m-1").await;

    assert!(harness.nodes.dialed().is_empty());
    assert_eq!(harness.replies().len(), 1);
}

mod live;

/// A command that acts on a node is relayed to the node it names, without
/// the name, and the node's answer comes back labelled with it.
#[tokio::test]
async fn a_node_command_reaches_the_node_it_names() {
    let fleet = fleet(&[("build-1", 2), ("build-2", 2)]);
    let harness = harness(&fleet, Nodes::with(&[]));

    let answering = async {
        let nonce = loop {
            let relayed =
                harness
                    .nodes
                    .received("build-2")
                    .into_iter()
                    .find_map(|frame| match frame {
                        Frame::Command { nonce, message, .. } => Some((nonce, message.content)),
                        _ => None,
                    });
            if let Some((nonce, content)) = relayed {
                assert_eq!(content, "!gc status");
                break nonce;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        };
        harness.nodes.push(
            "build-2",
            Frame::Answered {
                version: FRAME_VERSION,
                nonce,
                answer: Relayed::Said(Answer::Text("nothing is cold".to_owned())),
            },
        );
    };
    let asked = channel("!gc build-2 status");
    let (said, ()) = tokio::join!(harness.head.run_command(&asked), answering);

    assert_eq!(said, "build-2: nothing is cold");
    assert!(
        !harness
            .nodes
            .received("build-1")
            .iter()
            .any(|frame| matches!(frame, Frame::Command { .. }))
    );
}

/// A node command must name a configured node, and is an operator's.
#[tokio::test]
async fn a_node_command_names_a_node_and_needs_an_operator() {
    let fleet = fleet(&[("build-1", 2), ("build-2", 2)]);
    let harness = harness(&fleet, Nodes::with(&[]));

    for unnamed in ["!drain", "!drain build-9"] {
        let said = harness.head.run_command(&channel(unnamed)).await;
        assert!(said.contains("say which node"), "{said}");
        assert!(said.contains("build-1, build-2"), "{said}");
    }
    let mut stranger = channel("!drain build-1");
    stranger.user_id = "stranger".to_owned();
    let said = harness.head.run_command(&stranger).await;
    assert!(said.contains("only an operator"), "{said}");
    let mut stranger = channel("!shutdown build-1");
    stranger.user_id = "stranger".to_owned();
    let said = harness.head.run_command(&stranger).await;
    assert!(said.contains("may power off"), "{said}");
    assert!(harness.nodes.dialed().is_empty());
}

/// A node that goes away fails the command it was running rather than
/// leaving it to the timeout.
#[tokio::test]
async fn a_lost_node_fails_its_command() {
    let fleet = fleet(&[("build-1", 2)]);
    let harness = harness(&fleet, Nodes::with(&[]));

    let cutting = async {
        eventually("the command is relayed", || {
            harness
                .nodes
                .received("build-1")
                .iter()
                .any(|frame| matches!(frame, Frame::Command { .. }))
        })
        .await;
        harness.nodes.cut("build-1");
    };
    let asked = channel("!undrain build-1");
    let (said, ()) = tokio::join!(harness.head.run_command(&asked), cutting);
    assert!(said.contains("build-1 went away"), "{said}");
}

/// What one node stores is what the channel and every other node read: the
/// fleet keeps one memory, on the head.
#[tokio::test]
async fn the_fleet_remembers_in_one_place() {
    let fleet = fleet(&[("build-1", 2)]);
    let harness = harness(&fleet, Nodes::with(&[]));
    harness.start("m-1").await;

    harness.nodes.push(
        "build-1",
        Frame::Recall {
            version: FRAME_VERSION,
            nonce: 7,
            ask: MemoryAsk::Remember {
                scope: Scope::User,
                subject: "123456789".to_owned(),
                fact: "prefers jj".to_owned(),
                session_id: "s1".to_owned(),
                now: 1,
            },
        },
    );
    eventually("the head answers the ask", || {
        harness.nodes.received("build-1").iter().any(|frame| {
            *frame
                == Frame::Recalled {
                    version: FRAME_VERSION,
                    nonce: 7,
                    answer: MemoryAnswer::Stored(true),
                }
        })
    })
    .await;

    let said = harness
        .head
        .run_command(&channel("!facts <@123456789>"))
        .await;
    assert!(said.contains("prefers jj"), "{said}");
}

/// In a session's thread a node command needs no name: it goes to the node
/// running that session, and the session never sees it.
#[tokio::test]
async fn a_node_command_in_a_thread_goes_to_its_node() {
    let fleet = fleet(&[("build-1", 2), ("build-2", 2)]);
    let harness = harness(&fleet, Nodes::with(&[]));
    harness.start("m-1").await;

    let answering = async {
        let nonce = loop {
            let relayed =
                harness
                    .nodes
                    .received("build-1")
                    .into_iter()
                    .find_map(|frame| match frame {
                        Frame::Command { nonce, message, .. } => Some((nonce, message.content)),
                        _ => None,
                    });
            if let Some((nonce, content)) = relayed {
                assert_eq!(content, "!gc status");
                break nonce;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        };
        harness.nodes.push(
            "build-1",
            Frame::Answered {
                version: FRAME_VERSION,
                nonce,
                answer: Relayed::Said(Answer::Text("nothing is cold".to_owned())),
            },
        );
    };
    tokio::join!(harness.say("thread-m-1", "m-2", "!gc status"), answering);

    assert!(
        harness
            .replies()
            .contains(&"build-1: nothing is cold".to_owned()),
        "{:?}",
        harness.replies()
    );
    assert!(
        !harness
            .nodes
            .received("build-1")
            .iter()
            .any(|frame| matches!(frame, Frame::Deliver { .. }))
    );
}

/// A picture asked for in the channel is made on the first node that can be
/// reached and posted there as a file.
#[tokio::test]
async fn a_picture_is_drawn_on_a_reachable_node_and_posted() {
    let fleet = fleet(&[("build-1", 2), ("build-2", 2)]);
    let harness = harness(&fleet, Nodes::with(&[("build-1", Script::Unreachable)]));

    let answering = async {
        let nonce = loop {
            let relayed =
                harness
                    .nodes
                    .received("build-2")
                    .into_iter()
                    .find_map(|frame| match frame {
                        Frame::Command { nonce, message, .. } => Some((nonce, message.content)),
                        _ => None,
                    });
            if let Some((nonce, content)) = relayed {
                assert_eq!(content, "!gen-image a lighthouse");
                break nonce;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        };
        harness.nodes.push(
            "build-2",
            Frame::Answered {
                version: FRAME_VERSION,
                nonce,
                answer: Relayed::File {
                    name: "lighthouse.png".to_owned(),
                    bytes: vec![1, 2, 3],
                    caption: "a lighthouse".to_owned(),
                },
            },
        );
    };
    let asked = channel("!gen-image a lighthouse");
    let (said, ()) = tokio::join!(harness.head.run_command(&asked), answering);

    assert_eq!(said, "drew it, and the picture is in the channel");
    assert_eq!(
        *harness.files.lock().expect("the file lock"),
        vec![("lighthouse.png".to_owned(), vec![1, 2, 3])]
    );
}

/// A node that cannot make the picture says why, in the channel.
#[tokio::test]
async fn a_picture_a_node_cannot_draw_is_explained() {
    let fleet = fleet(&[("build-1", 2)]);
    let harness = harness(&fleet, Nodes::with(&[]));

    let answering = async {
        let nonce = loop {
            let relayed =
                harness
                    .nodes
                    .received("build-1")
                    .into_iter()
                    .find_map(|frame| match frame {
                        Frame::Command { nonce, .. } => Some(nonce),
                        _ => None,
                    });
            if let Some(nonce) = relayed {
                break nonce;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        };
        harness.nodes.push(
            "build-1",
            Frame::Answered {
                version: FRAME_VERSION,
                nonce,
                answer: Relayed::Said(Answer::Text("no speech model is configured".to_owned())),
            },
        );
    };
    tokio::join!(
        harness
            .head
            .handle(raw("m-1", "!gen-speech hello"), InboundDecision::Start),
        answering
    );

    assert_eq!(harness.replies(), vec!["no speech model is configured"]);
    assert!(harness.files.lock().expect("the file lock").is_empty());
    assert!(
        harness
            .threads
            .views
            .lock()
            .expect("the view lock")
            .is_empty()
    );
}
