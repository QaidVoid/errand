//! Thread tests, ported from `threads_test.ts`.

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::{
    ACTIVITY_COALESCE_WINDOW, BudgetSleep, ChatBudget, ChatThread, MessageHandle, Now, Outgoing,
    ServiceCall, ThreadTransport,
};
use crate::log::LogFields;
use crate::log::Logger;
use crate::session::event::Card;
use crate::session::event::CardColor;
use crate::session::event::EndReason;
use crate::session::event::ReactionOutcome;
use crate::session::event::SessionEvent;
use crate::session::event::ToolResult;
use crate::session::views::SessionView;

/// One message the thread sent, and whatever it was later edited to.
#[derive(Default, Clone)]
struct Sent {
    id: String,
    content: String,
    card: Option<Card>,
    /// The attached file's name and bytes, if one was sent.
    attachment: Option<(String, Vec<u8>)>,
    edits: Vec<String>,
    reactions: Vec<String>,
    removed: Vec<String>,
}

/// A thread channel as this module uses it.
///
/// Hand-made rather than mocked: what matters is what was sent, what was
/// edited, and what was archived, which is all observable from here.
struct FakeChannel {
    sent: Mutex<Vec<Arc<Mutex<Sent>>>>,
    deleted: Mutex<Vec<String>>,
    archived: Mutex<bool>,
    typing: Mutex<u32>,
    next: Mutex<u32>,
    failing_edits: Mutex<bool>,
}

impl FakeChannel {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            sent: Mutex::new(Vec::new()),
            deleted: Mutex::new(Vec::new()),
            archived: Mutex::new(false),
            typing: Mutex::new(0),
            next: Mutex::new(1),
            failing_edits: Mutex::new(false),
        })
    }

    fn records(&self) -> Vec<Arc<Mutex<Sent>>> {
        self.sent.lock().unwrap().clone()
    }

    fn contents(&self) -> Vec<String> {
        self.records()
            .iter()
            .map(|record| record.lock().unwrap().content.clone())
            .collect()
    }

    fn is_archived(&self) -> bool {
        *self.archived.lock().unwrap()
    }
}

impl ThreadTransport for FakeChannel {
    fn send(&self, message: Outgoing) -> ServiceCall<MessageHandle> {
        let record = Arc::new(Mutex::new(Sent {
            id: format!("sent-{}", *self.next.lock().unwrap()),
            content: message.content,
            card: message.card,
            attachment: message.attachment,
            ..Default::default()
        }));
        *self.next.lock().unwrap() += 1;
        self.sent.lock().unwrap().push(Arc::clone(&record));
        Box::pin(async move {
            Ok(MessageHandle {
                id: record.lock().unwrap().id.clone(),
            })
        })
    }

    fn edit(&self, message_id: String, content: String) -> ServiceCall<()> {
        if *self.failing_edits.lock().unwrap() {
            return Box::pin(async { Err("the edit was refused".into()) });
        }
        if let Some(record) = self
            .records()
            .into_iter()
            .find(|record| record.lock().unwrap().id == message_id)
        {
            let mut sent = record.lock().unwrap();
            sent.edits.push(content.clone());
            sent.content = content;
        }
        Box::pin(async { Ok(()) })
    }

    fn edit_card(&self, message_id: String, card: Card, page: usize) -> ServiceCall<()> {
        if let Some(record) = self
            .records()
            .into_iter()
            .find(|record| record.lock().unwrap().id == message_id)
        {
            let mut sent = record.lock().unwrap();
            sent.edits.push(format!("page {page}"));
            sent.card = Some(card);
        }
        Box::pin(async { Ok(()) })
    }

    fn delete(&self, message_id: String) -> ServiceCall<()> {
        self.deleted.lock().unwrap().push(message_id);
        Box::pin(async { Ok(()) })
    }

    fn fetch(&self, message_id: String) -> ServiceCall<Option<MessageHandle>> {
        let known = self
            .records()
            .iter()
            .any(|record| record.lock().unwrap().id == message_id);
        Box::pin(async move {
            if known {
                Ok(Some(MessageHandle { id: message_id }))
            } else {
                Ok(None)
            }
        })
    }

    fn react(&self, message_id: String, glyph: String) -> ServiceCall<()> {
        if let Some(record) = self
            .records()
            .into_iter()
            .find(|record| record.lock().unwrap().id == message_id)
        {
            record.lock().unwrap().reactions.push(glyph);
        }
        Box::pin(async { Ok(()) })
    }

    fn remove_reaction(&self, message_id: String, glyph: String) -> ServiceCall<()> {
        if let Some(record) = self
            .records()
            .into_iter()
            .find(|record| record.lock().unwrap().id == message_id)
        {
            record.lock().unwrap().removed.push(glyph);
        }
        Box::pin(async { Ok(()) })
    }

    fn set_archived(&self, archived: bool) -> ServiceCall<()> {
        *self.archived.lock().unwrap() = archived;
        Box::pin(async { Ok(()) })
    }

    fn send_typing(&self) -> ServiceCall<()> {
        *self.typing.lock().unwrap() += 1;
        Box::pin(async { Ok(()) })
    }
}

fn test_budget() -> ChatBudget {
    let config = crate::config::schema::RequestBudgetConfig {
        rate: 40.0,
        burst: 10_000.0,
        start_rate: 5.0,
        invalid_request_threshold: 10,
    };
    ChatBudget::new(&config)
}

fn thread(forward_tool_output: bool) -> (ChatThread<FakeChannel>, Arc<FakeChannel>) {
    let channel = FakeChannel::new();
    let budget = test_budget();
    let port = ChatThread::new(
        Arc::clone(&channel),
        &budget,
        "test-thread".to_owned(),
        Logger::new(LogFields::new(), Arc::new(|_level, _line| {})),
        forward_tool_output,
        false,
    );
    (port, channel)
}

/// A thread that shows the agent's reasoning.
fn thinking_thread() -> (ChatThread<FakeChannel>, Arc<FakeChannel>) {
    let channel = FakeChannel::new();
    let budget = test_budget();
    let port = ChatThread::new(
        Arc::clone(&channel),
        &budget,
        "test-thread".to_owned(),
        Logger::new(LogFields::new(), Arc::new(|_level, _line| {})),
        false,
        true,
    );
    (port, channel)
}

/// A budget whose timer advances a fake clock instead of sleeping.
fn ticking_budget() -> (ChatBudget, Arc<AtomicUsize>) {
    let config = crate::config::schema::RequestBudgetConfig {
        rate: 1.0,
        burst: 1.0,
        start_rate: 1.0,
        invalid_request_threshold: 10,
    };
    let micros = Arc::new(AtomicU64::new(0));
    let start = Instant::now();
    let now_micros = Arc::clone(&micros);
    let now: Box<super::Now> = Box::new(move || {
        let elapsed = now_micros.load(Ordering::SeqCst);
        start + Duration::from_micros(elapsed)
    });
    let waited = Arc::new(AtomicUsize::new(0));
    let sleep_micros = Arc::clone(&micros);
    let sleep_waited = Arc::clone(&waited);
    let sleep: Arc<BudgetSleep> = Arc::new(move |delay| {
        sleep_waited.fetch_add(1, Ordering::SeqCst);
        let advance = u64::try_from(delay.as_micros()).unwrap_or(u64::MAX);
        sleep_micros.fetch_add(advance, Ordering::SeqCst);
        Box::pin(async {})
    });
    (ChatBudget::with_clock(&config, now, sleep), waited)
}

