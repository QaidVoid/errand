//! Live check of a head and a node over a real `ssh` link.
//!
//! The node side runs in this process: a node daemon serves the socket in
//! `ERRAND_LIVE_NODE_STATE` with scripted sessions behind it, so no sandbox
//! and no provider is needed. Everything between the two is real: the head
//! dials `ERRAND_NODE_SSH_TARGET` with `ERRAND_NODE_SSH_KEY`, sshd runs the
//! forced `errand node stdio`, and that relay connects to the socket. The
//! relay's configuration must name `ERRAND_LIVE_NODE_STATE` as its state
//! directory, and `ERRAND_NODE_SSH_STATE` must hold a `known_hosts` with the
//! node's host key.
//!
//! The test is ignored and prints a SKIP when a variable is unset.
//! `scripts/live-fleet-ssh.sh` starts an unprivileged sshd on localhost with
//! all of that in place and runs it.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use super::{FakeThreads, config, limits, posts, raw};
use crate::chat::inbound::InboundDecision;
use crate::config::schema::{EgressMode, FleetConfig, NodeConfig};
use crate::fleet::head::{Head, HeadOptions};
use crate::fleet::placement::Placer;
use crate::fleet::registry::NodeRegistry;
use crate::memory::store::MemoryStore;
use crate::node::daemon::{Admission, BoxFuture, NodeDaemon, NodeDaemonOptions, SessionOps};
use crate::node::protocol::{EndCause, Limits, Message, Refusal, Spec};
use crate::node::server as node_server;
use crate::node::socket;
use crate::node::ssh::SshDial;
use crate::provider::usage::Provider429Counter;
use crate::session::event::SessionEvent;
use crate::session::event_log::{EventRecord, Recorded};
use crate::session::link_view::LinkQueue;
use crate::session::manager::ThreadFactory;

/// One scripted session: its log and the queue its live events use.
struct Scripted {
    log: Vec<EventRecord>,
    queue: LinkQueue,
}

/// Sessions that say `started` when they start and echo every message, each
/// numbered by its own log as a real session's events are.
#[derive(Default)]
struct ScriptedSessions {
    sessions: Mutex<BTreeMap<String, Scripted>>,
}

impl ScriptedSessions {
    /// Records a post in a session's log and offers it to its live queue.
    fn say(&self, thread: &str, text: &str) {
        let mut sessions = self.sessions.lock().expect("the sessions lock");
        let session = sessions.get_mut(thread).expect("the session exists");
        let seq = session.log.len() as u64 + 1;
        let event = SessionEvent::Post {
            text: text.to_owned(),
            card: None,
        };
        session.log.push(EventRecord {
            seq,
            at: 0,
            entry: Recorded::Event {
                event: event.clone(),
            },
        });
        session.queue.sender().try_send(seq, event);
    }
}

impl SessionOps for ScriptedSessions {
    fn start<'a>(
        &'a self,
        thread_id: &'a str,
        _spec: &'a Spec,
    ) -> BoxFuture<'a, Result<LinkQueue, Refusal>> {
        Box::pin(async move {
            let queue = LinkQueue::with_default_limit();
            self.sessions.lock().expect("the sessions lock").insert(
                thread_id.to_owned(),
                Scripted {
                    log: Vec::new(),
                    queue: queue.clone(),
                },
            );
            self.say(thread_id, &format!("started {thread_id}"));
            Ok(queue)
        })
    }

    fn deliver<'a>(
        &'a self,
        thread_id: &'a str,
        message: &'a Message,
    ) -> BoxFuture<'a, Result<Option<LinkQueue>, Refusal>> {
        Box::pin(async move {
            self.say(thread_id, &format!("heard {}", message.content));
            Ok(None)
        })
    }

    fn end<'a>(&'a self, thread_id: &'a str, _cause: EndCause) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            self.sessions
                .lock()
                .expect("the sessions lock")
                .remove(thread_id);
        })
    }

    fn withdraw<'a>(&'a self, _thread_id: &'a str, _message_id: &'a str) -> BoxFuture<'a, ()> {
        Box::pin(async {})
    }

    fn records_from(&self, thread_id: &str, from_seq: u64) -> Vec<EventRecord> {
        self.sessions
            .lock()
            .expect("the sessions lock")
            .get(thread_id)
            .map(|session| {
                session
                    .log
                    .iter()
                    .filter(|record| record.seq >= from_seq)
                    .cloned()
                    .collect()
            })
            .unwrap_or_default()
    }

    fn last_seq(&self, thread_id: &str) -> u64 {
        self.sessions
            .lock()
            .expect("the sessions lock")
            .get(thread_id)
            .map_or(0, |session| session.log.len() as u64)
    }

    fn sessions(&self) -> Vec<String> {
        self.sessions
            .lock()
            .expect("the sessions lock")
            .keys()
            .cloned()
            .collect()
    }

    fn queue(&self, thread_id: &str) -> Option<LinkQueue> {
        self.sessions
            .lock()
            .expect("the sessions lock")
            .get(thread_id)
            .map(|session| session.queue.clone())
    }
}

