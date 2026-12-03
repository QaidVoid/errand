//! The framed stream a node speaks to its head over standard input and output.
//!
//! Standard output carries one JSON frame per line and nothing else. Every
//! log line goes to stderr, so a message about the session cannot be read as
//! a frame. The reader and writer are injected, which lets a test drive the
//! bridge with memory buffers instead of a process or a socket.

use std::io::{BufRead, Read, Write};

use crate::node::protocol::Frame;

/// The longest line read as one frame.
///
/// A frame from the other end of the link is not trusted to be short. An
/// upload's bytes travel as a JSON array of numbers, up to four bytes per
/// byte, so this leaves room for one well above the default upload limit
/// while still bounding what a broken peer can make the reader hold.
pub const MAX_FRAME_BYTES: u64 = 256 * 1024 * 1024;

/// A framed link over a line-oriented reader and writer.
pub struct StdioLink<R, W> {
    reader: R,
    writer: W,
    limit: u64,
}

impl<R, W> StdioLink<R, W>
where
    R: BufRead,
    W: Write,
{
    /// Wraps the streams the link reads frames from and writes frames to.
    pub fn new(reader: R, writer: W) -> Self {
        Self {
            reader,
            writer,
            limit: MAX_FRAME_BYTES,
        }
    }

    /// The same link with a smaller frame limit, so a test need not send
    /// hundreds of megabytes to reach it.
    #[cfg(test)]
    pub fn with_limit(mut self, limit: u64) -> Self {
        self.limit = limit;
        self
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
    /// Returns the error from reading a line or from deserializing a frame,
    /// or says the line was longer than a frame may be.
    pub fn read_frame(&mut self) -> Result<Frame, String> {
        let mut line = String::new();
        loop {
            line.clear();
            let count = (&mut self.reader)
                .take(self.limit + 1)
                .read_line(&mut line)
                .map_err(|error| error.to_string())?;
            if count == 0 {
                return Err("the frame stream ended before a frame arrived".to_owned());
            }
            if count as u64 > self.limit {
                return Err(format!(
                    "a frame was longer than {} bytes, so the link was closed",
                    self.limit
                ));
            }
            if !line.trim().is_empty() {
                break;
            }
        }
        serde_json::from_str(line.trim()).map_err(|error| error.to_string())
    }
}

#[cfg(test)]
mod tests;