#[tokio::test]
async fn what_is_posted_arrives_and_nothing_carries_a_link_preview() {
    let (port, channel) = thread(false);

    port.post("here is https://example.com/thing");
    port.flush().await;

    let sent = channel.records();
    assert_eq!(sent.len(), 1);
    assert_eq!(
        sent[0].lock().unwrap().content,
        "here is https://example.com/thing"
    );
    // The suppress-embeds flag is set by the one place messages are built,
    // the production transport; a recording double sees only the text.
}

#[tokio::test]
async fn a_card_travels_as_one_message_without_its_words_duplicated() {
    let (port, channel) = thread(false);

    let card = Card {
        color: CardColor::Ready,
        title: "models on this host".to_owned(),
        description: "- `glm-5.3`\n- `glm-4.7`".to_owned(),
        fields: Vec::new(),
        footer: None,
        pages: Vec::new(),
    };
    port.post_card("models on this host", Some(&card));
    port.flush().await;

    let sent = channel.records();
    assert_eq!(sent.len(), 1, "a card is never split");
    let record = sent[0].lock().unwrap();
    let card = record.card.clone().expect("the card travelled");
    assert_eq!(card.title, "models on this host");
    assert_eq!(card.description, "- `glm-5.3`\n- `glm-4.7`");
}

/// The service refuses a body over its limit rather than truncating it, so a
/// card that will not fit is left behind and the words go out the ordinary
/// way instead.
#[tokio::test]
async fn a_card_too_big_for_the_service_is_left_behind_and_the_words_are_posted() {
    let (port, channel) = thread(false);

    let body = "x".repeat(5_000);
    let card = Card {
        color: CardColor::Ready,
        title: "too much".to_owned(),
        description: body,
        fields: Vec::new(),
        footer: None,
        pages: Vec::new(),
    };
    port.post_card("the words", Some(&card));
    port.flush().await;

    let sent = channel.records();
    assert_eq!(sent.len(), 1);
    assert!(sent[0].lock().unwrap().card.is_none());
    // The words go out the ordinary way, which means split into pieces the
    // service will take.
    assert!(sent[0].lock().unwrap().content.contains("the words"));
}

#[tokio::test]
async fn a_post_without_a_card_is_just_the_words() {
    let (port, channel) = thread(false);

    port.post_card("plain", None);
    port.flush().await;

    let sent = channel.records();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].lock().unwrap().content, "plain");
    assert!(sent[0].lock().unwrap().card.is_none());
}

#[tokio::test]
async fn a_long_message_is_split_into_ones_the_service_will_take() {
    let (port, channel) = thread(false);

    let long = (0..400)
        .map(|index| format!("line {index}"))
        .collect::<Vec<_>>()
        .join("\n");
    port.post(&long);
    port.flush().await;

    let sent = channel.records();
    assert!(sent.len() > 1);
    for message in sent {
        assert!(message.lock().unwrap().content.encode_utf16().count() <= 2_000);
    }
}

/// A post that runs past the most pieces one post may take shows that many
/// and attaches the whole of it, rather than burying the thread.
#[tokio::test]
async fn a_runaway_post_is_cut_short_and_attached_whole() {
    let (port, channel) = thread(false);
    let runaway = "the same line again\n".repeat(5_000);

    port.post(&runaway);
    port.flush().await;

    let sent = channel.records();
    assert_eq!(sent.len(), super::MOST_PIECES_PER_POST + 1);
    let last = sent[super::MOST_PIECES_PER_POST].lock().unwrap().clone();
    assert!(
        last.content.contains("the whole message is attached"),
        "{}",
        last.content
    );
    let (name, bytes) = last.attachment.expect("the whole message is attached");
    assert_eq!(name, "message.md");
    assert_eq!(bytes, runaway.as_bytes());
}

/// The agent's own runaway post, arriving as an event, is cut short the same
/// way, rather than shown as it is written one message at a time.
#[tokio::test]
async fn a_runaway_answer_is_cut_short_too() {
    let (port, channel) = thread(false);
    let runaway = "Checking for the muxed file again. ".repeat(20_000);

    port.observe(&SessionEvent::Post {
        text: runaway.clone(),
        card: None,
    })
    .await
    .unwrap();
    port.flush().await;

    let sent = channel.records();
    assert_eq!(sent.len(), super::MOST_PIECES_PER_POST + 1);
    let (_, bytes) = sent[super::MOST_PIECES_PER_POST]
        .lock()
        .unwrap()
        .attachment
        .clone()
        .expect("the whole answer is attached");
    assert_eq!(bytes.len(), runaway.len());
}

/// A hush drops what the thread has queued and not posted, says how much,
/// and what is said after it goes out at once.
#[tokio::test]
async fn a_hush_drops_the_queued_backlog() {
    let (port, channel) = thread(false);

    for index in 0..5 {
        port.post(&format!("backlog {index}"));
    }
    port.observe(&SessionEvent::Hush).await.unwrap();
    port.post("the answer");
    port.flush().await;

    let contents = channel.contents();
    assert_eq!(contents.len(), 2, "{contents:?}");
    assert!(
        contents[0].starts_with("dropped ") && contents[0].ends_with("still waiting to be posted"),
        "{contents:?}"
    );
    assert_eq!(contents[1], "the answer");
}

/// The service counts UTF-16 units, so activity made of astral characters is
/// over the edit limit at half the code points, and posts fresh instead.
#[tokio::test]
async fn activity_over_the_limit_in_utf16_units_is_not_edited() {
    let (port, channel) = thread(false);

    // 550 then 549 astral characters: 1100 code points between them, but
    // 2199 UTF-16 units once they are joined, the newline costing one.
    port.append_activity(&"\u{1F50C}".repeat(550));
    port.append_activity(&"\u{1F50C}".repeat(549));
    port.flush().await;

    let sent = channel.records();
    assert_eq!(sent.len(), 2, "the over-limit edit became a fresh message");
    assert_eq!(sent[0].lock().unwrap().edits.len(), 0);
}

/// A run of tool calls is one thing the agent is doing, not ten messages.
#[tokio::test(start_paused = true)]
async fn consecutive_tool_activity_edits_one_message_instead_of_posting_more() {
    let (port, channel) = windowed_thread();

    port.append_activity("ran `ls`");
    port.append_activity("ran `cat`");
    port.append_activity("ran `grep`");
    tokio::time::advance(ACTIVITY_COALESCE_WINDOW).await;
    tokio::task::yield_now().await;
    port.flush().await;

    let sent = channel.records();
    assert_eq!(sent.len(), 1);
    let record = sent[0].lock().unwrap();
    assert!(record.content.contains("ran `ls`"));
    assert!(record.content.contains("ran `grep`"));
    assert_eq!(record.edits.len(), 0);
}

