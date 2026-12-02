//! Tests for the fleet's node list and its capacity accounting.

use super::Placer;
use crate::config::schema::{FleetConfig, LimitsConfig, NodeConfig};
use crate::node::protocol::{Limits, RejectReason};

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

fn placer(nodes: Vec<NodeConfig>) -> Placer {
    Placer::new(Some(&FleetConfig { nodes, epoch: 0 }))
}

#[test]
fn only_configured_nodes_are_listed_in_configured_order() {
    let placer = placer(vec![node("build-2"), node("build-1")]);
    let names: Vec<&str> = placer
        .nodes()
        .iter()
        .map(|node| node.name.as_str())
        .collect();
    assert_eq!(names, ["build-2", "build-1"]);
    assert!(placer.node("build-1").is_some());
    assert!(placer.node("build-3").is_none());
    assert!(Placer::new(None).nodes().is_empty());
}

#[test]
fn a_node_at_its_own_session_cap_refuses_while_another_has_room() {
    let placer = placer(vec![
        node_with("build-1", limits_with(2, 1, 2)),
        node_with("build-2", limits_with(2, 2, 2)),
    ]);
    let capacity = placer.capacity();

    let first = capacity.try_reserve("build-1", "first").expect("room");
    assert_eq!(first.node(), "build-1");
    assert_eq!(first.thread(), "first");
    assert_eq!(
        capacity.try_reserve("build-1", "second").err(),
        Some(RejectReason::AtCapacity)
    );
    assert!(capacity.try_reserve("build-2", "second").is_ok());
}

#[test]
fn the_fleet_sum_cap_refuses_when_nodes_together_are_exhausted() {
    let placer = placer(vec![node("build-1"), node("build-2")]);
    let capacity = placer.capacity();

    assert!(capacity.try_reserve("build-1", "first").is_ok());
    assert!(capacity.try_reserve("build-2", "second").is_ok());
    for name in ["build-1", "build-2"] {
        assert_eq!(
            capacity.try_reserve(name, "third").err(),
            Some(RejectReason::AtCapacity)
        );
    }
}

/// A node that later advertises more cannot take the fleet past the size
/// the operator enrolled.
#[test]
fn the_fleet_sum_is_enforced_even_when_each_node_still_has_room() {
    let placer = placer(vec![node("build-1"), node("build-2")]);
    let capacity = placer.capacity();
    assert!(capacity.set_limits("build-1", advertised(4, 4, 4)));
    assert!(capacity.set_limits("build-2", advertised(4, 4, 4)));

    assert!(capacity.try_reserve("build-1", "first").is_ok());
    assert!(capacity.try_reserve("build-1", "second").is_ok());
    assert_eq!(
        capacity.try_reserve("build-2", "third").err(),
        Some(RejectReason::AtCapacity)
    );
}

#[test]
fn changing_advertised_limits_is_seen_on_the_next_reservation() {
    let placer = placer(vec![node("build-1"), node("build-2")]);
    let capacity = placer.capacity();
    assert!(!capacity.set_limits("build-3", advertised(2, 2, 2)));

    assert!(capacity.set_limits("build-2", advertised(0, 0, 0)));
    assert_eq!(
        capacity.try_reserve("build-2", "first").err(),
        Some(RejectReason::AtCapacity)
    );
    assert!(capacity.set_limits("build-2", advertised(2, 2, 2)));
    assert!(capacity.try_reserve("build-2", "first").is_ok());
}

#[test]
fn releasing_a_reservation_frees_capacity() {
    let placer = placer(vec![node("build-1")]);
    let capacity = placer.capacity();

    let first = capacity.try_reserve("build-1", "first").expect("room");
    assert!(capacity.try_reserve("build-1", "second").is_err());
    capacity.release(&first);
    assert!(capacity.try_reserve("build-1", "third").is_ok());
}
