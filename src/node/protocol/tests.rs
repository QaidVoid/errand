//! Tests for the frame boundary and the event classes.

use std::collections::BTreeMap;

use serde_json::Value;

use super::{FRAME_VERSION, Frame, Limits, SessionViewClass, Spec, class_of};
use crate::session::event::{
    Card, CardColor, EndReason, NoticeLevel, ReactionOutcome, SessionEvent, SessionUsage,
    ToolActivity, ToolResult,
};

/// Placeholder values carrying the markers the link must never see.
const MARKERS: [&str; 4] = ["secret-token", "sk-key", "authorization", "egress"];

fn spec() -> Spec {
    Spec {
        model: "model".to_owned(),
        provider: "provider".to_owned(),
        initial_prompt: "prompt".to_owned(),
        author_id: "owner".to_owned(),
        author_name: Some("OctoCat".to_owned()),
        attachments: Vec::new(),
    }
}

fn limits() -> Limits {
    Limits {
        max_concurrent_turns: 1,
        max_live_sessions: 2,
        max_queue_length: 3,
    }
}

fn usage() -> SessionUsage {
    SessionUsage {
        input: 1,
        output: 2,
        cache_read: 0,
        cache_write: 0,
        total_tokens: 3,
        cost: 0.0,
        context_tokens: 4,
        context_window: None,
        turns: 1,
        model: None,
    }
}

fn tool_result() -> ToolResult {
    ToolResult {
        id: "call".to_owned(),
        name: "tool".to_owned(),
        failed: false,
        output: "done".to_owned(),
    }
}

/// Events that change the conversation or its recorded state.
fn durable_events() -> Vec<SessionEvent> {
    use crate::session::event::Delegated;
    vec![
        SessionEvent::Post {
            text: "text".to_owned(),
            card: None,
        },
        SessionEvent::Prompt {
            author: "author".to_owned(),
            text: "text".to_owned(),
            id: None,
            withdrawn: false,
            from_interface: false,
        },
        SessionEvent::Aside {
            author: "author".to_owned(),
            text: "text".to_owned(),
            id: None,
            withdrawn: false,
            from_interface: false,
        },
        SessionEvent::Notice {
            text: "text".to_owned(),
            level: NoticeLevel::Started,
            card: None,
        },
        SessionEvent::Question {
            text: "text".to_owned(),
            title: "title".to_owned(),
            message: None,
            choices: Vec::new(),
        },
        SessionEvent::Reply {
            text: "text".to_owned(),
            command: "command".to_owned(),
            card: None,
        },
        SessionEvent::ToolResult {
            result: tool_result(),
        },
        SessionEvent::Delegation {
            delegated: Delegated {
                question: "question".to_owned(),
                model: None,
                describes: None,
                answer: None,
                refused: None,
                tokens: None,
                kept_out: None,
            },
        },
        SessionEvent::Diff {
            path: "path".to_owned(),
            added: 1,
            removed: 0,
            body: "body".to_owned(),
            cause: None,
        },
        SessionEvent::Attachment {
            name: "name".to_owned(),
            size: 1,
            file: None,
            caption: None,
        },
        SessionEvent::Upload {
            name: "name".to_owned(),
            bytes: vec![1],
            caption: "caption".to_owned(),
        },
        SessionEvent::Usage { usage: usage() },
        SessionEvent::Reaction {
            message_id: "message".to_owned(),
            outcome: ReactionOutcome::Accepted,
        },
        SessionEvent::BeginTurn { turn: 1 },
        SessionEvent::Close {
            reason: EndReason::Stopped,
        },
    ]
}

/// Events that describe the presentation of a moment.
fn live_events() -> Vec<SessionEvent> {
    vec![
        SessionEvent::Thinking {
            text: "text".to_owned(),
        },
        SessionEvent::Activity {
            line: "line".to_owned(),
            tool: Some(ToolActivity {
                id: None,
                name: "tool".to_owned(),
                target: None,
                failed: None,
            }),
        },
        SessionEvent::Waiting { text: None },
        SessionEvent::Busy { busy: true },
        SessionEvent::BackgroundAgents { running: 1 },
    ]
}

/// One event of every variant, paired with the class it must have.
fn events() -> Vec<(SessionEvent, SessionViewClass)> {
    let durable = durable_events()
        .into_iter()
        .map(|event| (event, SessionViewClass::Durable));
    let live = live_events()
        .into_iter()
        .map(|event| (event, SessionViewClass::Live));
    durable.chain(live).collect()
}

