//! Tests for static placement, driven by fake nodes and scripted answers.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use super::{ConfiguredNode, Dial, FrameReader, PlacementFailure, Placer, SessionLink};
use crate::config::schema::{FleetConfig, LimitsConfig, NodeConfig};
use crate::log::{LogFields, Logger};
use crate::node::protocol::{EndCause, FRAME_VERSION, Frame, Limits, Message, RejectReason, Spec};

fn limits() -> LimitsConfig {
    limits_with(1, 1, 1)
}

fn limits_with(turns: u32, sessions: u32, queue: u32) -> LimitsConfig {
    LimitsConfig {
        max_concurrent_turns: turns,
        max_live_sessions: sessions,
        max_queue_length: queue,
        max_queue_wait_ms: 1_000,
        allowed_attachment_hosts: Vec::new(),
    }
}

fn advertised(turns: u32, sessions: u32, queue: u32) -> Limits {
    Limits {
        max_concurrent_turns: turns,
        max_live_sessions: sessions,
        max_queue_length: queue,
    }
}

fn node(name: &str) -> NodeConfig {
    node_with(name, limits())
}

fn node_with(name: &str, limits: LimitsConfig) -> NodeConfig {
    NodeConfig {
        name: name.to_owned(),
        address: format!("ssh://{name}.example"),
        identity_file: format!("/state/head/{name}"),
        limits,
    }
}

fn fleet(names: &[&str]) -> Option<FleetConfig> {
    if names.is_empty() {
        return None;
    }
    Some(fleet_with(names.iter().map(|name| node(name)).collect()))
}

fn fleet_with(nodes: Vec<NodeConfig>) -> FleetConfig {
    FleetConfig { nodes, epoch: 0 }
}

fn silent() -> Logger {
    Logger::new(LogFields::new(), Arc::new(|_level, _line| {}))
}

fn spec() -> Spec {
    Spec {
        project: "project".to_owned(),
        model: "model".to_owned(),
        provider: "provider".to_owned(),
        initial_prompt: "hello".to_owned(),
        author_id: "owner".to_owned(),
        author_name: Some("OctoCat".to_owned()),
        attachments: Vec::new(),
    }
}

/// A fake session whose first answer is scripted and whose start is recorded.
struct FakeSession {
    name: String,
    answer: Frame,
    started: Arc<Mutex<Vec<(String, Spec)>>>,
    alive: Arc<Mutex<Vec<String>>>,
}

impl SessionLink for FakeSession {
    fn start(&mut self, thread: &str, spec: &Spec) -> Result<(), String> {
        self.started
            .lock()
            .expect("the started lock")
            .push((thread.to_owned(), spec.clone()));
        Ok(())
    }

    fn reply(&mut self) -> Result<Frame, String> {
        Ok(self.answer.clone())
    }

    fn deliver(&mut self, _thread: &str, _message: &Message) -> Result<(), String> {
        Ok(())
    }

    fn end(&mut self, _thread: &str, _cause: EndCause) -> Result<(), String> {
        Ok(())
    }

    fn withdraw(&mut self, _thread: &str, _message_id: &str) -> Result<(), String> {
        Ok(())
    }

    fn shutdown(&mut self) -> Result<(), String> {
        Ok(())
    }

    fn take_reader(&mut self) -> Option<Box<dyn FrameReader>> {
        None
    }
}

impl Drop for FakeSession {
    fn drop(&mut self) {
        self.alive
            .lock()
            .expect("the alive lock")
            .push(format!("dropped:{}", self.name));
    }
}

/// A dial that hands out scripted answers in configured order.
#[derive(Default)]
struct FakeDial {
    answers: Mutex<Vec<Frame>>,
    dialed: Mutex<Vec<String>>,
    started: Arc<Mutex<Vec<(String, Spec)>>>,
    alive: Arc<Mutex<Vec<String>>>,
    fail: Mutex<Option<String>>,
}

impl FakeDial {
    /// A dial whose nodes answer in the given order.
    fn with(answers: Vec<Frame>) -> Self {
        Self {
            answers: Mutex::new(answers),
            ..Self::default()
        }
    }

