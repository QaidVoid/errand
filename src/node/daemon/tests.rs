//! Tests for the node runtime, driven by an injected control link and clock.

use std::collections::BTreeMap;
use std::io::{BufReader, Cursor};
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicI64, Ordering};

use super::{
    Admission, AdmissionRules, Clock, DriveOutcome, Link, NodeDaemon, NodeDaemonOptions,
    PollSource, SessionOps,
};
use crate::chat::budget::{ResponseCounter, ResponseObserver};
use crate::config::schema::{Config, EgressMode, NetworkMode};
use crate::config::validate::validate_config;
use crate::log::{LogFields, Logger};
use crate::node::protocol::{FRAME_VERSION, Frame, GapReason, Limits, RejectReason, Spec};
use crate::node::stdio::StdioLink;
use crate::provider::usage::Provider429Counter;
use crate::session::event::{NoticeLevel, SessionEvent};

fn limits() -> Limits {
    Limits {
        max_concurrent_turns: 1,
        max_live_sessions: 2,
        max_queue_length: 3,
    }
}

fn spec() -> Spec {
    Spec {
        project: "project".to_owned(),
        model: "model".to_owned(),
        provider: "provider".to_owned(),
        initial_prompt: "hello".to_owned(),
    }
}

fn silent() -> Logger {
    Logger::new(LogFields::new(), Arc::new(|_level, _line| {}))
}

/// A clock the test advances, so stamping progress needs no waiting.
fn clock(at: Arc<AtomicI64>) -> Clock {
    Arc::new(move || at.load(Ordering::SeqCst))
}

/// A runtime double that records what it was asked and holds events to emit.
#[derive(Default)]
struct FakeOps {
    started: Mutex<Vec<(String, Spec)>>,
    stopped: Mutex<Vec<String>>,
    withdrawn: Mutex<Vec<(String, String)>>,
    pending: Mutex<Vec<SessionEvent>>,
    refuse: Mutex<Option<RejectReason>>,
}

impl SessionOps for FakeOps {
    fn start(&self, thread_id: &str, spec: &Spec) -> Result<Vec<SessionEvent>, RejectReason> {
        self.started
            .lock()
            .expect("the started lock")
            .push((thread_id.to_owned(), spec.clone()));
        if let Some(reason) = self.refuse.lock().expect("the refuse lock").take() {
            return Err(reason);
        }
        Ok(vec![SessionEvent::Notice {
            text: "started".to_owned(),
            level: NoticeLevel::Started,
            card: None,
        }])
    }

    fn events(&self, _thread_id: &str, _after_seq: u64) -> Vec<SessionEvent> {
        std::mem::take(&mut *self.pending.lock().expect("the pending lock"))
    }

    fn withdraw(&self, thread_id: &str, message_id: &str) {
        self.withdrawn
            .lock()
            .expect("the withdrawn lock")
            .push((thread_id.to_owned(), message_id.to_owned()));
    }

    fn stop(&self, thread_id: &str) {
        self.stopped
            .lock()
            .expect("the stopped lock")
            .push(thread_id.to_owned());
    }
}

/// A stand-in for the node's local admission rules.
#[derive(Default)]
struct FakeAdmission {
    /// The reason every start is refused, when one is set.
    refuse: Mutex<Option<RejectReason>>,
    /// How many starts were checked, so a refused start proves the runtime was skipped.
    checked: Mutex<usize>,
}

impl FakeAdmission {
    fn refusing(reason: RejectReason) -> Arc<Self> {
        Arc::new(Self {
            refuse: Mutex::new(Some(reason)),
            checked: Mutex::new(0),
        })
    }
}

impl AdmissionRules for FakeAdmission {
    fn allows(&self, _spec: &Spec) -> Result<(), RejectReason> {
        *self.checked.lock().expect("the checked lock") += 1;
        match *self.refuse.lock().expect("the admission refuse lock") {
            Some(reason) => Err(reason),
            None => Ok(()),
        }
    }
}

/// The bytes the daemon wrote, shared with the test.
type Written = Arc<Mutex<Vec<u8>>>;

