//! Tests for the fair node-level writer.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use tokio::sync::Notify;

use super::{FrameSink, LinkWriter};
use crate::node::protocol::FRAME_VERSION;
use crate::node::protocol::Frame;
use crate::session::event::SessionEvent;
use crate::session::link_view::{LinkQueue, LinkSender};

/// A frame reduced to what the tests need to see.
#[derive(Debug, Clone, PartialEq)]
struct Sent {
    thread: String,
    seq: u64,
    kind: Kind,
}

#[derive(Debug, Clone, PartialEq)]
enum Kind {
    Post(String),
    Upload(String),
    Attachment(String),
}

fn sent(frame: Frame) -> Sent {
    let Frame::Event {
        version,
        thread_id,
        seq,
        event,
    } = frame
    else {
        panic!("the writer only sends event frames");
    };
    assert_eq!(version, FRAME_VERSION);
    let kind = match event {
        SessionEvent::Post { text, .. } => Kind::Post(text),
        SessionEvent::Upload { name, .. } => Kind::Upload(name),
        SessionEvent::Attachment { name, .. } => Kind::Attachment(name),
        other => panic!("unexpected event: {other:?}"),
    };
    Sent {
        thread: thread_id,
        seq,
        kind,
    }
}

/// A sink that records every frame it is given.
#[derive(Default)]
struct Recording {
    frames: Vec<Sent>,
}

impl FrameSink for Recording {
    fn send(&mut self, frame: Frame) -> Result<(), String> {
        self.frames.push(sent(frame));
        Ok(())
    }
}

fn post(text: &str) -> SessionEvent {
    SessionEvent::Post {
        text: text.to_owned(),
        card: None,
    }
}

fn upload(name: &str) -> SessionEvent {
    SessionEvent::Upload {
        name: name.to_owned(),
        bytes: vec![1, 2],
        caption: String::new(),
    }
}

fn attachment(name: &str) -> SessionEvent {
    SessionEvent::Attachment {
        name: name.to_owned(),
        size: 2,
        file: None,
        caption: None,
    }
}

fn queue_with(events: Vec<SessionEvent>) -> (LinkSender, LinkQueue) {
    let queue = LinkQueue::new(events.len().max(1));
    let sender = queue.sender();
    for event in events {
        assert!(sender.try_send(event));
    }
    (sender, queue)
}

#[tokio::test]
async fn two_sessions_interleave_fairly() {
    let mut writer = LinkWriter::new();
    let (_a, qa) = queue_with(vec![post("a1"), post("a2"), post("a3")]);
    let (_b, qb) = queue_with(vec![post("b1"), post("b2"), post("b3")]);
    writer.add("alpha", qa.clone());
    writer.add("beta", qb.clone());
    qa.sender().close();
    qb.sender().close();

    let mut sink = Recording::default();
    writer
        .run(&mut sink)
        .await
        .expect("the sink accepts frames");

    let threads: Vec<&str> = sink
        .frames
        .iter()
        .map(|item| item.thread.as_str())
        .collect();
    assert_eq!(threads, ["alpha", "beta", "alpha", "beta", "alpha", "beta"]);
    let a: Vec<&str> = sink
        .frames
        .iter()
        .filter(|item| item.thread == "alpha")
        .map(|item| match &item.kind {
            Kind::Post(text) => text.as_str(),
            _ => panic!("expected a post"),
        })
        .collect();
    let b: Vec<&str> = sink
        .frames
        .iter()
        .filter(|item| item.thread == "beta")
        .map(|item| match &item.kind {
            Kind::Post(text) => text.as_str(),
            _ => panic!("expected a post"),
        })
        .collect();
    assert_eq!(a, ["a1", "a2", "a3"]);
    assert_eq!(b, ["b1", "b2", "b3"]);
    assert_eq!(writer.session_count(), 0);
}

#[tokio::test]
async fn a_busy_session_does_not_starve_another() {
    let mut writer = LinkWriter::new();
    let (_busy, busy) = queue_with((0..32).map(|n| post(&format!("busy-{n}"))).collect());
    let (_quiet, quiet) = queue_with(vec![post("quiet")]);
    writer.add("busy", busy.clone());
    writer.add("quiet", quiet.clone());
    busy.sender().close();
    quiet.sender().close();

    let mut sink = Recording::default();
    writer
        .run(&mut sink)
        .await
        .expect("the sink accepts frames");
    let quiet_index = sink
        .frames
        .iter()
        .position(|item| item.thread == "quiet")
        .expect("the quiet session was drained");
    assert!(
        quiet_index <= 1,
        "the quiet session went behind the busy one: {quiet_index}"
    );
}