    /// A dial that fails the named node's link.
    fn failing(node: &str, detail: &str) -> Self {
        Self {
            fail: Mutex::new(Some(format!("{node}:{detail}"))),
            ..Self::default()
        }
    }
}

impl Dial for FakeDial {
    fn dial(&self, node: &ConfiguredNode) -> Result<Box<dyn SessionLink>, String> {
        self.dialed
            .lock()
            .expect("the dialed lock")
            .push(node.name.clone());
        if let Some(failure) = self.fail.lock().expect("the fail lock").as_deref() {
            let (name, detail) = failure.split_once(':').expect("a name and a detail");
            if name == node.name {
                return Err(detail.to_owned());
            }
        }
        let mut answers = self.answers.lock().expect("the answers lock");
        let answer = if answers.is_empty() {
            Frame::Hello {
                version: FRAME_VERSION,
                applied_seq: BTreeMap::new(),
            }
        } else {
            answers.remove(0)
        };
        Ok(Box::new(FakeSession {
            name: node.name.clone(),
            answer,
            started: Arc::clone(&self.started),
            alive: Arc::clone(&self.alive),
        }))
    }
}

fn rejected(reason: RejectReason) -> Frame {
    Frame::Rejected {
        version: FRAME_VERSION,
        thread_id: "thread".to_owned(),
        reason,
    }
}

#[test]
fn the_first_node_admits_the_start() {
    let dial = FakeDial::with(vec![Frame::Hello {
        version: FRAME_VERSION,
        applied_seq: BTreeMap::new(),
    }]);
    let placer = Placer::new(fleet(&["build-1", "build-2"]).as_ref(), &dial, silent());

    let admitted = placer.place(&spec(), "thread").expect("the first admits");
    assert_eq!(admitted.node, "build-1");
    assert_eq!(
        *dial.dialed.lock().expect("the dialed lock"),
        vec!["build-1".to_owned()],
        "later nodes were dialed after one admitted"
    );
    let started = dial.started.lock().expect("the started lock");
    assert_eq!(started.len(), 1);
    assert_eq!(started[0].0, "thread");
    assert_eq!(started[0].1, spec());
}

#[test]
fn a_rejection_retries_the_next_node_and_reports_the_reason() {
    let dial = FakeDial::with(vec![
        rejected(RejectReason::UnknownProvider),
        Frame::Hello {
            version: FRAME_VERSION,
            applied_seq: BTreeMap::new(),
        },
    ]);
    let placer = Placer::new(fleet(&["build-1", "build-2"]).as_ref(), &dial, silent());

    let admitted = placer.place(&spec(), "thread").expect("the second admits");
    assert_eq!(admitted.node, "build-2");
    assert_eq!(
        *dial.dialed.lock().expect("the dialed lock"),
        vec!["build-1".to_owned(), "build-2".to_owned()]
    );
    assert_eq!(
        dial.started.lock().expect("the started lock").len(),
        2,
        "both nodes got the start"
    );
}

#[test]
fn all_rejections_report_the_last_reason() {
    let dial = FakeDial::with(vec![
        rejected(RejectReason::UnknownProvider),
        rejected(RejectReason::AtCapacity),
        rejected(RejectReason::NonProxyEgress),
    ]);
    let placer = Placer::new(
        fleet(&["build-1", "build-2", "build-3"]).as_ref(),
        &dial,
        silent(),
    );

    let Err(failure) = placer.place(&spec(), "thread") else {
        panic!("every node refused");
    };
    assert_eq!(
        failure,
        PlacementFailure::AllRejected {
            node: "build-3".to_owned(),
            reason: RejectReason::NonProxyEgress,
        }
    );
    assert!(failure.to_string().contains("NonProxyEgress"));
    assert_eq!(
        *dial.dialed.lock().expect("the dialed lock"),
        vec![
            "build-1".to_owned(),
            "build-2".to_owned(),
            "build-3".to_owned()
        ]
    );
}