/// A link made from an in-memory frame stream, like the standard-io bridge.
fn buffered_link(frames: &[Frame], written: Written) -> Box<dyn Link> {
    let mut input = Vec::new();
    for frame in frames {
        input.extend_from_slice(
            format!(
                "{}\n",
                serde_json::to_string(frame).expect("a frame serializes")
            )
            .as_bytes(),
        );
    }
    Box::new(StdioLink::new(
        BufReader::new(Cursor::new(input)),
        RecordingWriter(written),
    ))
}

/// A writer that keeps the frame bytes in memory instead of a pipe.
struct RecordingWriter(Written);

impl std::io::Write for RecordingWriter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0
            .lock()
            .expect("the written lock")
            .extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// A link that writes a fixed number of frames before it is cut.
///
/// Incoming frames are replayed from memory. Every write up to the limit
/// reaches the shared record; the next one fails as a cut link would.
struct CutLink {
    incoming: Vec<Frame>,
    written: Written,
    remaining: usize,
}

impl CutLink {
    fn new(incoming: Vec<Frame>, written: Written, remaining: usize) -> Self {
        Self {
            incoming,
            written,
            remaining,
        }
    }
}

impl Link for CutLink {
    fn read_frame(&mut self) -> Result<Frame, String> {
        if self.incoming.is_empty() {
            return Err("the link has no more frames".to_owned());
        }
        Ok(self.incoming.remove(0))
    }

    fn write_frame(&mut self, frame: &Frame) -> Result<(), String> {
        if self.remaining == 0 {
            return Err("the link was cut".to_owned());
        }
        self.remaining -= 1;
        let line = serde_json::to_string(frame).map_err(|error| error.to_string())?;
        self.written
            .lock()
            .expect("the written lock")
            .extend_from_slice(format!("{line}\n").as_bytes());
        Ok(())
    }
}

fn daemon(ops: Arc<FakeOps>, at: Arc<AtomicI64>) -> (NodeDaemon, Written) {
    daemon_with_admission(
        ops,
        at,
        Arc::new(Admission::new(["provider"], EgressMode::Proxy)),
    )
}

fn daemon_with_admission(
    ops: Arc<FakeOps>,
    at: Arc<AtomicI64>,
    admission: Arc<dyn AdmissionRules>,
) -> (NodeDaemon, Written) {
    daemon_with_applied_seq(ops, at, admission, BTreeMap::new())
}

fn daemon_with_applied_seq(
    ops: Arc<FakeOps>,
    at: Arc<AtomicI64>,
    admission: Arc<dyn AdmissionRules>,
    applied_seq: BTreeMap<String, u64>,
) -> (NodeDaemon, Written) {
    let written = Arc::new(Mutex::new(Vec::new()));
    let options = NodeDaemonOptions {
        nonce: "node-1".to_owned(),
        clock: clock(at),
        ops,
        limits: limits(),
        provider429: Provider429Counter::default(),
        chat_429: ResponseCounter::default(),
        identifies: Arc::default(),
        poll: PollSource::default(),
        applied_seq,
        admission,
        log: silent(),
    };
    (NodeDaemon::new(options), written)
}

/// Starts a session and records five events with sequences one through five.
fn start_with_five_events(daemon: &NodeDaemon) {
    let written = Arc::new(Mutex::new(Vec::new()));
    let start = Frame::Start {
        version: FRAME_VERSION,
        thread_id: "thread-1".to_owned(),
        spec: spec(),
    };
    let link = buffered_link(&[start], Arc::clone(&written));
    daemon.attach_link(link).expect("the link attaches");
    assert_eq!(daemon.drive(), DriveOutcome::Lost);
}

fn record_five_events(ops: &FakeOps) {
    ops.pending
        .lock()
        .expect("the pending lock")
        .extend([1, 2, 3, 4].into_iter().map(|index| SessionEvent::Busy {
            busy: index % 2 == 0,
        }));
}

fn replay_request(from_seq: u64) -> Frame {
    Frame::Replay {
        version: FRAME_VERSION,
        session: "thread-1".to_owned(),
        from_seq,
    }
}

fn event_seqs(sent: &[Frame]) -> Vec<u64> {
    sent.iter()
        .filter_map(|frame| match frame {
            Frame::Event { seq, .. } => Some(*seq),
            _ => None,
        })
        .collect()
}

