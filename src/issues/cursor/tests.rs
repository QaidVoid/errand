//! Tests for the durable forge poll cursor.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde_json::Value;

use super::{CURSOR_FILENAME, Cursor, Filesystem, LOOKBACK_SECS, MAX_PROCESSED, disk, load, save};
use crate::log::{LogFields, LogLevel, Logger};

type Lines = Arc<Mutex<Vec<(LogLevel, String)>>>;

const NOW: &str = "2026-09-24T12:00:00Z";

fn now() -> jiff::Timestamp {
    NOW.parse().expect("a time")
}

fn log() -> (Lines, Logger) {
    let lines = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&lines);
    (
        lines,
        Logger::new(
            LogFields::new(),
            Arc::new(move |level, line| {
                sink.lock().unwrap().push((level, line.to_owned()));
            }),
        ),
    )
}

/// An in-memory filesystem that records what was written and how it was
/// reached, so no test needs a real file.
#[derive(Default)]
struct Memory {
    files: Mutex<BTreeMap<PathBuf, Vec<u8>>>,
    restricted: Mutex<Vec<PathBuf>>,
    renamed: Mutex<Vec<(PathBuf, PathBuf)>>,
    written: Mutex<Vec<PathBuf>>,
}

impl Filesystem for Memory {
    fn create_dir(&self, _path: &Path) -> Result<(), std::io::Error> {
        Ok(())
    }

    fn read(&self, path: &Path) -> Result<String, std::io::Error> {
        match self.files.lock().unwrap().get(path) {
            Some(bytes) => Ok(String::from_utf8_lossy(bytes).into_owned()),
            None => Err(std::io::Error::new(std::io::ErrorKind::NotFound, "absent")),
        }
    }

    fn write(&self, path: &Path, body: &[u8]) -> Result<(), std::io::Error> {
        self.written.lock().unwrap().push(path.to_path_buf());
        self.files
            .lock()
            .unwrap()
            .insert(path.to_path_buf(), body.to_vec());
        Ok(())
    }

    fn exists(&self, path: &Path) -> bool {
        self.files.lock().unwrap().contains_key(path)
    }

    fn rename(&self, from: &Path, to: &Path) -> Result<(), std::io::Error> {
        self.renamed
            .lock()
            .unwrap()
            .push((from.to_path_buf(), to.to_path_buf()));
        let bytes = self.files.lock().unwrap().remove(from).ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::NotFound, "temporary file absent")
        })?;
        self.files.lock().unwrap().insert(to.to_path_buf(), bytes);
        Ok(())
    }

    fn restrict(&self, path: &Path) -> Result<(), std::io::Error> {
        self.restricted.lock().unwrap().push(path.to_path_buf());
        Ok(())
    }
}

fn path() -> PathBuf {
    Path::new("/state").join(CURSOR_FILENAME)
}

#[test]
fn a_first_run_uses_the_bounded_lookback_not_now() {
    let fs = Memory::default();
    let (_lines, log) = log();
    let cursor = load(&fs, &path(), now(), &log);

    assert_eq!(
        cursor.since,
        now()
            .checked_sub(jiff::Span::new().seconds(LOOKBACK_SECS))
            .expect("a time before now")
    );
    assert_ne!(cursor.since, now());
    assert!(cursor.floors.is_empty());
    assert_eq!(cursor.etag, None);
    assert_eq!(cursor.last_modified, None);
    assert!(cursor.processed.is_empty());
}

#[test]
fn a_restart_resumes_the_window_and_the_validators() {
    let fs = Memory::default();
    let target = path();
    let mut first = Cursor::first(now());
    first.since = "2026-09-24T11:05:00Z".parse().expect("a time");
    first.floors.insert(
        "Acme/widgets#7".to_owned(),
        "2026-09-24T11:30:00Z".parse().expect("a time"),
    );
    first.etag = Some("\"v3\"".to_owned());
    first.last_modified = Some("Wed, 23 Sep 2026 12:00:00 GMT".to_owned());
    first.remember("github-comment:7");
    let (_first_lines, first_log) = log();
    save(&fs, &target, &first, &first_log);

    let (_lines, log) = log();
    let reopened = load(
        &fs,
        &target,
        "2026-09-25T09:00:00Z".parse().expect("a time"),
        &log,
    );

    assert_eq!(reopened, first);
    assert_eq!(
        reopened.since,
        "2026-09-24T11:05:00Z"
            .parse::<jiff::Timestamp>()
            .expect("a time")
    );
    assert_eq!(reopened.etag.as_deref(), Some("\"v3\""));
    assert_eq!(
        reopened.last_modified.as_deref(),
        Some("Wed, 23 Sep 2026 12:00:00 GMT")
    );
    assert_eq!(
        reopened.floors.get("Acme/widgets#7"),
        first.floors.get("Acme/widgets#7")
    );
    assert!(reopened.processed("github-comment:7"));
}