#[test]
fn no_nodes_fails_clearly_without_dialing() {
    let dial = FakeDial::default();
    let placer = Placer::new(fleet(&[]).as_ref(), &dial, silent());

    let Err(failure) = placer.place(&spec(), "thread") else {
        panic!("no nodes");
    };
    assert_eq!(failure, PlacementFailure::NoNodes);
    assert!(failure.to_string().contains("no nodes are configured"));
    assert!(dial.dialed.lock().expect("the dialed lock").is_empty());
}

#[test]
fn a_rejection_does_not_leave_a_phantom_session() {
    let dial = FakeDial::with(vec![
        rejected(RejectReason::AtCapacity),
        Frame::Hello {
            version: FRAME_VERSION,
            applied_seq: BTreeMap::new(),
        },
    ]);
    let placer = Placer::new(fleet(&["build-1", "build-2"]).as_ref(), &dial, silent());

    let admitted = placer.place(&spec(), "thread").expect("the second admits");
    assert_eq!(admitted.node, "build-2");
    let alive = dial.alive.lock().expect("the alive lock");
    assert_eq!(
        *alive,
        vec!["dropped:build-1".to_owned()],
        "the refusing node kept no open session"
    );
}

#[test]
fn a_failed_link_is_reported_with_the_node_name() {
    let dial = FakeDial::failing("build-1", "connection refused");
    let placer = Placer::new(fleet(&["build-1", "build-2"]).as_ref(), &dial, silent());

    let Err(failure) = placer.place(&spec(), "thread") else {
        panic!("the link failed");
    };
    assert_eq!(
        failure,
        PlacementFailure::LinkFailed {
            node: "build-1".to_owned(),
            detail: "connection refused".to_owned(),
        }
    );
    assert_eq!(
        *dial.dialed.lock().expect("the dialed lock"),
        vec!["build-1".to_owned()],
        "a link failure does not move on to another node"
    );
}

#[test]
fn only_configured_nodes_are_tried_in_configured_order() {
    let dial = FakeDial::with(vec![
        rejected(RejectReason::AtCapacity),
        rejected(RejectReason::AtCapacity),
    ]);
    let placer = Placer::new(fleet(&["build-2", "build-1"]).as_ref(), &dial, silent());

    assert_eq!(
        placer
            .nodes()
            .iter()
            .map(|node| node.name.as_str())
            .collect::<Vec<_>>(),
        vec!["build-2", "build-1"]
    );
    let Err(failure) = placer.place(&spec(), "thread") else {
        panic!("the only configured node refused");
    };
    assert_eq!(
        failure,
        PlacementFailure::AllRejected {
            node: "build-1".to_owned(),
            reason: RejectReason::AtCapacity,
        }
    );
}

#[test]
fn a_node_at_its_own_session_cap_is_skipped_without_a_dial() {
    let dial = FakeDial::default();
    let placer = Placer::new(
        Some(fleet_with(vec![
            node_with("build-1", limits_with(2, 1, 2)),
            node_with("build-2", limits_with(2, 2, 2)),
        ]))
        .as_ref(),
        &dial,
        silent(),
    );

    let first = placer
        .place(&spec(), "first")
        .expect("the first node admits");
    assert_eq!(first.node, "build-1");
    let second = placer
        .place(&spec(), "second")
        .expect("the second node admits");
    assert_eq!(second.node, "build-2");

    assert_eq!(
        *dial.dialed.lock().expect("the dialed lock"),
        vec!["build-1".to_owned(), "build-2".to_owned()],
        "the full node was not dialled for the second start"
    );
}

#[test]
fn a_full_node_reports_at_capacity_when_no_other_node_has_room() {
    let dial = FakeDial::default();
    let placer = Placer::new(fleet(&["build-1"]).as_ref(), &dial, silent());

    let first = placer
        .place(&spec(), "first")
        .expect("the node admits once");
    assert_eq!(first.reservation.node(), "build-1");
    assert_eq!(first.reservation.thread(), "first");

    let Err(failure) = placer.place(&spec(), "second") else {
        panic!("the node has no room for a second session");
    };
    assert_eq!(
        failure,
        PlacementFailure::AllRejected {
            node: "build-1".to_owned(),
            reason: RejectReason::AtCapacity,
        }
    );
    assert_eq!(
        *dial.dialed.lock().expect("the dialed lock"),
        vec!["build-1".to_owned()],
        "the full node was not dialled again"
    );
}

