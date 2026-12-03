//! Tests for the fair node-level writer.

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::Notify;

use super::{FrameSink, LinkWriter};
use crate::log::{LogFields, Logger};
use crate::node::protocol::FRAME_VERSION;
use crate::node::protocol::Frame;
use crate::session::event::SessionEvent;
use crate::session::event_log::{EventRecord, Recorded};
use crate::session::link_view::{LinkQueue, LinkSender, LinkView};
use crate::session::views::ViewFanOut;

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
    Thinking(String),
    Upload(String),
    Attachment(String),
    Withdraw(String),
}

fn sent(frame: Frame) -> Sent {
    match frame {
        Frame::Event {
            version,
            thread_id,
            seq,
            event,
        } => {
            assert_eq!(version, FRAME_VERSION);
            let kind = match event {
                SessionEvent::Post { text, .. } => Kind::Post(text),
                SessionEvent::Thinking { text } => Kind::Thinking(text),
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
        Frame::Withdraw {
            version,
            thread_id,
            message_id,
        } => {
            assert_eq!(version, FRAME_VERSION);
            Sent {
                thread: thread_id,
                seq: 0,
                kind: Kind::Withdraw(message_id),
            }
        }
        other => panic!("the writer only sends event and withdrawal frames: {other:?}"),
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

fn thinking(text: &str) -> SessionEvent {
    SessionEvent::Thinking {
        text: text.to_owned(),
    }
}

/// Builds records with the given sequences, as a replay fixture would.
fn records(seqs: &[u64]) -> Vec<EventRecord> {
    seqs.iter()
        .map(|seq| EventRecord {
            seq: *seq,
            at: 0,
            entry: Recorded::Event {
                event: thinking(&format!("replay-{seq}")),
            },
        })
        .collect()
}

/// Builds a log with a post, a withdrawal, and another post.
fn post_withdraw_post() -> Vec<EventRecord> {
    vec![
        EventRecord {
            seq: 1,
            at: 0,
            entry: Recorded::Event {
                event: post("before"),
            },
        },
        EventRecord {
            seq: 2,
            at: 0,
            entry: Recorded::Withdraw {
                message_id: "m-2".to_owned(),
            },
        },
        EventRecord {
            seq: 3,
            at: 0,
            entry: Recorded::Event {
                event: post("after"),
            },
        },
    ]
}

/// A replay source that returns the records written for each thread.
fn source_for(map: BTreeMap<String, Vec<EventRecord>>) -> impl Fn(&str, u64) -> Vec<EventRecord> {
    move |thread_id, from_seq| {
        map.get(thread_id)
            .into_iter()
            .flatten()
            .filter(|record| record.seq >= from_seq)
            .cloned()
            .collect()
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
        received: Arc::new(Mutex::new(Vec::new())),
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

/// Delay each frame stands in for on a slow socket.
const DRAIN_SLEEP: Duration = Duration::from_millis(500);

/// Sends one batch through a fan-out and reports how long the caller waited.
async fn send_turn(fan: &ViewFanOut, texts: &[&str]) -> Duration {
    let started = Instant::now();
    for text in texts {
        fan.send(post(text)).await;
    }
    started.elapsed()
}

/// Collects frames at the far end while sleeping on each send.
struct SleepingSink {
    entered: Arc<Notify>,
    received: Arc<Mutex<Vec<Sent>>>,
}

impl FrameSink for SleepingSink {
    fn send(&mut self, frame: Frame) -> Result<(), String> {
        self.entered.notify_waiters();
        std::thread::sleep(DRAIN_SLEEP);
        self.received
            .lock()
            .expect("the received frame lock")
            .push(sent(frame));
        Ok(())
    }
}

/// A fan-out that stamps the record with a fixed time.
fn fixed_fan() -> ViewFanOut {
    let log = Logger::new(LogFields::new(), Arc::new(|_level, _line| {}));
    ViewFanOut::new(log).with_clock(|| 0)
}

/// A view that waits for the sink, standing in for a link in the fan-out.
struct BlockingView {
    entered: Arc<Notify>,
}

impl crate::session::views::SessionView for BlockingView {
    fn observe<'a>(
        &'a self,
        _event: &'a SessionEvent,
    ) -> std::pin::Pin<
        Box<dyn Future<Output = Result<(), crate::session::views::ViewError>> + Send + 'a>,
    > {
        let entered = Arc::clone(&self.entered);
        Box::pin(async move {
            entered.notify_waiters();
            tokio::time::sleep(DRAIN_SLEEP).await;
            Ok(())
        })
    }
}

/// Times a turn with a slow writer behind it, then times the same turn with
/// no link view attached. The two must agree within one drain sleep, while
/// the frames still reach the far end in the order sent. A view that blocks
/// inside the fan-out is timed too, to show this test would catch a stall.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_sleeping_writer_does_not_change_turn_wall_time() {
    const TURN: [&str; 3] = ["first", "second", "third"];
    let quiet = send_turn(&fixed_fan(), &TURN).await;

    let blocking = Arc::new(fixed_fan());
    let entered = Arc::new(Notify::new());
    let waiting = blocking
        .clone()
        .attach(Arc::new(BlockingView {
            entered: Arc::clone(&entered),
        }))
        .await;
    let slow_view = send_turn(&blocking, &TURN).await;
    waiting.detach();
    assert!(
        slow_view >= DRAIN_SLEEP,
        "a view that waits inside the fan-out must show up in the turn: {slow_view:?}"
    );

    let (view, queue) = LinkView::paired(16, usize::MAX);
    let fan = Arc::new(fixed_fan());
    let attached = fan.clone().attach(Arc::new(view)).await;
    let sender = queue.sender();
    let mut writer = LinkWriter::new();
    writer.add("thread", queue.clone());

    let received = Arc::new(Mutex::new(Vec::new()));
    let sink = SleepingSink {
        entered: Arc::clone(&entered),
        received: Arc::clone(&received),
    };
    let running = tokio::spawn(async move {
        let mut writer = writer;
        let mut sink = sink;
        writer.run(&mut sink).await
    });

    let busy = send_turn(&fan, &TURN).await;
    assert_eq!(queue.len(), TURN.len());
    assert!(
        busy < quiet + DRAIN_SLEEP,
        "the turn waited for the sleeping writer: {busy:?} versus {quiet:?}"
    );

    sender.close();
    let result = tokio::time::timeout(Duration::from_secs(5), running)
        .await
        .expect("the writer must finish draining");
    assert!(result.is_ok(), "the writer task must not fail");

    let frames = received.lock().expect("the received frame lock").clone();
    assert_eq!(frames.len(), TURN.len());
    assert_eq!(
        frames
            .iter()
            .map(|item| match &item.kind {
                Kind::Post(text) => text.as_str(),
                _ => panic!("expected a post"),
            })
            .collect::<Vec<_>>(),
        TURN
    );
    assert_eq!(
        frames.iter().map(|item| item.seq).collect::<Vec<_>>(),
        [1, 2, 3]
    );
    attached.detach();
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

#[tokio::test]
async fn replay_yields_to_live_events_after_the_first_walk() {
    let mut writer = LinkWriter::new().with_replay(source_for(BTreeMap::from([(
        "thread".to_owned(),
        records(&[1, 2, 3, 4, 5, 6, 7, 8]),
    )])));
    let queue = LinkQueue::new(16);
    let sender = queue.sender();
    writer.add("thread", queue.clone());
    assert!(sender.try_send(post("live-1")));

    let driving = async {
        tokio::task::yield_now().await;
        for n in 2..=4 {
            assert!(sender.try_send(post(&format!("live-{n}"))));
            tokio::task::yield_now().await;
        }
        sender.close();
        let mut sink = Recording::default();
        writer
            .run(&mut sink)
            .await
            .expect("the sink accepts frames");
        sink.frames
    };
    let frames = tokio::time::timeout(Duration::from_secs(3), driving)
        .await
        .expect("the writer must drain the session");
    let seqs: Vec<u64> = frames.iter().map(|item| item.seq).collect();
    assert_eq!(seqs, (1..=12).collect::<Vec<u64>>());
    let replays = frames
        .iter()
        .filter(|item| matches!(item.kind, Kind::Thinking(_)))
        .count();
    assert_eq!(replays, 8, "every record is sent exactly once");
    let lives = frames
        .iter()
        .filter(|item| matches!(item.kind, Kind::Post(_)))
        .count();
    assert_eq!(lives, 4);
}

#[tokio::test]
async fn replay_from_applied_seq_precedes_live_events() {
    let mut writer = LinkWriter::new().with_replay(source_for(BTreeMap::from([(
        "thread".to_owned(),
        records(&[1, 2, 3, 4, 5]),
    )])));
    writer.set_applied_seq("thread", 3);
    let (_sender, queue) = queue_with(vec![post("live")]);
    writer.add("thread", queue.clone());
    queue.sender().close();

    let mut sink = Recording::default();
    writer
        .run(&mut sink)
        .await
        .expect("the sink accepts frames");
    let seqs: Vec<u64> = sink.frames.iter().map(|item| item.seq).collect();
    assert_eq!(seqs, [4, 5, 6]);
    let kinds: Vec<&Kind> = sink.frames.iter().map(|item| &item.kind).collect();
    assert_eq!(
        kinds,
        [
            &Kind::Thinking("replay-4".to_owned()),
            &Kind::Thinking("replay-5".to_owned()),
            &Kind::Post("live".to_owned()),
        ],
        "records 3..N go out before the live event"
    );
}

#[tokio::test]
async fn replay_from_one_emits_all_records_then_live() {
    let mut writer = LinkWriter::new().with_replay(source_for(BTreeMap::from([(
        "thread".to_owned(),
        records(&[1, 2, 3]),
    )])));
    let (_sender, queue) = queue_with(vec![post("live-a"), post("live-b")]);
    writer.add("thread", queue.clone());
    queue.sender().close();

    let mut sink = Recording::default();
    writer
        .run(&mut sink)
        .await
        .expect("the sink accepts frames");
    let seqs: Vec<u64> = sink.frames.iter().map(|item| item.seq).collect();
    assert_eq!(seqs, [1, 2, 3, 4, 5]);
    let kinds: Vec<&Kind> = sink.frames.iter().map(|item| &item.kind).collect();
    assert_eq!(
        kinds,
        [
            &Kind::Thinking("replay-1".to_owned()),
            &Kind::Thinking("replay-2".to_owned()),
            &Kind::Thinking("replay-3".to_owned()),
            &Kind::Post("live-a".to_owned()),
            &Kind::Post("live-b".to_owned()),
        ]
    );
}

#[tokio::test]
async fn a_session_without_replay_sends_only_live_events() {
    let mut writer = LinkWriter::new().with_replay(source_for(BTreeMap::new()));
    let (_sender, queue) = queue_with(vec![post("only")]);
    writer.add("thread", queue.clone());
    queue.sender().close();

    let mut sink = Recording::default();
    writer
        .run(&mut sink)
        .await
        .expect("the sink accepts frames");
    assert_eq!(sink.frames.len(), 1);
    assert_eq!(sink.frames[0].seq, 1);
    assert_eq!(sink.frames[0].kind, Kind::Post("only".to_owned()));
}

#[tokio::test]
async fn replay_and_live_do_not_interleave_incorrectly() {
    let mut writer = LinkWriter::new().with_replay(source_for(BTreeMap::from([(
        "thread".to_owned(),
        records(&[1, 2, 3, 4, 5, 6, 7, 8]),
    )])));
    let queue = LinkQueue::new(16);
    let sender = queue.sender();
    writer.add("thread", queue.clone());

    let driving = async {
        for n in 0..4 {
            assert!(sender.try_send(post(&format!("live-{n}"))));
            tokio::task::yield_now().await;
        }
        sender.close();
        let mut sink = Recording::default();
        writer
            .run(&mut sink)
            .await
            .expect("the sink accepts frames");
        sink.frames
    };
    let frames = tokio::time::timeout(Duration::from_secs(3), driving)
        .await
        .expect("the writer must drain the session");

    let seqs: Vec<u64> = frames.iter().map(|item| item.seq).collect();
    let unique: std::collections::BTreeSet<u64> = seqs.iter().copied().collect();
    assert_eq!(
        unique.len(),
        seqs.len(),
        "a sequence was sent twice: {seqs:?}"
    );
    assert_eq!(
        seqs,
        (1..=12).collect::<Vec<u64>>(),
        "replay and live share one counter"
    );
    let replays_first = frames
        .iter()
        .take(8)
        .all(|item| matches!(item.kind, Kind::Thinking(_)));
    assert!(replays_first, "the initial replay must precede live events");
    let lives_last = frames
        .iter()
        .skip(8)
        .all(|item| matches!(item.kind, Kind::Post(_)));
    assert!(lives_last, "live events must follow the replay");
}

#[tokio::test]
async fn replay_sends_withdrawals_between_events_in_log_order() {
    let mut writer = LinkWriter::new().with_replay(source_for(BTreeMap::from([(
        "thread".to_owned(),
        post_withdraw_post(),
    )])));
    let (_sender, queue) = queue_with(Vec::new());
    writer.add("thread", queue.clone());
    queue.sender().close();

    let mut sink = Recording::default();
    writer
        .run(&mut sink)
        .await
        .expect("the sink accepts frames");
    assert_eq!(
        sink.frames,
        [
            Sent {
                thread: "thread".to_owned(),
                seq: 1,
                kind: Kind::Post("before".to_owned()),
            },
            Sent {
                thread: "thread".to_owned(),
                seq: 0,
                kind: Kind::Withdraw("m-2".to_owned()),
            },
            Sent {
                thread: "thread".to_owned(),
                seq: 3,
                kind: Kind::Post("after".to_owned()),
            },
        ]
    );
}

#[tokio::test]
async fn a_reused_id_starts_a_new_session_at_seq_one() {
    let map = BTreeMap::from([("thread".to_owned(), records(&[1, 2]))]);
    let source = source_for(map.clone());
    let mut writer = LinkWriter::new().with_replay(source);
    let (first_sender, first_queue) = queue_with(vec![post("first-live")]);
    writer.add("thread", first_queue.clone());
    first_sender.close();
    let mut first_sink = Recording::default();
    writer
        .run(&mut first_sink)
        .await
        .expect("the sink accepts frames");
    assert_eq!(
        first_sink
            .frames
            .iter()
            .map(|item| item.seq)
            .collect::<Vec<_>>(),
        [1, 2, 3]
    );

    let (second_sender, second_queue) = queue_with(vec![post("second-live")]);
    writer.add("thread", second_queue.clone());
    second_sender.close();
    let mut second_sink = Recording::default();
    writer
        .run(&mut second_sink)
        .await
        .expect("the sink accepts frames");
    assert_eq!(
        second_sink
            .frames
            .iter()
            .map(|item| item.seq)
            .collect::<Vec<_>>(),
        [1, 2, 3],
        "the reused id replays from the start with fresh sequences"
    );
    assert_eq!(
        second_sink
            .frames
            .iter()
            .map(|item| &item.kind)
            .collect::<Vec<_>>(),
        [
            &Kind::Thinking("replay-1".to_owned()),
            &Kind::Thinking("replay-2".to_owned()),
            &Kind::Post("second-live".to_owned()),
        ]
    );
}

#[tokio::test]
async fn replay_frames_keep_record_sequences_across_a_gap() {
    let mut writer = LinkWriter::new().with_replay(source_for(BTreeMap::from([(
        "thread".to_owned(),
        records(&[4, 7, 9]),
    )])));
    let (_sender, queue) = queue_with(vec![post("live")]);
    writer.add("thread", queue.clone());
    queue.sender().close();

    let mut sink = Recording::default();
    writer
        .run(&mut sink)
        .await
        .expect("the sink accepts frames");
    let seqs: Vec<u64> = sink.frames.iter().map(|item| item.seq).collect();
    assert_eq!(seqs, [4, 7, 9, 10], "replays carry the log's own seqs");
    assert_eq!(
        sink.frames
            .iter()
            .map(|item| &item.kind)
            .collect::<Vec<_>>(),
        [
            &Kind::Thinking("replay-4".to_owned()),
            &Kind::Thinking("replay-7".to_owned()),
            &Kind::Thinking("replay-9".to_owned()),
            &Kind::Post("live".to_owned()),
        ],
        "the live event follows the last replayed sequence"
    );
}
