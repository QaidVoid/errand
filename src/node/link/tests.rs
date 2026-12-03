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
use crate::session::event_log::{EventLog, EventRecord, MemoryFiles, Recorded};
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
    Withdraw(String),
    Gap(u64, u64),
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
        Frame::Gap {
            thread_id,
            from_seq,
            to_seq,
            ..
        } => Sent {
            thread: thread_id,
            seq: 0,
            kind: Kind::Gap(from_seq, to_seq),
        },
        other => panic!("the writer only sends event, withdrawal and gap frames: {other:?}"),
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

/// A queue holding the given events under the given sequences.
fn queue_of(events: Vec<(u64, SessionEvent)>) -> (LinkSender, LinkQueue) {
    let queue = LinkQueue::new(events.len().max(1));
    let sender = queue.sender();
    for (seq, event) in events {
        assert!(sender.try_send(seq, event));
    }
    (sender, queue)
}

/// A queue holding the given events, numbered from one.
fn queue_with(events: Vec<SessionEvent>) -> (LinkSender, LinkQueue) {
    queue_of((1..).zip(events).collect())
}

fn seqs(frames: &[Sent]) -> Vec<u64> {
    frames.iter().map(|item| item.seq).collect()
}

async fn run_closed(writer: &mut LinkWriter) -> Vec<Sent> {
    let mut sink = Recording::default();
    writer
        .run(&mut sink)
        .await
        .expect("the sink accepts frames");
    sink.frames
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

    let frames = run_closed(&mut writer).await;

    let threads: Vec<&str> = frames.iter().map(|item| item.thread.as_str()).collect();
    assert_eq!(threads, ["alpha", "beta", "alpha", "beta", "alpha", "beta"]);
    let texts = |thread: &str| -> Vec<Kind> {
        frames
            .iter()
            .filter(|item| item.thread == thread)
            .map(|item| item.kind.clone())
            .collect()
    };
    assert_eq!(
        texts("alpha"),
        ["a1", "a2", "a3"].map(|text| Kind::Post(text.to_owned()))
    );
    assert_eq!(
        texts("beta"),
        ["b1", "b2", "b3"].map(|text| Kind::Post(text.to_owned()))
    );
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

    let frames = run_closed(&mut writer).await;
    let quiet_index = frames
        .iter()
        .position(|item| item.thread == "quiet")
        .expect("the quiet session was drained");
    assert!(
        quiet_index <= 1,
        "the quiet session went behind the busy one: {quiet_index}"
    );
}