/// A node configuration the validator accepts, for the local config tests.
fn node_config(egress_mode: EgressMode, network: NetworkMode) -> Config {
    let mode = match egress_mode {
        EgressMode::Proxy => "proxy",
        EgressMode::Open => "open",
    };
    let network = match network {
        NetworkMode::Restricted => "restricted",
        NetworkMode::None => "none",
    };
    let raw = serde_json::json!({
        "role": "node",
        "agent": {
            "provider": "provider",
            "providers": {
                "provider": { "credential": "secret-value" },
                "other": { "credential": "another-value" }
            }
        },
        "projectRoot": "/tmp/errand-projects",
        "stateDir": "/tmp/errand-state",
        "sandbox": { "network": network, "egress": { "mode": mode } },
    });
    validate_config(&raw).expect("the node configuration is accepted")
}

fn frames(written: &Written) -> Vec<Frame> {
    let bytes = written.lock().expect("the written lock").clone();
    let text = String::from_utf8(bytes).expect("frames are UTF-8");
    text.lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).expect("a written line is a frame"))
        .collect()
}

#[test]
fn attaching_a_link_announces_the_node_and_its_limits() {
    let (daemon, written) = daemon(Arc::new(FakeOps::default()), Arc::new(AtomicI64::new(1)));
    let link = buffered_link(&[], Arc::clone(&written));
    daemon.attach_link(link).expect("the node announces itself");

    assert_eq!(
        frames(&written),
        vec![
            Frame::Hello {
                version: FRAME_VERSION,
                nonce: "node-1".to_owned(),
                applied_seq: BTreeMap::new(),
            },
            Frame::Heartbeat {
                version: FRAME_VERSION,
                node: "node-1".to_owned(),
                sessions: 0,
                queue: 0,
                bytes_behind: 0,
                chat_429: 0,
                provider_429: 0,
                identify_count: 0,
                poll_count: 0,
                not_modified_count: 0,
                limits: limits(),
            },
        ]
    );
}

/// A heartbeat reads its counters from the producers injected into the node.
#[test]
fn a_heartbeat_reports_each_producer_with_fake_state() {
    use std::sync::atomic::{AtomicU64, Ordering};

    let written = Arc::new(Mutex::new(Vec::new()));
    let counter = Provider429Counter::default();
    counter.increment();
    counter.increment();
    let identifies = Arc::new(AtomicU64::new(4));
    let now = Arc::new(AtomicI64::new(1));
    let poll = crate::issues::poll::PollCounters {
        poll_count: 5,
        not_modified_count: 6,
        ..Default::default()
    };
    let options = NodeDaemonOptions {
        nonce: "node-1".to_owned(),
        clock: clock(Arc::clone(&now)),
        ops: Arc::new(FakeOps::default()),
        limits: limits(),
        provider429: counter,
        chat_429: crate::chat::budget::ResponseCounter::default(),
        identifies: Arc::clone(&identifies),
        poll: crate::node::daemon::PollSource::new(move || poll),
        applied_seq: BTreeMap::new(),
        admission: Arc::new(Admission::new(["provider"], EgressMode::Proxy)),
        log: silent(),
    };
    let chat = options.chat_429.clone();
    chat.observe("channels/1/messages", &[], 429);
    identifies.store(7, Ordering::Relaxed);

    let daemon = NodeDaemon::new(options);
    let link = buffered_link(&[], Arc::clone(&written));
    daemon.attach_link(link).expect("the node announces itself");
    let sent = frames(&written);
    let heartbeat = sent
        .iter()
        .find(|frame| matches!(frame, Frame::Heartbeat { .. }))
        .expect("a heartbeat was written");
    match heartbeat {
        Frame::Heartbeat {
            node,
            provider_429,
            chat_429,
            identify_count,
            poll_count,
            not_modified_count,
            ..
        } => {
            assert_eq!(node, "node-1");
            assert_eq!(*provider_429, 2);
            assert_eq!(*chat_429, 1);
            assert_eq!(*identify_count, 7);
            assert_eq!(*poll_count, 5);
            assert_eq!(*not_modified_count, 6);
        }
        _ => unreachable!(),
    }
}

