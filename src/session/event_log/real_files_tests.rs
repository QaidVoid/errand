use crate::session::event::SessionEvent;
use crate::session::event_log::{EventLog, RealFiles};

#[test]
fn events_survive_a_real_filesystem_round_trip() {
    let root = tempfile::tempdir().expect("a temporary directory");
    let files = RealFiles::new(root.path());
    let mut log = EventLog::new(Box::new(files), None);
    for index in 0..250 {
        log.append(SessionEvent::Notice {
            text: format!("notice {index}"),
            level: crate::session::event::NoticeLevel::Started,
            card: None,
        });
    }
    assert_eq!(log.last_seq(), 250);

    let files = RealFiles::new(root.path());
    let reopened = EventLog::new(Box::new(files), None);
    let records = reopened.from_seq(248);
    let got: Vec<u64> = records.iter().map(|record| record.seq).collect();
    assert_eq!(got, vec![248, 249, 250]);
}
