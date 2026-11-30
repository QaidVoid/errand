use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use crate::log::{LogFields, Logger};
use crate::session::event::{
    EndReason, NoticeLevel, REFUSAL, ReactionOutcome, SessionEvent, SessionUsage,
};
use crate::session::event_log::{
    EventLog, EventRecord, Files, META_FILENAME, MemoryFiles, SEGMENT_BYTES, SEGMENT_PREFIX,
    SEGMENT_SUFFIX, segment_name,
};
use crate::session::transcript::{MAX_REPLAYED, Transcript};
use crate::session::views::{Recorder, SessionView, ViewError, ViewFanOut};

fn silent() -> Logger {
    Logger::new(LogFields::new(), Arc::new(|_, _| {}))
}

fn usage() -> SessionUsage {
    SessionUsage {
        input: 10,
        output: 2,
        cache_read: 90,
        cache_write: 0,
        total_tokens: 100,
        cost: 0.01,
        context_tokens: 100,
        context_window: None,
        turns: 1,
        model: None,
    }
}

/// The named variants that the transcript drops but the log must keep.
fn state_events() -> Vec<SessionEvent> {
    vec![
        SessionEvent::BeginTurn { turn: 3 },
        SessionEvent::Waiting {
            text: Some("position 2".to_owned()),
        },
        SessionEvent::Reaction {
            message_id: "m-1".to_owned(),
            outcome: ReactionOutcome::Accepted,
        },
        SessionEvent::Busy { busy: true },
        SessionEvent::BackgroundAgents { running: 2 },
        SessionEvent::Close {
            reason: EndReason::Idle,
        },
        SessionEvent::Reply {
            text: "not yours".to_owned(),
            command: REFUSAL.to_owned(),
            card: None,
        },
        SessionEvent::Usage { usage: usage() },
    ]
}

/// Captures the exact transcript bytes a recorder would write.
struct Bytes(Mutex<Vec<String>>);

impl Recorder for Bytes {
    fn append(&self, entry: &SessionEvent, turn: u32) {
        self.0.lock().unwrap().push(
            serde_json::to_string(&serde_json::json!({
                "at": 0,
                "turn": turn,
                "entry": entry,
            }))
            .unwrap(),
        );
    }
}

/// Collects what a live view is told.
struct Seeing(Mutex<Vec<String>>);

impl SessionView for Seeing {
    fn observe<'a>(
        &'a self,
        event: &'a SessionEvent,
    ) -> Pin<Box<dyn Future<Output = Result<(), ViewError>> + Send + 'a>> {
        self.0.lock().unwrap().push(
            serde_json::to_value(event).unwrap()["call"]
                .as_str()
                .unwrap()
                .to_owned(),
        );
        Box::pin(async { Ok(()) })
    }
}

#[tokio::test]
async fn every_named_variant_gets_a_sequence_from_the_owner() {
    let files = MemoryFiles::new();
    let log = EventLog::new(Box::new(files.clone()), None);
    let fan = Arc::new(ViewFanOut::with_recorder(silent(), 400, None).with_event_log(log));
    let view = Arc::new(Seeing(Mutex::new(Vec::new())));
    fan.clone().attach(view.clone()).await;

    let events = state_events();
    for event in &events {
        fan.send(event.clone()).await;
    }

    let records = EventLog::new(Box::new(files), None).from_seq(1);
    let seqs = records.iter().map(|record| record.seq).collect::<Vec<_>>();
    assert_eq!(seqs, (1..=8).collect::<Vec<_>>());
    for (index, record) in records.iter().enumerate() {
        assert_eq!(record.event, events[index]);
    }
    let calls = records
        .iter()
        .map(|record| {
            serde_json::to_value(&record.event).unwrap()["call"]
                .as_str()
                .unwrap()
                .to_owned()
        })
        .collect::<Vec<_>>();
    assert_eq!(
        calls,
        [
            "beginTurn",
            "waiting",
            "reaction",
            "busy",
            "backgroundAgents",
            "close",
            "reply",
            "usage"
        ]
    );
    assert_eq!(view.0.lock().unwrap().len(), events.len());
}