#[test]
fn a_session_survives_the_link_being_dropped() {
    let ops = Arc::new(FakeOps::default());
    let now = Arc::new(AtomicI64::new(5));
    let (daemon, written) = daemon(Arc::clone(&ops), Arc::clone(&now));
    let link = buffered_link(&[], Arc::clone(&written));
    daemon.attach_link(link).expect("the first link attaches");
    let start = Frame::Start {
        version: FRAME_VERSION,
        thread_id: "thread-1".to_owned(),
        spec: spec(),
    };
    {
        let link = buffered_link(&[start], Arc::clone(&written));
        daemon.attach_link(link).expect("a link takes the start");
    }
    assert_eq!(daemon.drive(), DriveOutcome::Lost);
    assert_eq!(daemon.sessions().len(), 1);
    assert_eq!(daemon.sessions()[0].thread_id, "thread-1");

    now.store(5_000, Ordering::SeqCst);
    daemon.advance();
    assert_eq!(daemon.sessions()[0].updated_at, 5_000);
    assert_eq!(daemon.sessions()[0].events, 1);
    assert_eq!(daemon.drive(), DriveOutcome::Idle);
    assert_eq!(daemon.sessions().len(), 1);
    assert_eq!(
        ops.started.lock().expect("the started lock").len(),
        1,
        "the session was not restarted by the link loss"
    );
}

#[test]
fn a_new_link_reports_the_same_session_and_replays_it() {
    let (daemon, written) = daemon(Arc::new(FakeOps::default()), Arc::new(AtomicI64::new(1)));
    let start = Frame::Start {
        version: FRAME_VERSION,
        thread_id: "thread-1".to_owned(),
        spec: spec(),
    };
    let first = buffered_link(&[start], Arc::clone(&written));
    daemon.attach_link(first).expect("the first link attaches");
    assert_eq!(daemon.drive(), DriveOutcome::Lost);

    let second = buffered_link(&[], Arc::new(Mutex::new(Vec::new())));
    daemon.attach_link(second).expect("a new link attaches");
    assert_eq!(daemon.sessions()[0].thread_id, "thread-1");
    assert!(
        frames(&written)
            .iter()
            .any(|frame| matches!(frame, Frame::Heartbeat { sessions: 1, .. }))
    );

    let replay_written = Arc::new(Mutex::new(Vec::new()));
    let replay_link = buffered_link(
        &[Frame::Replay {
            version: FRAME_VERSION,
            session: "thread-1".to_owned(),
            from_seq: 1,
        }],
        Arc::clone(&replay_written),
    );
    daemon
        .attach_link(replay_link)
        .expect("the replay link attaches");
    assert_eq!(daemon.drive(), DriveOutcome::Lost);
    let sent = frames(&replay_written);
    assert!(
        sent.iter().any(|frame| matches!(
            frame,
            Frame::Event {
                thread_id,
                seq: 1,
                ..
            } if thread_id == "thread-1"
        )),
        "the session's event was not replayed: {sent:?}"
    );
}

#[test]
fn a_session_continues_while_the_link_future_is_gone_and_then_reconnects() {
    let ops = Arc::new(FakeOps::default());
    let now = Arc::new(AtomicI64::new(10));
    let (daemon, written) = daemon(Arc::clone(&ops), Arc::clone(&now));
    let start = Frame::Start {
        version: FRAME_VERSION,
        thread_id: "long-session".to_owned(),
        spec: spec(),
    };
    let first = buffered_link(&[start], Arc::clone(&written));
    daemon.attach_link(first).expect("the first link attaches");
    assert_eq!(daemon.drive(), DriveOutcome::Lost);

    ops.pending
        .lock()
        .expect("the pending lock")
        .push(SessionEvent::Busy { busy: true });
    now.store(30_000, Ordering::SeqCst);
    daemon.advance();
    assert_eq!(daemon.sessions()[0].updated_at, 30_000);
    assert_eq!(daemon.sessions()[0].events, 2);

    let second_written = Arc::new(Mutex::new(Vec::new()));
    let second = buffered_link(
        &[Frame::Replay {
            version: FRAME_VERSION,
            session: "long-session".to_owned(),
            from_seq: 2,
        }],
        Arc::clone(&second_written),
    );
    daemon.attach_link(second).expect("the new link attaches");
    assert_eq!(daemon.drive(), DriveOutcome::Lost);
    assert_eq!(daemon.sessions().len(), 1);
    assert_eq!(daemon.sessions()[0].thread_id, "long-session");
    assert!(
        frames(&second_written).iter().any(|frame| matches!(
            frame,
            Frame::Event {
                seq: 2,
                event: SessionEvent::Busy { busy: true },
                ..
            }
        )),
        "the event seen without a link was not replayed on the new link"
    );
}

