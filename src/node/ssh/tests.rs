//! Tests for the pinned `ssh` link, driven by a fake process runner.

use std::collections::BTreeMap;
use std::io::{BufReader, Cursor};
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use super::{
    Clock, HeadIdentity, IdentityError, MAX_ATTEMPTS, Process, RETRY_DELAY, Sleep, Spawn, SshError,
    SshRunner, SshSession, Streams, ssh_argv,
};
use crate::config::schema::{LimitsConfig, NodeConfig};
use crate::log::{LogFields, Logger};
use crate::node::protocol::{FRAME_VERSION, Frame, Limits, Spec};

/// The limits a fixture node advertises. Placement reads them, not the link.
fn limits() -> LimitsConfig {
    LimitsConfig {
        max_concurrent_turns: 1,
        max_live_sessions: 1,
        max_queue_length: 1,
        max_queue_wait_ms: 1_000,
        allowed_attachment_hosts: Vec::new(),
    }
}

fn node() -> NodeConfig {
    NodeConfig {
        name: "build-1".to_owned(),
        address: "ssh://node.example".to_owned(),
        key: "/state/head/id_ed25519".to_owned(),
        limits: limits(),
    }
}

fn silent() -> Logger {
    Logger::new(LogFields::new(), Arc::new(|_level, _line| {}))
}

/// What the fake process has been handed on its standard input.
type Written = Arc<Mutex<Vec<u8>>>;

/// A writer that appends to a shared buffer instead of a pipe.
struct RecordingStdin(Written);

impl std::io::Write for RecordingStdin {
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

/// A process with in-memory pipes, so no test starts `ssh`.
struct FakeProcess {
    streams: Streams,
    code: Option<i32>,
    written: Written,
}

impl Process for FakeProcess {
    fn stdin(&mut self) -> &mut dyn std::io::Write {
        &mut *self.streams.stdin
    }

    fn stdout(&mut self) -> &mut dyn std::io::BufRead {
        &mut *self.streams.stdout
    }

    fn stderr(&mut self) -> &mut dyn std::io::BufRead {
        &mut *self.streams.stderr
    }

    fn wait(&mut self) -> std::io::Result<Option<i32>> {
        Ok(self.code)
    }
}

impl FakeProcess {
    /// A process that answers with the given frames and diagnostics.
    fn new(frames: &[Frame], stderr: &str) -> (Self, Written) {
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
        let written = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&written);
        let process = Self {
            streams: Streams {
                stdin: Box::new(RecordingStdin(sink)),
                stdout: Box::new(BufReader::new(Cursor::new(input))),
                stderr: Box::new(BufReader::new(Cursor::new(stderr.to_owned()))),
            },
            code: Some(0),
            written: Arc::clone(&written),
        };
        (process, written)
    }
}

/// A runner that fails a fixed number of starts before succeeding.
fn scripted_spawn(failures: usize, calls: Arc<Mutex<Vec<Vec<String>>>>) -> Spawn {
    Arc::new(move |argv| {
        let mut taken = calls.lock().expect("the call lock");
        taken.push(argv.to_vec());
        if taken.len() <= failures {
            return Err(std::io::Error::other("connection refused"));
        }
        Ok(Box::new(FakeProcess::new(&[], "").0))
    })
}

/// A runner that records the delays it was asked to make, without waiting.
fn recording_sleep(delays: Arc<Mutex<Vec<Duration>>>) -> Sleep {
    Arc::new(move |delay| delays.lock().expect("the delay lock").push(delay))
}

/// A clock that advances one second each time it is read.
fn advancing_clock(millis: Arc<AtomicU64>) -> Clock {
    Arc::new(move || millis.fetch_add(1_000, Ordering::SeqCst).cast_signed())
}

fn runner(spawn: Spawn, sleep: Sleep, clock: Clock) -> SshRunner {
    SshRunner::with_seams(
        node(),
        "/state",
        HeadIdentity::new("SHA256:head-key"),
        silent(),
        spawn,
        sleep,
        clock,
    )
    .expect("a valid node")
}

#[test]
fn the_argv_pins_one_ssh_channel_and_no_forwarding() {
    let argv = ssh_argv(&node(), "/state").expect("an argv");
    assert_eq!(
        argv,
        [
            "ssh",
            "-T",
            "-o",
            "BatchMode=yes",
            "-o",
            "ForwardAgent=no",
            "-o",
            "PermitLocalCommand=no",
            "-o",
            "ClearAllForwardings=yes",
            "-o",
            "ServerAliveInterval=15",
            "-o",
            "ServerAliveCountMax=3",
            "-i",
            "/state/head/id_ed25519",
            "-o",
            "UserKnownHostsFile=/state/known_hosts",
            "node.example",
            "errand",
            "node",
            "stdio",
        ]
    );
}