#[tokio::test]
async fn the_log_records_the_upload_and_leaves_transcript_bytes_unchanged() {
    let events = [
        SessionEvent::BeginTurn { turn: 1 },
        SessionEvent::Notice {
            text: "started".to_owned(),
            level: NoticeLevel::Started,
            card: None,
        },
        SessionEvent::Upload {
            name: "picture.png".to_owned(),
            bytes: vec![1, 2, 3],
            caption: "a caption".to_owned(),
        },
        SessionEvent::Usage { usage: usage() },
    ];

    let plain = Arc::new(Bytes(Mutex::new(Vec::new())));
    let fan = ViewFanOut::with_recorder(silent(), 400, Some(plain.clone()));
    for event in &events {
        fan.send(event.clone()).await;
    }

    let files = MemoryFiles::new();
    let log = EventLog::new(Box::new(files.clone()), None);
    let written = Arc::new(Bytes(Mutex::new(Vec::new())));
    let fan = ViewFanOut::with_recorder(silent(), 400, Some(written.clone())).with_event_log(log);
    for event in &events {
        fan.send(event.clone()).await;
    }

    assert_eq!(*plain.0.lock().unwrap(), *written.0.lock().unwrap());
    let records = EventLog::new(Box::new(files), None).from_seq(1);
    assert_eq!(records.len(), events.len());
    for (index, record) in records.iter().enumerate() {
        assert_eq!(record.event, events[index]);
    }
    assert_eq!(
        serde_json::to_value(&records[2].event).unwrap()["call"],
        "upload"
    );
}

#[tokio::test]
async fn a_logged_fan_out_still_keeps_state_events_out_of_the_transcript() {
    let files = MemoryFiles::new();
    let log = EventLog::new(Box::new(files.clone()), None);
    let written = Arc::new(Bytes(Mutex::new(Vec::new())));
    let fan = ViewFanOut::with_recorder(silent(), 400, Some(written.clone())).with_event_log(log);

    for event in state_events() {
        fan.send(event).await;
    }

    let transcript = written.0.lock().unwrap().clone();
    assert!(
        transcript
            .iter()
            .all(|line| !line.contains("waiting") && !line.contains("busy")),
        "{transcript:?}"
    );
    assert_eq!(EventLog::new(Box::new(files), None).from_seq(1).len(), 8);
}

#[test]
fn twenty_thousand_events_replay_from_several_sequences() {
    let files = MemoryFiles::new();
    let mut log = EventLog::new(Box::new(files.clone()), None);
    let mut expected = Vec::new();
    for index in 0..20_000 {
        let seq = log.append(SessionEvent::Post {
            text: format!("line {index}"),
            card: None,
        });
        assert_eq!(seq, index + 1);
        expected.push(seq);
    }
    assert_eq!(log.first_seq(), 1);
    assert_eq!(log.last_seq(), 20_000);
    assert!(log.bytes() > 0);

    for from in [1, 2, 1999, 2000, 2001, 9_999, 19_999, 20_000, 20_001] {
        let records = log.from_seq(from);
        let wanted = expected
            .iter()
            .copied()
            .skip_while(|seq| *seq < from)
            .collect::<Vec<_>>();
        let got = records.iter().map(|record| record.seq).collect::<Vec<_>>();
        assert_eq!(got, wanted, "reading from {from}");
        for record in &records {
            let index = record.seq - 1;
            assert_eq!(
                record.event,
                SessionEvent::Post {
                    text: format!("line {index}"),
                    card: None,
                }
            );
        }
    }

    assert_eq!(log.from_seq(20_001).len(), 0);
}

#[test]
fn segments_rotate_at_the_size_bound() {
    let files = MemoryFiles::new();
    let mut log = EventLog::new(Box::new(files.clone()), None);
    for _ in 0..20_000 {
        log.append(SessionEvent::Post {
            text: "a line long enough to fill segments eventually".to_owned(),
            card: None,
        });
    }
    let names = segment_names(&files);
    assert!(names.len() > 1, "the log should have more than one segment");
    for name in &names {
        let bytes = files.get(name).expect("a listed segment exists");
        assert!(
            bytes.len() as u64 <= SEGMENT_BYTES,
            "{name} exceeds the bound"
        );
        let leading = name
            .strip_prefix(SEGMENT_PREFIX)
            .and_then(|rest| rest.strip_suffix(SEGMENT_SUFFIX))
            .expect("a segment name");
        assert!(leading.parse::<u64>().is_ok());
    }
    let first = names.first().expect("at least one segment");
    assert_eq!(first, &segment_name(1));

    let first_bytes = files.get(first).expect("the first segment").len() as u64;
    assert!(first_bytes <= SEGMENT_BYTES);
    assert!(
        first_bytes + 512 >= SEGMENT_BYTES,
        "the first segment fills close to the bound before rotating"
    );

    let records = log.from_seq(1);
    let got: Vec<u64> = records.iter().map(|record| record.seq).collect();
    assert_eq!(got, (1..=20_000).collect::<Vec<_>>());
    for name in &names[1..] {
        let start = name
            .strip_prefix(SEGMENT_PREFIX)
            .and_then(|rest| rest.strip_suffix(SEGMENT_SUFFIX))
            .expect("a segment name")
            .parse::<u64>()
            .expect("a starting sequence");
        assert!(start > 1, "a later segment starts after the first");
    }
}