/// The whole frame stream, so a new variant cannot be left out of a test.
fn frames() -> Vec<Frame> {
    let (event, _) = events()
        .into_iter()
        .next()
        .expect("the event table is not empty");
    vec![
        Frame::Start {
            version: FRAME_VERSION,
            thread_id: "thread".to_owned(),
            spec: spec(),
        },
        Frame::Started {
            version: FRAME_VERSION,
            thread_id: "thread".to_owned(),
        },
        Frame::Rejected {
            version: FRAME_VERSION,
            thread_id: "thread".to_owned(),
            reason: super::RejectReason::UnknownProvider,
            detail: Some("no provider here serves `x`".to_owned()),
        },
        Frame::Deliver {
            version: FRAME_VERSION,
            thread_id: "thread".to_owned(),
            message: super::Message {
                id: "message".to_owned(),
                author_id: "owner".to_owned(),
                author_name: Some("OctoCat".to_owned()),
                content: "again".to_owned(),
                attachments: vec![super::Attachment {
                    id: "file".to_owned(),
                    name: "note.txt".to_owned(),
                    url: "https://cdn.example/note.txt".to_owned(),
                    size: 4,
                    content_type: Some("text/plain".to_owned()),
                }],
            },
        },
        Frame::End {
            version: FRAME_VERSION,
            thread_id: "thread".to_owned(),
            reason: super::EndCause::ThreadArchived,
        },
        Frame::Hello {
            version: FRAME_VERSION,
            applied_seq: BTreeMap::from([("thread".to_owned(), 7)]),
            node: String::new(),
        },
        Frame::Heartbeat {
            version: FRAME_VERSION,
            node: "node".to_owned(),
            sessions: 1,
            queue: 2,
            events_behind: 3,
            provider_429: 5,
            limits: limits(),
            models: Vec::new(),
            aliases: BTreeMap::new(),
            usage: Vec::new(),
            refresh: None,
        },
        Frame::Gap {
            version: FRAME_VERSION,
            thread_id: "thread".to_owned(),
            from_seq: 1,
            to_seq: 2,
            reason: super::GapReason::NotHeld,
        },
        Frame::Withdraw {
            version: FRAME_VERSION,
            thread_id: "thread".to_owned(),
            message_id: "message".to_owned(),
        },
        Frame::Event {
            version: FRAME_VERSION,
            thread_id: "thread".to_owned(),
            seq: 1,
            event,
        },
        Frame::Shutdown {
            version: FRAME_VERSION,
        },
        Frame::NodeLost {
            version: FRAME_VERSION,
            reason: super::LostReason::Disconnected,
        },
    ]
    .into_iter()
    .chain(asks())
    .collect()
}

/// The frames that ask the other side something and wait for its answer.
fn asks() -> Vec<Frame> {
    vec![
        Frame::Recall {
            version: FRAME_VERSION,
            nonce: 3,
            ask: crate::memory::handle::MemoryAsk::Remember {
                scope: crate::memory::store::Scope::User,
                subject: "u1".to_owned(),
                fact: "prefers jj".to_owned(),
                session_id: "s1".to_owned(),
                now: 1,
            },
        },
        Frame::Recalled {
            version: FRAME_VERSION,
            nonce: 3,
            answer: crate::memory::handle::MemoryAnswer::Facts(vec![crate::memory::store::Fact {
                id: 1,
                fact: "prefers jj".to_owned(),
                created_at: 1,
            }]),
        },
        Frame::Command {
            version: FRAME_VERSION,
            nonce: 4,
            message: super::Message {
                id: "m1".to_owned(),
                author_id: "u1".to_owned(),
                author_name: None,
                content: "!gc status".to_owned(),
                attachments: Vec::new(),
            },
        },
        Frame::Answered {
            version: FRAME_VERSION,
            nonce: 4,
            answer: super::Relayed::Said(crate::session::event::Answer::Text(
                "nothing is cold".to_owned(),
            )),
        },
        Frame::Answered {
            version: FRAME_VERSION,
            nonce: 5,
            answer: super::Relayed::File {
                name: "lighthouse.png".to_owned(),
                bytes: vec![1, 2, 3],
                caption: "a lighthouse".to_owned(),
            },
        },
    ]
}

