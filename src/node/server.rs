//! The node's control link over its unix socket.
//!
//! One connection is the head at a time. A new connection replaces the old
//! one: the old socket is shut down and logged once, and the new link gets the
//! node's `Hello` and every session already running. The daemon owns the
//! sessions, so a link that ends leaves them running for the next one.

use std::collections::BTreeMap;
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

/// The link writer's sink, which tells the daemon how far each thread has
/// been sent.
struct Tracked {
    sink: SocketSink,
    daemon: Arc<NodeDaemon>,
}

impl FrameSink for Tracked {
    fn send(&mut self, frame: Frame) -> Result<(), String> {
        let sent = match &frame {
            Frame::Event { thread_id, seq, .. } => Some((thread_id.clone(), *seq)),
            Frame::Gap {
                thread_id, to_seq, ..
            } => Some((thread_id.clone(), *to_seq)),
            _ => None,
        };
        self.sink.write(&frame)?;
        if let Some((thread_id, seq)) = sent {
            self.daemon.sent(&thread_id, seq);
        }
        Ok(())
    }
}

/// Accepts node links until the task is dropped.
///
/// The accept is asynchronous, so aborting the task on shutdown ends it at
/// once rather than leaving a thread parked in `accept`. Each accepted
/// connection is checked against this process's uid before it can send a
/// frame. A new connection replaces the current one by shutting its socket
/// down, which ends its read loop and its writer.
pub async fn serve(
    listener: UnixListener,
    daemon: Arc<NodeDaemon>,
    ops: Arc<dyn SessionOps>,
    log: Logger,
) {
    let listener = match listener
        .set_nonblocking(true)
        .and_then(|()| tokio::net::UnixListener::from_std(listener))
    {
        Ok(listener) => listener,
        Err(error) => {
            log.error(
                "the node socket could not be watched for links",
                &fields([("detail", LogValue::from(error.to_string()))]),
            );
            return;
        }
    };
    let current: Arc<Mutex<Option<UnixStream>>> = Arc::new(Mutex::new(None));
    loop {
        let stream = match listener.accept().await.and_then(|(stream, _)| {
            let stream = stream.into_std()?;
            stream.set_nonblocking(false)?;
            Ok(stream)
        }) {
            Ok(stream) => stream,
            Err(error) => {
                log.error(
                    "the node socket could not accept a link",
                    &fields([("detail", LogValue::from(error.to_string()))]),
                );
                continue;
            }
        };
        if let Err(reason) = require_same_uid(&stream) {
            log.error(&reason, &fields([]));
            continue;
        }
        let Ok(kept) = stream.try_clone() else {
            log.error("the accepted node link could not be kept", &fields([]));
            continue;
        };
        let previous = current.lock().expect("the current link lock").replace(kept);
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
///
/// Frames that name a thread go to that thread's own worker, so a start that
/// takes a minute to build its sandbox holds up only its own thread and not
/// every other session on the node. Each worker handles its thread's frames
/// in the order they arrived.
/// Reads the link's frames on a thread of their own, until it ends.
fn read_frames(reading: UnixStream) -> mpsc::UnboundedReceiver<Result<Frame, String>> {
    let (frames, received) = mpsc::unbounded_channel::<Result<Frame, String>>();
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
    received
}

async fn handle(
    stream: UnixStream,
    daemon: Arc<NodeDaemon>,
    ops: Arc<dyn SessionOps>,
    log: Logger,
) {
    let (reading, writing) = match (stream.try_clone(), stream.try_clone()) {
        (Ok(reading), Ok(writing)) => (reading, writing),
        (Err(error), _) | (_, Err(error)) => {
            log.error(
                "the node link could not be split",
                &fields([("detail", LogValue::from(error.to_string()))]),
            );
            return;
        }
    };
    let mut received = read_frames(reading);
    let sink = SocketSink::new(writing, log.clone());
    let Some((applied, named)) = greet(received.recv().await, &sink, &log) else {
        return;
    };
    daemon.name(named);
    let (initial, queues, generation) = daemon.attach(applied.clone());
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
    for (thread, seq) in &applied {
        writer.set_applied_seq(thread, *seq);
    }
    for (thread, queue) in queues {
        writer.add(thread, queue);
    }
    let (additions, mut added) = mpsc::unbounded_channel();
    daemon.set_writer(generation, additions);
    link_memory(&daemon, generation, &sink);
    let mut writer_sink = Tracked {
        sink: sink.clone(),
        daemon: Arc::clone(&daemon),
    };
    let mut writer_task = tokio::spawn(async move {
        let mut writer = writer;
        writer.run_with(&mut writer_sink, Some(&mut added)).await
    });

    let mut workers: BTreeMap<String, mpsc::UnboundedSender<Frame>> = BTreeMap::new();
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
                        log.info(
                            "the node link closed",
                            &fields([("detail", LogValue::from(error))]),
                        );
                        break;
                    }
                    None => break,
                };
                dispatch(frame, &daemon, &sink, &log, &mut workers).await;
            }
        }
    }
    daemon.clear_writer(generation);
    writer_task.abort();
}