#[test]
fn a_corrupt_line_is_skipped_and_its_neighbours_survive() {
    let files = MemoryFiles::new();
    for seq in 1..=5 {
        let record = EventRecord {
            seq,
            at: 1_000 + i64::try_from(seq).expect("a small sequence"),
            event: SessionEvent::Thinking {
                text: format!("thought {seq}"),
            },
        };
        let payload = serde_json::to_string(&record).expect("a record serializes");
        let line = format!("{} {} {payload}\n", payload.len(), checksum_for(&payload));
        files
            .append(&segment_name(1), line.as_bytes())
            .expect("write");
    }
    files.set(META_FILENAME, br#"{"firstSeq":1,"lastSeq":5,"bytes":0}"#);

    let lines = {
        let bytes = files.get(&segment_name(1)).expect("segment exists");
        String::from_utf8(bytes).expect("segment is text")
    };
    let mut corrupted = lines.lines().map(str::to_owned).collect::<Vec<_>>();
    let victim = corrupted[2]
        .splitn(3, ' ')
        .map(str::to_owned)
        .collect::<Vec<_>>();
    let damaged = format!(
        "{} {} {}",
        victim[0],
        checksum_for("tampered") + 1,
        victim[2]
    );
    corrupted[2] = damaged;
    files.set(&segment_name(1), corrupted.join("\n").as_bytes());

    let log = EventLog::new(Box::new(files), None);
    let records = log.from_seq(1);
    let kept: Vec<u64> = records.iter().map(|record| record.seq).collect();
    assert_eq!(kept, vec![1, 2, 4, 5]);
}

#[test]
fn replay_is_not_bound_by_the_transcript_cap() {
    let files = MemoryFiles::new();
    let mut log = EventLog::new(Box::new(files), None);
    for index in 0..(MAX_REPLAYED + 500) {
        log.append(SessionEvent::Post {
            text: format!("later {index}"),
            card: None,
        });
    }
    let records = log.from_seq(1);
    assert_eq!(records.len(), MAX_REPLAYED + 500);
    assert_eq!(
        u64::try_from(records.len()).expect("a small count"),
        records.last().expect("a last record").seq
    );
}

#[test]
fn reopening_the_log_continues_the_sequence() {
    let files = MemoryFiles::new();
    let first = {
        let mut log = EventLog::new(Box::new(files.clone()), None);
        for index in 0..10 {
            log.append(SessionEvent::Thinking {
                text: format!("first {index}"),
            });
        }
        log.last_seq()
    };
    let mut reopened = EventLog::new(Box::new(files), None);
    assert_eq!(reopened.last_seq(), first);
    assert_eq!(
        reopened.append(SessionEvent::Thinking {
            text: "after reopen".to_owned(),
        }),
        first + 1
    );
    assert_eq!(reopened.from_seq(first + 1).len(), 1);
}

fn segment_names(files: &MemoryFiles) -> Vec<String> {
    let mut names = files
        .list()
        .expect("list")
        .into_iter()
        .filter(|name| name.starts_with(SEGMENT_PREFIX) && name.ends_with(SEGMENT_SUFFIX))
        .collect::<Vec<_>>();
    names.sort();
    names
}

fn checksum_for(text: &str) -> u64 {
    text.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3)
    })
}

#[test]
fn transcript_bytes_are_untouched_by_the_log() {
    let root = tempfile::tempdir().expect("a temporary directory");
    let path = root.path().join("transcript.jsonl");
    let transcript = Transcript::new(path.clone(), None);
    transcript.append_at(
        &SessionEvent::Post {
            text: "kept verbatim".to_owned(),
            card: None,
        },
        Some(3),
        1_234,
    );
    let bytes = std::fs::read(&path).expect("the transcript");
    assert!(String::from_utf8_lossy(&bytes).contains("kept verbatim"));
    assert!(!String::from_utf8_lossy(&bytes).contains("seq"));
}