#[test]
fn the_fleet_sum_cap_refuses_when_nodes_together_are_exhausted() {
    let dial = FakeDial::default();
    let placer = Placer::new(fleet(&["build-1", "build-2"]).as_ref(), &dial, silent());

    let first = placer.place(&spec(), "first").expect("the first admits");
    let second = placer.place(&spec(), "second").expect("the second admits");
    assert_eq!(first.node, "build-1");
    assert_eq!(second.node, "build-2");

    let Err(failure) = placer.place(&spec(), "third") else {
        panic!("the fleet sum is exhausted even though each node has room");
    };
    assert_eq!(
        failure,
        PlacementFailure::AllRejected {
            node: "build-2".to_owned(),
            reason: RejectReason::AtCapacity,
        }
    );
    assert_eq!(
        *dial.dialed.lock().expect("the dialed lock"),
        vec!["build-1".to_owned(), "build-2".to_owned()],
        "no node was dialled for the third start"
    );
}

#[test]
fn the_fleet_sum_is_enforced_even_when_each_node_still_has_room() {
    let dial = FakeDial::default();
    let mut placer = Placer::new(fleet(&["build-1", "build-2"]).as_ref(), &dial, silent());
    assert!(placer.advertise("build-1", advertised(4, 4, 4)));
    assert!(placer.advertise("build-2", advertised(4, 4, 4)));

    let first = placer.place(&spec(), "first").expect("the first admits");
    let second = placer.place(&spec(), "second").expect("the second admits");
    assert_eq!(first.node, "build-1");
    assert_eq!(second.node, "build-1");

    let Err(failure) = placer.place(&spec(), "third") else {
        panic!("the fleet sum is two even though both nodes advertise four");
    };
    assert_eq!(
        failure,
        PlacementFailure::AllRejected {
            node: "build-2".to_owned(),
            reason: RejectReason::AtCapacity,
        }
    );
    assert_eq!(
        *dial.dialed.lock().expect("the dialed lock"),
        vec!["build-1".to_owned(), "build-1".to_owned()],
        "no node was dialled after the fleet filled"
    );
}

#[test]
fn changing_advertised_limits_is_seen_on_the_next_start() {
    let dial = FakeDial::default();
    let mut placer = Placer::new(fleet(&["build-1", "build-2"]).as_ref(), &dial, silent());

    let first = placer.place(&spec(), "first").expect("the node admits");
    assert_eq!(first.node, "build-1");
    assert!(!placer.advertise("build-3", advertised(2, 2, 2)));
    assert!(placer.advertise("build-2", advertised(0, 0, 0)));

    let Err(failure) = placer.place(&spec(), "second") else {
        panic!("the lowered cap refuses a further start");
    };
    assert_eq!(
        failure,
        PlacementFailure::AllRejected {
            node: "build-2".to_owned(),
            reason: RejectReason::AtCapacity,
        }
    );

    assert!(placer.advertise("build-2", advertised(2, 2, 2)));
    let second = placer
        .place(&spec(), "third")
        .expect("the raised cap admits another");
    assert_eq!(second.node, "build-2");
    assert_eq!(
        *dial.dialed.lock().expect("the dialed lock"),
        vec!["build-1".to_owned(), "build-2".to_owned()],
        "only admitted starts opened a link"
    );
}

#[test]
fn releasing_a_reservation_frees_capacity_for_the_next_start() {
    let dial = FakeDial::default();
    let placer = Placer::new(fleet(&["build-1"]).as_ref(), &dial, silent());

    let first = placer.place(&spec(), "first").expect("the node admits");
    assert!(placer.place(&spec(), "second").is_err(), "the node is full");
    placer.release(&first.reservation);
    let third = placer
        .place(&spec(), "third")
        .expect("the freed slot admits another");
    assert_eq!(third.node, "build-1");
    assert_eq!(
        *dial.dialed.lock().expect("the dialed lock"),
        vec!["build-1".to_owned(), "build-1".to_owned()],
        "the full node was not dialled while exhausted"
    );
}
