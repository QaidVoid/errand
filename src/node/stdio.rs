//! The framed stream a node speaks to its head over standard input and output.
//!
//! Standard output carries one JSON frame per line and nothing else. Every
//! log line goes to stderr, so a message about the session cannot be read as
//! a frame. The reader and writer are injected, which lets a test drive the
//! bridge with memory buffers instead of a process or a socket.

use std::io::{BufRead, Write};

use crate::log::{LogFields, LogLevel, Logger, Sink, stderr_sink};
use crate::node::protocol::Frame;

/// A framed link over a line-oriented reader and writer.
pub struct StdioLink<R, W> {
    reader: R,
    writer: W,
}

impl<R, W> StdioLink<R, W>
where
    R: BufRead,
    W: Write,
{
    /// Wraps the streams the link reads frames from and writes frames to.
    pub fn new(reader: R, writer: W) -> Self {
        Self { reader, writer }
    }

    /// Writes one frame as a single line and flushes it before returning.
    ///
    /// A frame is not delivered until it is flushed, so a head waiting for a
    /// reply never sees a line held in a buffer.
    ///
    /// # Errors
    ///
    /// Returns the error from serializing the frame or from writing it.
    pub fn write_frame(&mut self, frame: &Frame) -> Result<(), String> {
        let line = serde_json::to_string(frame).map_err(|error| error.to_string())?;
        self.writer
            .write_all(line.as_bytes())
            .and_then(|()| self.writer.write_all(b"\n"))
            .and_then(|()| self.writer.flush())
            .map_err(|error| error.to_string())
    }

    /// Reads one frame from the next line, skipping empty lines.
    ///
    /// End of input before a frame is an error, so a head that disappears is
    /// reported rather than read as a frame that never came.
    ///
    /// # Errors
    ///
    /// Returns the error from reading a line or from deserializing a frame.
    pub fn read_frame(&mut self) -> Result<Frame, String> {
        let mut line = String::new();
        loop {
            line.clear();
            let count = self
                .reader
                .read_line(&mut line)
                .map_err(|error| error.to_string())?;
            if count == 0 {
                return Err("the frame stream ended before a frame arrived".to_owned());
            }
            if !line.trim().is_empty() {
                break;
            }
        }
        serde_json::from_str(line.trim()).map_err(|error| error.to_string())
    }
}

/// Builds the logger a node uses while its stdout carries frames.
///
/// The sink is injected so a test can read the lines instead of a stream.
pub fn frame_logger(max: LogLevel, sink: Sink) -> Logger {
    Logger::new(LogFields::new(), sink).up_to(max)
}

/// Checks that a logger writes every level to the stderr sink.
///
/// The check runs before the bridge starts, so a logger that would put a line
/// on stdout is refused before it can corrupt a frame. A test can pass a
/// logger bound to an injected sink and check that no line reaches the frame
/// writer.
///
/// # Errors
///
/// Returns the reason the logger cannot keep the frame stream clean.
pub fn check_frame_stream(max: LogLevel, log: &Logger) -> Result<(), String> {
    if !log.uses_sink(&stderr_sink()) {
        return Err("the node logger does not write to stderr".to_owned());
    }
    for level in [
        LogLevel::Error,
        LogLevel::Warn,
        LogLevel::Info,
        LogLevel::Debug,
        LogLevel::Trace,
        LogLevel::Wire,
    ] {
        if level <= max && !log.enabled(level) {
            return Err(format!("the logger refuses {level:?} lines"));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
