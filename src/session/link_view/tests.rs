//! Tests for the enqueue-only session view.
//!
//! The important properties are that a session never waits for the link, and
//! that the queue numbers events exactly as the session's log does.

use std::sync::Arc;
use std::time::Duration;

use super::{LinkQueue, LinkView};
use crate::log::{LogFields, Logger};
use crate::node::protocol::{SessionViewClass, class_of};
use crate::session::event::SessionEvent;
use crate::session::event_log::{EventLog, MemoryFiles};
use crate::session::views::ViewFanOut;

fn silent() -> Logger {
    Logger::new(LogFields::new(), Arc::new(|_level, _line| {}))
}

fn post(text: &str) -> SessionEvent {
    SessionEvent::Post {
        text: text.to_owned(),
        card: None,
    }
}

/// A fan-out with a sequenced log held in memory, as a node session has.
fn logged_fan() -> Arc<ViewFanOut> {
    let log = EventLog::with_clock(Box::new(MemoryFiles::new()), None, || 0);
    Arc::new(ViewFanOut::new(silent()).with_event_log(log))
}

#[tokio::test]
async fn a_sent_event_is_queued_with_the_sequence_the_log_gave_it() {
    let fan = logged_fan();
    let queue = LinkQueue::new(8);
    let attached = fan.clone().attach(Arc::new(LinkView::new(&queue))).await;

    fan.send(post("first")).await;
    fan.send(post("second")).await;

    assert_eq!(queue.drain(), vec![(1, post("first")), (2, post("second"))]);
    attached.detach();
}

/// The log keeps an upload as itself, and the attachment the fan-out shows
/// after it is not logged, so the link carries one event under one sequence.
#[tokio::test]
async fn an_upload_is_queued_once_under_its_own_sequence() {
    let fan = logged_fan();
    let queue = LinkQueue::new(8);
    let attached = fan.clone().attach(Arc::new(LinkView::new(&queue))).await;
    let upload = SessionEvent::Upload {
        name: "file".to_owned(),
        bytes: vec![1, 2],
        caption: String::new(),
    };

    fan.send(upload.clone()).await;
    fan.send(post("after")).await;

    assert_eq!(queue.drain(), vec![(1, upload), (2, post("after"))]);
    attached.detach();
}

/// History a view is shown when it attaches comes from the log on the link,
/// so the replay the fan-out gives a new view is not queued again.
#[tokio::test]
async fn history_shown_on_attach_is_not_queued() {
    let fan = logged_fan();
    fan.send(post("before")).await;
    let queue = LinkQueue::new(8);
    let attached = fan.clone().attach(Arc::new(LinkView::new(&queue))).await;

    assert!(queue.is_empty());
    fan.send(post("after")).await;
    assert_eq!(queue.drain(), vec![(2, post("after"))]);
    attached.detach();
}

#[tokio::test]
async fn a_full_queue_does_not_delay_the_fan_out() {
    let fan = logged_fan();
    let queue = LinkQueue::new(1);
    let attached = fan.clone().attach(Arc::new(LinkView::new(&queue))).await;

    let sends = async {
        for text in ["one", "two", "three"] {
            fan.send(post(text)).await;
        }
    };
    tokio::time::timeout(Duration::from_millis(200), sends)
        .await
        .expect("a full queue must never stall the session");
    assert_eq!(queue.drain(), vec![(1, post("one"))]);
    assert_eq!(queue.overflow_count(), 2);
    assert!(queue.take_behind());
    attached.detach();
}

#[test]
fn an_overflowing_live_event_is_dropped_and_counted() {
    let queue = LinkQueue::new(1);
    let sender = queue.sender();
    assert!(sender.try_send(1, post("first")));
    let live = SessionEvent::Busy { busy: true };
    assert_eq!(class_of(&live), SessionViewClass::Live);

    assert!(!sender.try_send(2, live));
    assert_eq!(queue.len(), 1);
    assert_eq!(queue.overflow_count(), 1);
    assert!(!queue.take_behind(), "a live event is not recovered");
}

#[test]
fn an_overflowing_durable_event_marks_the_queue_behind_once() {
    let queue = LinkQueue::new(1);
    let sender = queue.sender();
    assert!(sender.try_send(1, post("first")));

    assert!(!sender.try_send(2, post("second")));
    assert!(!queue.is_closed(), "the session keeps its queue");
    assert!(queue.take_behind());
    assert!(!queue.take_behind(), "taking it clears it");
}

#[test]
fn a_byte_bound_is_enforced_independently_of_the_event_count() {
    let queue = LinkQueue::with_limits(usize::MAX, 200);
    let sender = queue.sender();
    assert!(sender.try_send(1, post("small")));
    assert!(sender.try_send(2, post("small")));

    assert!(!sender.try_send(3, post(&"x".repeat(500))));
    assert_eq!(queue.len(), 2);
    assert!(queue.take_behind());
}

#[test]
fn a_closed_queue_refuses_without_counting() {
    let queue = LinkQueue::new(4);
    let sender = queue.sender();
    sender.close();

    assert!(!sender.try_send(1, post("late")));
    assert!(queue.is_closed());
    assert_eq!(queue.overflow_count(), 0);
}

#[tokio::test]
async fn ready_wakes_for_an_event_a_backlog_or_a_close() {
    for wake in ["event", "behind", "close"] {
        let queue = LinkQueue::with_limits(4, 200);
        let sender = queue.sender();
        let waiting = {
            let queue = queue.clone();
            tokio::spawn(async move { queue.ready().await })
        };
        tokio::task::yield_now().await;
        match wake {
            "event" => assert!(sender.try_send(1, post("woken"))),
            "behind" => assert!(!sender.try_send(1, post(&"x".repeat(500)))),
            _ => sender.close(),
        }
        tokio::time::timeout(Duration::from_secs(2), waiting)
            .await
            .unwrap_or_else(|_| panic!("ready must wake for {wake}"))
            .expect("the waiting task must not panic");
    }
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