#[test]
fn the_cursor_is_bounded_and_written_by_rename() {
    let fs = Memory::default();
    let target = path();
    let temporary = PathBuf::from(format!("{}.tmp", target.to_string_lossy()));
    let mut cursor = Cursor::first(now());
    for index in 0..(MAX_PROCESSED + 3) {
        cursor.remember(format!("id-{index}"));
    }
    assert_eq!(cursor.processed.len(), MAX_PROCESSED);
    assert!(!cursor.processed("id-0"));
    assert!(!cursor.processed("id-2"));
    assert!(cursor.processed(&format!("id-{}", MAX_PROCESSED + 2)));
    cursor.remember("id-5");
    assert_eq!(cursor.processed.len(), MAX_PROCESSED);
    assert!(cursor.processed("id-5"));

    let (_lines, log) = log();
    save(&fs, &target, &cursor, &log);

    assert_eq!(*fs.written.lock().unwrap(), vec![temporary.clone()]);
    assert_eq!(*fs.restricted.lock().unwrap(), vec![temporary.clone()]);
    assert_eq!(
        *fs.renamed.lock().unwrap(),
        vec![(temporary.clone(), target.clone())]
    );
    assert!(!fs.exists(&temporary));
    let stored: Value =
        serde_json::from_slice(&fs.files.lock().unwrap()[&target]).expect("a JSON cursor");
    assert_eq!(stored["since"], "2026-09-23T12:00:00Z");
    assert_eq!(
        stored["processed"].as_array().expect("an array").len(),
        MAX_PROCESSED
    );
}

#[test]
fn an_unreadable_cursor_falls_back_to_the_lookback_and_says_so() {
    let fs = Memory::default();
    let target = path();
    fs.files
        .lock()
        .unwrap()
        .insert(target.clone(), b"{ not json".to_vec());
    let (lines, log) = log();

    let cursor = load(&fs, &target, now(), &log);

    assert_eq!(cursor.since, Cursor::first(now()).since);
    assert_eq!(lines.lock().unwrap().len(), 1);
    assert_eq!(lines.lock().unwrap()[0].0, LogLevel::Warn);
}

#[test]
fn a_failed_write_is_reported_and_leaves_no_temporary_cursor() {
    struct RefusesTemporary;
    impl Filesystem for RefusesTemporary {
        fn create_dir(&self, _path: &Path) -> Result<(), std::io::Error> {
            Ok(())
        }
        fn read(&self, _path: &Path) -> Result<String, std::io::Error> {
            Err(std::io::Error::new(std::io::ErrorKind::NotFound, "absent"))
        }
        fn write(&self, path: &Path, _body: &[u8]) -> Result<(), std::io::Error> {
            if path.to_string_lossy().ends_with(".tmp") {
                Err(std::io::Error::other("no space"))
            } else {
                Ok(())
            }
        }
        fn exists(&self, _path: &Path) -> bool {
            false
        }
        fn rename(&self, _from: &Path, _to: &Path) -> Result<(), std::io::Error> {
            Ok(())
        }
        fn restrict(&self, _path: &Path) -> Result<(), std::io::Error> {
            Ok(())
        }
    }

    let (lines, log) = log();
    save(&RefusesTemporary, &path(), &Cursor::first(now()), &log);

    assert_eq!(lines.lock().unwrap().len(), 1);
    assert_eq!(lines.lock().unwrap()[0].0, LogLevel::Error);
    assert!(
        lines.lock().unwrap()[0]
            .1
            .contains("cursor could not be written")
    );
}

#[test]
fn the_disk_adapter_writes_the_file_for_its_owner_only() {
    let root = tempfile::TempDir::with_prefix("errand-cursor-").expect("a temporary directory");
    let target = root.path().join("poll-cursor.json");
    let adapter = disk::Disk;
    let cursor = Cursor::first(now());

    save(&adapter, &target, &cursor, &log().1);
    let reopened = load(&adapter, &target, now(), &log().1);

    assert_eq!(reopened, cursor);
    let mut left: Vec<String> = std::fs::read_dir(root.path())
        .expect("readable")
        .map(|entry| {
            entry
                .expect("an entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    left.sort();
    assert_eq!(left, [CURSOR_FILENAME.to_owned()]);
    assert_eq!(reopened.etag, None, "no validator on a first run");

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&target)
            .expect("a file")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }
}