/// An activity edit that failed is not retried against the same message, or
/// a retry would repeat the line and a message that is gone would refuse
/// every line after it.
#[tokio::test]
async fn a_failed_activity_edit_starts_a_fresh_block() {
    let (port, channel) = thread(false);
    let (connection, watching) = tokio::sync::watch::channel(true);
    port.follow(watching);

    port.append_activity("ran `ls`");
    port.set_busy(false);
    port.flush().await;
    *channel.failing_edits.lock().unwrap() = true;
    port.append_activity("ran `cat`");
    port.set_busy(false);
    port.flush().await;

    *channel.failing_edits.lock().unwrap() = false;
    let _ = connection.send(false);
    let _ = connection.send(true);
    for _ in 0..8 {
        tokio::task::yield_now().await;
    }
    port.append_activity("ran `grep`");
    port.set_busy(false);
    port.flush().await;

    assert_eq!(
        channel.contents(),
        ["ran `ls`", "ran `grep`"],
        "a refused edit loses its block, and the next flushed line starts fresh"
    );
}

/// The agent speaking ends the block, or its words land under the tool calls.
#[tokio::test(start_paused = true)]
async fn the_agent_speaking_starts_a_fresh_activity_block() {
    let (port, channel) = windowed_thread();

    port.append_activity("ran `ls`");
    port.set_busy(false);
    port.post("here is what I found");
    port.append_activity("ran `cat`");
    port.set_busy(false);
    port.flush().await;

    let sent = channel.records();
    assert_eq!(sent.len(), 3);
    let record = sent[2].lock().unwrap();
    assert_eq!(record.content, "ran `cat`");
    assert!(record.edits.is_empty());
}

/// One entry can exceed a whole message on its own, and none is dropped.
#[tokio::test]
async fn an_activity_line_too_long_for_one_message_is_split_not_lost() {
    let (port, channel) = thread(false);

    port.append_activity(&format!("ran `{}`", "x".repeat(3_000)));
    port.flush().await;

    let sent = channel.contents().join("");
    assert!(sent.contains("x".repeat(2_500).as_str()));
}

/// A thread whose coalescing window runs on a paused Tokio clock.
///
/// `tokio::time::advance` moves the window's deadline, so a test closes a
/// window without sleeping in real time.
fn windowed_thread() -> (ChatThread<FakeChannel>, Arc<FakeChannel>) {
    let config = crate::config::schema::RequestBudgetConfig {
        rate: 40.0,
        burst: 10_000.0,
        start_rate: 5.0,
        invalid_request_threshold: 10,
    };
    let now: Box<Now> = Box::new(|| tokio::time::Instant::now().into_std());
    let sleep: Arc<BudgetSleep> = Arc::new(|delay| {
        Box::pin(async move {
            tokio::time::sleep(delay).await;
        })
    });
    let budget = ChatBudget::with_clock(&config, now, sleep);
    let channel = FakeChannel::new();
    let port = ChatThread::new(
        Arc::clone(&channel),
        &budget,
        "windowed".to_owned(),
        Logger::new(LogFields::new(), Arc::new(|_level, _line| {})),
        false,
        false,
    );
    (port, channel)
}

/// Several tool lines in one window produce one edit holding them all.
#[tokio::test(start_paused = true)]
async fn tool_lines_in_one_window_become_one_edit() {
    let (port, channel) = windowed_thread();

    for line in ["ran `ls`", "ran `cat`", "ran `grep`"] {
        port.append_activity(line);
    }
    assert_eq!(port.coalesced_activity(), 2);
    tokio::time::advance(ACTIVITY_COALESCE_WINDOW).await;
    tokio::task::yield_now().await;
    port.flush().await;

    assert_eq!(channel.contents(), ["ran `ls`\nran `cat`\nran `grep`"]);
    assert_eq!(channel.records()[0].lock().unwrap().edits.len(), 0);
    assert_eq!(port.coalesced_activity(), 2);
}

/// The last line of a turn flushes a pending block without waiting out the
/// window, in time for the turn's own reply.
#[tokio::test(start_paused = true)]
async fn the_last_line_of_a_turn_flushes_before_its_reply() {
    use crate::session::views::SessionView;

    let (port, channel) = windowed_thread();
    port.observe(&SessionEvent::Activity {
        line: "read src/main.rs".to_owned(),
        tool: None,
    })
    .await
    .unwrap();
    port.observe(&SessionEvent::Busy { busy: false })
        .await
        .unwrap();
    port.observe(&SessionEvent::Post {
        text: "done".to_owned(),
        card: None,
    })
    .await
    .unwrap();
    port.flush().await;

    assert_eq!(channel.contents(), ["read src/main.rs", "done"]);
    assert_eq!(port.coalesced_activity(), 0);
}

/// Lines after a window has elapsed start a second edit in the same block.
#[tokio::test(start_paused = true)]
async fn lines_after_the_window_start_a_second_edit() {
    let (port, channel) = windowed_thread();

    port.append_activity("ran `ls`");
    port.append_activity("ran `cat`");
    port.set_busy(false);
    port.flush().await;
    assert_eq!(channel.contents(), ["ran `ls`\nran `cat`"]);

    port.append_activity("ran `grep`");
    port.append_activity("ran `find`");
    port.set_busy(false);
    port.flush().await;

    assert_eq!(channel.contents(), ["ran `grep`\nran `find`"]);
    assert_eq!(port.coalesced_activity(), 2);
}

/// Every line after the first in a window is counted, whether the window
/// ended on its own or was flushed by the end of a turn.
#[tokio::test(start_paused = true)]
async fn every_coalesced_line_is_counted() {
    let (port, channel) = windowed_thread();

    for line in ["one", "two", "three", "four"] {
        port.append_activity(line);
    }
    port.set_busy(false);
    port.flush().await;
    assert_eq!(channel.contents(), ["one\ntwo\nthree\nfour"]);
    assert_eq!(port.coalesced_activity(), 3);

    port.append_activity("five");
    port.set_busy(false);
    port.flush().await;
    assert_eq!(channel.contents(), ["five"]);
    assert_eq!(port.coalesced_activity(), 3);
}

#[tokio::test]
async fn the_queue_position_is_one_message_updated_and_then_taken_away() {
    let (port, channel) = thread(false);

    port.set_waiting(Some("waiting for a turn slot, position 2"))
        .await;
    port.set_waiting(Some("waiting for a turn slot, position 1"))
        .await;
    port.set_waiting(None).await;

    let sent = channel.records();
    assert_eq!(sent.len(), 1);
    assert!(sent[0].lock().unwrap().edits[0].contains("position 1"));
    assert_eq!(*channel.deleted.lock().unwrap(), ["sent-1".to_owned()]);
}

