//! Tests for the head's dispatch over fake nodes.

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use super::{Head, HeadOptions};
use crate::chat::inbound::{InboundDecision, RawMessage};
use crate::config::schema::{FleetConfig, LimitsConfig, NodeConfig};
use crate::daemon::SlashCommand;
use crate::fleet::placement::{Dial, FrameReader, Placer, SessionLink};
use crate::fleet::registry::NodeRegistry;
use crate::log::{LogFields, Logger};
use crate::node::protocol::{EndCause, FRAME_VERSION, Frame, Message, Spec};
use crate::session::event::{Answer, SessionEvent};
use crate::session::manager::{CreatedThread, FoundView, MadeThread, ThreadFactory};
use crate::session::session::IncomingMessage;
use crate::session::views::{SessionView, ViewError};

fn silent() -> Logger {
    Logger::new(LogFields::new(), Arc::new(|_level, _line| {}))
}

fn limits() -> LimitsConfig {
    LimitsConfig {
        max_concurrent_turns: 1,
        max_live_sessions: 1,
        max_queue_length: 1,
        max_queue_wait_ms: 1_000,
        allowed_attachment_hosts: Vec::new(),
    }
}

fn fleet() -> FleetConfig {
    FleetConfig {
        epoch: 1,
        nodes: vec![NodeConfig {
            name: "build-1".to_owned(),
            address: "ssh://build.example".to_owned(),
            identity_file: "/state/id_ed25519".to_owned(),
            limits: limits(),
        }],
    }
}

/// What a fake link was asked to do.
#[derive(Default)]
struct Sent {
    started: Mutex<Vec<(String, Spec)>>,
    delivered: Mutex<Vec<(String, Message)>>,
    ended: Mutex<Vec<(String, EndCause)>>,
}

struct FakeLink {
    sent: Arc<Sent>,
}

impl SessionLink for FakeLink {
    fn start(&mut self, thread: &str, spec: &Spec) -> Result<(), String> {
        self.sent
            .started
            .lock()
            .expect("the started lock")
            .push((thread.to_owned(), spec.clone()));
        Ok(())
    }

    fn reply(&mut self) -> Result<Frame, String> {
        Ok(Frame::Heartbeat {
            version: FRAME_VERSION,
            node: "build-1".to_owned(),
            sessions: 1,
            queue: 0,
            bytes_behind: 0,
            chat_429: 0,
            provider_429: 0,
            identify_count: 0,
            poll_count: 0,
            not_modified_count: 0,
            limits: crate::node::protocol::Limits {
                max_concurrent_turns: 1,
                max_live_sessions: 1,
                max_queue_length: 1,
            },
        })
    }

    fn deliver(&mut self, thread: &str, message: &Message) -> Result<(), String> {
        self.sent
            .delivered
            .lock()
            .expect("the delivered lock")
            .push((thread.to_owned(), message.clone()));
        Ok(())
    }

    fn end(&mut self, thread: &str, cause: EndCause) -> Result<(), String> {
        self.sent
            .ended
            .lock()
            .expect("the ended lock")
            .push((thread.to_owned(), cause));
        Ok(())
    }

    fn withdraw(&mut self, _thread: &str, _message_id: &str) -> Result<(), String> {
        Ok(())
    }

    fn shutdown(&mut self) -> Result<(), String> {
        Ok(())
    }

    fn take_reader(&mut self) -> Option<Box<dyn FrameReader>> {
        None
    }
}

struct FakeDial {
    sent: Arc<Sent>,
}

impl Dial for FakeDial {
    fn dial(
        &self,
        _node: &crate::fleet::placement::ConfiguredNode,
    ) -> Result<Box<dyn SessionLink>, String> {
        Ok(Box::new(FakeLink {
            sent: Arc::clone(&self.sent),
        }))
    }
}

/// A view that records what it was shown.
#[derive(Default)]
struct FakeView {
    seen: Mutex<Vec<SessionEvent>>,
}

impl SessionView for FakeView {
    fn observe<'a>(
        &'a self,
        event: &'a SessionEvent,
    ) -> Pin<Box<dyn Future<Output = Result<(), ViewError>> + Send + 'a>> {
        self.seen.lock().expect("the seen lock").push(event.clone());
        Box::pin(async { Ok(()) })
    }
}

/// A thread factory that always makes the same thread.
struct FakeThreads {
    view: Arc<FakeView>,
}

impl ThreadFactory for FakeThreads {
    fn create(self: Arc<Self>, _message: IncomingMessage, _name: String) -> MadeThread {
        let view = Arc::clone(&self.view);
        Box::pin(async move {
            Ok(CreatedThread {
                id: "thread-1".to_owned(),
                view: view as Arc<dyn SessionView>,
            })
        })
    }

    fn open(self: Arc<Self>, _name: String, _opener: String) -> MadeThread {
        Box::pin(async { Err("not used".to_owned()) })
    }

    fn port_for(self: Arc<Self>, _thread_id: String) -> FoundView {
        Box::pin(async { None })
    }
}

