//! Tests for the enqueue-only session view.
//!
//! The important property is that a blocked writer cannot delay the session:
//! a writer that never drains its queue holds the link while `observe` still
//! hands events over.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use tokio::sync::Notify;

use super::{DEFAULT_QUEUE_LIMIT, LinkQueue, LinkView};
use crate::log::{LogFields, Logger};
use crate::node::protocol::{SessionViewClass, class_of};
use crate::session::event::SessionEvent;
use crate::session::views::{SessionView, ViewFanOut};

fn silent() -> Logger {
    Logger::new(LogFields::new(), Arc::new(|_level, _line| {}))
}

fn post(text: &str) -> SessionEvent {
    SessionEvent::Post {
        text: text.to_owned(),
        card: None,
    }
}

struct BlockedWriter {
    queue: LinkQueue,
    entered: Arc<Notify>,
    release: Arc<Notify>,
    done: Arc<AtomicBool>,
}

impl BlockedWriter {
    fn start(mut self) -> tokio::task::JoinHandle<Vec<SessionEvent>> {
        tokio::spawn(async move {
            let mut received = Vec::new();
            self.entered.notify_one();
            self.release.notified().await;
            while let Some(event) = self.queue.recv().await {
                received.push(event);
                if received.len() == 3 {
                    break;
                }
            }
            self.done.store(true, Ordering::SeqCst);
            received
        })
    }
}

#[tokio::test]
async fn observe_returns_while_the_writer_is_blocked() {
    let (view, queue) = LinkView::paired(DEFAULT_QUEUE_LIMIT, usize::MAX);
    let fan = Arc::new(ViewFanOut::new(silent()));
    let attached = fan.clone().attach(Arc::new(view)).await;

    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let done = Arc::new(AtomicBool::new(false));
    let writer = BlockedWriter {
        queue,
        entered: Arc::clone(&entered),
        release: Arc::clone(&release),
        done: Arc::clone(&done),
    }
    .start();
    entered.notified().await;

    let observe_post = async {
        fan.send(post("first")).await;
        fan.send(post("second")).await;
        fan.send(post("third")).await;
    };
    tokio::time::timeout(Duration::from_millis(200), observe_post)
        .await
        .expect("send must not wait for the writer");

    assert!(!done.load(Ordering::SeqCst), "the writer is still blocked");
    release.notify_one();
    let received = tokio::time::timeout(Duration::from_secs(2), writer)
        .await
        .expect("the writer must finish once released")
        .expect("the writer task must not panic");
    let texts: Vec<String> = received
        .iter()
        .map(|event| match event {
            SessionEvent::Post { text, .. } => text.clone(),
            _ => panic!("expected a post"),
        })
        .collect();
    assert_eq!(texts, ["first", "second", "third"]);
    attached.detach();
}

#[tokio::test]
async fn observe_clones_the_event_into_the_queue() {
    let (view, queue) = LinkView::paired(4, usize::MAX);
    view.observe(&post("held")).await.unwrap();
    assert_eq!(queue.len(), 1);
    assert_eq!(queue.drain(), vec![post("held")]);
    assert!(queue.is_empty());
}

#[tokio::test]
async fn a_full_queue_is_reported_without_blocking() {
    let (view, queue) = LinkView::paired(1, usize::MAX);
    view.observe(&post("first")).await.unwrap();
    let second = view.observe(&post("second")).await;
    assert!(second.is_err());
    assert_eq!(queue.len(), 1);
    assert_eq!(queue.overflow_count(), 1);
    assert!(queue.closed());

    assert_eq!(queue.drain(), vec![post("first")]);
    assert!(view.observe(&post("third")).await.is_err());
    assert_eq!(queue.overflow_count(), 2);
}

#[tokio::test]
async fn a_full_queue_does_not_delay_the_fan_out() {
    let (view, queue) = LinkView::paired(1, usize::MAX);
    let fan = Arc::new(ViewFanOut::new(silent()));
    let attached = fan.clone().attach(Arc::new(view)).await;

    let sends = async {
        for text in ["one", "two", "three"] {
            fan.send(post(text)).await;
        }
    };
    tokio::time::timeout(Duration::from_millis(200), sends)
        .await
        .expect("a full queue must never stall the session");
    assert_eq!(queue.drain(), vec![post("one")]);
    assert_eq!(queue.overflow_count(), 2);
    attached.detach();
}

#[tokio::test]
async fn recv_waits_for_an_event_and_wakes_on_arrival() {
    let (view, mut queue) = LinkView::paired(2, usize::MAX);
    let sending = tokio::spawn(async move {
        tokio::task::yield_now().await;
        view.observe(&post("woken")).await.unwrap();
    });
    let received = tokio::time::timeout(Duration::from_secs(2), queue.recv())
        .await
        .expect("recv must wake when an event is queued")
        .expect("a queue with a live sender must not close");
    assert_eq!(received, post("woken"));
    sending.await.unwrap();
}