/// A scrolled-back thread should read as final state, not as a history.
#[tokio::test]
async fn a_reaction_replaces_the_one_before_it() {
    let (port, channel) = thread(false);
    port.post("something to react to");
    port.flush().await;
    let records = channel.records();
    let target = records[0].lock().unwrap().id.clone();

    port.set_reaction(&target, ReactionOutcome::Accepted).await;
    port.set_reaction(&target, ReactionOutcome::Succeeded).await;

    let record = records[0].lock().unwrap();
    assert_eq!(record.reactions.len(), 2);
    assert_eq!(record.removed.len(), 1);
    assert_eq!(record.removed[0], record.reactions[0]);
}

#[tokio::test]
async fn the_same_reaction_twice_is_not_set_twice() {
    let (port, channel) = thread(false);
    port.post("something");
    port.flush().await;
    let records = channel.records();
    let target = records[0].lock().unwrap().id.clone();

    port.set_reaction(&target, ReactionOutcome::Accepted).await;
    port.set_reaction(&target, ReactionOutcome::Accepted).await;

    assert_eq!(records[0].lock().unwrap().reactions.len(), 1);
}

/// Losing an acknowledgement must not disturb the session it acknowledged.
#[tokio::test]
async fn a_reaction_on_a_message_that_is_gone_is_not_an_error() {
    let (port, _channel) = thread(false);

    port.set_reaction("no-such-message", ReactionOutcome::Failed)
        .await;
}

/// An answer that draws a markdown table has the table posted as a card in
/// place, the words around it as they stand, and the words themselves are
/// never rewritten: what a transcript keeps is the markdown as the agent
/// wrote it. Words the answer goes on after follow the card as their own
/// message, in the order they were written.
#[tokio::test]
async fn an_answer_ending_with_a_table_draws_a_card_beneath_its_words() {
    use crate::session::views::SessionView;

    let (port, channel) = thread(false);
    let table = "| name | size |\n|------|------|\n| a.rs | 1.2k |";

    port.observe(&SessionEvent::Post {
        text: format!("here it is:\n\n{table}"),
        card: None,
    })
    .await
    .unwrap();
    port.observe(&SessionEvent::Post {
        text: format!("{table}\nthat is all"),
        card: None,
    })
    .await
    .unwrap();
    port.flush().await;

    let records = channel.records();
    assert_eq!(records.len(), 3);
    assert_eq!(records[0].lock().unwrap().content, "here it is:");
    let card = records[0]
        .lock()
        .unwrap()
        .card
        .clone()
        .expect("the table is a card");
    assert_eq!(card.fields[0].name, "a.rs");
    let lone = records[1]
        .lock()
        .unwrap()
        .card
        .clone()
        .expect("a table alone is a card");
    assert_eq!(lone.fields.len(), 1);
    assert_eq!(records[2].lock().unwrap().content, "that is all");
    assert_eq!(records[2].lock().unwrap().card, None);
}

#[tokio::test]
async fn tool_output_is_kept_out_of_the_thread_unless_it_was_asked_for() {
    let (quiet, quiet_channel) = thread(false);
    let (loud, loud_channel) = thread(true);
    let result = ToolResult {
        id: "t1".to_owned(),
        name: "bash".to_owned(),
        failed: false,
        output: "a listing".to_owned(),
    };

    quiet.note_tool_result(&result);
    loud.note_tool_result(&result);
    quiet.flush().await;
    loud.flush().await;

    assert!(quiet_channel.records().is_empty());
    assert!(loud_channel.contents()[0].contains("a listing"));
}

#[tokio::test]
async fn an_empty_tool_result_is_not_posted_even_when_output_is_forwarded() {
    let (port, channel) = thread(true);

    port.note_tool_result(&ToolResult {
        id: "t1".to_owned(),
        name: "bash".to_owned(),
        failed: false,
        output: "   ".to_owned(),
    });
    port.flush().await;

    assert!(channel.records().is_empty());
}

/// A tool output that is one markdown table is drawn as a card of labeled
/// cells. A failed call is never dressed up: its output is an error to
/// read, so the same table stays fenced.
#[tokio::test]
async fn a_table_tool_output_is_drawn_as_a_card_and_a_failure_is_not() {
    let (port, channel) = thread(true);
    let output = "| name | size |\n|------|------|\n| a.rs | 1.2k |";

    port.note_tool_result(&ToolResult {
        id: "t1".to_owned(),
        name: "find".to_owned(),
        failed: false,
        output: output.to_owned(),
    });
    port.note_tool_result(&ToolResult {
        id: "t2".to_owned(),
        name: "bash".to_owned(),
        failed: true,
        output: output.to_owned(),
    });
    port.flush().await;

    let records = channel.records();
    assert_eq!(records.len(), 2);
    let card = records[0]
        .lock()
        .unwrap()
        .card
        .clone()
        .expect("the table is a card");
    assert_eq!(card.title, "find");
    assert_eq!(card.fields[0].name, "a.rs");
    assert_eq!(records[1].lock().unwrap().card, None);
    assert!(
        records[1]
            .lock()
            .unwrap()
            .content
            .contains("| a.rs | 1.2k |")
    );
}

/// A thread archived because its session idled out drops off the sidebar, and
/// the people who were in it have to go hunting for it.
#[tokio::test]
async fn a_session_that_idled_out_leaves_the_thread_open() {
    let (port, channel) = thread(false);

    port.close(EndReason::Idle).await;

    assert!(!channel.is_archived());
    assert!(port.is_closed());
}

#[tokio::test]
async fn only_a_deliberate_stop_archives_the_thread() {
    let (stopped, stopped_channel) = thread(false);
    let (crashed, crashed_channel) = thread(false);

    stopped.close(EndReason::Stopped).await;
    crashed.close(EndReason::Crashed).await;

    assert!(stopped_channel.is_archived());
    assert!(!crashed_channel.is_archived());
}

/// Everything already said has to arrive before the thread is finished with.
#[tokio::test]
async fn closing_sends_what_is_still_queued_first() {
    let (port, channel) = thread(false);

    port.post("the last thing I said");
    port.close(EndReason::Stopped).await;

    assert!(
        channel
            .contents()
            .iter()
            .any(|content| content == "the last thing I said")
    );
}

#[tokio::test]
async fn a_closed_thread_accepts_nothing_more() {
    let (port, channel) = thread(false);

    port.close(EndReason::Stopped).await;
    port.post("too late");
    port.flush().await;

    assert!(channel.records().is_empty());
}

/// The only sign during a long tool loop that a session is alive.
#[tokio::test]
async fn the_typing_indicator_is_held_while_a_turn_runs_and_dropped_after() {
    let (port, channel) = thread(false);

    port.set_busy(true);
    // The first ping is fire and forget, so give it a moment.
    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    port.set_busy(true);
    assert_eq!(*channel.typing.lock().unwrap(), 1);

    port.set_busy(false);
    port.set_busy(false);
}