#[tokio::test]
async fn a_sleeping_sink_does_not_block_enqueue() {
    let mut writer = LinkWriter::new();
    let queue = LinkQueue::new(4);
    let sender = queue.sender();
    assert!(sender.try_send(1, post("first")));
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
        assert!(sender.try_send(2, post("second")));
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
        for n in 1..=3 {
            assert!(sender.try_send(n, post(&format!("event-{n}"))));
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
    assert_eq!(seqs(&frames), [1, 2, 3]);
}

/// The log is read when a session joins, while the queue may already hold
/// the newest of the same events. Each sequence goes out once, in order.
#[tokio::test]
async fn history_and_queued_events_that_overlap_are_sent_once() {
    let mut writer = LinkWriter::new().with_replay(source_for(BTreeMap::from([(
        "thread".to_owned(),
        records(&[1, 2, 3, 4, 5]),
    )])));
    let (_sender, queue) = queue_of(vec![
        (4, thinking("replay-4")),
        (5, thinking("replay-5")),
        (6, post("live")),
    ]);
    writer.add("thread", queue.clone());
    queue.sender().close();

    let frames = run_closed(&mut writer).await;
    assert_eq!(seqs(&frames), [1, 2, 3, 4, 5, 6]);
    assert_eq!(frames[5].kind, Kind::Post("live".to_owned()));
}

#[tokio::test]
async fn replay_starts_after_the_applied_sequence() {
    let mut writer = LinkWriter::new().with_replay(source_for(BTreeMap::from([(
        "thread".to_owned(),
        records(&[1, 2, 3, 4, 5]),
    )])));
    writer.set_applied_seq("thread", 3);
    let (_sender, queue) = queue_of(vec![(6, post("live"))]);
    writer.add("thread", queue.clone());
    queue.sender().close();

    let frames = run_closed(&mut writer).await;
    assert_eq!(
        frames.iter().map(|item| &item.kind).collect::<Vec<_>>(),
        [
            &Kind::Thinking("replay-4".to_owned()),
            &Kind::Thinking("replay-5".to_owned()),
            &Kind::Post("live".to_owned()),
        ],
    );
    assert_eq!(seqs(&frames), [4, 5, 6]);
}

/// History the log no longer holds goes out as a gap where it would have
/// been, so the head knows the hole is real.
#[tokio::test]
async fn a_hole_in_the_history_is_reported_as_a_gap() {
    let mut writer = LinkWriter::new().with_replay(source_for(BTreeMap::from([(
        "thread".to_owned(),
        records(&[3, 4, 7]),
    )])));
    writer.set_applied_seq("thread", 1);
    let (_sender, queue) = queue_of(vec![(8, post("live"))]);
    writer.add("thread", queue.clone());
    queue.sender().close();

    let frames = run_closed(&mut writer).await;
    assert_eq!(
        frames
            .iter()
            .map(|item| item.kind.clone())
            .collect::<Vec<_>>(),
        [
            Kind::Gap(2, 2),
            Kind::Thinking("replay-3".to_owned()),
            Kind::Thinking("replay-4".to_owned()),
            Kind::Gap(5, 6),
            Kind::Thinking("replay-7".to_owned()),
            Kind::Post("live".to_owned()),
        ],
    );
}

#[tokio::test]
async fn a_session_without_history_sends_only_live_events() {
    let mut writer = LinkWriter::new().with_replay(source_for(BTreeMap::new()));
    let (_sender, queue) = queue_with(vec![post("only")]);
    writer.add("thread", queue.clone());
    queue.sender().close();

    let frames = run_closed(&mut writer).await;
    assert_eq!(seqs(&frames), [1]);
    assert_eq!(frames[0].kind, Kind::Post("only".to_owned()));
}

/// A session's history spends its turns like live events do, so a long
/// history on one session does not hold another session's events back.
#[tokio::test]
async fn a_long_history_takes_turns_with_other_sessions() {
    let mut writer = LinkWriter::new().with_replay(source_for(BTreeMap::from([(
        "alpha".to_owned(),
        records(&(1..=20).collect::<Vec<_>>()),
    )])));
    let (_a, qa) = queue_of(Vec::new());
    let (_b, qb) = queue_with(vec![post("b1")]);
    writer.add("alpha", qa.clone());
    writer.add("beta", qb.clone());
    qa.sender().close();
    qb.sender().close();

    let frames = run_closed(&mut writer).await;
    let beta = frames
        .iter()
        .position(|item| item.thread == "beta")
        .expect("beta was sent");
    assert!(beta <= 1, "beta waited behind alpha's history: {beta}");
    assert_eq!(frames.len(), 21);
}

#[tokio::test]
async fn replay_sends_withdrawals_between_events_in_log_order() {
    let mut writer = LinkWriter::new().with_replay(source_for(BTreeMap::from([(
        "thread".to_owned(),
        post_withdraw_post(),
    )])));
    let (_sender, queue) = queue_of(Vec::new());
    writer.add("thread", queue.clone());
    queue.sender().close();

    let frames = run_closed(&mut writer).await;
    assert_eq!(
        frames,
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

/// A resumed session hands the writer a new queue under the same thread. Its
/// log continues, and nothing the first queue sent is sent again.
#[tokio::test]
async fn a_new_queue_for_a_thread_continues_after_what_was_sent() {
    let mut writer = LinkWriter::new().with_replay(source_for(BTreeMap::from([(
        "thread".to_owned(),
        records(&[1, 2]),
    )])));
    let (first, queue) = queue_of(vec![(3, post("first-live"))]);
    writer.add("thread", queue);
    first.close();
    assert_eq!(seqs(&run_closed(&mut writer).await), [1, 2, 3]);

    let (second, queue) = queue_of(vec![(4, post("second-live"))]);
    writer.add("thread", queue);
    second.close();
    let frames = run_closed(&mut writer).await;
    assert_eq!(seqs(&frames), [4]);
    assert_eq!(frames[0].kind, Kind::Post("second-live".to_owned()));
}

#[tokio::test]
async fn replay_frames_keep_record_sequences_across_a_gap() {
    let mut writer = LinkWriter::new().with_replay(source_for(BTreeMap::from([(
        "thread".to_owned(),
        records(&[4, 7, 9]),
    )])));
    let (_sender, queue) = queue_of(vec![(10, post("live"))]);
    writer.add("thread", queue.clone());
    queue.sender().close();

    let frames = run_closed(&mut writer).await;
    let (gaps, events): (Vec<_>, Vec<_>) = frames
        .into_iter()
        .partition(|item| matches!(item.kind, Kind::Gap(..)));
    assert_eq!(
        seqs(&events),
        [4, 7, 9, 10],
        "replays carry the log's own seqs"
    );
    assert_eq!(
        gaps.into_iter().map(|item| item.kind).collect::<Vec<_>>(),
        [Kind::Gap(1, 3), Kind::Gap(5, 6), Kind::Gap(8, 8)]
    );
}

/// A durable event the queue had no room for is still in the log, so the
/// writer reads the log again rather than losing it.
#[tokio::test]
async fn an_event_the_queue_refused_is_recovered_from_the_log() {
    let log: Arc<Mutex<Vec<EventRecord>>> = Arc::new(Mutex::new(Vec::new()));
    let reading = Arc::clone(&log);
    let mut writer = LinkWriter::new().with_replay(move |_: &str, from_seq: u64| {
        reading
            .lock()
            .expect("the fixture log lock")
            .iter()
            .filter(|record| record.seq >= from_seq)
            .cloned()
            .collect::<Vec<_>>()
    });
    let queue = LinkQueue::new(1);
    let sender = queue.sender();
    writer.add("thread", queue.clone());

    log.lock()
        .expect("the fixture log lock")
        .extend(records(&[1, 2, 3]));
    assert!(sender.try_send(1, post("one")));
    assert!(!sender.try_send(2, post("two")));
    assert!(!sender.try_send(3, post("three")));
    sender.close();

    let frames = run_closed(&mut writer).await;
    assert_eq!(seqs(&frames), [1, 2, 3]);
}

/// A node session runs on while its link is replaced. The new link is told
/// what the head applied, reads the rest from the session's log, and the same
/// events still queued for the old link are not sent twice.
#[tokio::test]
async fn each_event_arrives_once_across_a_link_change() {
    let fan = Arc::new(fixed_fan());
    let queue = LinkQueue::new(64);
    let attached = fan.clone().attach(Arc::new(LinkView::new(&queue))).await;
    let reading = Arc::clone(&fan);
    let replay = move |_: &str, from_seq: u64| reading.records_from(from_seq);

    for text in ["one", "two", "three"] {
        fan.send(post(text)).await;
    }
    let mut first = LinkWriter::new().with_replay(replay.clone());
    first.add("thread", queue.clone());
    let mut sink = Recording::default();
    for _ in 0..2 {
        first
            .serve("thread", &mut sink)
            .expect("the sink accepts frames");
    }
    assert_eq!(
        seqs(&sink.frames),
        [1, 2],
        "the old link went away after two"
    );

    fan.send(post("four")).await;
    let mut second = LinkWriter::new().with_replay(replay);
    second.set_applied_seq("thread", 2);
    second.add("thread", queue.clone());
    queue.sender().close();
    let frames = run_closed(&mut second).await;

    assert_eq!(seqs(&frames), [3, 4]);
    assert_eq!(
        frames.iter().map(|item| &item.kind).collect::<Vec<_>>(),
        [
            &Kind::Post("three".to_owned()),
            &Kind::Post("four".to_owned())
        ]
    );
    attached.detach();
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

/// A fan-out with an in-memory log that stamps records with a fixed time.
fn fixed_fan() -> ViewFanOut {
    let log = Logger::new(LogFields::new(), Arc::new(|_level, _line| {}));
    let event_log = EventLog::with_clock(Box::new(MemoryFiles::new()), None, || 0);
    ViewFanOut::new(log)
        .with_clock(|| 0)
        .with_event_log(event_log)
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

    let queue = LinkQueue::new(16);
    let fan = Arc::new(fixed_fan());
    let attached = fan.clone().attach(Arc::new(LinkView::new(&queue))).await;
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
    assert!(
        queue.len() >= TURN.len() - 1,
        "the sleeping writer took more than its first event"
    );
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