#[test]
fn replay_after_a_link_cut_resumes_at_the_head_applied_sequence() {
    let ops = Arc::new(FakeOps::default());
    let (daemon, _) = daemon(Arc::clone(&ops), Arc::new(AtomicI64::new(1)));
    start_with_five_events(&daemon);
    record_five_events(&ops);
    daemon.advance();
    assert_eq!(daemon.sessions()[0].events, 5);

    let first_written = Arc::new(Mutex::new(Vec::new()));
    let first = CutLink::new(vec![replay_request(1)], Arc::clone(&first_written), 4);
    daemon
        .attach_link(Box::new(first))
        .expect("the link attaches");
    assert_eq!(daemon.drive(), DriveOutcome::Lost);
    assert_eq!(event_seqs(&frames(&first_written)), vec![1, 2]);

    let head_applied = BTreeMap::from([("thread-1".to_owned(), 2)]);
    let resumed_ops = Arc::new(FakeOps::default());
    let (resumed, _) = daemon_with_applied_seq(
        Arc::clone(&resumed_ops),
        Arc::new(AtomicI64::new(1)),
        Arc::new(Admission::new(["provider"], EgressMode::Proxy)),
        head_applied,
    );
    start_with_five_events(&resumed);
    record_five_events(&resumed_ops);
    resumed.advance();

    let resumed_written = Arc::new(Mutex::new(Vec::new()));
    let resumed_link = CutLink::new(vec![replay_request(3)], Arc::clone(&resumed_written), 10);
    resumed
        .attach_link(Box::new(resumed_link))
        .expect("the resumed link attaches");
    assert_eq!(resumed.drive(), DriveOutcome::Lost);
    let sent = frames(&resumed_written);
    assert_eq!(event_seqs(&sent), vec![3, 4, 5]);
    assert!(
        !sent.iter().any(|frame| matches!(frame, Frame::Gap { .. })),
        "a clean cut must not report a gap: {sent:?}"
    );
}

#[test]
fn a_crash_between_recording_and_posting_reports_a_gap_on_the_next_hello() {
    let ops = Arc::new(FakeOps::default());
    let (daemon, _) = daemon(Arc::clone(&ops), Arc::new(AtomicI64::new(1)));
    start_with_five_events(&daemon);
    record_five_events(&ops);
    daemon.advance();

    let cut_written = Arc::new(Mutex::new(Vec::new()));
    let cut = CutLink::new(vec![replay_request(1)], Arc::clone(&cut_written), 3);
    daemon
        .attach_link(Box::new(cut))
        .expect("the link attaches");
    assert_eq!(daemon.drive(), DriveOutcome::Lost);
    assert_eq!(event_seqs(&frames(&cut_written)), vec![1]);

    let resumed_written = Arc::new(Mutex::new(Vec::new()));
    let hello = Frame::Hello {
        version: FRAME_VERSION,
        nonce: "node-1".to_owned(),
        applied_seq: BTreeMap::from([("thread-1".to_owned(), 1)]),
    };
    let resumed_link = CutLink::new(vec![hello], Arc::clone(&resumed_written), 10);
    daemon
        .attach_link(Box::new(resumed_link))
        .expect("a new link attaches");
    assert_eq!(daemon.drive(), DriveOutcome::Lost);

    let sent = frames(&resumed_written);
    assert!(
        sent.iter().any(|frame| matches!(
            frame,
            Frame::Gap {
                thread_id,
                from_seq: 2,
                to_seq: 2,
                reason: GapReason::Unposted,
                ..
            } if thread_id == "thread-1"
        )),
        "the unposted sequence was not reported: {sent:?}"
    );
    assert_eq!(
        event_seqs(&sent),
        Vec::<u64>::new(),
        "the recorded sequence must not be posted twice: {sent:?}"
    );
}