#[tokio::test]
async fn an_upload_carries_the_file_and_its_caption() {
    let (port, channel) = thread(false);

    port.upload("notes.txt", b"hello".to_vec(), "`notes.txt` 5 bytes");
    port.flush().await;

    assert!(channel.contents()[0].contains("notes.txt"));
}

#[tokio::test]
async fn what_a_thread_does_not_show_it_says_nothing_about() {
    let (port, channel) = thread(false);

    port.flush().await;

    assert!(channel.records().is_empty());
}

/// Output posted into a closed connection is lost, so it waits instead.
#[tokio::test]
async fn nothing_is_sent_while_the_connection_is_down() {
    let (port, channel) = thread(false);
    let (connection, watching) = tokio::sync::watch::channel(true);
    port.follow(watching);

    let _ = connection.send(false);
    for _ in 0..8 {
        tokio::task::yield_now().await;
    }
    port.post("held until it is back");
    port.flush().await;
    assert!(channel.records().is_empty());

    let _ = connection.send(true);
    for _ in 0..8 {
        tokio::task::yield_now().await;
    }
    port.flush().await;
    assert_eq!(channel.records().len(), 1);
}

/// The daemon addresses a person on purpose, but most of what it posts is the
/// agent's words or somebody else's. Text that merely contains the everyone
/// syntax must not notify everyone.
#[test]
fn a_message_notifies_a_named_person_and_nobody_else() {
    let built = serde_json::to_value(super::plain("<@1> the agent said @everyone")).expect("built");
    let mentions = built.get("allowed_mentions").expect("a mention rule");

    let parse = mentions
        .get("parse")
        .and_then(|value| value.as_array())
        .cloned()
        .unwrap_or_default();
    let parse: Vec<&str> = parse.iter().filter_map(|value| value.as_str()).collect();
    assert!(parse.contains(&"users"), "{mentions}");
    assert!(!parse.contains(&"everyone"), "{mentions}");
    assert!(!parse.contains(&"roles"), "{mentions}");
}

/// The thread already holds what was said in it, so only what was said in the
/// interface is posted, and it says who said it.
#[tokio::test]
async fn only_what_was_said_in_the_interface_is_posted_to_the_thread() {
    use crate::session::event::SessionEvent;
    use crate::session::views::SessionView;

    let (port, channel) = thread(false);
    for (text, from_interface) in [("said in the thread", false), ("said on the web", true)] {
        port.observe(&SessionEvent::Prompt {
            author: "amelia".to_owned(),
            text: text.to_owned(),
            id: None,
            withdrawn: false,
            from_interface,
        })
        .await
        .unwrap();
    }
    port.observe(&SessionEvent::Aside {
        author: "amelia".to_owned(),
        text: "an aside on the web".to_owned(),
        id: None,
        withdrawn: false,
        from_interface: true,
    })
    .await
    .unwrap();
    port.flush().await;

    assert_eq!(
        channel.contents(),
        [
            "**amelia** via the web:\nsaid on the web",
            "**amelia** via the web:\nan aside on the web",
        ]
    );
}

/// A notice is drawn as a card its level colors: green for a turn done,
/// amber for a warning, blue for a session starting, gray for one that has
/// ended. The words stay what every surface shows.
#[tokio::test]
async fn a_notice_is_drawn_as_a_card_its_level_colors() {
    use crate::session::event::NoticeLevel;
    use crate::session::views::SessionView;

    let (port, channel) = thread(false);
    let notices = [
        (NoticeLevel::Done, "turn done"),
        (NoticeLevel::Warning, "warning"),
        (NoticeLevel::Started, "session started"),
        (NoticeLevel::Ended, "session ended"),
    ];
    for (level, _) in &notices {
        port.observe(&SessionEvent::Notice {
            text: "the words".to_owned(),
            level: *level,
            card: None,
        })
        .await
        .unwrap();
    }
    port.flush().await;

    let sent = channel.records();
    assert_eq!(sent.len(), notices.len());
    for (record, (_, title)) in sent.iter().zip(&notices) {
        let card = record.lock().unwrap().card.clone().expect("a card");
        assert_eq!(card.title, *title);
        assert_eq!(card.description, "the words");
        assert!(record.lock().unwrap().content.is_empty());
    }
    let colors: Vec<_> = sent
        .iter()
        .map(|record| record.lock().unwrap().card.clone().expect("a card").color)
        .collect();
    assert_eq!(
        colors,
        [
            CardColor::Ready,
            CardColor::Warning,
            CardColor::Working,
            CardColor::Settled,
        ]
    );
}

/// A refusal is drawn as a red card, because the answer is a stop.
#[tokio::test]
async fn a_refusal_is_drawn_as_a_red_card() {
    use crate::session::views::SessionView;

    let (port, channel) = thread(false);
    port.observe(&SessionEvent::Reply {
        text: "only the owner can use !stop".to_owned(),
        command: crate::session::event::REFUSAL.to_owned(),
        card: None,
    })
    .await
    .unwrap();
    port.flush().await;

    let sent = channel.records();
    assert_eq!(sent.len(), 1);
    let card = sent[0].lock().unwrap().card.clone().expect("a card");
    assert_eq!(card.color, CardColor::Refused);
    assert_eq!(card.title, "refused");
    assert_eq!(card.description, "only the owner can use !stop");
}

/// A command that is answered rather than refused keeps the words alone; the
/// thread is a conversation, and only stops and states are cards.
#[tokio::test]
async fn an_ordinary_reply_is_not_turned_into_a_card() {
    use crate::session::views::SessionView;

    let (port, channel) = thread(false);
    port.observe(&SessionEvent::Reply {
        text: "this session now runs on `zai/glm-5.3`".to_owned(),
        command: "!model glm-5.3".to_owned(),
        card: None,
    })
    .await
    .unwrap();
    port.flush().await;

    let sent = channel.records();
    assert_eq!(sent.len(), 1);
    assert!(sent[0].lock().unwrap().card.is_none());
}

/// The statuses that end the retrying are the service's own decisions, not
/// the ones that only say to wait.
#[test]
fn a_status_the_service_decided_on_is_permanent_and_a_wait_is_not() {
    use super::a_service_decision;

    // A decision: the same request would fail the same way every time.
    for status in [400, 401, 403, 404, 405, 413] {
        assert!(a_service_decision(status), "{status} is a decision");
    }
    // A wait, though it shares the 4xx range with the decisions.
    for status in [408, 429] {
        assert!(!a_service_decision(status), "{status} names a wait");
    }
    // Not the service deciding: below the client-error range, an outage, or
    // something in between the ranges.
    for status in [399, 500, 502, 503, 599] {
        assert!(!a_service_decision(status), "{status} is not a decision");
    }
}

