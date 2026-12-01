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
    let (view, queue) = LinkView::paired(DEFAULT_QUEUE_LIMIT);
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
    let (view, queue) = LinkView::paired(4);
    view.observe(&post("held")).await.unwrap();
    assert_eq!(queue.len(), 1);
    assert_eq!(queue.drain(), vec![post("held")]);
    assert!(queue.is_empty());
}

#[tokio::test]
async fn a_full_queue_is_reported_without_blocking() {
    let (view, queue) = LinkView::paired(1);
    view.observe(&post("first")).await.unwrap();
    let second = view.observe(&post("second")).await;
    assert!(second.is_err());
    assert_eq!(queue.len(), 1);
    assert_eq!(queue.overflow_count(), 1);

    assert_eq!(queue.drain(), vec![post("first")]);
    view.observe(&post("third")).await.unwrap();
    assert_eq!(queue.drain(), vec![post("third")]);
}

#[tokio::test]
async fn a_full_queue_does_not_delay_the_fan_out() {
    let (view, queue) = LinkView::paired(1);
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
    let (view, mut queue) = LinkView::paired(2);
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
    let (_view, mut queue) = LinkView::paired(2);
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