#[tokio::test]
async fn closing_the_queue_ends_recv() {
    let (_view, mut queue) = LinkView::paired(2, usize::MAX);
    let go_ahead = Arc::new(Notify::new());
    let closer_task = {
        let queue = queue.sender();
        let signal = Arc::clone(&go_ahead);
        tokio::spawn(async move {
            signal.notified().await;
            queue.close();
        })
    };
    go_ahead.notify_one();
    let result = tokio::time::timeout(Duration::from_secs(2), queue.recv())
        .await
        .expect("recv must wake when the queue closes");
    assert!(result.is_none());
    closer_task.await.unwrap();
}

fn fixture_usage() -> crate::session::event::SessionUsage {
    use crate::session::event::SessionUsage;
    SessionUsage {
        input: 1,
        output: 2,
        cache_read: 0,
        cache_write: 0,
        total_tokens: 3,
        cost: 0.0,
        context_tokens: 4,
        context_window: None,
        turns: 1,
        model: None,
    }
}

fn durable_variants() -> Vec<SessionEvent> {
    use crate::session::event::{
        Card, CardColor, Delegated, EndReason, NoticeLevel, ReactionOutcome, ToolResult,
    };
    let result = ToolResult {
        id: "call".to_owned(),
        name: "tool".to_owned(),
        failed: false,
        output: "done".to_owned(),
    };
    vec![
        SessionEvent::Post {
            text: "text".to_owned(),
            card: Some(Card {
                color: CardColor::Ready,
                title: "title".to_owned(),
                description: "description".to_owned(),
                fields: Vec::new(),
                footer: None,
                pages: Vec::new(),
            }),
        },
        SessionEvent::Prompt {
            author: "author".to_owned(),
            text: "text".to_owned(),
            id: None,
            withdrawn: false,
            from_interface: false,
        },
        SessionEvent::Aside {
            author: "author".to_owned(),
            text: "text".to_owned(),
            id: None,
            withdrawn: false,
            from_interface: false,
        },
        SessionEvent::Notice {
            text: "text".to_owned(),
            level: NoticeLevel::Started,
            card: None,
        },
        SessionEvent::Question {
            text: "text".to_owned(),
            title: "title".to_owned(),
            message: None,
            choices: Vec::new(),
        },
        SessionEvent::Reply {
            text: "text".to_owned(),
            command: "command".to_owned(),
            card: None,
        },
        SessionEvent::ToolResult { result },
        SessionEvent::Delegation {
            delegated: Delegated {
                question: "question".to_owned(),
                model: None,
                describes: None,
                answer: None,
                refused: None,
                tokens: None,
                kept_out: None,
            },
        },
        SessionEvent::Diff {
            path: "path".to_owned(),
            added: 1,
            removed: 0,
            body: "body".to_owned(),
            cause: None,
        },
        SessionEvent::Attachment {
            name: "name".to_owned(),
            size: 1,
            file: None,
            caption: None,
        },
        SessionEvent::Upload {
            name: "name".to_owned(),
            bytes: vec![1],
            caption: "caption".to_owned(),
        },
        SessionEvent::Usage {
            usage: fixture_usage(),
        },
        SessionEvent::Reaction {
            message_id: "message".to_owned(),
            outcome: ReactionOutcome::Accepted,
        },
        SessionEvent::BeginTurn { turn: 1 },
        SessionEvent::Close {
            reason: EndReason::Stopped,
        },
    ]
}

fn live_variants() -> Vec<SessionEvent> {
    use crate::session::event::ToolActivity;
    vec![
        SessionEvent::Thinking {
            text: "text".to_owned(),
        },
        SessionEvent::Activity {
            line: "line".to_owned(),
            tool: Some(ToolActivity {
                id: None,
                name: "tool".to_owned(),
                target: None,
                failed: None,
            }),
        },
        SessionEvent::Waiting { text: None },
        SessionEvent::Busy { busy: true },
        SessionEvent::BackgroundAgents { running: 1 },
    ]
}

fn one_event_of_every_variant() -> Vec<(SessionEvent, SessionViewClass)> {
    durable_variants()
        .into_iter()
        .map(|event| (event, SessionViewClass::Durable))
        .chain(
            live_variants()
                .into_iter()
                .map(|event| (event, SessionViewClass::Live)),
        )
        .collect()
}