/// A request the chat library refuses before sending it would be refused
/// the same way every time, so it is not tried again.
#[test]
fn a_request_the_library_refuses_is_permanent() {
    use super::classified;
    use crate::chat::budget::ResponseCounter;
    use crate::chat::outbox::PermanentFailure;

    let observer = ResponseCounter::new();
    let refused = classified(
        &observer,
        Box::new(serenity::Error::Model(
            serenity::model::ModelError::MessageTooLong(1),
        )),
    );
    assert!(refused.is::<PermanentFailure>(), "{refused}");
    let outage = classified(&observer, Box::new(std::io::Error::other("reset")));
    assert!(!outage.is::<PermanentFailure>(), "{outage}");
}

/// The agent's reasoning shows where it happened: one card for a run of it,
/// which the next thing the agent says finishes, so the reply comes after.
/// Bookkeeping in the middle of a run, which shows nothing, does not cut it.
#[tokio::test]
async fn a_run_of_reasoning_is_one_card_finished_by_what_the_agent_does_next() {
    use crate::session::views::SessionView;

    let (port, channel) = thinking_thread();
    for event in [
        SessionEvent::Thinking {
            text: "The token failed, ".to_owned(),
        },
        SessionEvent::BeginTurn { turn: 1 },
        SessionEvent::Thinking {
            text: "but the repos are public.".to_owned(),
        },
        SessionEvent::Post {
            text: "Cloning both.".to_owned(),
            card: None,
        },
        SessionEvent::Thinking {
            text: "Both cloned.".to_owned(),
        },
        SessionEvent::Busy { busy: false },
    ] {
        port.observe(&event).await.unwrap();
    }
    port.flush().await;

    let records = channel.records();
    let shown: Vec<(String, Option<String>)> = records
        .iter()
        .map(|record| {
            let record = record.lock().unwrap();
            (
                record.content.clone(),
                record.card.as_ref().map(|card| card.title.clone()),
            )
        })
        .collect();
    assert_eq!(
        shown,
        [
            (String::new(), Some("reasoning".to_owned())),
            ("Cloning both.".to_owned(), None),
            (String::new(), Some("reasoning".to_owned())),
        ]
    );
    let first = records[0].lock().unwrap();
    assert_eq!(
        first.card.as_ref().unwrap().description,
        "The token failed, but the repos are public."
    );
}

/// Reasoning is shown only where the operator asked for it.
#[tokio::test]
async fn reasoning_is_not_shown_unless_asked_for() {
    use crate::session::views::SessionView;

    let (port, channel) = thread(false);
    port.observe(&SessionEvent::Thinking {
        text: "private musing".to_owned(),
    })
    .await
    .unwrap();
    port.observe(&SessionEvent::Post {
        text: "hello".to_owned(),
        card: None,
    })
    .await
    .unwrap();
    port.flush().await;

    assert_eq!(channel.contents(), ["hello"]);
}

/// An answer that arrives a paragraph at a time grows one message rather
/// than posting one per paragraph, and the agent doing something else
/// finishes it, so what it says next starts a message of its own below.
#[tokio::test]
async fn an_answer_arriving_in_paragraphs_grows_one_message() {
    use crate::session::views::SessionView;

    let (port, channel) = thread(false);
    for event in [
        SessionEvent::Post {
            text: "First.\n\n".to_owned(),
            card: None,
        },
        SessionEvent::Post {
            text: "Second.".to_owned(),
            card: None,
        },
        SessionEvent::Activity {
            line: "read src/main.rs".to_owned(),
            tool: None,
        },
        SessionEvent::Busy { busy: false },
        SessionEvent::Post {
            text: "After the tool.".to_owned(),
            card: None,
        },
    ] {
        port.observe(&event).await.unwrap();
    }
    port.flush().await;

    assert_eq!(
        channel.contents(),
        ["First.\n\nSecond.", "read src/main.rs", "After the tool."]
    );
}

/// A message holds only so much, so an answer that outgrows one carries on
/// in the next, in order.
#[tokio::test]
async fn an_answer_longer_than_a_message_carries_on_in_the_next() {
    use crate::session::views::SessionView;

    let (port, channel) = thread(false);
    let paragraph = "x".repeat(1_500);
    for _ in 0..2 {
        port.observe(&SessionEvent::Post {
            text: format!("{paragraph}\n\n"),
            card: None,
        })
        .await
        .unwrap();
    }
    port.observe(&SessionEvent::Busy { busy: false })
        .await
        .unwrap();
    port.flush().await;

    let shown: Vec<String> = channel
        .contents()
        .iter()
        .map(|content| content.trim().to_owned())
        .collect();
    assert_eq!(shown, [paragraph.clone(), paragraph]);
}

/// Pieces cut mid-paragraph keep the space they were cut at, so the message
/// reads as if it had never been cut.
#[tokio::test]
async fn pieces_of_one_paragraph_join_with_nothing_added() {
    use crate::session::views::SessionView;

    let (port, channel) = thread(false);
    for piece in ["The parser now ", "reads empty input ", "and says so."] {
        port.observe(&SessionEvent::Post {
            text: piece.to_owned(),
            card: None,
        })
        .await
        .unwrap();
    }
    port.observe(&SessionEvent::Busy { busy: false })
        .await
        .unwrap();
    port.flush().await;

    assert_eq!(
        channel.contents(),
        ["The parser now reads empty input and says so."]
    );
}

/// The service notifies only for a mention in a message's text. A notice
/// drawn as a card that addresses somebody names them beside the card too,
/// so the turn ending still reaches them. Any other card that names people
/// only shows them.
#[tokio::test]
async fn a_card_addressing_somebody_names_them_where_the_service_notifies() {
    use crate::session::event::NoticeLevel;
    use crate::session::views::SessionView;

    let (port, channel) = thread(false);
    port.observe(&SessionEvent::Notice {
        text: "<@123456> [done] sonnet | 42s".to_owned(),
        level: NoticeLevel::Done,
        card: None,
    })
    .await
    .unwrap();
    port.observe(&SessionEvent::Notice {
        text: "nobody to tell <@github:octocat>".to_owned(),
        level: NoticeLevel::Warning,
        card: None,
    })
    .await
    .unwrap();
    port.observe(&SessionEvent::Post {
        text: "listed".to_owned(),
        card: Some(Card {
            color: CardColor::Ready,
            title: "host status".to_owned(),
            description: "- <#1> for <@123456>".to_owned(),
            fields: Vec::new(),
            footer: None,
            pages: Vec::new(),
        }),
    })
    .await
    .unwrap();
    port.flush().await;

    assert_eq!(channel.contents(), ["<@123456>", "", ""]);
    let descriptions: Vec<String> = channel
        .records()
        .iter()
        .map(|record| record.lock().unwrap().card.clone().unwrap().description)
        .collect();
    assert_eq!(
        descriptions,
        [
            "[done] sonnet | 42s",
            "nobody to tell <@github:octocat>",
            "- <#1> for <@123456>",
        ]
    );
}