fn head(sent: Arc<Sent>, view: Arc<FakeView>) -> Head<FakeDial> {
    let dial = FakeDial { sent };
    let placer = Arc::new(Placer::new(Some(&fleet()), dial, silent()));
    let registry = NodeRegistry::new(
        "/tmp/errand-head-test",
        Some(&fleet()),
        Box::new(crate::fleet::registry::disk::Disk),
        Arc::new(crate::fleet::registry::SystemClock),
        silent(),
    );
    Head::new(HeadOptions {
        placer,
        threads: Arc::new(FakeThreads { view }),
        reply_in_channel: Arc::new(|_, _: Answer| Box::pin(async {})),
        registry: Arc::new(Mutex::new(registry)),
        provider: "acme".to_owned(),
        model: "muse-lite".to_owned(),
        log: silent(),
    })
}

fn raw(id: &str, content: &str) -> RawMessage {
    RawMessage {
        id: id.to_owned(),
        author_id: "owner".to_owned(),
        author_name: Some("OctoCat".to_owned()),
        author_is_bot: false,
        channel_id: "channel".to_owned(),
        parent_channel_id: None,
        content: content.to_owned(),
        attachments: Vec::new(),
    }
}

#[tokio::test]
async fn a_channel_message_places_a_session_on_a_node() {
    let sent = Arc::new(Sent::default());
    let head = head(Arc::clone(&sent), Arc::new(FakeView::default()));

    head.handle(raw("m-1", "fix the tests"), InboundDecision::Start)
        .await;

    let started = sent.started.lock().expect("the started lock");
    assert_eq!(started.len(), 1);
    assert_eq!(started[0].0, "thread-1");
    assert_eq!(started[0].1.provider, "acme");
    assert_eq!(started[0].1.initial_prompt, "fix the tests");
}

#[tokio::test]
async fn a_thread_message_is_delivered_to_the_placed_link() {
    let sent = Arc::new(Sent::default());
    let head = head(Arc::clone(&sent), Arc::new(FakeView::default()));
    head.handle(raw("m-1", "fix the tests"), InboundDecision::Start)
        .await;

    head.handle(
        raw("m-2", "again"),
        InboundDecision::Thread {
            thread_id: "thread-1".to_owned(),
        },
    )
    .await;

    let delivered = sent.delivered.lock().expect("the delivered lock");
    assert_eq!(delivered.len(), 1);
    assert_eq!(delivered[0].0, "thread-1");
    assert_eq!(delivered[0].1.content, "again");
}

#[tokio::test]
async fn closing_a_thread_ends_its_session() {
    let sent = Arc::new(Sent::default());
    let head = head(Arc::clone(&sent), Arc::new(FakeView::default()));
    head.handle(raw("m-1", "fix the tests"), InboundDecision::Start)
        .await;

    head.thread_closed("thread-1");

    assert_eq!(
        *sent.ended.lock().expect("the ended lock"),
        vec![("thread-1".to_owned(), EndCause::ThreadArchived)]
    );
}

#[tokio::test]
async fn a_stop_command_ends_the_threads_session() {
    let sent = Arc::new(Sent::default());
    let head = head(Arc::clone(&sent), Arc::new(FakeView::default()));
    head.handle(raw("m-1", "fix the tests"), InboundDecision::Start)
        .await;

    let answer = head.run_command(&SlashCommand {
        thread_id: Some("thread-1".to_owned()),
        user_id: "owner".to_owned(),
        user_name: "OctoCat".to_owned(),
        content: "!stop".to_owned(),
    });

    assert!(answer.contains("stopped"));
    assert_eq!(
        *sent.ended.lock().expect("the ended lock"),
        vec![("thread-1".to_owned(), EndCause::Stopped)]
    );
}

/// A fleet with no nodes refuses a start instead of inventing one.
#[tokio::test]
async fn a_fleet_with_no_nodes_refuses_a_start() {
    let sent = Arc::new(Sent::default());
    let dial = FakeDial {
        sent: Arc::clone(&sent),
    };
    let empty = FleetConfig {
        epoch: 1,
        nodes: Vec::new(),
    };
    let placer = Arc::new(Placer::new(Some(&empty), dial, silent()));
    let registry = NodeRegistry::new(
        "/tmp/errand-head-test",
        Some(&empty),
        Box::new(crate::fleet::registry::disk::Disk),
        Arc::new(crate::fleet::registry::SystemClock),
        silent(),
    );
    let replies = Arc::new(Mutex::new(Vec::new()));
    let kept = Arc::clone(&replies);
    let head = Head::new(HeadOptions {
        placer,
        threads: Arc::new(FakeThreads {
            view: Arc::new(FakeView::default()),
        }),
        reply_in_channel: Arc::new(move |_, answer: Answer| {
            kept.lock().expect("the reply lock").push(answer);
            Box::pin(async {})
        }),
        registry: Arc::new(Mutex::new(registry)),
        provider: "acme".to_owned(),
        model: "muse-lite".to_owned(),
        log: silent(),
    });

    head.handle(raw("m-1", "fix the tests"), InboundDecision::Start)
        .await;

    assert!(sent.started.lock().expect("the started lock").is_empty());
    assert_eq!(replies.lock().expect("the reply lock").len(), 1);
}