/// The field names a frame may serialize. Anything else is a new way to
/// carry data across the link and has to be considered at the boundary.
const ALLOWED_KEYS: &[&str] = &[
    "type",
    "version",
    "threadId",
    "detail",
    "spec",
    "model",
    "provider",
    "initialPrompt",
    "authorId",
    "authorName",
    "attachments",
    "content",
    "contentType",
    "url",
    "message",
    "reason",
    "appliedSeq",
    "thread",
    "node",
    "sessions",
    "queue",
    "eventsBehind",
    "chat429",
    "provider429",
    "identifyCount",
    "pollCount",
    "notModifiedCount",
    "limits",
    "maxConcurrentTurns",
    "maxLiveSessions",
    "maxQueueLength",
    "fromSeq",
    "toSeq",
    "messageId",
    "seq",
    "event",
    "call",
    "text",
    "card",
    "level",
    "color",
    "title",
    "description",
    "fields",
    "footer",
    "pages",
    "name",
    "value",
    "inline",
    "label",
    "author",
    "id",
    "withdrawn",
    "fromInterface",
    "choices",
    "command",
    "result",
    "output",
    "failed",
    "line",
    "tool",
    "target",
    "question",
    "describes",
    "answer",
    "refused",
    "tokens",
    "keptOut",
    "path",
    "added",
    "removed",
    "body",
    "cause",
    "size",
    "file",
    "caption",
    "bytes",
    "usage",
    "input",
    "cacheRead",
    "cacheWrite",
    "totalTokens",
    "cost",
    "contextTokens",
    "contextWindow",
    "turns",
    "outcome",
    "busy",
    "running",
    "turn",
    "nonce",
    "ask",
    "op",
    "scope",
    "subject",
    "fact",
    "sessionId",
    "now",
    "facts",
    "createdAt",
    "said",
];

fn keys(value: &Value, into: &mut Vec<String>) {
    match value {
        Value::Object(map) => {
            for (key, nested) in map {
                into.push(key.clone());
                keys(nested, into);
            }
        }
        Value::Array(items) => {
            for item in items {
                keys(item, into);
            }
        }
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => {}
    }
}

#[test]
fn every_frame_is_versioned_and_round_trips() {
    for frame in frames() {
        let bytes = serde_json::to_string(&frame).expect("the frame serializes");
        let value: Value = serde_json::from_str(&bytes).expect("the frame is JSON");
        assert_eq!(value["version"], FRAME_VERSION, "{bytes}");
        let back: Frame = serde_json::from_str(&bytes).expect("the frame deserializes");
        assert_eq!(back, frame, "{bytes}");
    }
}

/// A refusal from a node that predates refusal words still reads, as one
/// with no words beyond its reason.
#[test]
fn a_refusal_without_words_still_reads() {
    let frame: Frame = serde_json::from_str(
        r#"{"type":"rejected","version":1,"threadId":"t","reason":"atCapacity"}"#,
    )
    .expect("an older refusal deserializes");
    assert_eq!(
        frame,
        Frame::Rejected {
            version: 1,
            thread_id: "t".to_owned(),
            reason: super::RejectReason::AtCapacity,
            detail: None,
        }
    );
}

#[test]
fn no_frame_can_carry_a_secret_or_a_route() {
    for frame in frames() {
        let bytes = serde_json::to_string(&frame).expect("the frame serializes");
        for marker in MARKERS {
            assert!(!bytes.contains(marker), "a frame exposed {marker}: {bytes}");
        }
        let value: Value = serde_json::from_str(&bytes).expect("the frame is JSON");
        let mut present = Vec::new();
        keys(&value, &mut present);
        for key in &present {
            assert!(
                ALLOWED_KEYS.contains(&key.as_str()),
                "a frame introduced a field it must not carry: {key}"
            );
        }
        assert!(
            !present.iter().any(|key| key.contains("egress")
                || key.eq_ignore_ascii_case("mode")
                || key.contains("credential")
                || key.contains("token")
                || key.contains("header")),
            "a frame exposed a route or egress setting: {bytes}"
        );
    }
}

#[test]
fn every_event_has_one_durable_or_live_class() {
    let table = events();
    let expected = [
        "post",
        "prompt",
        "aside",
        "notice",
        "thinking",
        "question",
        "reply",
        "toolResult",
        "activity",
        "delegation",
        "diff",
        "attachment",
        "upload",
        "usage",
        "waiting",
        "reaction",
        "busy",
        "backgroundAgents",
        "beginTurn",
        "close",
    ];
    let named = table
        .iter()
        .map(|(event, _)| {
            serde_json::to_value(event).expect("the event serializes")["call"]
                .as_str()
                .expect("an event has a call name")
                .to_owned()
        })
        .collect::<Vec<_>>();
    let mut sorted = named.clone();
    sorted.sort_unstable();
    let mut wanted = expected.to_vec();
    wanted.sort_unstable();
    assert_eq!(sorted, wanted);
    for (index, (event, class)) in table.iter().enumerate() {
        assert_eq!(class_of(event), *class, "{}", named[index]);
    }
    assert!(
        table
            .iter()
            .any(|(_, class)| *class == SessionViewClass::Durable)
    );
    assert!(
        table
            .iter()
            .any(|(_, class)| *class == SessionViewClass::Live)
    );
}