#[test]
fn no_forbidden_option_appears_in_the_argv() {
    let argv = ssh_argv(&node(), "/state").expect("an argv");
    let said = argv.join(" ");
    for forbidden in [
        "ControlMaster",
        "ControlPath",
        "ControlPersist",
        "-L",
        "-R",
        "-D",
        "LocalForward",
        "RemoteForward",
        "DynamicForward",
        "ExitOnForwardFailure",
        "AllowTcpForwarding=yes",
        "-N",
        "-n",
    ] {
        assert!(
            !said.contains(forbidden),
            "the link asked ssh for {forbidden}: {said}"
        );
    }
}

#[test]
fn the_uri_spelling_is_stripped_from_the_destination() {
    let mut named = node();
    named.address = "ssh://node.example/".to_owned();
    let argv = ssh_argv(&named, "/state").expect("an argv");
    assert_eq!(argv[18], "node.example");
    assert!(!argv[18].contains("ssh://"));
}

#[test]
fn an_empty_address_is_refused() {
    let mut named = node();
    named.address = "ssh://".to_owned();
    assert!(ssh_argv(&named, "/state").is_err());
}

#[test]
fn the_head_announces_its_fingerprint_as_the_first_frame() {
    let identity = HeadIdentity::new("SHA256:head-key");
    let (process, written) = FakeProcess::new(&[], "");
    let mut session = SshSession::new(process, identity, "build-1".to_owned(), silent());
    session.announce_head().expect("the first frame is written");

    let bytes = written.lock().expect("the written lock").clone();
    let frame: Frame =
        serde_json::from_str(std::str::from_utf8(&bytes).expect("UTF-8").trim()).expect("a frame");
    assert_eq!(
        frame,
        Frame::Hello {
            version: FRAME_VERSION,
            nonce: "SHA256:head-key".to_owned(),
            applied_seq: BTreeMap::new(),
        }
    );
}

#[test]
fn a_wrong_head_fingerprint_is_refused_before_any_session_frame() {
    let identity = HeadIdentity::new("SHA256:head-key");
    let forged = Frame::Hello {
        version: FRAME_VERSION,
        nonce: "SHA256:impostor".to_owned(),
        applied_seq: BTreeMap::new(),
    };
    let (process, written) = FakeProcess::new(&[forged], "");
    let mut session = SshSession::new(process, identity, "build-1".to_owned(), silent());

    let error = session.accept_head().expect_err("the impostor is refused");
    match error {
        SshError::Identity(IdentityError::Mismatch { expected, found }) => {
            assert_eq!(expected, "SHA256:head-key");
            assert_eq!(found, "SHA256:impostor");
        }
        other => panic!("the fingerprint was not checked: {other}"),
    }
    assert!(
        session
            .write_frame(&Frame::Shutdown {
                version: FRAME_VERSION
            })
            .is_err(),
        "a session frame escaped after a refused fingerprint"
    );
    assert!(
        written.lock().expect("the written lock").is_empty(),
        "a frame was sent to an unverified head"
    );
}

#[test]
fn a_first_frame_that_is_not_hello_is_refused() {
    let identity = HeadIdentity::new("SHA256:head-key");
    let start = Frame::Start {
        version: FRAME_VERSION,
        thread_id: "thread".to_owned(),
        spec: Spec {
            project: "p".to_owned(),
            model: "m".to_owned(),
            provider: "provider".to_owned(),
            initial_prompt: "hello".to_owned(),
        },
    };
    let (process, _) = FakeProcess::new(&[start], "");
    let mut session = SshSession::new(process, identity, "build-1".to_owned(), silent());
    let error = session.accept_head().expect_err("a Start is not a Hello");
    assert!(
        matches!(error, SshError::Identity(IdentityError::NotHello)),
        "{error}"
    );
}

#[test]
fn a_first_frame_with_the_wrong_version_is_refused() {
    let identity = HeadIdentity::new("SHA256:head-key");
    let hello = Frame::Hello {
        version: FRAME_VERSION + 1,
        nonce: "SHA256:head-key".to_owned(),
        applied_seq: BTreeMap::new(),
    };
    let (process, _) = FakeProcess::new(&[hello], "");
    let mut session = SshSession::new(process, identity, "build-1".to_owned(), silent());
    let error = session.accept_head().expect_err("a new version is refused");
    assert!(
        matches!(
            error,
            SshError::Identity(IdentityError::Version(version)) if version == FRAME_VERSION + 1
        ),
        "{error}"
    );
}

