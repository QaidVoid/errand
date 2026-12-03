//! Tests for the framed bridge over injected streams.

use std::io::BufReader;

use super::StdioLink;
use crate::node::protocol::{FRAME_VERSION, Frame, LostReason};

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

/// A line longer than a frame may be ends the link instead of growing the
/// reader without bound.
#[test]
fn a_line_longer_than_a_frame_is_refused() {
    let long = format!("{}\n", "x".repeat(200));
    let mut link = StdioLink::new(BufReader::new(long.as_bytes()), Vec::new()).with_limit(100);
    let error = link.read_frame().expect_err("the line is too long");
    assert!(error.contains("longer than 100 bytes"), "{error}");
}
