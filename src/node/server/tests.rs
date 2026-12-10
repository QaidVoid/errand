//! Tests for the node link over a real unix socket.

use std::collections::BTreeMap;
use std::io::BufReader;
use std::os::unix::net::UnixStream;
use std::sync::{Arc, Mutex};

use tokio::sync::Notify;

use super::handle;
use crate::config::schema::EgressMode;
use crate::log::{LogFields, Logger};
use crate::node::daemon::{
    Admission, BoxFuture, NodeDaemon, NodeDaemonOptions, NodeName, SessionOps,
};
use crate::node::protocol::{
    EndCause, FRAME_VERSION, Frame, Limits, Message, Refusal, RejectReason, Spec,
};
use crate::node::socket::{listen, socket_path};
use crate::node::stdio::StdioLink;
use crate::provider::usage::Provider429Counter;
use crate::session::event_log::EventRecord;
use crate::session::link_view::LinkQueue;

fn silent() -> Logger {
    Logger::new(LogFields::new(), Arc::new(|_level, _line| {}))
}

/// A session runtime double. A start for the thread named `slow` waits
/// until the test releases it, standing in for a sandbox that takes a while.
#[derive(Default)]
struct FakeOps {
    queues: Mutex<BTreeMap<String, LinkQueue>>,
    release_slow: Arc<Notify>,
}

impl SessionOps for FakeOps {
    fn start<'a>(
        &'a self,
        thread_id: &'a str,
        _spec: &'a Spec,
    ) -> BoxFuture<'a, Result<LinkQueue, Refusal>> {
        let hold = (thread_id == "slow").then(|| Arc::clone(&self.release_slow));
        Box::pin(async move {
            if let Some(hold) = hold {
                hold.notified().await;
            }
            let queue = LinkQueue::with_default_limit();
            self.queues
                .lock()
                .expect("the queue lock")
                .insert(thread_id.to_owned(), queue.clone());
            Ok(queue)
        })
    }

    fn deliver<'a>(
        &'a self,
        _thread_id: &'a str,
        _message: &'a Message,
    ) -> BoxFuture<'a, Result<Option<LinkQueue>, Refusal>> {
        Box::pin(async { Ok(None) })
    }

    fn end<'a>(&'a self, _thread_id: &'a str, _cause: EndCause) -> BoxFuture<'a, ()> {
        Box::pin(async {})
    }

    fn withdraw<'a>(&'a self, _thread_id: &'a str, _message_id: &'a str) -> BoxFuture<'a, ()> {
        Box::pin(async {})
    }

    fn records_from(&self, _thread_id: &str, _from_seq: u64) -> Vec<EventRecord> {
        Vec::new()
    }

    fn last_seq(&self, _thread_id: &str) -> u64 {
        0
    }

    fn sessions(&self) -> Vec<String> {
        self.queues
            .lock()
            .expect("the queue lock")
            .keys()
            .cloned()
            .collect()
    }

    fn queue(&self, thread_id: &str) -> Option<LinkQueue> {
        self.queues
            .lock()
            .expect("the queue lock")
            .get(thread_id)
            .cloned()
    }
}

fn spec(provider: &str) -> Spec {
    Spec {
        model: "muse-lite".to_owned(),
        provider: provider.to_owned(),
        initial_prompt: "hello".to_owned(),
        author_id: "owner".to_owned(),
        author_name: Some("OctoCat".to_owned()),
        attachments: Vec::new(),
    }
}

fn node(ops: Arc<FakeOps>) -> NodeDaemon {
    named_node(ops, Arc::default())
}

fn named_node(ops: Arc<FakeOps>, name: NodeName) -> NodeDaemon {
    NodeDaemon::new(NodeDaemonOptions {
        node: "node-1".to_owned(),
        ops,
        limits: Limits {
            max_concurrent_turns: 1,
            max_live_sessions: 2,
            max_queue_length: 2,
        },
        provider429: Provider429Counter::default(),
        admission: Arc::new(Admission::new(["acme"], EgressMode::Proxy)),
        catalog: crate::provider::discover::Catalog::default(),
        usage: Arc::default(),
        refresh_models: None,
        memory: None,
        host_command: None,
        log: silent(),
        name,
    })
}

