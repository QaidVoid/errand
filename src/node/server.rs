//! The node's control link over its unix socket.
//!
//! One connection is the head at a time. A new connection replaces the old
//! one: the old socket is shut down and logged once, and the new link gets the
//! node's `Hello` and every session already running. The daemon owns the
//! sessions, so a link that ends leaves them running for the next one.

use std::io::{BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::{Arc, Mutex};

use tokio::sync::mpsc;

use crate::log::{LogValue, Logger, fields};
use crate::node::daemon::{NodeDaemon, SessionOps};
use crate::node::link::{FrameSink, LinkWriter};
use crate::node::protocol::{FRAME_VERSION, Frame};
use crate::node::socket::{require_same_uid, socket_path};
use crate::node::stdio::StdioLink;

/// A frame writer shared by the control loop and the link writer.
#[derive(Clone)]
struct SocketSink {
    stream: Arc<Mutex<UnixStream>>,
    log: Logger,
}

impl SocketSink {
    fn new(stream: UnixStream, log: Logger) -> Self {
        Self {
            stream: Arc::new(Mutex::new(stream)),
            log,
        }
    }

    fn write(&self, frame: &Frame) -> Result<(), String> {
        let line = serde_json::to_string(frame).map_err(|error| error.to_string())?;
        let mut stream = self.stream.lock().expect("the node socket lock");
        stream
            .write_all(line.as_bytes())
            .and_then(|()| stream.write_all(b"\n"))
            .and_then(|()| stream.flush())
            .map_err(|error| {
                self.log.warn(
                    "a frame could not be written to the node link",
                    &fields([("detail", LogValue::from(error.to_string()))]),
                );
                error.to_string()
            })
    }
}

impl FrameSink for SocketSink {
    fn send(&mut self, frame: Frame) -> Result<(), String> {
        self.write(&frame)
    }
}

/// Accepts node links until the process ends.
///
/// Each accepted connection is checked against this process's uid before it
/// can send a frame. A new connection replaces the current one by shutting
/// its socket down, which ends its read loop and its writer.
pub async fn serve(
    listener: UnixListener,
    daemon: Arc<NodeDaemon>,
    ops: Arc<dyn SessionOps>,
    log: Logger,
) {
    let listener = Arc::new(listener);
    let current: Arc<Mutex<Option<UnixStream>>> = Arc::new(Mutex::new(None));
    loop {
        let accepting = Arc::clone(&listener);
        let accepted = tokio::task::spawn_blocking(move || accepting.accept()).await;
        let stream = match accepted {
            Ok(Ok((stream, _))) => stream,
            Ok(Err(error)) => {
                log.error(
                    "the node socket could not accept a link",
                    &fields([("detail", LogValue::from(error.to_string()))]),
                );
                continue;
            }
            Err(error) => {
                log.error(
                    "the node socket accept task failed",
                    &fields([("detail", LogValue::from(error.to_string()))]),
                );
                continue;
            }
        };
        if let Err(reason) = require_same_uid(&stream) {
            log.error(&reason, &fields([]));
            continue;
        }
        let previous = current
            .lock()
            .expect("the current link lock")
            .replace(stream.try_clone().expect("the accepted socket clones"));
        if let Some(previous) = previous {
            let _ = previous.shutdown(std::net::Shutdown::Both);
            log.info("a new node link replaced the previous one", &fields([]));
        }
        let daemon = Arc::clone(&daemon);
        let ops = Arc::clone(&ops);
        let log = log.clone();
        tokio::spawn(async move {
            handle(stream, daemon, ops, log.clone()).await;
            log.info(
                "the node link ended with its sessions still running",
                &fields([]),
            );
        });
    }
}

/// Drives one accepted link until it ends.
#[expect(
    clippy::too_many_lines,
    reason = "one linear connection lifetime, from Hello to the last frame"
)]
async fn handle(
    stream: UnixStream,
    daemon: Arc<NodeDaemon>,
    ops: Arc<dyn SessionOps>,
    log: Logger,
) {
    let reading = match stream.try_clone() {
        Ok(reading) => reading,
        Err(error) => {
            log.error(
                "the node link could not be read",
                &fields([("detail", LogValue::from(error.to_string()))]),
            );
            return;
        }
    };
    let writing = match stream.try_clone() {
        Ok(writing) => writing,
        Err(error) => {
            log.error(
                "the node link could not be written",
                &fields([("detail", LogValue::from(error.to_string()))]),
            );
            return;
        }
    };
    let (frames, mut received) = mpsc::unbounded_channel::<Result<Frame, String>>();
    std::thread::spawn(move || {
        let mut link = StdioLink::new(BufReader::new(reading), Vec::new());
        loop {
            let frame = link.read_frame();
            let ended = frame.is_err();
            if frames.send(frame).is_err() || ended {
                break;
            }
        }
    });

    let first = match received.recv().await {
        Some(Ok(frame)) => frame,
        Some(Err(error)) => {
            log.warn(
                "the node link ended before a frame arrived",
                &fields([("detail", LogValue::from(error))]),
            );
            return;
        }
        None => return,
    };
    let applied = match first {
        Frame::Hello {
            version,
            applied_seq,
        } if version == FRAME_VERSION => applied_seq,
        other => {
            log.warn(
                "the node link did not begin with a current Hello",
                &fields([("type", LogValue::from(frame_type(&other)))]),
            );
            return;
        }
    };

    let sink = SocketSink::new(writing, log.clone());
    let (initial, queues) = daemon.attach(applied.clone());
    for frame in initial {
        if let Err(error) = sink.write(&frame) {
            log.warn(
                "the node could not announce itself",
                &fields([("detail", LogValue::from(error))]),
            );
            return;
        }
    }

    let replayer = Arc::clone(&ops);
    let mut writer = LinkWriter::new()
        .with_replay(move |thread: &str, from_seq: u64| replayer.records_from(thread, from_seq));
    for (thread, queue) in queues {
        let applied = applied.get(&thread).copied().unwrap_or(0);
        writer.set_applied_seq(&thread, applied);
        let _ = queue.drain();
        writer.add(thread, queue);
    }
    let (additions, mut added) = mpsc::unbounded_channel();
    daemon.set_writer(Some(additions));
    let writer_sink = sink.clone();
    let mut writer_task = tokio::spawn(async move {
        let mut writer = writer;
        let mut writer_sink = writer_sink;
        writer.run_with(&mut writer_sink, Some(&mut added)).await
    });

    loop {
        tokio::select! {
            written = &mut writer_task => {
                if let Ok(Err(error)) = written {
                    log.warn(
                        "the node link writer ended",
                        &fields([("detail", LogValue::from(error))]),
                    );
                }
                break;
            }
            frame = received.recv() => {
                let frame = match frame {
                    Some(Ok(frame)) => frame,
                    Some(Err(error)) => {
                        log.warn(
                            "the node link ended with its sessions still running",
                            &fields([("detail", LogValue::from(error))]),
                        );
                        break;
                    }
                    None => break,
                };
                match daemon.handle(frame).await {
                    Ok(frames) => {
                        for frame in frames {
                            if let Err(error) = sink.write(&frame) {
                                log.warn(
                                    "the node could not answer a control frame",
                                    &fields([("detail", LogValue::from(error))]),
                                );
                                daemon.set_writer(None);
                                return;
                            }
                        }
                    }
                    Err(error) => {
                        log.error(
                            "a control frame could not be handled",
                            &fields([("detail", LogValue::from(error))]),
                        );
                        break;
                    }
                }
            }
        }
    }
    daemon.set_writer(None);
    writer_task.abort();
}

/// The name of a frame, for a log line that must not print its body.
fn frame_type(frame: &Frame) -> String {
    serde_json::to_value(frame)
        .ok()
        .and_then(|value| value["type"].as_str().map(str::to_owned))
        .unwrap_or_default()
}

/// The path a node serves on, for a log line.
#[must_use]
pub fn served_path(state_dir: &str) -> String {
    socket_path(state_dir).display().to_string()
}

#[cfg(test)]
mod tests;