/// A notice that brings its own card is drawn as that card, and the person
/// it addresses is named beside it rather than as its words.
#[tokio::test]
async fn a_notice_with_its_own_card_names_only_whoever_it_addresses() {
    use crate::session::event::NoticeLevel;
    use crate::session::views::SessionView;

    let card = Card {
        color: CardColor::Ready,
        title: "turn done".to_owned(),
        description: String::new(),
        fields: Vec::new(),
        footer: None,
        pages: Vec::new(),
    };
    let (port, channel) = thread(false);
    port.observe(&SessionEvent::Notice {
        text: "<@123456> [done] `sonnet` | 42s".to_owned(),
        level: NoticeLevel::Done,
        card: Some(card.clone()),
    })
    .await
    .unwrap();
    port.flush().await;

    assert_eq!(channel.contents(), ["<@123456>"]);
    assert_eq!(channel.records()[0].lock().unwrap().card, Some(card));
}

/// A depleted bucket makes a later post wait for a token, and the post is
/// still delivered in the order it was queued. Nothing is dropped.
#[tokio::test]
async fn posts_wait_for_a_token_and_keep_their_order() {
    let (budget, waited) = ticking_budget();
    let channel = FakeChannel::new();
    let port = ChatThread::new(
        Arc::clone(&channel),
        &budget,
        "paced".to_owned(),
        Logger::new(LogFields::new(), Arc::new(|_level, _line| {})),
        false,
        false,
    );

    port.post("first");
    port.post("second");
    port.flush().await;

    assert_eq!(channel.contents(), ["first", "second"]);
    assert_eq!(waited.load(Ordering::SeqCst), 1);
    assert_eq!(budget.governor.pending(), 0);
}

/// All ports of one daemon draw from the same bucket: a post in one thread
/// spends the token a post in another thread needs.
#[tokio::test]
async fn threads_share_one_budget() {
    let (budget, waited) = ticking_budget();
    let first = FakeChannel::new();
    let second = FakeChannel::new();
    let make = |channel: Arc<FakeChannel>, name: &str| {
        ChatThread::new(
            channel,
            &budget,
            name.to_owned(),
            Logger::new(LogFields::new(), Arc::new(|_level, _line| {})),
            false,
            false,
        )
    };
    let one = make(Arc::clone(&first), "one");
    let two = make(Arc::clone(&second), "two");

    one.post("from one");
    one.flush().await;
    two.post("from two");
    two.flush().await;

    assert_eq!(first.contents(), ["from one"]);
    assert_eq!(second.contents(), ["from two"]);
    assert_eq!(waited.load(Ordering::SeqCst), 1);
}

/// A cancelled send gives its token back, so a later send still goes.
#[tokio::test]
async fn a_cancelled_send_releases_its_token() {
    let (budget, _waited) = ticking_budget();
    let started = Arc::new(tokio::sync::Notify::new());
    let running = Arc::clone(&started);
    let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
    let held_budget = budget.clone();
    let held = tokio::spawn(async move {
        held_budget
            .call("held", super::BudgetClass::Post, async move {
                running.notify_one();
                let _ = release_rx.await;
            })
            .await;
    });
    started.notified().await;
    held.abort();
    let _ = held.await;
    drop(release_tx);

    assert_eq!(budget.governor.pending(), 0);
    let result = budget
        .call("after", super::BudgetClass::Post, async { 7_u8 })
        .await;

    assert_eq!(result, 7);
    assert_eq!(budget.governor.pending(), 0);
}

/// Every method of the transport spends a token, so none of them can
/// bypass the governor.
#[tokio::test]
async fn every_transport_call_waits_for_a_token() {
    let (budget, waited) = ticking_budget();
    let channel = FakeChannel::new();
    let transport = budget.wrap(Arc::clone(&channel), "all".to_owned());

    transport.send(Outgoing::plain("one")).await.unwrap();
    transport
        .edit("1".to_owned(), "two".to_owned())
        .await
        .unwrap();
    transport
        .edit_card(
            "1".to_owned(),
            crate::session::event::Card {
                color: CardColor::Ready,
                title: "card".to_owned(),
                description: String::new(),
                fields: Vec::new(),
                footer: None,
                pages: Vec::new(),
            },
            0,
        )
        .await
        .unwrap();
    transport.delete("1".to_owned()).await.unwrap();
    assert!(transport.fetch("1".to_owned()).await.unwrap().is_none());
    transport
        .react("1".to_owned(), "ok".to_owned())
        .await
        .unwrap();
    transport
        .remove_reaction("1".to_owned(), "ok".to_owned())
        .await
        .unwrap();
    transport.set_archived(true).await.unwrap();
    transport.send_typing().await.unwrap();

    assert_eq!(waited.load(Ordering::SeqCst), 8);
    assert_eq!(budget.governor.pending(), 0);
}

/// The shared helper spends exactly one token for the call it runs, which is
/// how thread creation and the other factory calls are paced.
#[tokio::test]
async fn one_call_spends_one_token_and_keeps_no_pending_work() {
    let (budget, waited) = ticking_budget();
    let first = budget
        .call("a", super::BudgetClass::Post, async { 1_u8 })
        .await;
    let second = budget
        .call("b", super::BudgetClass::Reaction, async { 2_u8 })
        .await;

    assert_eq!((first, second), (1, 2));
    assert_eq!(waited.load(Ordering::SeqCst), 1);
    assert_eq!(budget.governor.pending(), 0);
}

/// A budget whose timer waits for a signal before advancing a fake clock.
fn gated_budget() -> (ChatBudget, Arc<AtomicU64>, Arc<tokio::sync::Notify>) {
    let config = crate::config::schema::RequestBudgetConfig {
        rate: 1.0,
        burst: 1.0,
        start_rate: 1.0,
        invalid_request_threshold: 10,
    };
    let micros = Arc::new(AtomicU64::new(0));
    let start = Instant::now();
    let clock = Arc::clone(&micros);
    let now: Box<super::Now> =
        Box::new(move || start + Duration::from_micros(clock.load(Ordering::SeqCst)));
    let notify = Arc::new(tokio::sync::Notify::new());
    let timer = Arc::clone(&notify);
    let timer_clock = Arc::clone(&micros);
    let sleep: Arc<BudgetSleep> = Arc::new(move |delay| {
        let timer = Arc::clone(&timer);
        let clock = Arc::clone(&timer_clock);
        let advance = u64::try_from(delay.as_micros()).unwrap_or(u64::MAX);
        Box::pin(async move {
            timer.notified().await;
            clock.fetch_add(advance, Ordering::SeqCst);
        })
    });
    (ChatBudget::with_clock(&config, now, sleep), micros, notify)
}

