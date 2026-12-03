use std::future::Future;
use std::io::{self, ErrorKind};
use std::path::Path;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use crate::log::{LogFields, Logger};
use crate::session::event::{
    EndReason, NoticeLevel, REFUSAL, ReactionOutcome, SessionEvent, SessionUsage,
};
use crate::session::event_log::{
    DEFAULT_SESSION_CAP_BYTES, EventLog, EventRecord, FORMAT_VERSION, Files, GAPS_FILENAME,
    LEGACY_FORMAT_VERSION, META_FILENAME, MemoryFiles, RECORDED_WITHDRAW_KIND, Recorded,
    ReplayQueue, SEGMENT_BYTES, SEGMENT_PREFIX, SEGMENT_SUFFIX, Seq, TEST_CAP_BYTES, segment_name,
};
use crate::session::record::{record_dir, withdraw_from_record};
use crate::session::transcript::{MAX_REPLAYED, TRANSCRIPT_FILENAME, Transcript};
use crate::session::views::{Recorder, SessionView, ViewError, ViewFanOut, WITHDRAWN_NOTE};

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
        assert_eq!(record.event().expect("an event"), &events[index]);
    }
    let calls = records
        .iter()
        .map(|record| {
            serde_json::to_value(record.event().expect("an event")).unwrap()["call"]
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
        assert_eq!(record.event().expect("an event"), &events[index]);
    }
    assert_eq!(
        serde_json::to_value(records[2].event().expect("an event")).unwrap()["call"],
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
                record.event().expect("an event"),
                &SessionEvent::Post {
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
            entry: Recorded::Event {
                event: SessionEvent::Thinking {
                    text: format!("thought {seq}"),
                },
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
fn a_torn_one_token_line_is_skipped_without_panicking() {
    let files = MemoryFiles::new();
    let mut log = EventLog::new(Box::new(files.clone()), None);
    log.append(SessionEvent::Post {
        text: "kept".to_owned(),
        card: None,
    });
    let original = String::from_utf8(files.read(&segment_name(1)).expect("the segment exists"))
        .expect("the segment is text");
    let with_torn = format!("2\n{original}");
    files.set(&segment_name(1), with_torn.as_bytes());
    let records = EventLog::new(Box::new(files), None).from_seq(1);
    assert_eq!(records.len(), 1);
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

/// A filesystem that refuses a named write, for the gap-before-eviction test.
#[derive(Clone)]
struct RefusingAppend {
    inner: MemoryFiles,
    refused: String,
}

impl Files for RefusingAppend {
    fn write(&self, name: &str, bytes: &[u8]) -> io::Result<()> {
        self.inner.write(name, bytes)
    }

    fn append(&self, name: &str, bytes: &[u8]) -> io::Result<()> {
        if name == self.refused {
            return Err(io::Error::new(ErrorKind::PermissionDenied, name));
        }
        self.inner.append(name, bytes)
    }

    fn read(&self, name: &str) -> io::Result<Vec<u8>> {
        self.inner.read(name)
    }

    fn remove(&self, name: &str) -> io::Result<()> {
        self.inner.remove(name)
    }

    fn rename(&self, from: &str, to: &str) -> io::Result<()> {
        self.inner.rename(from, to)
    }

    fn list(&self) -> io::Result<Vec<String>> {
        self.inner.list()
    }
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

/// A capped log drops whole oldest segments and writes a gap covering their
/// sequence range before they go. The newest segment is never evicted, so the
/// sequence handed out next has somewhere to land.
#[test]
fn a_capped_log_evicts_old_segments_and_writes_a_gap() {
    let files = MemoryFiles::new();
    let mut log = EventLog::with_cap(Box::new(files.clone()), None, 1);
    for index in 0..12 {
        log.append(SessionEvent::Post {
            text: format!("line {index}") + &"x".repeat(100_000),
            card: None,
        });
    }
    let evicted = log.first_seq();
    assert!(evicted > 1, "old segments were evicted");
    assert_eq!(log.last_seq(), 12, "the sequence keeps rising");
    assert!(!segment_names(&files).contains(&segment_name(1)));

    let gaps = log.gaps_from(1);
    assert_eq!(gaps.first().expect("a gap").from_seq, 1);
    assert_eq!(
        gaps.first().expect("a gap").summary,
        "the session log exceeded its byte cap"
    );
    assert_eq!(gaps.first().expect("a gap").to_seq, evicted - 1);
    assert_eq!(log.first_seq(), evicted);
    let on_disk: u64 = segment_names(&files)
        .iter()
        .map(|name| files.get(name).expect("a segment").len() as u64)
        .sum();
    assert_eq!(log.bytes(), on_disk);
    assert_eq!(
        log.from_seq(1).len(),
        usize::try_from(13 - evicted).expect("a small count")
    );
}

/// A gap lives in its own file, which is never removed with the segments it
/// describes.
#[test]
fn a_gap_is_not_evicted_with_the_events_it_covers() {
    let files = MemoryFiles::new();
    let mut log = EventLog::with_cap(Box::new(files.clone()), None, TEST_CAP_BYTES);
    for index in 0..12 {
        log.append(SessionEvent::Thinking {
            text: format!("thought {index}") + &"x".repeat(100_000),
        });
    }
    for index in 0..12 {
        log.append(SessionEvent::Thinking {
            text: format!("later {index}") + &"y".repeat(100_000),
        });
    }
    let gaps = log.gaps_from(1);
    let first = gaps.first().expect("a cap gap");
    assert_eq!(first.from_seq, 1);
    assert_eq!(first.summary, "the session log exceeded its byte cap");
    let written = files.get(GAPS_FILENAME).expect("the gaps file");
    assert!(
        String::from_utf8_lossy(&written)
            .contains(&serde_json::to_string(first).expect("a gap serializes"))
    );
    assert!(!segment_names(&files).contains(&segment_name(1)));
    assert!(log.first_seq() > 1);
}

#[test]
fn gaps_from_starts_at_a_sequence_and_keeps_a_gap_that_covers_it() {
    let files = MemoryFiles::new();
    let mut log = EventLog::with_cap(Box::new(files.clone()), None, TEST_CAP_BYTES);
    for index in 0..24 {
        log.append(SessionEvent::Thinking {
            text: format!("thought {index}") + &"x".repeat(100_000),
        });
    }
    let all = log.gaps_from(1);
    assert!(!all.is_empty(), "a capped log reports its gap");
    let last = all.last().expect("a last gap");
    assert!(!log.gaps_from(last.to_seq + 1).contains(last));
    assert!(log.gaps_from(last.to_seq).contains(last));
    assert_eq!(DEFAULT_SESSION_CAP_BYTES, 16 * 1024 * 1024);
}

#[test]
fn gaps_survive_later_rotations() {
    let files = MemoryFiles::new();
    let mut log = EventLog::with_cap(Box::new(files.clone()), None, TEST_CAP_BYTES);
    for index in 0..24 {
        log.append(SessionEvent::Thinking {
            text: format!("thought {index}") + &"x".repeat(100_000),
        });
    }
    let before = log.gaps_from(1);
    let count = before.len();
    assert!(count > 0);

    for index in 0..12 {
        log.append(SessionEvent::Thinking {
            text: format!("later {index}") + &"y".repeat(100_000),
        });
    }
    let after = log.gaps_from(1);
    assert!(after.len() > count);
    for gap in &before {
        assert!(
            after.contains(gap),
            "a gap vanished after rotation: {gap:?}"
        );
    }
    let reopened = EventLog::with_cap(Box::new(files), None, TEST_CAP_BYTES);
    assert_eq!(reopened.gaps_from(1), after);
    assert_eq!(reopened.gaps_from(1).first(), before.first());
}

#[test]
fn a_restart_gap_reports_events_lost_before_the_meta_was_written() {
    let files = MemoryFiles::new();
    {
        let mut log = EventLog::new(Box::new(files.clone()), None);
        for index in 0..5 {
            log.append(SessionEvent::Thinking {
                text: format!("thought {index}"),
            });
        }
    }
    files
        .remove(&segment_name(1))
        .expect("the first segment is gone");
    files.set(META_FILENAME, br#"{"firstSeq":1,"lastSeq":5,"bytes":0}"#);

    let mut log = EventLog::new(Box::new(files), None);
    let gaps = log.gaps_from(1);
    assert_eq!(gaps.len(), 1, "{gaps:?}");
    assert_eq!(gaps[0].from_seq, 1);
    assert_eq!(gaps[0].to_seq, 5);
    assert!(gaps[0].summary.contains("restart"));
    assert_eq!(log.first_seq(), 6);
    assert_eq!(log.append(SessionEvent::Busy { busy: true }), 6);
    assert_eq!(log.gaps_from(1).len(), 1, "the restart gap is not repeated");
}

/// A withdrawal blanks a line in place in the transcript. It writes no gap,
/// and it never makes a later line disappear from the log.
#[test]
fn a_gap_never_replaces_a_withdrawn_line() {
    let root = tempfile::tempdir().expect("a temporary directory");
    let state = root.path().join("a-session");
    let directory = record_dir(state.to_str().expect("a path"));
    std::fs::create_dir_all(&directory).expect("the record directory");
    let transcript = Path::new(&directory).join(TRANSCRIPT_FILENAME);
    std::fs::write(
        &transcript,
        [
            serde_json::json!({
                "at": 1,
                "entry": {
                    "call": "prompt",
                    "author": "amelia",
                    "text": "please withdraw this",
                    "id": "m-7",
                    "withdrawn": false,
                },
            })
            .to_string(),
            serde_json::json!({
                "at": 2,
                "entry": { "call": "post", "text": "still here" },
            })
            .to_string(),
        ]
        .join("\n"),
    )
    .expect("the transcript");

    let files = MemoryFiles::new();
    let mut log = EventLog::with_cap(Box::new(files.clone()), None, TEST_CAP_BYTES);
    log.append(SessionEvent::Prompt {
        author: "amelia".to_owned(),
        text: "please withdraw this".to_owned(),
        id: Some("m-7".to_owned()),
        withdrawn: false,
        from_interface: false,
    });
    for index in 0..24 {
        log.append(SessionEvent::Thinking {
            text: format!("thought {index}") + &"z".repeat(100_000),
        });
    }
    log.append(SessionEvent::Post {
        text: "still here".to_owned(),
        card: None,
    });
    let gaps_before = log.gaps_from(1);
    assert!(!gaps_before.is_empty());

    let state = state.to_str().expect("a path").to_owned();
    let withdrawn = log
        .withdraw("m-7", || withdraw_from_record(&state, "m-7"))
        .expect("the withdrawal is written");
    assert_eq!(withdrawn.as_deref(), Some("please withdraw this"));
    let text = std::fs::read_to_string(&transcript).expect("the transcript");
    assert!(text.contains(r#""withdrawn":true"#));
    assert!(text.contains("still here"));

    assert_eq!(log.gaps_from(1), gaps_before, "withdrawal writes no gap");
    assert!(
        log.from_seq(1).iter().any(|record| matches!(
            record.event(),
            Some(SessionEvent::Post { text, .. }) if text == "still here"
        )),
        "a later line is still in the log"
    );
    assert!(!files.get(GAPS_FILENAME).expect("the gaps file").is_empty());
}

/// The gap is written first. If it cannot be written, the covered segment is
/// left alone rather than becoming a hole nobody can explain.
#[test]
fn a_segment_is_not_evicted_before_its_gap_is_written() {
    let files = MemoryFiles::new();
    let mut log = EventLog::with_cap(Box::new(files.clone()), None, TEST_CAP_BYTES);
    for index in 0..24 {
        log.append(SessionEvent::Thinking {
            text: format!("thought {index}") + &"x".repeat(100_000),
        });
    }
    let before = segment_names(&files);
    assert!(before.len() > 1);

    let files = RefusingAppend {
        inner: MemoryFiles::new(),
        refused: GAPS_FILENAME.to_owned(),
    };
    let mut log = EventLog::with_cap(Box::new(files.clone()), None, TEST_CAP_BYTES);
    for index in 0..24 {
        log.append(SessionEvent::Thinking {
            text: format!("thought {index}") + &"x".repeat(100_000),
        });
    }
    assert_eq!(segment_names(&files.inner), before);
    assert!(files.inner.get(GAPS_FILENAME).is_none());
}

/// An event that cannot be written uses up its sequence. The next event
/// takes a new one, so a sequence is never both a gap and a record, and the
/// meta on disk says the same after a reopen.
#[test]
fn a_failed_append_uses_up_its_sequence() {
    let files = RefusingAppend {
        inner: MemoryFiles::new(),
        refused: super::segment_name(1),
    };
    let mut log = EventLog::new(Box::new(files.clone()), None);

    let lost = log.append(SessionEvent::Thinking {
        text: "lost".to_owned(),
    });
    let refusing = RefusingAppend {
        inner: files.inner.clone(),
        refused: String::new(),
    };
    let mut log = EventLog::new(Box::new(refusing), None);
    let kept = log.append(SessionEvent::Thinking {
        text: "kept".to_owned(),
    });

    assert_eq!((lost, kept), (1, 2));
    let records = log.from_seq(1);
    assert_eq!(
        records.iter().map(|record| record.seq).collect::<Vec<_>>(),
        [2]
    );
    let gaps = log.gaps_from(1);
    assert_eq!(
        gaps.iter()
            .map(|gap| (gap.from_seq, gap.to_seq))
            .collect::<Vec<_>>(),
        [(1, 1)]
    );
}

/// A withdrawal is an entry in the log, carrying only the message id. The
/// transcript patch runs through the same call and its result comes back for
/// the caller to reconcile the agent's own copy.
#[test]
fn a_withdrawal_is_an_entry_in_the_log() {
    let files = MemoryFiles::new();
    let mut log = EventLog::new(Box::new(files.clone()), None);
    log.append(SessionEvent::Prompt {
        author: "amelia".to_owned(),
        text: "take this back".to_owned(),
        id: Some("m-9".to_owned()),
        withdrawn: false,
        from_interface: false,
    });
    let patches = std::sync::Arc::new(Mutex::new(Vec::new()));
    let seen = patches.clone();
    let said = log
        .withdraw("m-9", move || {
            seen.lock().unwrap().push("m-9".to_owned());
            Ok(Some("take this back".to_owned()))
        })
        .expect("the patch ran");
    assert_eq!(said.as_deref(), Some("take this back"));
    assert_eq!(*patches.lock().unwrap(), ["m-9".to_owned()]);
    log.append(SessionEvent::Post {
        text: "a later line".to_owned(),
        card: None,
    });

    let records = EventLog::new(Box::new(files.clone()), None).from_seq(1);
    let seqs = records.iter().map(|record| record.seq).collect::<Vec<_>>();
    assert_eq!(seqs, vec![1, 2, 3]);
    assert_eq!(
        records[1].entry,
        Recorded::Withdraw {
            message_id: "m-9".to_owned(),
        }
    );
    assert!(records[1].event().is_none());
    assert_eq!(
        records[2].event().expect("the later line"),
        &SessionEvent::Post {
            text: "a later line".to_owned(),
            card: None,
        }
    );
    let line = String::from_utf8(
        files
            .get(&segment_name(1))
            .expect("the segment holds all three entries"),
    )
    .expect("the segment is text");
    assert!(line.contains(RECORDED_WITHDRAW_KIND));
    assert!(line.contains("m-9"));
}

/// A filesystem that holds one append on a channel, so a writer can be kept
/// in the middle of recording an event while a withdrawal and a second append
/// are issued against the same owner.
#[derive(Clone)]
struct HeldWriter {
    inner: MemoryFiles,
    entered: std::sync::mpsc::Sender<()>,
    release: std::sync::Arc<Mutex<std::sync::mpsc::Receiver<()>>>,
    held: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl Files for HeldWriter {
    fn write(&self, name: &str, bytes: &[u8]) -> io::Result<()> {
        self.inner.write(name, bytes)
    }

    fn append(&self, name: &str, bytes: &[u8]) -> io::Result<()> {
        if name.starts_with(SEGMENT_PREFIX)
            && !self.held.swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            let _ = self.entered.send(());
            let receiver = self.release.lock().expect("the release lock");
            let _ = receiver.recv();
        }
        self.inner.append(name, bytes)
    }

    fn read(&self, name: &str) -> io::Result<Vec<u8>> {
        self.inner.read(name)
    }

    fn remove(&self, name: &str) -> io::Result<()> {
        self.inner.remove(name)
    }

    fn rename(&self, from: &str, to: &str) -> io::Result<()> {
        self.inner.rename(from, to)
    }

    fn list(&self) -> io::Result<Vec<String>> {
        self.inner.list()
    }
}

/// While a writer is held, neither a withdrawal nor a later append can get
/// through. Once it is released both finish, and the log holds the first
/// event, then the withdrawal and the later event in whichever order they
/// took the lock, since the waiting threads wake in no set order. Nothing is silently
/// missing, and a view attaching afterwards is shown the withdrawal marker
/// rather than the words that were taken back.
#[test]
fn a_held_writer_serializes_a_withdrawal_and_an_append() {
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let files = HeldWriter {
        inner: MemoryFiles::new(),
        entered: entered_tx,
        release: Arc::new(Mutex::new(release_rx)),
        held: Arc::new(std::sync::atomic::AtomicBool::new(false)),
    };
    let fan = Arc::new(
        ViewFanOut::with_recorder(silent(), 400, None)
            .with_event_log(EventLog::new(Box::new(files.clone()), None)),
    );

    let first_done = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let withdraw_done = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let later_done = Arc::new(std::sync::atomic::AtomicBool::new(false));

    let first_flag = first_done.clone();
    let first_fan = fan.clone();
    let first = std::thread::spawn(move || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("a runtime")
            .block_on(first_fan.send(prompt("m-held", "the words")));
        first_flag.store(true, std::sync::atomic::Ordering::SeqCst);
    });

    entered_rx
        .recv_timeout(std::time::Duration::from_secs(5))
        .expect("the first writer was held");

    let withdraw_flag = withdraw_done.clone();
    let withdraw_fan = fan.clone();
    let withdrawal = std::thread::spawn(move || {
        let said = withdraw_fan
            .withdraw("m-held", || Ok(Some("the words".to_owned())))
            .expect("the patch ran");
        withdraw_flag.store(true, std::sync::atomic::Ordering::SeqCst);
        said
    });

    let later_flag = later_done.clone();
    let later_fan = fan.clone();
    let later = std::thread::spawn(move || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("a runtime")
            .block_on(later_fan.send(SessionEvent::Post {
                text: "a later line".to_owned(),
                card: None,
            }));
        later_flag.store(true, std::sync::atomic::Ordering::SeqCst);
    });

    std::thread::sleep(std::time::Duration::from_millis(50));
    assert!(
        !withdraw_done.load(std::sync::atomic::Ordering::SeqCst),
        "the withdrawal waited for the log owner"
    );
    assert!(
        !later_done.load(std::sync::atomic::Ordering::SeqCst),
        "the append waited for the log owner"
    );

    let _ = release_tx.send(());
    first.join().expect("the first writer finished");
    assert_eq!(
        withdrawal
            .join()
            .expect("the withdrawal finished")
            .as_deref(),
        Some("the words")
    );
    later.join().expect("the later append finished");
    assert!(first_done.load(std::sync::atomic::Ordering::SeqCst));
    assert!(withdraw_done.load(std::sync::atomic::Ordering::SeqCst));
    assert!(later_done.load(std::sync::atomic::Ordering::SeqCst));

    assert_held_writer_result(&files.inner, &fan);
}

/// Checks that nothing went missing and that replay shows the marker instead
/// of the withdrawn words.
fn assert_held_writer_result(files: &MemoryFiles, fan: &Arc<ViewFanOut>) {
    let records = EventLog::new(Box::new(files.clone()), None).from_seq(1);
    let seqs = records.iter().map(|record| record.seq).collect::<Vec<_>>();
    assert_eq!(seqs, vec![1, 2, 3], "all three entries are in the log");
    let kinds = records
        .iter()
        .map(|record| match &record.entry {
            Recorded::Event { event } => match event {
                SessionEvent::Prompt { .. } => "prompt",
                SessionEvent::Post { .. } => "post",
                _ => "event",
            },
            Recorded::Withdraw { .. } => "withdraw",
        })
        .collect::<Vec<_>>();
    assert_eq!(kinds[0], "prompt");
    let mut waited = kinds[1..].to_vec();
    waited.sort_unstable();
    assert_eq!(waited, ["post", "withdraw"]);
    assert!(
        EventLog::new(Box::new(files.clone()), None)
            .gaps_from(1)
            .is_empty(),
        "nothing was lost to a gap"
    );

    let late = Arc::new(Texts(Mutex::new(Vec::new())));
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a runtime")
        .block_on(fan.clone().attach(late.clone()));
    let seen = late.0.lock().unwrap().clone();
    let words = seen
        .iter()
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>();
    assert_eq!(words.len(), 2, "the withdrawal is not replayed");
    assert_eq!(words[0], WITHDRAWN_NOTE);
    assert_eq!(words[1], "a later line");
    assert!(!seen.iter().any(|line| line.contains("the words")));
}

/// What a replaying view is shown, so a withdrawn line's words can be checked.
struct Texts(Mutex<Vec<String>>);

impl SessionView for Texts {
    fn observe<'a>(
        &'a self,
        event: &'a SessionEvent,
    ) -> Pin<Box<dyn Future<Output = Result<(), ViewError>> + Send + 'a>> {
        self.0.lock().unwrap().push(match event {
            SessionEvent::Prompt { text, .. }
            | SessionEvent::Aside { text, .. }
            | SessionEvent::Post { text, .. } => text.clone(),
            _ => String::new(),
        });
        Box::pin(async { Ok(()) })
    }
}

fn prompt(id: &str, text: &str) -> SessionEvent {
    SessionEvent::Prompt {
        author: "amelia".to_owned(),
        text: text.to_owned(),
        id: Some(id.to_owned()),
        withdrawn: false,
        from_interface: false,
    }
}

/// A reader starts at a sequence in the middle of the stream and returns
/// exactly the records from there, without walking transcripts the caps drop.
#[test]
fn reading_from_an_arbitrary_seq_returns_the_exact_records() {
    let files = MemoryFiles::new();
    let mut log = EventLog::new(Box::new(files.clone()), None);
    let events: Vec<SessionEvent> = (0..200)
        .map(|index| SessionEvent::Thinking {
            text: format!("thought {index}"),
        })
        .collect();
    for event in &events {
        log.append(event.clone());
    }

    let middle = Seq::new(137);
    let records = EventLog::new(Box::new(files), None).from(middle);
    let expected = &events[usize::try_from(middle.get() - 1).expect("a small seq")..];
    assert_eq!(records.len(), expected.len());
    for (offset, (record, event)) in records.iter().zip(expected).enumerate() {
        assert_eq!(
            record.seq,
            middle.get() + u64::try_from(offset).expect("a small offset")
        );
        assert_eq!(record.event().expect("an event"), event);
    }
    assert_eq!(records.first().expect("a first record").seq, 137);
    assert_eq!(records.last().expect("a last record").seq, 200);
}

/// New logs mark their format in the meta file, and that marker is visible
/// to a caller before any frames are read.
#[test]
fn metadata_carries_the_format_version() {
    let files = MemoryFiles::new();
    let mut log = EventLog::new(Box::new(files.clone()), None);
    log.append(SessionEvent::Busy { busy: true });

    assert_eq!(log.format(), FORMAT_VERSION);
    assert_eq!(EventLog::meta_format(&files as &dyn Files), FORMAT_VERSION);
    let meta = files.get(META_FILENAME).expect("the meta file");
    let json: serde_json::Value = serde_json::from_slice(&meta).expect("meta json");
    assert_eq!(json["format"], FORMAT_VERSION);
}

/// Meta files written before the marker existed are read as version one.
#[test]
fn a_meta_without_a_version_reads_as_the_legacy_format() {
    let files = MemoryFiles::new();
    files.set(META_FILENAME, br#"{"firstSeq":1,"lastSeq":3,"bytes":0}"#);
    assert_eq!(
        EventLog::meta_format(&files as &dyn Files),
        LEGACY_FORMAT_VERSION
    );
    let log = EventLog::new(Box::new(files), None);
    assert_eq!(log.format(), LEGACY_FORMAT_VERSION);
    assert_eq!(log.last_seq(), 3);
}

/// Gaps written now carry the format version, and a gap written without one
/// still reads as version one.
#[test]
fn gaps_carry_a_format_version_and_legacy_gaps_still_read() {
    let files = MemoryFiles::new();
    let mut log = EventLog::with_cap(Box::new(files.clone()), None, TEST_CAP_BYTES);
    for index in 0..24 {
        log.append(SessionEvent::Thinking {
            text: format!("thought {index}") + &"x".repeat(100_000),
        });
    }
    let gap = log.gaps_from(1).first().expect("a gap").clone();
    assert_eq!(gap.format, FORMAT_VERSION);

    let legacy: crate::session::event_log::Gap =
        serde_json::from_str(r#"{"fromSeq":1,"toSeq":5,"summary":"old"}"#).expect("a legacy gap");
    assert_eq!(legacy.format, LEGACY_FORMAT_VERSION);
    assert_eq!(legacy.from_seq, 1);
    assert_eq!(legacy.to_seq, 5);
}

/// A framed line written with the version marker is read, as is the older
/// three-field line from earlier logs.
#[test]
fn framed_records_read_with_and_without_a_version_marker() {
    let record = EventRecord {
        seq: 9,
        at: 7,
        entry: Recorded::Event {
            event: SessionEvent::Thinking {
                text: "marked".to_owned(),
            },
        },
    };
    let payload = serde_json::to_string(&record).expect("a record serializes");
    let files = MemoryFiles::new();
    let versioned = format!(
        "{} {} {} {}\n",
        FORMAT_VERSION,
        payload.len(),
        checksum_for(&payload),
        payload
    );
    let legacy = format!("{} {} {}\n", payload.len(), checksum_for(&payload), payload);
    files.set(&segment_name(1), format!("{versioned}{legacy}").as_bytes());

    let log = EventLog::new(Box::new(files), None);
    let records = log.from_seq(1);
    assert_eq!(records.len(), 2);
    assert!(records.iter().all(|item| item == &record));
}

/// A small batch of replay records, so the fairness budget can be observed
/// without filling a log.
fn replay_records(count: u64) -> Vec<EventRecord> {
    (1..=count)
        .map(|seq| EventRecord {
            seq,
            at: 0,
            entry: Recorded::Event {
                event: SessionEvent::Thinking {
                    text: format!("record {seq}"),
                },
            },
        })
        .collect()
}

/// Replay never runs ahead of live events. With a budget of four, four live
/// events are needed before one replay record is released, and the credit is
/// spent on that one record.
#[test]
fn replay_advances_once_per_four_live_events() {
    let mut queue = ReplayQueue::new(4);
    queue.push_back(replay_records(8));
    assert_eq!(queue.budget(), 4);
    assert_eq!(queue.len(), 8);

    for _ in 0..3 {
        queue.observe_live();
        assert!(
            queue.next_replay().is_none(),
            "three live events are not a batch"
        );
    }
    queue.observe_live();
    let first = queue
        .next_replay()
        .expect("the fourth live event releases one");
    assert_eq!(first.seq, 1);
    assert!(queue.next_replay().is_none(), "the credit was spent");

    for _ in 0..4 {
        queue.observe_live();
    }
    let second = queue.next_replay().expect("a second batch releases one");
    assert_eq!(second.seq, 2);
    assert_eq!(queue.len(), 6);
}

/// Under a continuous stream of live events replay still advances. Each
/// batch of `budget` live events releases exactly one record, never more, so
/// replay cannot starve and cannot overtake new events.
#[test]
fn replay_keeps_advancing_under_continuous_live_events() {
    let budget = 4;
    let live_events = 80;
    let mut queue = ReplayQueue::new(budget);
    queue.push_back(replay_records(
        u64::try_from(live_events).expect("a small count"),
    ));

    let mut released = Vec::new();
    for _ in 0..live_events {
        queue.observe_live();
        if let Some(record) = queue.next_replay() {
            released.push(record.seq);
        }
    }

    let expected = (1..=20).collect::<Vec<u64>>();
    assert_eq!(
        released, expected,
        "one replay record per batch of live events"
    );
    assert_eq!(queue.len(), 60, "the remaining records are still queued");
}

/// A budget of zero would never spend a credit, so it reads as one and replay
/// advances after a single live event.
#[test]
fn a_zero_budget_still_releases_one_record_per_live_event() {
    let mut queue = ReplayQueue::new(0);
    assert_eq!(queue.budget(), 1);
    queue.push_back(replay_records(3));
    queue.observe_live();
    assert_eq!(queue.next_replay().map(|record| record.seq), Some(1));
    assert!(queue.next_replay().is_none());
}
