//! Tests for the node control runtime, driven by an injected session runtime.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use super::{
    Admission, BoxFuture, Message, NodeDaemon, NodeDaemonOptions, Refusal, RejectReason,
    SessionOps, Spec,
};
use crate::config::schema::EgressMode;
use crate::daemon::RefreshModels;
use crate::log::{LogFields, Logger};
use crate::memory::handle::{HeadMemory, Memory, MemoryAnswer};
use crate::node::protocol::{EndCause, FRAME_VERSION, Frame, Limits, Relayed};
use crate::provider::usage::Provider429Counter;
use crate::session::event::Answer;
use crate::session::event_log::EventRecord;
use crate::session::link_view::LinkQueue;

fn limits() -> Limits {
    Limits {
        max_concurrent_turns: 1,
        max_live_sessions: 2,
        max_queue_length: 3,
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

fn silent() -> Logger {
    Logger::new(LogFields::new(), Arc::new(|_level, _line| {}))
}

/// A runtime double that records what it was asked and keeps session queues.
#[derive(Default)]
struct FakeOps {
    started: Mutex<Vec<(String, Spec)>>,
    ended: Mutex<Vec<(String, EndCause)>>,
    withdrawn: Mutex<Vec<(String, String)>>,
    queues: Mutex<BTreeMap<String, LinkQueue>>,
    started_count: Mutex<u32>,
}

impl FakeOps {
    fn start(&self, thread: &str) -> LinkQueue {
        let queue = LinkQueue::with_default_limit();
        self.queues
            .lock()
            .expect("the queue lock")
            .insert(thread.to_owned(), queue.clone());
        self.started
            .lock()
            .expect("the started lock")
            .push((thread.to_owned(), spec("acme")));
        *self.started_count.lock().expect("the count lock") += 1;
        queue
    }
}

impl SessionOps for FakeOps {
    fn start<'a>(
        &'a self,
        thread_id: &'a str,
        spec: &'a Spec,
    ) -> BoxFuture<'a, Result<LinkQueue, Refusal>> {
        self.started
            .lock()
            .expect("the started lock")
            .push((thread_id.to_owned(), spec.clone()));
        let queue = self.start(thread_id);
        Box::pin(async move { Ok(queue) })
    }

    fn deliver<'a>(
        &'a self,
        _thread_id: &'a str,
        _message: &'a Message,
    ) -> BoxFuture<'a, Result<Option<LinkQueue>, Refusal>> {
        Box::pin(async { Err(RejectReason::NoSession.into()) })
    }

    fn end<'a>(&'a self, thread_id: &'a str, cause: EndCause) -> BoxFuture<'a, ()> {
        self.ended
            .lock()
            .expect("the ended lock")
            .push((thread_id.to_owned(), cause));
        Box::pin(async {})
    }

    fn withdraw<'a>(&'a self, thread_id: &'a str, message_id: &'a str) -> BoxFuture<'a, ()> {
        self.withdrawn
            .lock()
            .expect("the withdrawn lock")
            .push((thread_id.to_owned(), message_id.to_owned()));
        Box::pin(async {})
    }

    fn records_from(&self, _thread_id: &str, _from_seq: u64) -> Vec<EventRecord> {
        Vec::new()
    }

    fn last_seq(&self, thread_id: &str) -> u64 {
        if self.queues.lock().unwrap().contains_key(thread_id) {
            10
        } else {
            0
        }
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

fn daemon(ops: Arc<FakeOps>) -> NodeDaemon {
    NodeDaemon::new(NodeDaemonOptions {
        node: "node-1".to_owned(),
        ops,
        limits: limits(),
        provider429: Provider429Counter::default(),
        admission: Arc::new(Admission::new(["acme"], EgressMode::Proxy)),
        catalog: crate::provider::discover::Catalog::default(),
        usage: Arc::default(),
        refresh_models: None,
        memory: None,
        host_command: None,
        log: silent(),
        name: Arc::default(),
    })
}

fn start(thread: &str) -> Frame {
    Frame::Start {
        version: FRAME_VERSION,
        thread_id: thread.to_owned(),
        spec: spec("acme"),
    }
}

#[tokio::test]
async fn attaching_announces_the_node_and_its_limits() {
    let ops = Arc::new(FakeOps::default());
    let node = daemon(Arc::clone(&ops));
    let (frames, queues, _) = node.attach(BTreeMap::new());

    assert!(queues.is_empty());
    assert_eq!(
        frames,
        vec![Frame::Hello {
            version: FRAME_VERSION,
            applied_seq: BTreeMap::new(),
            node: String::new(),
        }]
    );
}

#[tokio::test]
async fn an_unknown_provider_is_refused_before_a_session_starts() {
    let ops = Arc::new(FakeOps::default());
    let node = daemon(Arc::clone(&ops));
    node.attach(BTreeMap::new());

    let answer = node
        .handle(Frame::Start {
            version: FRAME_VERSION,
            thread_id: "thread-1".to_owned(),
            spec: spec("unknown"),
        })
        .await
        .expect("the frame is handled");

    assert_eq!(
        answer,
        vec![Frame::Rejected {
            version: FRAME_VERSION,
            thread_id: "thread-1".to_owned(),
            reason: RejectReason::UnknownProvider,
            detail: None,
        }]
    );
    assert!(ops.started.lock().expect("the started lock").is_empty());
}

#[tokio::test]
async fn an_admitted_start_reports_a_session_and_hands_its_queue_to_the_writer() {
    let ops = Arc::new(FakeOps::default());
    let node = daemon(Arc::clone(&ops));
    let (_, _, generation) = node.attach(BTreeMap::new());
    let (writer, mut added) = tokio::sync::mpsc::unbounded_channel();
    node.set_writer(generation, writer);

    let answer = node
        .handle(start("thread-1"))
        .await
        .expect("the frame is handled");
    assert_eq!(
        answer[0],
        Frame::Started {
            version: FRAME_VERSION,
            thread_id: "thread-1".to_owned(),
        }
    );
    assert!(matches!(answer[1], Frame::Heartbeat { sessions: 1, .. }));
    let (thread, _) = added.try_recv().expect("the queue was handed over");
    assert_eq!(thread, "thread-1");
}

/// A start the head sends again, as it may after a link drops mid-answer,
/// is answered as started rather than left without a reply.
#[tokio::test]
async fn a_repeated_start_is_answered_as_started() {
    let ops = Arc::new(FakeOps::default());
    let node = daemon(Arc::clone(&ops));
    node.attach(BTreeMap::new());
    node.handle(start("thread-1"))
        .await
        .expect("the session starts");

    let answer = node
        .handle(start("thread-1"))
        .await
        .expect("the frame is handled");

    assert_eq!(
        answer,
        vec![Frame::Started {
            version: FRAME_VERSION,
            thread_id: "thread-1".to_owned(),
        }]
    );
    assert_eq!(*ops.started_count.lock().expect("the count lock"), 1);
}

#[tokio::test]
async fn a_link_that_is_replaced_keeps_its_sessions() {
    let ops = Arc::new(FakeOps::default());
    let node = daemon(Arc::clone(&ops));
    node.attach(BTreeMap::new());
    node.handle(start("thread-1"))
        .await
        .expect("the session starts");

    let (frames, queues, _) = node.attach(BTreeMap::new());
    assert_eq!(queues.len(), 1);
    assert_eq!(queues[0].0, "thread-1");
    assert!(matches!(frames[0], Frame::Hello { .. }));
}

/// A thread the head names that is no longer running still gets a queue,
/// already closed, so the writer replays what the head missed of it.
#[tokio::test]
async fn a_thread_that_ended_while_away_is_still_replayed() {
    let ops = Arc::new(FakeOps::default());
    let node = daemon(Arc::clone(&ops));
    node.attach(BTreeMap::new());
    node.handle(start("thread-1"))
        .await
        .expect("the session starts");

    let (_, queues, _) = node.attach(BTreeMap::from([
        ("thread-1".to_owned(), 3),
        ("thread-gone".to_owned(), 5),
    ]));

    let names: Vec<&str> = queues.iter().map(|(thread, _)| thread.as_str()).collect();
    assert_eq!(names, ["thread-1", "thread-gone"]);
    assert!(!queues[0].1.is_closed());
    assert!(queues[1].1.is_closed());
}

#[tokio::test]
async fn a_message_to_a_thread_that_cannot_resume_is_refused() {
    let ops = Arc::new(FakeOps::default());
    let node = daemon(Arc::clone(&ops));
    node.attach(BTreeMap::new());

    let answer = node
        .handle(Frame::Deliver {
            version: FRAME_VERSION,
            thread_id: "thread-1".to_owned(),
            message: Message {
                id: "m-1".to_owned(),
                author_id: "owner".to_owned(),
                author_name: None,
                content: "again".to_owned(),
                attachments: Vec::new(),
            },
        })
        .await
        .expect("the frame is handled");
    assert_eq!(
        answer,
        vec![Frame::Rejected {
            version: FRAME_VERSION,
            thread_id: "thread-1".to_owned(),
            reason: RejectReason::NoSession,
            detail: None,
        }]
    );
}

#[tokio::test]
async fn ending_and_withdrawing_reach_the_session_runtime() {
    let ops = Arc::new(FakeOps::default());
    let node = daemon(Arc::clone(&ops));
    node.attach(BTreeMap::new());

    node.handle(Frame::End {
        version: FRAME_VERSION,
        thread_id: "thread-1".to_owned(),
        reason: EndCause::ThreadArchived,
    })
    .await
    .expect("the end is handled");
    node.handle(Frame::Withdraw {
        version: FRAME_VERSION,
        thread_id: "thread-1".to_owned(),
        message_id: "m-1".to_owned(),
    })
    .await
    .expect("the withdrawal is handled");

    assert_eq!(
        *ops.ended.lock().expect("the ended lock"),
        vec![("thread-1".to_owned(), EndCause::ThreadArchived)]
    );
    assert_eq!(
        *ops.withdrawn.lock().expect("the withdrawn lock"),
        vec![("thread-1".to_owned(), "m-1".to_owned())]
    );
}

#[tokio::test]
async fn a_frame_from_another_version_is_ignored() {
    let ops = Arc::new(FakeOps::default());
    let node = daemon(Arc::clone(&ops));
    node.attach(BTreeMap::new());

    let answer = node
        .handle(Frame::Start {
            version: FRAME_VERSION + 1,
            thread_id: "thread-1".to_owned(),
            spec: spec("acme"),
        })
        .await
        .expect("the frame is handled");

    assert!(answer.is_empty());
    assert!(ops.started.lock().expect("the started lock").is_empty());
}

/// Admission refuses an egress mode that is not proxy, before a session runs.
#[test]
fn admission_refuses_a_non_proxy_egress() {
    let rules = Admission::new(["acme"], EgressMode::Open);
    assert_eq!(
        rules.allows(&spec("acme")),
        Err(RejectReason::NonProxyEgress)
    );
}

/// A head that closes its link, as it does when it stops, leaves the node's
/// sessions running for the next link to drive.
#[tokio::test]
async fn a_head_closing_its_link_leaves_sessions_running() {
    let ops = Arc::new(FakeOps::default());
    let node = daemon(Arc::clone(&ops));
    node.attach(BTreeMap::new());
    node.handle(start("thread-1"))
        .await
        .expect("the session starts");

    let answer = node
        .handle(Frame::Shutdown {
            version: FRAME_VERSION,
        })
        .await
        .expect("the frame is handled");

    assert!(answer.is_empty());
    assert!(ops.ended.lock().expect("the ended lock").is_empty());
    assert_eq!(ops.sessions(), ["thread-1"]);
}

/// A handler of a link that was replaced may finish late. Clearing its
/// writer then must not take the newer link's writer away.
#[tokio::test]
async fn a_replaced_link_cannot_clear_the_new_links_writer() {
    let ops = Arc::new(FakeOps::default());
    let node = daemon(Arc::clone(&ops));
    let (_, _, old) = node.attach(BTreeMap::new());
    let (stale, _stale_added) = tokio::sync::mpsc::unbounded_channel();
    node.set_writer(old, stale);
    let (_, _, new) = node.attach(BTreeMap::new());
    let (writer, mut added) = tokio::sync::mpsc::unbounded_channel();
    node.set_writer(new, writer);

    node.clear_writer(old);
    let (late, _late_added) = tokio::sync::mpsc::unbounded_channel();
    node.set_writer(old, late);
    node.handle(start("thread-1"))
        .await
        .expect("the session starts");

    let (thread, _) = added
        .try_recv()
        .expect("the new link's writer got the queue");
    assert_eq!(thread, "thread-1");
}

/// The events behind that a node's heartbeat reports.
async fn behind(node: &NodeDaemon) -> u64 {
    let answer = node
        .handle(Frame::Hello {
            version: FRAME_VERSION,
            applied_seq: BTreeMap::new(),
            node: String::new(),
        })
        .await
        .expect("the frame is handled");
    let [Frame::Heartbeat { events_behind, .. }] = answer.as_slice() else {
        panic!("a heartbeat answers a heartbeat: {answer:?}");
    };
    *events_behind
}

/// The backlog a heartbeat reports shrinks as the link sends, rather than
/// staying measured from what the head named when the link opened.
#[tokio::test]
async fn the_backlog_counts_from_what_was_sent() {
    let ops = Arc::new(FakeOps::default());
    let node = daemon(Arc::clone(&ops));
    node.attach(BTreeMap::new());
    node.handle(start("thread-1"))
        .await
        .expect("the session starts");
    node.attach(BTreeMap::from([("thread-1".to_owned(), 2)]));
    assert_eq!(behind(&node).await, 8);

    node.sent("thread-1", 7);

    assert_eq!(behind(&node).await, 3);
}

/// A heartbeat carries the models the node serves and the usage windows it
/// last read, so the head can answer `!model` and `!usage` without asking.
#[tokio::test]
async fn a_heartbeat_reports_the_models_served_and_the_usage_read() {
    let ops = Arc::new(FakeOps::default());
    let catalog = crate::provider::discover::Catalog::default();
    catalog.replace(
        serde_json::Map::new(),
        vec![crate::provider::models::AvailableModel {
            provider: "acme".to_owned(),
            id: "muse-lite".to_owned(),
            default_level: None,
        }],
        BTreeMap::new(),
    );
    let window = crate::node::protocol::UsageWindow {
        provider: "acme".to_owned(),
        percentage: Some(42.0),
        resets_at: Some(1_700_000_000_000),
    };
    let node = NodeDaemon::new(NodeDaemonOptions {
        node: "node-1".to_owned(),
        ops,
        limits: limits(),
        provider429: Provider429Counter::default(),
        admission: Arc::new(Admission::new(["acme"], EgressMode::Proxy)),
        catalog,
        usage: Arc::new(std::sync::Mutex::new(vec![window.clone()])),
        refresh_models: None,
        memory: None,
        host_command: None,
        log: silent(),
        name: Arc::default(),
    });
    node.attach(BTreeMap::new());

    let answer = node
        .handle(Frame::Hello {
            version: FRAME_VERSION,
            applied_seq: BTreeMap::new(),
            node: String::new(),
        })
        .await
        .expect("the frame is handled");

    let [Frame::Heartbeat { models, usage, .. }] = answer.as_slice() else {
        panic!("a heartbeat answers a heartbeat: {answer:?}");
    };
    assert_eq!(
        models,
        &[crate::node::protocol::ServedModel {
            provider: "acme".to_owned(),
            id: "muse-lite".to_owned(),
        }]
    );
    assert_eq!(usage, &[window]);
}

/// A refresh ask runs the injected ask beside the link, so the frames
/// behind it are not held for the providers' answers.
#[tokio::test]
async fn a_refresh_models_frame_asks_the_providers_again() {
    let ops = Arc::new(FakeOps::default());
    let (asked, asked_rx) = tokio::sync::oneshot::channel::<()>();
    let asked = Arc::new(Mutex::new(Some(asked)));
    let refresh_models: RefreshModels = {
        let asked = Arc::clone(&asked);
        Arc::new(move || {
            let asked = Arc::clone(&asked);
            Box::pin(async move {
                if let Some(asked) = asked.lock().expect("the asked lock").take() {
                    let _ = asked.send(());
                }
                Vec::new()
            })
        })
    };
    let node = NodeDaemon::new(NodeDaemonOptions {
        node: "node-1".to_owned(),
        ops,
        limits: limits(),
        provider429: Provider429Counter::default(),
        admission: Arc::new(Admission::new(["acme"], EgressMode::Proxy)),
        catalog: crate::provider::discover::Catalog::default(),
        usage: Arc::default(),
        refresh_models: Some(refresh_models),
        memory: None,
        host_command: None,
        log: silent(),
        name: Arc::default(),
    });

    let frames = node
        .handle(Frame::RefreshModels {
            version: FRAME_VERSION,
            nonce: 7,
        })
        .await
        .expect("the frame is handled");
    assert!(frames.is_empty());
    tokio::time::timeout(std::time::Duration::from_secs(5), asked_rx)
        .await
        .expect("the providers were asked")
        .expect("the ask was signalled");

    // What the ask came to rides the next heartbeat, once.
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    let answer = node
        .handle(Frame::Hello {
            version: FRAME_VERSION,
            applied_seq: BTreeMap::new(),
            node: String::new(),
        })
        .await
        .expect("the frame is handled");
    let [Frame::Heartbeat { refresh, .. }] = answer.as_slice() else {
        panic!("a heartbeat answers a hello: {answer:?}");
    };
    let report = refresh.as_ref().expect("the heartbeat carries the report");
    assert_eq!(report.nonce, 7);
    assert!(report.providers.is_empty());

    let answer = node
        .handle(Frame::Hello {
            version: FRAME_VERSION,
            applied_seq: BTreeMap::new(),
            node: String::new(),
        })
        .await
        .expect("the frame is handled");
    let [Frame::Heartbeat { refresh, .. }] = answer.as_slice() else {
        panic!("a heartbeat answers a hello: {answer:?}");
    };
    assert!(refresh.is_none(), "the report is sent once");
}

/// A command the head relays runs on this node and is answered under the
/// nonce it came with.
#[tokio::test]
async fn a_relayed_command_is_run_and_answered() {
    let ran: Arc<Mutex<Vec<String>>> = Arc::default();
    let into = Arc::clone(&ran);
    let mut options = daemon(Arc::new(FakeOps::default())).options;
    options.host_command = Some(Arc::new(move |message: crate::node::protocol::Message| {
        into.lock().expect("ran").push(message.content);
        Box::pin(async { Relayed::Said(Answer::Text("collected".to_owned())) })
    }));
    let node = NodeDaemon::new(options);

    let answered = node
        .handle(Frame::Command {
            version: FRAME_VERSION,
            nonce: 9,
            message: crate::node::protocol::Message {
                id: "m1".to_owned(),
                author_id: "u1".to_owned(),
                author_name: None,
                content: "!gc".to_owned(),
                attachments: Vec::new(),
            },
        })
        .await
        .expect("the command is handled");

    assert_eq!(*ran.lock().expect("ran"), vec!["!gc".to_owned()]);
    assert_eq!(
        answered,
        vec![Frame::Answered {
            version: FRAME_VERSION,
            nonce: 9,
            answer: Relayed::Said(Answer::Text("collected".to_owned())),
        }]
    );
}

/// The head's answer about memory reaches the session that asked, and a
/// closed link fails asks made through it.
#[tokio::test]
async fn memory_is_asked_of_the_head_over_the_current_link() {
    let head = Arc::new(HeadMemory::default());
    let mut options = daemon(Arc::new(FakeOps::default())).options;
    options.memory = Some(Arc::clone(&head));
    let node = Arc::new(NodeDaemon::new(options));
    let (_, _, generation) = node.attach(BTreeMap::new());

    let sent: Arc<Mutex<Vec<u64>>> = Arc::default();
    let into = Arc::clone(&sent);
    node.link_memory(
        generation,
        Box::new(move |nonce, _| {
            into.lock().expect("sent").push(nonce);
            Ok(())
        }),
    );
    let memory = Memory::Head(Arc::clone(&head));
    let asking = tokio::spawn(async move { memory.display_name("u1").await });
    let nonce = loop {
        if let Some(nonce) = sent.lock().expect("sent").first() {
            break *nonce;
        }
        tokio::task::yield_now().await;
    };
    node.handle(Frame::Recalled {
        version: FRAME_VERSION,
        nonce,
        answer: MemoryAnswer::Name(Some("Ajam".to_owned())),
    })
    .await
    .expect("the answer is handled");
    assert_eq!(
        asking.await.expect("the ask ran"),
        Ok(Some("Ajam".to_owned()))
    );

    node.clear_writer(generation);
    let failed = Memory::Head(head)
        .display_name("u1")
        .await
        .expect_err("the link is gone");
    assert!(failed.contains("no head is linked"), "{failed}");
}