/// Hands one frame from the head to whatever handles it.
///
/// A thread's frames go to that thread's worker, in order. A command can take
/// minutes, as `!gc` does, so it runs beside the link rather than holding the
/// heartbeats. Anything else is answered here.
async fn dispatch(
    frame: Frame,
    daemon: &Arc<NodeDaemon>,
    sink: &SocketSink,
    log: &Logger,
    workers: &mut BTreeMap<String, mpsc::UnboundedSender<Frame>>,
) {
    if matches!(frame, Frame::Command { .. }) {
        let (daemon, sink, log) = (Arc::clone(daemon), sink.clone(), log.clone());
        tokio::spawn(async move { answer(&daemon, frame, &sink, &log).await });
        return;
    }
    let Some(thread) = thread_of(&frame) else {
        answer(daemon, frame, sink, log).await;
        return;
    };
    let thread = thread.to_owned();
    let thread_worker = workers
        .entry(thread.clone())
        .or_insert_with(|| worker(Arc::clone(daemon), sink.clone(), log.clone()));
    if let Err(unsent) = thread_worker.send(frame) {
        log.error(
            "a thread's frame worker had stopped; starting another",
            &fields([("thread", LogValue::from(thread.as_str()))]),
        );
        let fresh = worker(Arc::clone(daemon), sink.clone(), log.clone());
        let _ = fresh.send(unsent.0);
        *thread_worker = fresh;
    }
}

/// Asks the head about memory through this link while it lasts.
fn link_memory(daemon: &NodeDaemon, generation: u64, sink: &SocketSink) {
    let asking = sink.clone();
    daemon.link_memory(
        generation,
        Box::new(move |nonce, ask| {
            asking.write(&Frame::Recall {
                version: FRAME_VERSION,
                nonce,
                ask,
            })
        }),
    );
}

/// Reads the head's `Hello`, answering a version mismatch with the node's own.
///
/// Returns what the head applied and the name it configured this node under.
/// A head that speaks another frame version is told this node's version
/// before the link closes, and both versions are logged, so neither side is
/// left guessing why the link ended.
fn greet(
    first: Option<Result<Frame, String>>,
    sink: &SocketSink,
    log: &Logger,
) -> Option<(BTreeMap<String, u64>, String)> {
    match first? {
        Ok(Frame::Hello {
            version,
            applied_seq,
            node,
        }) if version == FRAME_VERSION => Some((applied_seq, node)),
        Ok(Frame::Hello { version, .. }) => {
            log.error(
                "the head speaks another frame version; upgrade the older side",
                &fields([
                    ("head_version", LogValue::from(i64::from(version))),
                    ("node_version", LogValue::from(i64::from(FRAME_VERSION))),
                ]),
            );
            let _ = sink.write(&Frame::Hello {
                version: FRAME_VERSION,
                applied_seq: BTreeMap::new(),
                node: String::new(),
            });
            None
        }
        Ok(other) => {
            log.warn(
                "the node link did not begin with a Hello",
                &fields([("type", LogValue::from(frame_type(&other)))]),
            );
            None
        }
        Err(error) => {
            log.warn(
                "the node link ended before a frame arrived",
                &fields([("detail", LogValue::from(error))]),
            );
            None
        }
    }
}

/// The thread a control frame is about, when it is about one.
fn thread_of(frame: &Frame) -> Option<&str> {
    match frame {
        Frame::Start { thread_id, .. }
        | Frame::Deliver { thread_id, .. }
        | Frame::End { thread_id, .. }
        | Frame::Withdraw { thread_id, .. } => Some(thread_id),
        _ => None,
    }
}

/// Starts a worker that handles one thread's frames in order.
fn worker(daemon: Arc<NodeDaemon>, sink: SocketSink, log: Logger) -> mpsc::UnboundedSender<Frame> {
    let (frames, mut received) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Some(frame) = received.recv().await {
            answer(&daemon, frame, &sink, &log).await;
        }
    });
    frames
}

/// Handles one frame and writes the answers back on the link.
async fn answer(daemon: &NodeDaemon, frame: Frame, sink: &SocketSink, log: &Logger) {
    match daemon.handle(frame).await {
        Ok(frames) => {
            for frame in frames {
                if let Err(error) = sink.write(&frame) {
                    log.warn(
                        "the node could not answer a control frame",
                        &fields([("detail", LogValue::from(error))]),
                    );
                    return;
                }
            }
        }
        Err(error) => log.error(
            "a control frame could not be handled",
            &fields([("detail", LogValue::from(error))]),
        ),
    }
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