#[test]
fn a_rejected_start_does_not_leave_a_session() {
    let ops = Arc::new(FakeOps::default());
    *ops.refuse.lock().expect("the refuse lock") = Some(RejectReason::AtCapacity);
    let (daemon, written) = daemon(ops, Arc::new(AtomicI64::new(1)));
    let start = Frame::Start {
        version: FRAME_VERSION,
        thread_id: "full".to_owned(),
        spec: spec(),
    };
    let link = buffered_link(&[start], Arc::clone(&written));
    daemon.attach_link(link).expect("the link attaches");
    assert_eq!(daemon.drive(), DriveOutcome::Lost);
    assert!(daemon.sessions().is_empty());
    assert!(frames(&written).iter().any(|frame| matches!(
        frame,
        Frame::Rejected {
            reason: RejectReason::AtCapacity,
            ..
        }
    )));
}

#[test]
fn withdraw_reaches_the_runtime_and_the_recorded_event() {
    let ops = Arc::new(FakeOps::default());
    let (daemon, _) = daemon(Arc::clone(&ops), Arc::new(AtomicI64::new(1)));
    let start = Frame::Start {
        version: FRAME_VERSION,
        thread_id: "thread-1".to_owned(),
        spec: spec(),
    };
    let written = Arc::new(Mutex::new(Vec::new()));
    let link = buffered_link(
        &[
            start,
            Frame::Withdraw {
                version: FRAME_VERSION,
                thread_id: "thread-1".to_owned(),
                message_id: "message-1".to_owned(),
            },
        ],
        written,
    );
    daemon.attach_link(link).expect("the link attaches");
    assert_eq!(daemon.drive(), DriveOutcome::Lost);
    assert_eq!(
        ops.withdrawn.lock().expect("the withdrawn lock").as_slice(),
        &[("thread-1".to_owned(), "message-1".to_owned())]
    );
}