#[test]
fn an_event_frame_carries_only_the_event_and_its_sequence() {
    let (event, _) = events()
        .into_iter()
        .next()
        .expect("the event table is not empty");
    let frame = Frame::Event {
        version: FRAME_VERSION,
        thread_id: "thread".to_owned(),
        seq: 7,
        event,
    };
    let value = serde_json::to_value(&frame).expect("the frame serializes");
    assert_eq!(value["seq"], 7);
    assert_eq!(value["threadId"], "thread");
    let keys = value.as_object().expect("a frame is an object");
    assert_eq!(keys.len(), 5, "version, type, thread, seq and event");
    assert!(keys.contains_key("event"));
}

#[test]
fn hello_carries_one_applied_sequence_per_session() {
    let applied_seq = BTreeMap::from([("alpha".to_owned(), 3), ("beta".to_owned(), 9)]);
    let frame = Frame::Hello {
        version: FRAME_VERSION,
        applied_seq: applied_seq.clone(),
        node: String::new(),
    };
    let bytes = serde_json::to_string(&frame).expect("the frame serializes");
    let value: serde_json::Value = serde_json::from_str(&bytes).expect("the frame is JSON");
    assert_eq!(value["appliedSeq"]["alpha"], 3);
    assert_eq!(value["appliedSeq"]["beta"], 9);
    let back: Frame = serde_json::from_str(&bytes).expect("the frame deserializes");
    assert_eq!(back, frame);

    let mut keys = applied_seq.into_keys();
    assert_eq!(keys.next().as_deref(), Some("alpha"));
    assert_eq!(keys.next().as_deref(), Some("beta"));
    assert!(keys.next().is_none());
}

#[test]
fn a_gap_names_the_range_the_head_must_skip() {
    let frame = Frame::Gap {
        version: FRAME_VERSION,
        thread_id: "thread-1".to_owned(),
        from_seq: 4,
        to_seq: 6,
        reason: super::GapReason::NotHeld,
    };
    let bytes = serde_json::to_string(&frame).expect("the gap serializes");
    let back: Frame = serde_json::from_str(&bytes).expect("the gap deserializes");
    assert_eq!(back, frame);
    let value: Value = serde_json::from_str(&bytes).expect("the gap is JSON");
    assert_eq!(value["fromSeq"], 4);
    assert_eq!(value["toSeq"], 6);
    assert_eq!(value["reason"], "notHeld");
}

#[test]
fn a_card_is_still_only_event_data() {
    let card = Card {
        color: CardColor::Ready,
        title: "title".to_owned(),
        description: "description".to_owned(),
        fields: Vec::new(),
        footer: None,
        pages: Vec::new(),
    };
    let frame = Frame::Event {
        version: FRAME_VERSION,
        thread_id: "thread".to_owned(),
        seq: 1,
        event: SessionEvent::Post {
            text: "text".to_owned(),
            card: Some(card),
        },
    };
    let bytes = serde_json::to_string(&frame).expect("the frame serializes");
    for marker in MARKERS {
        assert!(!bytes.contains(marker), "a frame exposed {marker}: {bytes}");
    }
}

/// A heartbeat with no models, aliases, or usage leaves the keys out, and one
/// without them reads back as empty, so an idle node's heartbeat stays small.
#[test]
fn a_heartbeat_without_models_or_usage_omits_them() {
    let frame = Frame::Heartbeat {
        version: FRAME_VERSION,
        node: "node-1".to_owned(),
        sessions: 0,
        queue: 0,
        events_behind: 0,
        provider_429: 0,
        limits: Limits {
            max_concurrent_turns: 1,
            max_live_sessions: 1,
            max_queue_length: 1,
        },
        models: Vec::new(),
        aliases: BTreeMap::new(),
        usage: Vec::new(),
        refresh: None,
    };
    let value = serde_json::to_value(&frame).expect("the frame serializes");
    assert!(value.get("models").is_none());
    assert!(value.get("aliases").is_none());
    assert!(value.get("usage").is_none());
    let back: Frame = serde_json::from_value(value).expect("the frame reads back");
    assert_eq!(back, frame);
}