/// One client channel to the node, with a reader and a writer.
struct Client {
    link: StdioLink<BufReader<UnixStream>, UnixStream>,
}

impl Client {
    fn open(path: &std::path::Path) -> Self {
        let stream = UnixStream::connect(path).expect("the node accepts a link");
        let reader = BufReader::new(stream.try_clone().expect("the client socket clones"));
        Self {
            link: StdioLink::new(reader, stream),
        }
    }

    fn hello(&mut self) {
        self.link
            .write_frame(&Frame::Hello {
                version: FRAME_VERSION,
                applied_seq: BTreeMap::new(),
                node: String::new(),
            })
            .expect("the Hello is written");
        let answer = self.link.read_frame().expect("the node answers its Hello");
        assert!(matches!(answer, Frame::Hello { .. }), "{answer:?}");
    }
}

/// Accepts one connection, drives it to its end, and returns.
async fn one_link(
    listener: &std::os::unix::net::UnixListener,
    daemon: &Arc<NodeDaemon>,
    ops: &Arc<FakeOps>,
) {
    let listener = listener.try_clone().expect("the listener clones");
    let stream =
        tokio::task::spawn_blocking(move || listener.accept().expect("a client connects").0)
            .await
            .expect("the accept finishes");
    handle(
        stream,
        Arc::clone(daemon),
        Arc::clone(ops) as Arc<dyn SessionOps>,
        silent(),
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unknown_provider_is_refused_over_the_socket() {
    let dir = tempfile::tempdir().expect("a temporary directory");
    let state = dir.path().display().to_string();
    let listener = listen(&state, &silent()).expect("the node socket binds");
    let path = socket_path(&state);
    let ops = Arc::new(FakeOps::default());
    let daemon = Arc::new(node(Arc::clone(&ops)));

    let client = std::thread::spawn(move || {
        let mut client = Client::open(&path);
        client.hello();
        client
            .link
            .write_frame(&Frame::Start {
                version: FRAME_VERSION,
                thread_id: "thread-1".to_owned(),
                spec: spec("unknown"),
            })
            .expect("the Start is written");
        client.link.read_frame().expect("the refusal arrives")
    });
    one_link(&listener, &daemon, &ops).await;
    let answer = client.join().expect("the client finishes");

    assert_eq!(
        answer,
        Frame::Rejected {
            version: FRAME_VERSION,
            thread_id: "thread-1".to_owned(),
            reason: RejectReason::UnknownProvider,
            detail: None,
        }
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_session_survives_the_link_that_started_it() {
    let dir = tempfile::tempdir().expect("a temporary directory");
    let state = dir.path().display().to_string();
    let listener = listen(&state, &silent()).expect("the node socket binds");
    let path = socket_path(&state);
    let ops = Arc::new(FakeOps::default());
    let daemon = Arc::new(node(Arc::clone(&ops)));

    let first = std::thread::spawn({
        let path = path.clone();
        move || {
            let mut client = Client::open(&path);
            client.hello();
            client
                .link
                .write_frame(&Frame::Start {
                    version: FRAME_VERSION,
                    thread_id: "thread-1".to_owned(),
                    spec: spec("acme"),
                })
                .expect("the Start is written");
            let answer = client.link.read_frame().expect("the answer arrives");
            assert!(matches!(answer, Frame::Started { .. }), "{answer:?}");
        }
    });
    one_link(&listener, &daemon, &ops).await;
    first.join().expect("the first client finishes");

    let second = std::thread::spawn({
        let path = path.clone();
        move || {
            let mut client = Client::open(&path);
            client.hello();
            client
                .link
                .write_frame(&Frame::Heartbeat {
                    version: FRAME_VERSION,
                    node: "node-1".to_owned(),
                    sessions: 0,
                    queue: 0,
                    events_behind: 0,
                    provider_429: 0,
                    limits: Limits {
                        max_concurrent_turns: 1,
                        max_live_sessions: 2,
                        max_queue_length: 2,
                    },
                    models: Vec::new(),
                    aliases: BTreeMap::new(),
                    usage: Vec::new(),
                    refresh: None,
                })
                .expect("the Heartbeat is written");
            client.link.read_frame().expect("the report arrives")
        }
    });
    one_link(&listener, &daemon, &ops).await;
    let answer = second.join().expect("the second client finishes");

    assert!(
        matches!(answer, Frame::Heartbeat { sessions: 1, .. }),
        "the session did not survive the link: {answer:?}"
    );
}

fn start(thread: &str) -> Frame {
    Frame::Start {
        version: FRAME_VERSION,
        thread_id: thread.to_owned(),
        spec: spec("acme"),
    }
}

/// The first frame naming `thread` that answers a start.
fn answer_for(client: &mut Client, thread: &str) -> Frame {
    loop {
        let frame = client.link.read_frame().expect("the node answers");
        match &frame {
            Frame::Started { thread_id, .. } | Frame::Rejected { thread_id, .. }
                if thread_id == thread =>
            {
                return frame;
            }
            _ => {}
        }
    }
}

/// One link carries every session on a node, so a start that is slow to
/// build its sandbox must not hold up a start for another thread.
#[tokio::test(flavor = "multi_thread")]
async fn a_slow_start_does_not_hold_up_another_thread() {
    let dir = tempfile::tempdir().expect("a temporary directory");
    let state = dir.path().display().to_string();
    let listener = listen(&state, &silent()).expect("the node socket binds");
    let path = socket_path(&state);
    let ops = Arc::new(FakeOps::default());
    let daemon = Arc::new(node(Arc::clone(&ops)));
    let release = Arc::clone(&ops.release_slow);

    let client = std::thread::spawn(move || {
        let mut client = Client::open(&path);
        client.hello();
        client.link.write_frame(&start("slow")).expect("written");
        client.link.write_frame(&start("fast")).expect("written");
        let fast = answer_for(&mut client, "fast");
        release.notify_one();
        let slow = answer_for(&mut client, "slow");
        (fast, slow)
    });
    one_link(&listener, &daemon, &ops).await;
    let (fast, slow) = client.join().expect("the client finishes");

    assert!(matches!(fast, Frame::Started { .. }), "{fast:?}");
    assert!(matches!(slow, Frame::Started { .. }), "{slow:?}");
}

/// A head that speaks another frame version is told the node's version
/// before the link closes, so it can name both.
/// The name a head gives the node in its `Hello` is kept for the node's
/// sessions, and a head that names nothing leaves the last name in place.
#[tokio::test(flavor = "multi_thread")]
async fn the_name_a_head_gives_is_kept_for_the_sessions() {
    let dir = tempfile::tempdir().expect("a temporary directory");
    let state = dir.path().display().to_string();
    let listener = listen(&state, &silent()).expect("the node socket binds");
    let path = socket_path(&state);
    let ops = Arc::new(FakeOps::default());
    let name = NodeName::default();
    let daemon = Arc::new(named_node(Arc::clone(&ops), Arc::clone(&name)));

    for named in ["forge", ""] {
        let path = path.clone();
        let client = std::thread::spawn(move || {
            let mut client = Client::open(&path);
            client
                .link
                .write_frame(&Frame::Hello {
                    version: FRAME_VERSION,
                    applied_seq: BTreeMap::new(),
                    node: named.to_owned(),
                })
                .expect("the Hello is written");
            client
                .link
                .read_frame()
                .expect("the node answers its Hello");
        });
        one_link(&listener, &daemon, &ops).await;
        client.join().expect("the client finishes");

        assert_eq!(*name.lock().expect("the name lock"), "forge");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_head_on_another_version_is_told_the_nodes() {
    let dir = tempfile::tempdir().expect("a temporary directory");
    let state = dir.path().display().to_string();
    let listener = listen(&state, &silent()).expect("the node socket binds");
    let path = socket_path(&state);
    let ops = Arc::new(FakeOps::default());
    let daemon = Arc::new(node(Arc::clone(&ops)));

    let client = std::thread::spawn(move || {
        let mut client = Client::open(&path);
        client
            .link
            .write_frame(&Frame::Hello {
                version: FRAME_VERSION + 1,
                applied_seq: BTreeMap::new(),
                node: String::new(),
            })
            .expect("the Hello is written");
        client.link.read_frame().expect("the node answers")
    });
    one_link(&listener, &daemon, &ops).await;
    let answer = client.join().expect("the client finishes");

    assert_eq!(
        answer,
        Frame::Hello {
            version: FRAME_VERSION,
            applied_seq: BTreeMap::new(),
            node: String::new(),
        }
    );
}
