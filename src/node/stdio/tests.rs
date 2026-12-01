//! Tests for the framed bridge over injected streams.

use std::io::BufReader;
use std::sync::{Arc, Mutex};

use super::{StdioLink, check_frame_stream, frame_logger};
use crate::log::{LogLevel, LogValue, Sink, fields, stderr_sink};
use crate::node::protocol::{FRAME_VERSION, Frame, LostReason};

/// The lines a sink has been handed, in order.
type Lines = Arc<Mutex<Vec<(LogLevel, String)>>>;

/// A logger sink that keeps every line it is handed.
fn collecting_sink() -> (Sink, Lines) {
    let lines = Arc::new(Mutex::new(Vec::new()));
    let kept = Arc::clone(&lines);
    let sink: Sink = Arc::new(move |level, line| {
        kept.lock()
            .expect("the line lock")
            .push((level, line.to_owned()));
    });
    (sink, lines)
}

/// The frame a start reply would carry on the link.
fn lost() -> Frame {
    Frame::NodeLost {
        version: FRAME_VERSION,
        reason: LostReason::Shutdown,
    }
}

#[test]
fn a_frame_round_trips_over_injected_streams() {
    let input = BufReader::new(&b""[..]);
    let mut link = StdioLink::new(input, Vec::new());
    let sent = lost();
    link.write_frame(&sent).expect("the frame is written");

    let bytes = link.writer.clone();
    let expected = format!(
        "{}\n",
        serde_json::to_string(&sent).expect("the frame serializes")
    );
    assert_eq!(bytes, expected.into_bytes());

    let mut reader = StdioLink::new(BufReader::new(bytes.as_slice()), Vec::new());
    assert_eq!(reader.read_frame().expect("the frame is read"), sent);
}

#[test]
fn blank_lines_are_skipped_before_the_next_frame() {
    let bytes = b"\n\n{\"type\":\"shutdown\",\"version\":1}\n";
    let mut link = StdioLink::new(BufReader::new(&bytes[..]), Vec::new());
    assert_eq!(
        link.read_frame().expect("the frame is read"),
        Frame::Shutdown {
            version: FRAME_VERSION
        }
    );
}

#[test]
fn an_empty_stream_reports_that_the_head_is_gone() {
    let mut link = StdioLink::new(BufReader::new(&b""[..]), Vec::new());
    let error = link.read_frame().expect_err("no frame is available");
    assert!(error.contains("ended"), "{error}");
}

#[test]
fn a_bad_line_is_reported_instead_of_becoming_a_frame() {
    let mut link = StdioLink::new(BufReader::new(&b"not json\n"[..]), Vec::new());
    assert!(link.read_frame().is_err());
}

#[test]
fn the_startup_check_accepts_a_stderr_logger_at_every_level() {
    let log = frame_logger(LogLevel::Wire, stderr_sink());
    check_frame_stream(LogLevel::Wire, &log).expect("every level goes to stderr");
}

#[test]
fn the_startup_check_refuses_a_logger_on_another_sink() {
    let (sink, _) = collecting_sink();
    let log = frame_logger(LogLevel::Wire, sink);
    let error = check_frame_stream(LogLevel::Wire, &log).expect_err("the sink is not stderr");
    assert!(error.contains("stderr"), "{error}");
}

#[test]
fn an_injected_log_line_never_appears_in_the_frame_stream() {
    let (sink, lines) = collecting_sink();
    let log = frame_logger(LogLevel::Wire, sink);
    let mut frames = Vec::new();
    let mut link = StdioLink::new(BufReader::new(&b""[..]), &mut frames);

    log.info(
        "a line about the session",
        &fields([("id", LogValue::from("s-1"))]),
    );
    link.write_frame(&lost()).expect("the frame is written");

    let written = String::from_utf8(frames.clone()).expect("frames are UTF-8");
    assert_eq!(written.lines().count(), 1, "{written}");
    assert_eq!(
        serde_json::from_str::<Frame>(written.trim()).expect("the line is a frame"),
        lost()
    );
    assert!(!written.contains("a line about the session"), "{written}");
    assert_eq!(lines.lock().expect("the line lock").len(), 1);
}

#[test]
fn a_stderr_logger_keeps_its_lines_out_of_a_frame_writer() {
    let log = frame_logger(LogLevel::Wire, stderr_sink());
    assert!(log.uses_sink(&stderr_sink()));
    check_frame_stream(LogLevel::Wire, &log).expect("the frame stream is clean");
    let mut frames = Vec::new();
    let mut link = StdioLink::new(BufReader::new(&b""[..]), &mut frames);
    log.error("a failure on stderr", &fields([]));
    link.write_frame(&lost()).expect("the frame is written");
    let written = String::from_utf8(frames).expect("frames are UTF-8");
    assert_eq!(written.lines().count(), 1, "{written}");
}