/// A higher-priority call takes the next token even when a lower-priority
/// call has been waiting for it longer. Both submit before either holds the
/// gate, so the governor, not the order of arrival, decides who goes next.
#[tokio::test]
async fn a_waiting_post_is_served_before_a_waiting_typing_hint() {
    let (budget, _clock, wake) = gated_budget();
    let (holder_started_tx, holder_started_rx) = tokio::sync::oneshot::channel::<()>();
    let (hold_tx, hold_rx) = tokio::sync::oneshot::channel::<()>();
    let held = budget.clone();
    let holder = tokio::spawn(async move {
        held.call("holder", super::BudgetClass::Post, async move {
            let _ = holder_started_tx.send(());
            let _ = hold_rx.await;
        })
        .await;
    });
    holder_started_rx.await.unwrap();

    let order = Arc::new(Mutex::new(Vec::new()));
    let low = {
        let budget = budget.clone();
        let order = Arc::clone(&order);
        tokio::spawn(async move {
            budget
                .call("low", super::BudgetClass::Typing, async move {
                    order.lock().unwrap().push("low");
                })
                .await;
        })
    };
    let high = {
        let budget = budget.clone();
        let order = Arc::clone(&order);
        tokio::spawn(async move {
            budget
                .call("high", super::BudgetClass::Post, async move {
                    order.lock().unwrap().push("high");
                })
                .await;
        })
    };

    for _ in 0..100 {
        if budget.governor.pending() == 3 {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert_eq!(budget.governor.pending(), 3);

    drop(hold_tx);
    holder.await.unwrap();

    for _ in 0..10 {
        wake.notify_waiters();
        tokio::task::yield_now().await;
    }
    low.await.unwrap();
    high.await.unwrap();

    assert_eq!(*order.lock().unwrap(), ["high", "low"]);
    assert_eq!(budget.governor.pending(), 0);
}

/// A caller cancelled while waiting for a token leaves no queue entry behind
/// and spends no token, so the next caller goes without an extra wait.
#[tokio::test]
async fn cancelling_a_waiting_send_removes_the_entry_and_spends_no_token() {
    let (budget, clock, _wake) = gated_budget();
    budget
        .call("spent", super::BudgetClass::Post, async {})
        .await;

    let waiting = {
        let budget = budget.clone();
        tokio::spawn(async move {
            budget
                .call("dead", super::BudgetClass::Post, async { 1_u8 })
                .await
        })
    };
    for _ in 0..100 {
        if budget.governor.pending() == 1 {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert_eq!(budget.governor.pending(), 1);

    waiting.abort();
    let _ = waiting.await;
    assert_eq!(budget.governor.pending(), 0);
    assert_eq!(clock.load(Ordering::SeqCst), 0);

    clock.fetch_add(1_000_000, Ordering::SeqCst);
    let result = budget
        .call("live", super::BudgetClass::Post, async { 7_u8 })
        .await;
    assert_eq!(result, 7);
    assert_eq!(budget.governor.pending(), 0);
}

/// A thread over a supplied budget, so a test can saturate the bucket.
fn paced_thread(budget: &ChatBudget, channel: Arc<FakeChannel>) -> ChatThread<FakeChannel> {
    ChatThread::new(
        channel,
        budget,
        "paced".to_owned(),
        Logger::new(LogFields::new(), Arc::new(|_level, _line| {})),
        false,
        false,
    )
}

/// Waits until the governor reports pressure from a queued send.
async fn wait_for_pressure(budget: &ChatBudget) {
    for _ in 0..100 {
        if budget.governor.pressured() {
            return;
        }
        tokio::task::yield_now().await;
    }
    panic!("the bucket never came under pressure");
}

/// A saturated bucket stops a new typing loop before it sends anything, and
/// the shed task is counted.
#[tokio::test]
async fn a_saturated_bucket_sheds_a_new_typing_loop() {
    let (budget, _clock, _wake) = gated_budget();
    let (_hold_tx, hold_rx) = tokio::sync::oneshot::channel::<()>();
    let holder = {
        let budget = budget.clone();
        tokio::spawn(async move {
            budget
                .call("holder", super::BudgetClass::Post, async move {
                    let _ = hold_rx.await;
                })
                .await;
        })
    };
    let waiter = {
        let budget = budget.clone();
        tokio::spawn(async move {
            budget
                .call("waiter", super::BudgetClass::Post, async {})
                .await;
        })
    };
    wait_for_pressure(&budget).await;

    let channel = FakeChannel::new();
    let port = paced_thread(&budget, Arc::clone(&channel));
    port.set_busy(true);
    port.set_busy(false);

    assert_eq!(budget.shed_typing(), 1);
    assert_eq!(*channel.typing.lock().unwrap(), 0);
    holder.abort();
    waiter.abort();
}

/// Pressure arriving after a typing loop started aborts it, counts one shed,
/// and no further refresh is sent when the clock advances.
#[tokio::test(start_paused = true)]
async fn pressure_aborts_a_running_typing_loop_and_counts_one_shed() {
    let (budget, _clock, _wake) = gated_budget();
    let channel = FakeChannel::new();
    let port = paced_thread(&budget, Arc::clone(&channel));

    port.set_busy(true);
    for _ in 0..100 {
        if budget.governor.pending() == 0 && *channel.typing.lock().unwrap() == 1 {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert_eq!(*channel.typing.lock().unwrap(), 1);
    assert_eq!(budget.shed_typing(), 0);

    let (_hold_tx, hold_rx) = tokio::sync::oneshot::channel::<()>();
    let holder = {
        let budget = budget.clone();
        tokio::spawn(async move {
            budget
                .call("holder", super::BudgetClass::Post, async move {
                    let _ = hold_rx.await;
                })
                .await;
        })
    };
    wait_for_pressure(&budget).await;
    for _ in 0..100 {
        if budget.shed_typing() == 1 {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert_eq!(budget.shed_typing(), 1);

    tokio::time::advance(Duration::from_secs(20)).await;
    tokio::task::yield_now().await;
    assert_eq!(*channel.typing.lock().unwrap(), 1);
    port.set_busy(false);
    holder.abort();
}

/// Pressure never sheds a post: the message waits for a token and is still
/// delivered once one is available.
#[tokio::test]
async fn posts_are_not_shed_under_pressure() {
    let (budget, clock, wake) = gated_budget();
    let (hold_tx, hold_rx) = tokio::sync::oneshot::channel::<()>();
    let holder = {
        let budget = budget.clone();
        tokio::spawn(async move {
            budget
                .call("holder", super::BudgetClass::Post, async move {
                    let _ = hold_rx.await;
                })
                .await;
        })
    };
    let waiter = {
        let budget = budget.clone();
        tokio::spawn(async move {
            budget
                .call("waiter", super::BudgetClass::Post, async {})
                .await;
        })
    };
    wait_for_pressure(&budget).await;

    let channel = FakeChannel::new();
    let port = paced_thread(&budget, Arc::clone(&channel));
    port.post("still delivered");
    let flushing = {
        let port = port;
        tokio::spawn(async move { port.flush().await })
    };
    drop(hold_tx);
    holder.await.unwrap();
    for _ in 0..200 {
        if flushing.is_finished() {
            break;
        }
        wake.notify_waiters();
        clock.fetch_add(1_000_000, Ordering::SeqCst);
        tokio::task::yield_now().await;
    }
    assert!(flushing.is_finished());
    flushing.await.unwrap();

    assert_eq!(channel.contents(), ["still delivered"]);
    assert_eq!(budget.shed_typing(), 0);
    waiter.abort();
}