#[test]
fn every_event_variant_has_its_protocol_class() {
    let table = one_event_of_every_variant();
    let expected = [
        "post",
        "prompt",
        "aside",
        "notice",
        "question",
        "reply",
        "toolResult",
        "delegation",
        "diff",
        "attachment",
        "upload",
        "usage",
        "reaction",
        "beginTurn",
        "close",
        "thinking",
        "activity",
        "waiting",
        "busy",
        "backgroundAgents",
    ];
    let named = table
        .iter()
        .map(|(event, _)| {
            serde_json::to_value(event).expect("the event serializes")["call"]
                .as_str()
                .expect("an event has a call name")
                .to_owned()
        })
        .collect::<Vec<_>>();
    let mut sorted = named.clone();
    sorted.sort_unstable();
    let mut wanted = expected.to_vec();
    wanted.sort_unstable();
    assert_eq!(sorted, wanted);
    for (index, (event, class)) in table.iter().enumerate() {
        assert_eq!(class_of(event), *class, "{}", named[index]);
    }
}

#[tokio::test]
async fn an_overflowing_live_event_is_dropped_and_counted() {
    let (view, queue) = LinkView::paired(1, usize::MAX);
    view.observe(&post("first")).await.unwrap();
    let live = SessionEvent::Busy { busy: true };
    assert_eq!(class_of(&live), SessionViewClass::Live);
    view.observe(&live).await.unwrap();
    assert_eq!(queue.len(), 1);
    assert_eq!(queue.overflow_count(), 1);
    assert!(!queue.closed());
}

#[tokio::test]
async fn an_overflowing_durable_event_closes_the_queue_for_replay() {
    let (view, queue) = LinkView::paired(1, usize::MAX);
    view.observe(&post("first")).await.unwrap();
    let second = post("second");
    assert_eq!(class_of(&second), SessionViewClass::Durable);
    let error = view
        .observe(&second)
        .await
        .expect_err("durable overflow is reported");
    assert!(error.to_string().contains("replayed"));
    assert_eq!(queue.len(), 1);
    assert_eq!(queue.overflow_count(), 1);
    assert!(queue.closed());
}

#[tokio::test]
async fn a_byte_bound_is_enforced_independently_of_the_event_count() {
    let (view, queue) = LinkView::paired(usize::MAX, 200);
    let big = post(&"x".repeat(500));
    assert!(view.observe(&big).await.is_err());
    assert!(queue.closed());
    assert_eq!(queue.len(), 0);
    assert_eq!(queue.overflow_count(), 1);
}

#[tokio::test]
async fn a_byte_bound_admits_small_events_until_full() {
    let (view, queue) = LinkView::paired(usize::MAX, 200);
    let small = post("small");
    assert!(view.observe(&small).await.is_ok());
    assert_eq!(queue.len(), 1);
    assert!(!queue.closed());
    assert!(view.observe(&small).await.is_ok());
    assert_eq!(queue.len(), 2);
    assert!(!queue.closed());
    assert_eq!(queue.drain(), vec![small.clone(), small]);
}

#[tokio::test]
async fn a_full_queue_does_not_stall_session_fan_out() {
    let (view, queue) = LinkView::paired(1, usize::MAX);
    let fan = Arc::new(ViewFanOut::new(silent()));
    let attached = fan.clone().attach(Arc::new(view)).await;
    let sends = async {
        for text in ["one", "two", "three"] {
            fan.send(post(text)).await;
        }
    };
    tokio::time::timeout(Duration::from_millis(200), sends)
        .await
        .expect("a full queue must never stall the session");
    assert_eq!(queue.drain(), vec![post("one")]);
    assert_eq!(queue.overflow_count(), 2);
    assert!(queue.closed());
    attached.detach();
}

#[tokio::test]
async fn a_saturated_queue_never_blocks_the_session() {
    let (view, queue) = LinkView::paired(1, usize::MAX);
    view.observe(&post("first")).await.unwrap();
    let durable = post("second");
    let live = SessionEvent::Busy { busy: true };
    assert_eq!(class_of(&durable), SessionViewClass::Durable);
    assert_eq!(class_of(&live), SessionViewClass::Live);

    let closes = async { view.observe(&durable).await };
    let error = tokio::time::timeout(Duration::from_millis(200), closes)
        .await
        .expect("a saturated queue must not block the session")
        .expect_err("the durable event must report the closed link");
    assert!(error.to_string().contains("replayed"));
    assert!(queue.closed());
    assert_eq!(queue.len(), 1);
    assert_eq!(queue.overflow_count(), 1);

    let drops = async { view.observe(&live).await };
    tokio::time::timeout(Duration::from_millis(200), drops)
        .await
        .expect("a live event must not block the session")
        .expect("a live event is dropped, not reported");
    assert_eq!(queue.len(), 1);
    assert_eq!(queue.overflow_count(), 2);

    assert_eq!(queue.drain(), vec![post("first")]);
}