/// A withdrawn line keeps its sequence and carries the withdrawn mark, and
/// the later line still arrives after it. A head showing the record replaces
/// the marked text with the withdrawal note, so the words never come back.
#[test]
fn replay_after_a_withdrawal_never_shows_the_words_and_keeps_the_later_line() {
    let ops = Arc::new(FakeOps::default());
    let (daemon, _) = daemon(Arc::clone(&ops), Arc::new(AtomicI64::new(1)));
    let written = Arc::new(Mutex::new(Vec::new()));
    let first = buffered_link(
        &[Frame::Start {
            version: FRAME_VERSION,
            thread_id: "thread-1".to_owned(),
            spec: spec(),
        }],
        Arc::clone(&written),
    );
    daemon.attach_link(first).expect("the first link attaches");
    assert_eq!(daemon.drive(), DriveOutcome::Lost);

    ops.pending.lock().expect("the pending lock").extend([
        SessionEvent::Prompt {
            author: "amelia".to_owned(),
            text: "the words".to_owned(),
            id: Some("message-1".to_owned()),
            withdrawn: false,
            from_interface: false,
        },
        SessionEvent::Busy { busy: true },
    ]);
    daemon.advance();
    assert_eq!(daemon.sessions()[0].events, 3);

    let second = buffered_link(
        &[Frame::Withdraw {
            version: FRAME_VERSION,
            thread_id: "thread-1".to_owned(),
            message_id: "message-1".to_owned(),
        }],
        Arc::new(Mutex::new(Vec::new())),
    );
    daemon
        .attach_link(second)
        .expect("the second link attaches");
    assert_eq!(daemon.drive(), DriveOutcome::Lost);
    assert_eq!(
        ops.withdrawn.lock().expect("the withdrawn lock").as_slice(),
        &[("thread-1".to_owned(), "message-1".to_owned())]
    );

    let replay_written = Arc::new(Mutex::new(Vec::new()));
    let replay = buffered_link(&[replay_request(1)], Arc::clone(&replay_written));
    daemon
        .attach_link(replay)
        .expect("the replay link attaches");
    assert_eq!(daemon.drive(), DriveOutcome::Lost);

    let sent = frames(&replay_written);
    assert_eq!(event_seqs(&sent), vec![1, 2, 3]);
    let replayed: Vec<SessionEvent> = sent
        .iter()
        .filter_map(|frame| match frame {
            Frame::Event { event, .. } => Some(event.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(
        replayed[1],
        SessionEvent::Prompt {
            author: "amelia".to_owned(),
            text: "the words".to_owned(),
            id: Some("message-1".to_owned()),
            withdrawn: true,
            from_interface: false,
        },
        "the withdrawal was not applied in sequence order: {replayed:?}"
    );
    assert_eq!(replayed[2], SessionEvent::Busy { busy: true });
    let shown = match &replayed[1] {
        SessionEvent::Prompt {
            text, withdrawn, ..
        }
        | SessionEvent::Aside {
            text, withdrawn, ..
        } => crate::session::views::shown_text(*withdrawn, text),
        _ => panic!("the withdrawn line was not a prompt or aside"),
    };
    assert_ne!(shown, "the words", "the withdrawn words were posted again");
    assert_eq!(shown, crate::session::views::WITHDRAWN_NOTE);
}

#[test]
fn shutdown_ends_every_session_and_stops_the_runtime() {
    let ops = Arc::new(FakeOps::default());
    let (daemon, written) = daemon(Arc::clone(&ops), Arc::new(AtomicI64::new(1)));
    let start = Frame::Start {
        version: FRAME_VERSION,
        thread_id: "thread-1".to_owned(),
        spec: spec(),
    };
    let link = buffered_link(
        &[
            start,
            Frame::Shutdown {
                version: FRAME_VERSION,
            },
        ],
        written,
    );
    daemon.attach_link(link).expect("the link attaches");
    assert_eq!(daemon.drive(), DriveOutcome::Shutdown);
    assert_eq!(
        ops.stopped.lock().expect("the stopped lock").as_slice(),
        &["thread-1".to_owned()]
    );
    assert_eq!(daemon.drive(), DriveOutcome::Idle);
}

#[test]
fn a_hello_on_a_new_link_reannounces_the_node_without_losing_sessions() {
    let (daemon, written) = daemon(Arc::new(FakeOps::default()), Arc::new(AtomicI64::new(1)));
    let start = Frame::Start {
        version: FRAME_VERSION,
        thread_id: "thread-1".to_owned(),
        spec: spec(),
    };
    let first = buffered_link(&[start], Arc::clone(&written));
    daemon.attach_link(first).expect("the first link attaches");
    assert_eq!(daemon.drive(), DriveOutcome::Lost);

    let second_written = Arc::new(Mutex::new(Vec::new()));
    let second = buffered_link(
        &[Frame::Hello {
            version: FRAME_VERSION,
            nonce: "node-1".to_owned(),
            applied_seq: BTreeMap::new(),
        }],
        Arc::clone(&second_written),
    );
    daemon.attach_link(second).expect("the new link attaches");
    assert_eq!(daemon.drive(), DriveOutcome::Lost);
    let sent = frames(&second_written);
    assert!(sent.iter().any(|frame| matches!(
        frame,
        Frame::Hello { nonce, .. } if nonce == "node-1"
    )));
    assert!(
        sent.iter()
            .any(|frame| matches!(frame, Frame::Heartbeat { sessions: 1, .. }))
    );
    assert_eq!(daemon.sessions()[0].thread_id, "thread-1");
}

#[test]
fn a_forged_provider_name_is_refused_without_a_session() {
    let ops = Arc::new(FakeOps::default());
    let (daemon, written) = daemon_with_admission(
        Arc::clone(&ops),
        Arc::new(AtomicI64::new(1)),
        FakeAdmission::refusing(RejectReason::UnknownProvider),
    );
    let forged = Spec {
        provider: "not-defined-here".to_owned(),
        ..spec()
    };
    let link = buffered_link(
        &[Frame::Start {
            version: FRAME_VERSION,
            thread_id: "forged".to_owned(),
            spec: forged,
        }],
        Arc::clone(&written),
    );
    daemon.attach_link(link).expect("the link attaches");
    assert_eq!(daemon.drive(), DriveOutcome::Lost);
    assert!(daemon.sessions().is_empty());
    assert!(ops.started.lock().expect("the started lock").is_empty());
    assert!(
        frames(&written)
            .iter()
            .any(|frame| matches!(frame, Frame::Rejected {
                thread_id,
                reason: RejectReason::UnknownProvider,
                ..
            } if thread_id == "forged"))
    );
}

#[test]
fn a_local_non_proxy_mode_refuses_the_start() {
    let ops = Arc::new(FakeOps::default());
    let (daemon, written) = daemon_with_admission(
        Arc::clone(&ops),
        Arc::new(AtomicI64::new(1)),
        FakeAdmission::refusing(RejectReason::NonProxyEgress),
    );
    let link = buffered_link(
        &[Frame::Start {
            version: FRAME_VERSION,
            thread_id: "open-egress".to_owned(),
            spec: spec(),
        }],
        Arc::clone(&written),
    );
    daemon.attach_link(link).expect("the link attaches");
    assert_eq!(daemon.drive(), DriveOutcome::Lost);
    assert!(daemon.sessions().is_empty());
    assert!(ops.started.lock().expect("the started lock").is_empty());
    assert!(frames(&written).iter().any(|frame| matches!(
        frame,
        Frame::Rejected {
            reason: RejectReason::NonProxyEgress,
            ..
        }
    )));
}

#[test]
fn a_valid_start_proceeds_when_admission_allows_it() {
    let ops = Arc::new(FakeOps::default());
    let (daemon, written) = daemon(Arc::clone(&ops), Arc::new(AtomicI64::new(1)));
    let link = buffered_link(
        &[Frame::Start {
            version: FRAME_VERSION,
            thread_id: "thread-1".to_owned(),
            spec: spec(),
        }],
        Arc::clone(&written),
    );
    daemon.attach_link(link).expect("the link attaches");
    assert_eq!(daemon.drive(), DriveOutcome::Lost);
    assert_eq!(daemon.sessions().len(), 1);
    assert_eq!(ops.started.lock().expect("the started lock").len(), 1);
}

#[test]
fn admission_reads_the_providers_and_egress_mode_from_local_config() {
    let proxy = Admission::from_config(&node_config(EgressMode::Proxy, NetworkMode::Restricted));
    assert_eq!(proxy.allows(&spec()), Ok(()));
    assert_eq!(
        proxy.allows(&Spec {
            provider: "not-defined-here".to_owned(),
            ..spec()
        }),
        Err(RejectReason::UnknownProvider)
    );

    let open = Admission::from_config(&node_config(EgressMode::Open, NetworkMode::Restricted));
    assert_eq!(open.allows(&spec()), Err(RejectReason::NonProxyEgress));
    let no_network = Admission::from_config(&node_config(EgressMode::Proxy, NetworkMode::None));
    assert_eq!(
        no_network.allows(&spec()),
        Err(RejectReason::NonProxyEgress)
    );
}

#[test]
fn admission_is_consulted_before_the_session_runtime() {
    let ops = Arc::new(FakeOps::default());
    let admission = FakeAdmission::refusing(RejectReason::AtCapacity);
    let (daemon, written) = daemon_with_admission(
        Arc::clone(&ops),
        Arc::new(AtomicI64::new(1)),
        Arc::clone(&admission) as Arc<dyn AdmissionRules>,
    );
    let link = buffered_link(
        &[Frame::Start {
            version: FRAME_VERSION,
            thread_id: "checked".to_owned(),
            spec: spec(),
        }],
        Arc::clone(&written),
    );
    daemon.attach_link(link).expect("the link attaches");
    assert_eq!(daemon.drive(), DriveOutcome::Lost);
    assert_eq!(*admission.checked.lock().expect("the checked lock"), 1);
    assert!(ops.started.lock().expect("the started lock").is_empty());
    assert!(frames(&written).iter().any(|frame| matches!(
        frame,
        Frame::Rejected {
            reason: RejectReason::AtCapacity,
            ..
        }
    )));
}