#[tokio::test]
async fn upload_and_attachment_stay_adjacent_and_in_order() {
    let mut writer = LinkWriter::new();
    let events = vec![
        post("before"),
        upload("file"),
        attachment("file"),
        post("after"),
    ];
    let (_sender, queue) = queue_with(events);
    writer.add("thread", queue.clone());
    queue.sender().close();

    let mut sink = Recording::default();
    writer
        .run(&mut sink)
        .await
        .expect("the sink accepts frames");
    let kinds: Vec<&Kind> = sink.frames.iter().map(|item| &item.kind).collect();
    assert_eq!(
        kinds,
        [
            &Kind::Post("before".to_owned()),
            &Kind::Upload("file".to_owned()),
            &Kind::Attachment("file".to_owned()),
            &Kind::Post("after".to_owned()),
        ]
    );
    let seqs: Vec<u64> = sink.frames.iter().map(|item| item.seq).collect();
    assert_eq!(seqs, [1, 2, 3, 4]);
}

#[tokio::test]
async fn an_upload_pair_stays_adjacent_across_sessions() {
    let mut writer = LinkWriter::new();
    let events = vec![upload("file"), attachment("file"), post("tail")];
    let (_a, qa) = queue_with(events);
    let (_b, qb) = queue_with(vec![post("b1"), post("b2")]);
    writer.add("alpha", qa.clone());
    writer.add("beta", qb.clone());
    qa.sender().close();
    qb.sender().close();

    let mut sink = Recording::default();
    writer
        .run(&mut sink)
        .await
        .expect("the sink accepts frames");
    let kinds: Vec<&Kind> = sink.frames.iter().map(|item| &item.kind).collect();
    assert_eq!(
        kinds,
        [
            &Kind::Upload("file".to_owned()),
            &Kind::Attachment("file".to_owned()),
            &Kind::Post("b1".to_owned()),
            &Kind::Post("tail".to_owned()),
            &Kind::Post("b2".to_owned()),
        ]
    );
}

#[tokio::test]
async fn a_sleeping_sink_does_not_block_enqueue() {
    let mut writer = LinkWriter::new();
    let (sender, queue) = queue_with(vec![post("first")]);
    writer.add("thread", queue.clone());

    let entered = Arc::new(Notify::new());
    let sleeping = SleepingSink {
        entered: Arc::clone(&entered),
    };
    let running = tokio::spawn(async move {
        let mut writer = writer;
        let mut sink = sleeping;
        writer.run(&mut sink).await
    });
    entered.notified().await;

    let queued = tokio::time::timeout(Duration::from_millis(100), async {
        assert!(sender.try_send(post("second")));
    })
    .await;
    assert!(
        queued.is_ok(),
        "enqueue must not wait for the sleeping sink"
    );
    assert_eq!(queue.len(), 1);

    sender.close();
    let result = tokio::time::timeout(Duration::from_secs(3), running)
        .await
        .expect("the writer must finish once the sink wakes");
    assert!(result.is_ok(), "the writer task must not fail");
}

#[tokio::test]
async fn a_slow_writer_keeps_event_order() {
    let mut writer = LinkWriter::new();
    let queue = LinkQueue::new(3);
    let sender = queue.sender();
    writer.add("thread", queue.clone());
    let saw = Arc::new(AtomicUsize::new(0));
    let mut sink = SlowSink {
        frames: Vec::new(),
        saw: Arc::clone(&saw),
    };

    let driving = async {
        for n in 0..3 {
            assert!(sender.try_send(post(&format!("event-{n}"))));
            tokio::task::yield_now().await;
        }
        sender.close();
        writer
            .run(&mut sink)
            .await
            .expect("the sink accepts frames");
        sink.frames
    };
    let frames = tokio::time::timeout(Duration::from_secs(3), driving)
        .await
        .expect("the writer must drain the queue");
    assert_eq!(saw.load(Ordering::SeqCst), 3);
    let seqs: Vec<u64> = frames.iter().map(|item| item.seq).collect();
    assert_eq!(seqs, [1, 2, 3]);
    let texts: Vec<String> = frames
        .iter()
        .map(|item| match &item.kind {
            Kind::Post(text) => text.clone(),
            _ => panic!("expected a post"),
        })
        .collect();
    assert_eq!(texts, ["event-0", "event-1", "event-2"]);
}

/// A sink that sleeps on each frame, standing in for a slow socket.
struct SleepingSink {
    entered: Arc<Notify>,
}

impl FrameSink for SleepingSink {
    fn send(&mut self, _frame: Frame) -> Result<(), String> {
        self.entered.notify_one();
        std::thread::sleep(Duration::from_millis(500));
        Ok(())
    }
}

/// A sink that records frames after a short sleep on each one.
struct SlowSink {
    frames: Vec<Sent>,
    saw: Arc<AtomicUsize>,
}

impl FrameSink for SlowSink {
    fn send(&mut self, frame: Frame) -> Result<(), String> {
        std::thread::sleep(Duration::from_millis(20));
        self.saw.fetch_add(1, Ordering::SeqCst);
        self.frames.push(sent(frame));
        Ok(())
    }
}