#[test]
fn a_matching_head_is_accepted_before_frames_flow() {
    let identity = HeadIdentity::new("SHA256:head-key");
    let heartbeat = Frame::Heartbeat {
        version: FRAME_VERSION,
        node: "node-1".to_owned(),
        sessions: 1,
        queue: 0,
        bytes_behind: 0,
        chat_429: 0,
        provider_429: 0,
        identify_count: 0,
        poll_count: 0,
        not_modified_count: 0,
        limits: Limits {
            max_concurrent_turns: 1,
            max_live_sessions: 1,
            max_queue_length: 1,
        },
    };
    let (process, written) = FakeProcess::new(
        &[
            Frame::Hello {
                version: FRAME_VERSION,
                nonce: "SHA256:head-key".to_owned(),
                applied_seq: BTreeMap::new(),
            },
            heartbeat.clone(),
        ],
        "",
    );
    let mut session = SshSession::new(process, identity, "build-1".to_owned(), silent());
    session.accept_head().expect("the pinned head is accepted");
    assert_eq!(session.read_frame().expect("a frame follows"), heartbeat);
    session
        .write_frame(&Frame::Shutdown {
            version: FRAME_VERSION,
        })
        .expect("a session can now start");
    assert!(
        !written.lock().expect("the written lock").is_empty(),
        "the frame was not written"
    );
}

#[test]
fn child_stderr_reaches_the_logger_and_not_the_frame_stream() {
    let lines = Arc::new(Mutex::new(Vec::new()));
    let kept = Arc::clone(&lines);
    let log = Logger::new(
        LogFields::new(),
        Arc::new(move |_level, line| {
            kept.lock().expect("the line lock").push(line.to_owned());
        }),
    );
    let (process, written) =
        FakeProcess::new(&[], "Warning: remote port forwarding failed\nsecond line\n");
    let mut session = SshSession::new(
        process,
        HeadIdentity::new("SHA256:head-key"),
        "build-1".to_owned(),
        log,
    );
    session.accept_head().expect_err("no Hello arrived");
    session.drain_stderr();
    let written_lines = lines.lock().expect("the line lock").clone();
    assert_eq!(written_lines.len(), 2, "{written_lines:?}");
    assert!(written_lines[0].contains("remote port forwarding failed"));
    assert!(written_lines[1].contains("second line"));
    assert!(
        written.lock().expect("the written lock").is_empty(),
        "a diagnostic became a frame"
    );
}

#[test]
fn the_reconnect_loop_tries_at_most_three_times_and_records_delays() {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let delays = Arc::new(Mutex::new(Vec::new()));
    let clock_millis = Arc::new(AtomicU64::new(0));
    let runner = runner(
        scripted_spawn(usize::MAX, Arc::clone(&calls)),
        recording_sleep(Arc::clone(&delays)),
        advancing_clock(clock_millis),
    );

    let Err(error) = runner.open() else {
        panic!("every start failed");
    };
    assert_eq!(
        error.to_string(),
        format!("ssh to build-1 failed after {MAX_ATTEMPTS} attempts: connection refused")
    );
    assert_eq!(
        calls.lock().expect("the call lock").len(),
        MAX_ATTEMPTS as usize
    );
    assert_eq!(
        *delays.lock().expect("the delay lock"),
        vec![RETRY_DELAY; MAX_ATTEMPTS as usize - 1]
    );
}

#[test]
fn a_later_start_succeeds_inside_the_bound() {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let delays = Arc::new(Mutex::new(Vec::new()));
    let clock_millis = Arc::new(AtomicU64::new(0));
    let runner = runner(
        scripted_spawn(2, Arc::clone(&calls)),
        recording_sleep(Arc::clone(&delays)),
        advancing_clock(clock_millis),
    );

    let mut session = runner.open().expect("the third attempt starts");
    assert_eq!(session.wait().expect("a wait"), Some(0));
    assert_eq!(calls.lock().expect("the call lock").len(), 3);
    assert_eq!(
        *delays.lock().expect("the delay lock"),
        vec![RETRY_DELAY; 2]
    );
}

#[test]
fn every_attempt_uses_the_same_pinned_argv() {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let clock_millis = Arc::new(AtomicU64::new(0));
    let runner = runner(
        scripted_spawn(2, Arc::clone(&calls)),
        recording_sleep(Arc::new(Mutex::new(Vec::new()))),
        advancing_clock(clock_millis),
    );

    let _session = runner.open().expect("a later attempt starts");
    let taken = calls.lock().expect("the call lock");
    assert_eq!(taken.len(), 3);
    for argv in taken.iter() {
        assert_eq!(argv, runner.argv());
    }
}

#[test]
fn an_ended_frame_stream_is_reported_instead_of_reading_a_frame() {
    let hello = Frame::Hello {
        version: FRAME_VERSION,
        nonce: "SHA256:head-key".to_owned(),
        applied_seq: BTreeMap::new(),
    };
    let (process, _) = FakeProcess::new(&[hello], "");
    let mut session = SshSession::new(
        process,
        HeadIdentity::new("SHA256:head-key"),
        "build-1".to_owned(),
        silent(),
    );
    session.accept_head().expect("the first frame is a Hello");
    assert!(
        matches!(
            session.read_frame(),
            Err(SshError::Io { .. } | SshError::Identity(_))
        ),
        "the stream ending is reported rather than read as a frame"
    );
}
