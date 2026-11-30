use crate::session::event::SessionEvent;
use crate::session::event_log::{
    EventLog, EventRecord, Files, META_FILENAME, MemoryFiles, SEGMENT_BYTES, SEGMENT_PREFIX,
    SEGMENT_SUFFIX, segment_name,
};
use crate::session::transcript::{MAX_REPLAYED, Transcript};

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