/// Waits up to ten seconds for a condition, since a real link is slower than
/// the in-memory one the other tests use.
async fn within(what: &str, check: impl Fn() -> bool) {
    for _ in 0..200 {
        if check() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("{what} did not happen");
}

/// Logs to stderr, so a failed run with `--nocapture` shows what happened.
fn said() -> crate::log::Logger {
    crate::log::stderr_logger(crate::log::LogLevel::Debug)
}

fn setting(name: &str) -> Option<String> {
    match std::env::var(name) {
        Ok(value) if !value.trim().is_empty() => Some(value.trim().to_owned()),
        _ => {
            println!("SKIP {name} is not set; no live ssh node is configured");
            None
        }
    }
}

/// A head that dials the live node over ssh.
fn head(
    fleet: &FleetConfig,
    head_state: &str,
    threads: &Arc<FakeThreads>,
    replies: &Arc<Mutex<Vec<String>>>,
) -> Head {
    let mut registry = NodeRegistry::new(
        head_state,
        Some(fleet),
        Box::new(crate::fleet::registry::disk::Disk),
        Arc::new(crate::fleet::registry::SystemClock),
        said(),
    );
    registry.load();
    let replies = Arc::clone(replies);
    Head::new(HeadOptions {
        config: config(),
        placer: Arc::new(Placer::new(Some(fleet))),
        dial: Arc::new(SshDial::new(head_state, said())),
        threads: Arc::clone(threads) as Arc<dyn ThreadFactory>,
        reply_in_channel: Arc::new(move |_, answer| {
            replies.lock().expect("the reply lock").push(answer.words());
            Box::pin(async {})
        }),
        reply_with_file: Arc::new(|_, _, _, _| Box::pin(async { true })),
        registry: Arc::new(Mutex::new(registry)),
        provider: "acme".to_owned(),
        model: "muse-lite".to_owned(),
        answer_timeout: Duration::from_secs(20),
        redial_first: Duration::from_millis(200),
        link_timeout: Duration::from_secs(10),
        heartbeat_every: Duration::from_secs(1),
        memory: Arc::new(MemoryStore::open(":memory:").expect("a memory store")),
        command_timeout: Duration::from_secs(5),
        log: said(),
    })
}

/// Serves the node socket in this process, with scripted sessions behind it.
fn serve_node(node_state: &str) -> Arc<ScriptedSessions> {
    let sessions = Arc::new(ScriptedSessions::default());
    let ops: Arc<dyn SessionOps> = Arc::clone(&sessions) as Arc<dyn SessionOps>;
    let node = Arc::new(NodeDaemon::new(NodeDaemonOptions {
        node: "live-node".to_owned(),
        ops: Arc::clone(&ops),
        limits: Limits {
            max_concurrent_turns: 2,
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
        log: said(),
        name: Arc::default(),
    }));
    let listener = socket::listen(node_state, &said()).expect("the node socket binds");
    tokio::spawn(node_server::serve(
        listener,
        Arc::clone(&node),
        Arc::clone(&ops),
        said(),
    ));
    sessions
}

async fn say(head: &Head, thread: &str, id: &str, content: &str) {
    head.handle(
        raw(id, content),
        InboundDecision::Thread {
            thread_id: thread.to_owned(),
        },
    )
    .await;
}

/// Two sessions share one real ssh link. Each thread sees only its own
/// events, once each, through a killed link and a restarted head.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs sshd with a forced errand node stdio; run scripts/live-fleet-ssh.sh"]
async fn two_sessions_survive_a_cut_link_and_a_head_restart() {
    let (Some(target), Some(key), Some(head_state), Some(node_state)) = (
        setting("ERRAND_NODE_SSH_TARGET"),
        setting("ERRAND_NODE_SSH_KEY"),
        setting("ERRAND_NODE_SSH_STATE"),
        setting("ERRAND_LIVE_NODE_STATE"),
    ) else {
        return;
    };

    let sessions = serve_node(&node_state);

    let fleet = FleetConfig {
        epoch: 1,
        nodes: vec![NodeConfig {
            name: "live-node".to_owned(),
            address: target,
            identity_file: key,
            limits: limits(2),
        }],
    };
    let threads = Arc::new(FakeThreads::default());
    let replies = Arc::new(Mutex::new(Vec::new()));
    let first = head(&fleet, &head_state, &threads, &replies);
    first
        .handle(raw("m-1", "first task"), InboundDecision::Start)
        .await;
    first
        .handle(raw("m-2", "second task"), InboundDecision::Start)
        .await;
    assert!(
        replies.lock().expect("the reply lock").is_empty(),
        "{replies:?}"
    );
    let one = threads.view("thread-m-1");
    let two = threads.view("thread-m-2");
    within("both sessions say they started", || {
        posts(&one).len() == 1 && posts(&two).len() == 1
    })
    .await;

    say(&first, "thread-m-1", "m-3", "a").await;
    say(&first, "thread-m-2", "m-4", "b").await;
    within("both messages are echoed", || {
        posts(&one).len() == 2 && posts(&two).len() == 2
    })
    .await;

    let killed = std::process::Command::new("pkill")
        .args([
            "-f",
            &format!("UserKnownHostsFile={head_state}/known_hosts"),
        ])
        .status()
        .expect("pkill runs");
    assert!(killed.success(), "the ssh link was found and killed");
    sessions.say("thread-m-1", "while cut one");
    sessions.say("thread-m-2", "while cut two");
    within("the head redials and catches up", || {
        posts(&one).len() == 3 && posts(&two).len() == 3
    })
    .await;

    first.shutdown().await;
    sessions.say("thread-m-1", "while restarting");
    let second = head(&fleet, &head_state, &threads, &replies);
    second.resume();
    say(&second, "thread-m-2", "m-5", "c").await;
    within("the restarted head catches up", || {
        posts(&one).len() == 4 && posts(&two).len() == 4
    })
    .await;
    tokio::time::sleep(Duration::from_millis(500)).await;

    assert_eq!(
        posts(&one),
        [
            "started thread-m-1",
            "heard a",
            "while cut one",
            "while restarting"
        ]
    );
    assert_eq!(
        posts(&two),
        ["started thread-m-2", "heard b", "while cut two", "heard c"]
    );
    assert!(
        replies.lock().expect("the reply lock").is_empty(),
        "{replies:?}"
    );
    second.shutdown().await;
}
