//! Splits and formats agent output into messages the chat service will take.
//!
//! Splitting counts what the service counts, UTF-16 units, and never cuts a
//! character in half. A split landing inside a fenced code block closes the
//! fence in the earlier message and reopens it with the same language in the
//! next, so every message posted is independently well formed.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use serde_json::Value;

use crate::agent::protocol::DialogMethod;
use crate::agent::protocol::DialogRequest;
use crate::chat::chars::{PrefixKey, prefixed};
use crate::provider::discover::{ProviderRefresh, ProviderRefreshResult};
use crate::provider::models::AvailableModel;
use crate::provider::usage::{Quota, is_spent};
use crate::session::event::Card;
use crate::session::event::CardColor;
use crate::session::event::CardField;
use crate::session::event::Delegated;
use crate::session::event::{CardPage, PAGE_BUDGET, pack_pages};
use crate::session::files::Entry;
use crate::session::files::{FileContents, MAX_INLINE_BYTES};
use crate::session::model::split_level;

/// Makes free text inert inside captions by removing mention and span syntax.
pub fn inert(text: &str) -> String {
    text.chars()
        .map(|character| {
            if matches!(character, '<' | '@' | '`') {
                ' '
            } else {
                character
            }
        })
        .collect()
}

/// The longest stretch of an image server's free text a caption shows.
pub const MAX_SERVER_TEXT_CHARS: usize = 300;

/// An image server's free text, ready to sit inside a caption's code span:
/// made inert, kept to printable ASCII on one line, and cut short with `...`
/// where it was cut. Inside the span no markdown renders, so the text cannot
/// format the thread or carry a masked link. Empty when nothing printable is
/// left.
pub fn server_text(text: &str) -> String {
    let printable: String = inert(text)
        .chars()
        .map(|c| if c.is_ascii_graphic() { c } else { ' ' })
        .collect();
    let whole = printable.split_whitespace().collect::<Vec<_>>().join(" ");
    if whole.len() > MAX_SERVER_TEXT_CHARS {
        format!("{}...", whole[..MAX_SERVER_TEXT_CHARS].trim_end())
    } else {
        whole
    }
}

/// The longest stretch of a person's prompt a caption quotes back.
pub const MAX_QUOTED_CHARS: usize = 600;

/// A person's text as a block quote, one `> ` per line, cut short with `...`
/// past [`MAX_QUOTED_CHARS`].
///
/// Markdown and mention syntax is escaped rather than removed, so the quote
/// reads as it was written, yet cannot ping anyone, format the message, or
/// carry a masked link under the bot's name.
pub fn quoted(text: &str) -> String {
    let text = text.trim();
    let mut kept: String = text.chars().take(MAX_QUOTED_CHARS).collect();
    if kept.len() < text.len() {
        kept = format!("{}...", kept.trim_end());
    }
    kept.lines()
        .map(|line| {
            let mut out = String::from("> ");
            for character in line.chars() {
                if "\\*_~`|<>#[]()-".contains(character) {
                    out.push('\\');
                }
                out.push(character);
            }
            out
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// The service's per-message character limit.
pub const MESSAGE_LIMIT: usize = 2000;

/// The service's thread name limit.
pub const THREAD_NAME_LIMIT: usize = 100;

/// The fence marker.
const FENCE: &str = "```";

/// The cost of closing one at the end of a chunk.
const CLOSING_COST: usize = FENCE.len() + 1;

/// Room left for a reopened fence when pre-splitting an over-long line.
const FENCE_HEADROOM: usize = 32;

/// The longest fence language carried into a reopened fence. A longer one
/// is left behind, so the reopened fence, its line break and the closing
/// fence always fit the headroom.
const REOPENED_LANGUAGE_LIMIT: usize = FENCE_HEADROOM - FENCE.len() - 1 - CLOSING_COST;

/// Most entries listed in a thread before the rest is summarised.
pub const MAX_LISTED_ENTRIES: usize = 200;

/// Splits a string into pieces of at most `size` UTF-16 units, never between
/// the two halves of a character the limit counts as two.
fn split_by_utf16(text: &str, size: usize) -> Vec<String> {
    if length(text) <= size {
        return vec![text.to_owned()];
    }
    let mut pieces: Vec<String> = Vec::new();
    let mut piece = String::new();
    let mut piece_length = 0;
    for character in text.chars() {
        let units = character.len_utf16();
        if piece_length + units > size {
            pieces.push(std::mem::take(&mut piece));
            piece_length = 0;
        }
        piece.push(character);
        piece_length += units;
    }
    pieces.push(piece);
    pieces
}

/// Length in UTF-16 units, which is what the limit actually counts.
fn length(text: &str) -> usize {
    text.encode_utf16().count()
}

/// The first `limit` UTF-16 units of the text, ending on a whole character.
fn take_units(text: &str, limit: usize) -> String {
    let mut taken = String::new();
    let mut units = 0;
    for character in text.chars() {
        let next = units + character.len_utf16();
        if next > limit {
            break;
        }
        units = next;
        taken.push(character);
    }
    taken
}

/// Returns the fence language when the line opens or closes a fenced block,
/// or nothing when it is ordinary text.
///
/// A backtick after the fence makes it inline code rather than a fence, as
/// in markdown itself. A model that loops can write thousands of those on
/// one line.
fn fence_language(line: &str) -> Option<String> {
    let info = line.trim_start().strip_prefix(FENCE)?;
    if info.contains('`') {
        return None;
    }
    Some(info.trim().to_owned())
}

/// Splits text into messages that each fit the limit, preferring line
/// boundaries and repairing any fence the split lands inside.
pub fn split_message(text: &str, limit: usize) -> Vec<String> {
    if length(text) <= limit {
        return if text.is_empty() {
            Vec::new()
        } else {
            vec![text.to_owned()]
        };
    }

    // Each piece is marked with whether it starts a line, since only a
    // line's start can open or close a fence, and the rest of a cut line
    // starts a message of its own rather than being joined on with a line
    // break the text never had.
    let mut lines = Vec::new();
    for line in text.split('\n') {
        let pieces = split_by_utf16(line, limit - FENCE_HEADROOM);
        lines.extend(
            pieces
                .into_iter()
                .enumerate()
                .map(|(index, piece)| (piece, index == 0)),
        );
    }

    let mut chunks: Vec<String> = Vec::new();
    let mut current: Vec<String> = Vec::new();
    let mut current_length = 0;
    let mut open_language: Option<String> = None;

    for (line, starts_line) in &lines {
        let reserve = if open_language.is_some() {
            CLOSING_COST
        } else {
            0
        };
        let cost = if current.is_empty() {
            length(line)
        } else {
            length(line) + 1
        };
        if !starts_line || current_length + cost + reserve > limit {
            flush(
                &mut chunks,
                &mut current,
                &mut current_length,
                open_language.as_ref(),
            );
        }

        let first_in_chunk = current.is_empty();
        current.push(line.clone());
        current_length += if first_in_chunk {
            length(line)
        } else {
            length(line) + 1
        };

        if let Some(language) = fence_language(line).filter(|_| *starts_line) {
            open_language = if open_language.is_none() {
                Some(language)
            } else {
                None
            };
        }
    }

    if !current.is_empty() {
        chunks.push(current.join("\n"));
    }

    chunks
        .into_iter()
        .filter(|chunk| !chunk.is_empty())
        .collect()
}

/// Closes the chunk under construction, and reopens its fence in the next one
/// when a split landed inside the block.
fn flush(
    chunks: &mut Vec<String>,
    current: &mut Vec<String>,
    current_length: &mut usize,
    open_language: Option<&String>,
) {
    if current.is_empty() {
        return;
    }
    let mut body = current.join("\n");
    if open_language.is_some() {
        body.push('\n');
        body.push_str(FENCE);
    }
    chunks.push(body);
    current.clear();
    *current_length = 0;
    if let Some(language) = open_language {
        let language = if length(language) <= REOPENED_LANGUAGE_LIMIT {
            language.as_str()
        } else {
            ""
        };
        let reopened = format!("{FENCE}{language}");
        *current_length = length(&reopened);
        current.push(reopened);
    }
}

/// Derives a thread name from the first prompt, truncated to the limit
/// without splitting a character.
///
/// The project is not named in it: every session works in a directory of
/// its own, named after its id, which would say nothing to whoever reads the
/// channel.
pub fn thread_name(prompt: &str) -> String {
    let first_line = prompt
        .split('\n')
        .find(|line| !line.trim().is_empty())
        .unwrap_or("session");
    let collapsed = collapse_spaces(first_line.trim());
    let mut body: String = take_units(&collapsed, THREAD_NAME_LIMIT);
    while body.ends_with(|c: char| c.is_whitespace()) {
        body.pop();
    }
    if body.is_empty() {
        "session".clone_into(&mut body);
    }
    body
}

/// Any run of whitespace becomes one space.
fn collapse_spaces(text: &str) -> String {
    let mut collapsed = String::with_capacity(text.len());
    let mut previous_was_space = false;
    for character in text.chars() {
        if character.is_whitespace() {
            if !previous_was_space {
                collapsed.push(' ');
            }
            previous_was_space = true;
        } else {
            collapsed.push(character);
            previous_was_space = false;
        }
    }
    collapsed.trim_end().to_owned()
}

/// Truncates tool output and says so, rather than posting a silent prefix.
pub fn truncate(text: &str, max: usize) -> String {
    let points: Vec<char> = text.chars().collect();
    if points.len() <= max {
        return text.to_owned();
    }
    let kept: String = points[..max].iter().collect();
    format!(
        "{kept}\n[truncated, {} more characters]",
        points.len() - max
    )
}

/// The line announcing that a tool call started.
///
/// The command is shown whole. Its tail is often the part that says what it
/// was for, so shortening throws away the half worth reading. Only the
/// service's own message limit ever cuts anything, and that is handled where
/// blocks are sent.
///
/// Whitespace is flattened so a multi-line command stays one entry in a block,
/// and the target is wrapped in inline code, which stops the client turning
/// any URL in it into a link.
pub fn tool_line(tool_name: &str, target: Option<&str>) -> String {
    let Some(target) = target else {
        return prefixed(PrefixKey::Tool, &format!("`{tool_name}`"));
    };
    if target.trim().is_empty() {
        return prefixed(PrefixKey::Tool, &format!("`{tool_name}`"));
    }

    let flattened = collapse_spaces(target.trim());
    // Backticks inside the target would end the inline code span early.
    let flattened = flattened.replace('`', "'");
    prefixed(PrefixKey::Tool, &format!("`{tool_name}` `{flattened}`"))
}

/// What a session has cost, in one short line.
///
/// Cached input is reported as a share of everything sent, because that is the
/// number worth watching: it is what keeps a long session affordable. Counts
/// the agent did not report are left out rather than shown as zero, since a
/// zero reads as a real figure.
pub fn usage_summary(usage: &Usage) -> String {
    let mut parts = Vec::new();
    if usage.total_tokens > 0.0 {
        parts.push(format!("{} tokens", tokens(usage.total_tokens)));
    }
    if let Some(cached) = cached_share(usage) {
        parts.push(format!("{cached}% cached"));
    }
    if let Some((context, share)) = context_figure(usage) {
        parts.push(match share {
            Some(share) => format!("{context} context ({share}%)"),
            None => format!("{context} context"),
        });
    }
    if usage.cost > 0.0 {
        parts.push(format!("${:.4}", usage.cost));
    }
    if let Some(rate) = usage.output_rate {
        parts.push(format!("{rate:.0} tok/s"));
    }
    parts.join(", ")
}

/// The share of input served from the cache, as a whole percentage, or
/// nothing when no input was reported.
fn cached_share(usage: &Usage) -> Option<i64> {
    let sent = usage.input + usage.cache_read + usage.cache_write;
    #[expect(clippy::cast_possible_truncation)]
    (sent > 0.0).then(|| ((usage.cache_read / sent) * 100.0).round() as i64)
}

/// What the conversation is carrying now, against the window when it is
/// known, and the share of the window that is. This is as opposed to what it
/// has spent in total. The share is the useful part: it says how much room is
/// left.
fn context_figure(usage: &Usage) -> Option<(String, Option<i64>)> {
    if usage.context_tokens <= 0.0 {
        return None;
    }
    if usage.context_window <= 0.0 {
        return Some((tokens(usage.context_tokens), None));
    }
    #[expect(clippy::cast_possible_truncation)]
    let share = ((usage.context_tokens / usage.context_window) * 100.0).round() as i64;
    Some((
        format!(
            "{}/{}",
            tokens(usage.context_tokens),
            tokens(usage.context_window)
        ),
        Some(share),
    ))
}

/// Output tokens per second over `elapsed_ms`, or nothing when either is
/// missing.
///
/// Measured from the prompt to the turn's end, so the wait for the first
/// token and time spent running tools count too, and a tool heavy turn reads
/// slower than the model streams.
pub fn output_rate(output: u64, elapsed_ms: i64) -> Option<f64> {
    #[expect(
        clippy::cast_precision_loss,
        reason = "a turn's token count and length are far below f64's exact range"
    )]
    (output > 0 && elapsed_ms > 0).then(|| output as f64 * 1_000.0 / elapsed_ms as f64)
}

/// Which model answered, what the turn took, and what it spent.
///
/// Grouped rather than run together: which model, how long it took, and what
/// it cost are separate questions, and a single comma separated run makes the
/// reader count commas to find the one they wanted. The model leads because a
/// session can be switched from under a reader, and a turn that reads oddly
/// is worth attributing before it is worth timing.
pub fn turn_summary(model: Option<&str>, timing: &str, usage: Option<&Usage>) -> String {
    let mut groups = Vec::new();
    if let Some(model) = model.filter(|model| !model.is_empty()) {
        groups.push(format!("`{model}`"));
    }
    if !timing.is_empty() {
        groups.push(timing.to_owned());
    }
    if let Some(usage) = usage {
        let spent = usage_summary(usage);
        if !spent.is_empty() {
            groups.push(spent);
        }
    }
    groups.join(" | ")
}

/// What a session has spent, as labeled figures: its tokens with the share
/// served from the cache, the context it carries now, and what it cost.
/// Figures the agent did not report are left out rather than shown as zero.
pub fn usage_cells(usage: &Usage) -> Vec<(&'static str, String)> {
    let mut cells = Vec::new();
    if usage.total_tokens > 0.0 {
        let mut spent = tokens(usage.total_tokens);
        if let Some(cached) = cached_share(usage) {
            let _ = write!(spent, " ({cached}% cached)");
        }
        cells.push(("Tokens", spent));
    }
    if let Some((context, share)) = context_figure(usage) {
        cells.push((
            "Context",
            share.map_or_else(|| context.clone(), |share| format!("{context} ({share}%)")),
        ));
    }
    if usage.cost > 0.0 {
        cells.push(("Cost", format!("${:.4}", usage.cost)));
    }
    cells
}

/// How many background agents a settled turn left at work, for its done line.
pub fn agents_still_running(count: usize) -> String {
    if count == 1 {
        "1 background agent still running".to_owned()
    } else {
        format!("{count} background agents still running")
    }
}

/// The card a settled turn is drawn as.
///
/// The figures sit in a grid rather than a sentence, so each is found by its
/// label. Nobody is named in it: the service notifies only for a mention in
/// a message's text, so whoever asked is named beside the card. The token
/// count and cost are the session's, not the turn's, and are labeled so.
pub fn turn_card(
    model: Option<&str>,
    timing: Option<(Option<i64>, i64)>,
    usage: Option<&Usage>,
    produced: bool,
    failure: Option<&str>,
) -> Card {
    let (color, title, description) = match (failure, produced) {
        (Some(failure), _) => (CardColor::Warning, "turn failed", failure.to_owned()),
        (None, true) => (CardColor::Ready, "turn done", String::new()),
        (None, false) => (
            CardColor::Ready,
            "turn done",
            "The turn finished without producing any output.".to_owned(),
        ),
    };
    let mut fields = Vec::new();
    let mut cell = |name: &str, value: String| {
        fields.push(CardField {
            name: name.to_owned(),
            value,
            inline: true,
        });
    };
    if let Some(model) = model.filter(|model| !model.is_empty()) {
        cell("Model", format!("`{model}`"));
    }
    if let Some((first, wall)) = timing {
        cell("Took", duration(wall.max(0)));
        if let Some(first) = first.filter(|first| *first >= 0) {
            cell("First word", duration(first));
        }
    }
    let mut footer = None;
    if let Some(usage) = usage {
        if let Some(rate) = usage.output_rate {
            cell("Speed", format!("{rate:.0} tok/s"));
        }
        if let Some((context, share)) = context_figure(usage) {
            cell(
                "Context",
                share.map_or_else(|| context.clone(), |share| format!("{context} ({share}%)")),
            );
        }
        if usage.cost > 0.0 {
            cell("Session cost", format!("${:.4}", usage.cost));
        }
        if usage.total_tokens > 0.0 {
            let mut line = format!("{} tokens this session", tokens(usage.total_tokens));
            if let Some(cached) = cached_share(usage) {
                let _ = write!(line, ", {cached}% cached");
            }
            footer = Some(line);
        }
    }
    Card {
        color,
        title: title.to_owned(),
        description,
        fields,
        footer,
        pages: Vec::new(),
    }
}

/// What a session runs on: the fleet node when there is one, the sandbox
/// backend, and the versions of kage and errand, each with the commit it was
/// built from when that is known.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Runtime {
    /// The fleet node the session runs on, as its head named it.
    pub node: Option<String>,
    /// The sandbox backend, as the configuration names it.
    pub backend: String,
    /// The version kage named in the handshake, when it named one.
    pub kage: Option<String>,
    /// The version of errand running.
    pub errand: String,
}

impl Runtime {
    /// The same facts as one line, for a surface without cards.
    pub fn line(&self) -> String {
        let on = self
            .node
            .as_ref()
            .map(|node| format!("node {node}, "))
            .unwrap_or_default();
        format!(
            "{on}{} sandbox, kage {}, errand {}",
            self.backend,
            self.kage.as_deref().unwrap_or("of unknown version"),
            self.errand
        )
    }

    /// The same facts as cells that share a row.
    pub fn fields(&self) -> Vec<CardField> {
        self.node
            .iter()
            .map(|node| ("Node", node.clone()))
            .chain([
                ("Sandbox", self.backend.clone()),
                (
                    "kage",
                    self.kage.clone().unwrap_or_else(|| "unknown".to_owned()),
                ),
                ("errand", self.errand.clone()),
            ])
            .map(|(name, value)| CardField {
                name: name.to_owned(),
                value: format!("`{value}`"),
                inline: true,
            })
            .collect()
    }
}

/// The card a session's opening is drawn as: what it works on, where its
/// transcript is, and what it runs on.
pub fn started_card(opening: &str, transcript: Option<&str>, runtime: &Runtime) -> Card {
    let mut description = opening.to_owned();
    if let Some(link) = transcript {
        let _ = write!(description, "\n[transcript]({link})");
    }
    Card {
        color: CardColor::Working,
        title: "session started".to_owned(),
        description,
        fields: runtime.fields(),
        footer: None,
        pages: Vec::new(),
    }
}

/// What a session has spent, as the renderer reads it.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Usage {
    /// Input tokens the turn charged uncached.
    pub input: f64,
    /// Input tokens served from the provider's cache.
    pub cache_read: f64,
    /// Input tokens written to the provider's cache.
    pub cache_write: f64,
    /// Everything the session charged.
    pub total_tokens: f64,
    /// What the session cost, when the provider prices it.
    pub cost: f64,
    /// What the conversation is carrying now.
    pub context_tokens: f64,
    /// How much the model holds before it is compacted.
    pub context_window: f64,
    /// The turn's output tokens per second, when that can be told.
    pub output_rate: Option<f64>,
}

/// Suffixes, smallest first, each a thousand times the one before.
const MAGNITUDES: [(f64, &str); 3] = [(1_000_000_000.0, "B"), (1_000_000.0, "M"), (1_000.0, "k")];

/// A count as a person would read it.
///
/// Carries up rather than growing a long number: a million tokens reads as
/// `1.0M`, not `1000.0k`. Below a thousand it is left exactly as it is, since
/// rounding a small count loses the only detail it had.
pub fn tokens(count: f64) -> String {
    let size = count.abs();
    for (index, (magnitude, suffix)) in MAGNITUDES.iter().enumerate() {
        if size < *magnitude {
            continue;
        }

        let scaled = count / magnitude;
        // One decimal until three digits, then none: 12.3M, but 123M.
        let digits = usize::from(scaled.abs() < 100.0);

        #[expect(
            clippy::uninlined_format_args,
            reason = "rounding can push a value into the next magnitude: 999,999 would read as 1000k, which is a magnitude out. Carry it up instead"
        )]
        let rounded = format!("{scaled:.digits$}", digits = digits);
        if rounded
            .trim_start_matches('-')
            .parse::<f64>()
            .is_ok_and(|value| value.abs() >= 1000.0)
            && index > 0
        {
            let (bigger, bigger_suffix) = MAGNITUDES[index - 1];
            return format!("{:.1}{}", count / bigger, bigger_suffix);
        }
        #[expect(clippy::uninlined_format_args)]
        return format!("{scaled:.digits$}{suffix}", digits = digits);
    }
    format!("{count}")
}

/// A moment, rendered so the client counts down to it in the reader's own zone.
///
/// `<t:seconds:R>` is resolved by the client, so one message reads correctly
/// for everyone and keeps reading correctly as the wait shortens. Writing the
/// time out here would be wrong for anyone in another zone and stale a minute
/// later.
pub fn when_relative(epoch_ms: i64) -> String {
    format!("<t:{}:R>", epoch_ms.div_euclid(1000))
}

/// The same moment in plain text, for a surface that renders no markup.
///
/// A bot's status is one such surface: `<t:seconds:R>` arrives there verbatim
/// and reads as punctuation. This is coarse on purpose. A status is refreshed
/// on an interval rather than per second, so a minute is the smallest unit
/// that is still true by the time anybody reads it.
pub fn when_relative_plain(epoch_ms: i64, now: i64) -> String {
    #[expect(clippy::cast_possible_truncation, clippy::cast_precision_loss)]
    let minutes = ((epoch_ms - now) as f64 / 60_000.0).ceil() as i64;
    if minutes <= 0 {
        return "now".to_owned();
    }
    if minutes < 60 {
        return format!("in {minutes}m");
    }
    let hours = minutes / 60;
    let rest = minutes % 60;
    if rest == 0 {
        format!("in {hours}h")
    } else {
        format!("in {hours}h {rest}m")
    }
}

/// The most text an embed holds all together, as the service limits it.
const EMBED_WEIGHT_LIMIT: usize = 6_000;

/// The most body an embed carries, as the service limits it.
pub const EMBED_DESCRIPTION_LIMIT: usize = 4_096;

/// What `!usage` found, as a card.
///
/// A provider is its field: the name on its own row, and under it one line
/// with what is left and, when the provider named a moment, the service's
/// own timestamp, which counts down in place. A provider that named no
/// reset says only what is left: a dash would repeat the line above it
/// without saying anything new.
///
/// Past a page's worth of cells the providers go onto further pages. A
/// reading of nothing says so, rather than drawing an empty card.
///
/// The color carries the verdict: amber when a provider has spent its
/// window, green otherwise. A provider that did not answer is not a
/// warning. It says unknown and the card stays calm.
pub fn usage_card(rows: &[(String, Option<Quota>)]) -> Card {
    let spent = rows
        .iter()
        .any(|(_, quota)| quota.as_ref().is_some_and(is_spent));
    let color = if spent {
        CardColor::Warning
    } else {
        CardColor::Ready
    };
    let title = "usage windows".to_owned();
    if rows.is_empty() {
        return Card {
            color,
            title,
            description: "no provider reports a usage window".to_owned(),
            fields: Vec::new(),
            footer: None,
            pages: Vec::new(),
        };
    }
    let groups = rows
        .iter()
        .map(|(provider, quota)| CardPage {
            label: provider.clone(),
            description: String::new(),
            fields: vec![CardField {
                name: provider.clone(),
                value: window_line(quota.as_ref()),
                inline: false,
            }],
        })
        .collect();
    Card::paged(color, title, pack_pages(groups), None)
}

/// What one provider says of its window, as its cell's text.
fn window_line(quota: Option<&Quota>) -> String {
    let Some(quota) = quota else {
        return "unknown".to_owned();
    };
    let left = if is_spent(quota) {
        "**spent**".to_owned()
    } else {
        format!("**{}** left", left_of(quota))
    };
    match quota.resets_at {
        None => left,
        // The service's own seconds, which the client counts down live, on
        // the same line as what is left, so a provider is one row of facts
        // under its name.
        Some(at) => format!("{left} \u{b7} resets <t:{}:R>", at / 1000),
    }
}

/// A markdown table's one row, cut into its cells.
///
/// The line has to be fenced by pipes on both ends, which is how every
/// writer of a table writes one; the cells are trimmed of the padding a
/// writer puts around them.
fn cells_of(line: &str) -> Option<Vec<String>> {
    let inside = line.trim().strip_prefix('|')?.strip_suffix('|')?;
    Some(
        inside
            .split('|')
            .map(|cell| cell.trim().to_owned())
            .collect(),
    )
}

/// Whether a row is the rule between a table's head and its body: dashes
/// on every cell, with an alignment colon allowed at either end, which is
/// part of the syntax and not a word to draw.
fn is_rule(cells: &[String]) -> bool {
    !cells.is_empty()
        && cells.iter().all(|cell| {
            let dashes = cell.trim_matches(':');
            !dashes.is_empty() && dashes.chars().all(|ch| ch == '-')
        })
}

/// Reads the whole text as one markdown table: a head, a rule under it, and
/// rows as wide as the head.
fn parse_table(text: &str) -> Option<(Vec<String>, Vec<Vec<String>>)> {
    let mut lines = text.lines();
    let header = cells_of(lines.next()?)?;
    let rule = cells_of(lines.next()?)?;
    if header.len() < 2 || rule.len() != header.len() || !is_rule(&rule) {
        return None;
    }
    let mut rows = Vec::new();
    for line in lines {
        let row = cells_of(line)?;
        if row.len() != header.len() {
            return None;
        }
        rows.push(row);
    }
    Some((header, rows))
}

/// A table drawn whole, its columns padded so every row lines up under the
/// fixed-width font of a fence.
fn aligned_table(header: &[String], rows: &[Vec<String>]) -> String {
    let mut table = vec![header.to_vec()];
    table.extend(rows.iter().cloned());
    let mut widths = vec![0; header.len()];
    for row in &table {
        for (cell, width) in row.iter().zip(&mut widths) {
            *width = (*width).max(cell.chars().count());
        }
    }
    let line = |cells: &[String]| {
        let cells: Vec<String> = cells
            .iter()
            .zip(&widths)
            .map(|(cell, width)| format!("{cell:<width$}"))
            .collect();
        format!("| {} |", cells.join(" | "))
    };
    let rule = widths
        .iter()
        .map(|width| "-".repeat(width + 2))
        .collect::<Vec<_>>()
        .join("|");
    let mut lines = vec![line(&table[0]), format!("|{rule}|")];
    lines.extend(table[1..].iter().map(|row| line(row)));
    lines.join("\n")
}

/// A markdown table, drawn as a card.
///
/// A table of two columns is a name and its value, so it becomes labeled
/// cells: nothing to misalign, and the same layout the usage card draws. A
/// wider table has columns a reader maps values back to, which stacked
/// cells lose, so it is drawn as an aligned block, which the fence's
/// fixed-width font keeps lined up. A table longer than a page goes onto
/// several, each with the table's header, so every page reads on its own.
/// Anything else (a ragged or unheaded table, a row too long for a page of
/// its own) is not drawn at all: the caller keeps the words exactly as the
/// writer wrote them.
pub fn table_card(title: &str, text: &str) -> Option<Card> {
    let (header, rows) = parse_table(text.trim())?;
    let pages = if header.len() == 2 {
        let head = format!("**{}**", header.join(" \u{b7} "));
        let mut groups = Vec::with_capacity(rows.len());
        for (index, row) in rows.into_iter().enumerate() {
            let mut cells = row.into_iter();
            let (name, value) = (cells.next()?, cells.next()?);
            // A cell with nothing to head its field with would draw a
            // label over a value nobody can place.
            if name.is_empty() {
                return None;
            }
            groups.push(CardPage {
                label: (index + 1).to_string(),
                description: String::new(),
                fields: vec![CardField {
                    name,
                    value,
                    inline: false,
                }],
            });
        }
        pack_pages(groups)
            .into_iter()
            .map(|page| CardPage {
                label: format!("rows {}", page.label),
                description: head.clone(),
                ..page
            })
            .collect()
    } else {
        let aligned = aligned_table(&header, &rows);
        let mut lines = aligned.lines();
        let top = format!("{}\n{}", lines.next()?, lines.next()?);
        let mut pages: Vec<CardPage> = Vec::new();
        let (mut held, mut first) = (Vec::new(), 1);
        for (index, line) in lines.enumerate() {
            let size: usize = held.iter().map(|row: &&str| row.len() + 1).sum();
            if !held.is_empty() && size + line.len() > PAGE_BUDGET {
                pages.push(table_page(&top, &held, first, index));
                held.clear();
                first = index + 1;
            }
            held.push(line);
        }
        if !held.is_empty() {
            pages.push(table_page(&top, &held, first, first + held.len() - 1));
        }
        pages
    };
    let fits = pages.iter().all(|page| {
        let weight = page.description.encode_utf16().count()
            + page
                .fields
                .iter()
                .map(|field| field.name.encode_utf16().count() + field.value.encode_utf16().count())
                .sum::<usize>();
        page.description.encode_utf16().count() <= EMBED_DESCRIPTION_LIMIT
            && weight <= EMBED_WEIGHT_LIMIT
    });
    fits.then(|| Card::paged(CardColor::Ready, title.to_owned(), pages, None))
}

/// One page of a wide table: its header, then rows `first` to `last`.
fn table_page(top: &str, rows: &[&str], first: usize, last: usize) -> CardPage {
    CardPage {
        label: if first == last {
            format!("row {first}")
        } else {
            format!("rows {first} to {last}")
        },
        description: format!("```\n{top}\n{}\n```", rows.join("\n")),
        fields: Vec::new(),
    }
}

/// Splits an answer at its markdown tables, each table drawn as a card and
/// the words around it kept as they were written.
///
/// Every table outside a code fence that can be drawn becomes a piece: the
/// words written before it travel with the card as the message's content,
/// when they fit one message, and words written after follow as their own
/// message, because a card draws under the words it travels with and
/// lifting a followed table would turn the answer around. A table that
/// cannot be drawn stays in the words; an answer with no table comes back
/// as it went in, so a surface without cards posts exactly what it would
/// have without any of this.
pub fn split_tables(text: &str) -> Vec<(String, Option<Card>)> {
    let lines: Vec<&str> = text.lines().collect();
    let mut pieces: Vec<(String, Option<Card>)> = Vec::new();
    let mut words: Vec<&str> = Vec::new();
    let mut fenced = false;
    let mut at = 0;
    while at < lines.len() {
        let line = lines[at];
        if line.trim_start().starts_with("```") {
            fenced = !fenced;
            words.push(line);
            at += 1;
            continue;
        }
        if !fenced && line.trim_start().starts_with('|') {
            let mut end = at;
            while end < lines.len() && lines[end].trim_start().starts_with('|') {
                end += 1;
            }
            if let Some(card) = table_card("", &lines[at..end].join("\n")) {
                let intro = words.join("\n").trim().to_owned();
                if intro.encode_utf16().count() > MESSAGE_LIMIT {
                    // Words too long for one message travel on their own,
                    // where the ordinary split handles their length.
                    pieces.push((intro, None));
                    pieces.push((String::new(), Some(card)));
                } else {
                    pieces.push((intro, Some(card)));
                }
                words.clear();
                at = end;
                continue;
            }
        }
        words.push(line);
        at += 1;
    }
    if pieces.is_empty() {
        return vec![(text.to_owned(), None)];
    }
    let rest = words.join("\n").trim().to_owned();
    if !rest.is_empty() {
        pieces.push((rest, None));
    }
    pieces
}

/// A short name is shown beside the model it stands for.
///
/// The first line is empty, so the intro the caller writes stands apart from
/// the first header. Shared because a session lists from its own model and
/// the daemon lists from the catalog, and the two must not drift apart.
pub fn listed_models(
    available: &[AvailableModel],
    current_provider: &str,
    current_model: &str,
    aliases: &BTreeMap<String, String>,
) -> Vec<String> {
    let mut ordered: Vec<&AvailableModel> = available.iter().collect();
    // Stable, so the order a provider lists its models in survives.
    ordered.sort_by_key(|model| (model.provider != current_provider, &model.provider));

    let mut served: BTreeMap<&str, usize> = BTreeMap::new();
    for model in available {
        *served.entry(model.id.as_str()).or_default() += 1;
    }

    let mut lines = vec![String::new()];
    let mut group: Option<&str> = None;
    for model in ordered {
        if group != Some(model.provider.as_str()) {
            if group.is_some() {
                lines.push(String::new());
            }
            group = Some(model.provider.as_str());
            lines.push(format!("**{}**", model.provider));
        }

        let mut name = if served[model.id.as_str()] > 1 {
            model.qualified()
        } else {
            model.id.clone()
        };
        if let Some(level) = &model.default_level {
            name.push_str(level);
        }
        let mut line = if model.provider == current_provider && model.id == current_model {
            format!("- **`{name}`**")
        } else {
            format!("- `{name}`")
        };
        for short in short_names(aliases, model) {
            line.push(' ');
            line.push_str(&short);
        }
        lines.push(line);
    }
    lines
}

/// A model listing as card pages: a group per provider, small ones sharing a
/// page, and every page opening with `intro`, so whichever page a reader is
/// on says what a new choice is measured against.
pub fn model_pages(intro: &str, list: &[String]) -> Vec<CardPage> {
    let mut groups: Vec<CardPage> = Vec::new();
    for line in list.iter().filter(|line| !line.is_empty()) {
        if let Some(provider) = line
            .strip_prefix("**")
            .and_then(|rest| rest.strip_suffix("**"))
        {
            groups.push(CardPage {
                label: provider.to_owned(),
                description: line.clone(),
                fields: Vec::new(),
            });
        } else if let Some(group) = groups.last_mut() {
            group.description.push('\n');
            group.description.push_str(line);
        }
    }
    pack_pages(groups)
        .into_iter()
        .map(|page| CardPage {
            description: format!("{intro}\n\n{}", page.description),
            ..page
        })
        .collect()
}

/// The most of a reasoning page, below the card body's limit so a page split
/// inside a fence has room to close and reopen it.
const THOUGHT_PAGE: usize = 3_500;

/// A run of the agent's reasoning, as a card turned a page at a time.
///
/// While the run goes on it says so in its title, and a surface shows its
/// newest page. Once the agent acts, the run is done, and the title says
/// what it was.
pub fn thought_card(text: &str, live: bool) -> Card {
    let pages = split_message(text.trim(), THOUGHT_PAGE)
        .into_iter()
        .map(|description| CardPage {
            label: String::new(),
            description,
            fields: Vec::new(),
        })
        .collect();
    Card::paged(
        CardColor::Settled,
        if live { "thinking..." } else { "reasoning" }.to_owned(),
        pages,
        None,
    )
}

/// The short names that stand for one model, in the order they were written.
///
/// A short name spelled the same as the model teaches nobody anything, so it
/// is left out rather than shown beside the name it repeats.
pub fn short_names(aliases: &BTreeMap<String, String>, model: &AvailableModel) -> Vec<String> {
    let qualified = model.qualified();
    aliases
        .iter()
        .filter(|(short, target)| {
            let bare = split_level(target).0;
            (bare == qualified || bare == model.id) && **short != model.id
        })
        .map(|(short, _)| format!("`{short}`"))
        .collect()
}

/// A short name spelled the same as the model teaches nobody anything, so it
/// is left out rather than shown beside the name it repeats.
/// What is left of a window, or that it is spent.
fn left_of(quota: &Quota) -> String {
    if is_spent(quota) {
        "spent".to_owned()
    } else {
        format!("{}%", (100.0 - quota.percentage).round().clamp(0.0, 100.0))
    }
}

/// What asking the providers for their models again came to, one line per
/// provider, with what its listing gained and lost.
pub fn models_refresh_report(providers: &[ProviderRefresh]) -> String {
    if providers.is_empty() {
        return "no provider is set to be asked for its models; set `discover` on one".to_owned();
    }
    providers
        .iter()
        .map(|refresh| {
            let moved = match &refresh.result {
                ProviderRefreshResult::Listed {
                    total,
                    added,
                    removed,
                } => {
                    let mut parts = Vec::new();
                    if *added > 0 {
                        parts.push(format!("+{added} added"));
                    }
                    if *removed > 0 {
                        parts.push(format!("-{removed} removed"));
                    }
                    if parts.is_empty() {
                        format!("{total} models")
                    } else {
                        format!("{total} models ({})", parts.join(", "))
                    }
                }
                ProviderRefreshResult::Failed { reason } => {
                    format!("kept the models it names, since {reason}")
                }
            };
            format!("`{}`: {moved}", refresh.provider)
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// How long a turn took, and how much of it was spent before it said
/// anything.
///
/// The wait before the first token is what a person in a thread actually
/// feels, and it is not the same number as how long the whole turn took: a
/// turn that answers at once and then runs tools for a minute reads very
/// differently from one that sits silent for a minute and then answers.
pub fn turn_timing(first_output_ms: Option<i64>, wall_ms: i64) -> String {
    let wall = duration(wall_ms.max(0));
    match first_output_ms.filter(|first| *first >= 0) {
        Some(first) => format!("{wall} ({} to first word)", duration(first)),
        None => wall,
    }
}

/// A span, in the largest unit that still says something useful.
///
/// Sub-second is where the interesting end of a first-token wait lives, and
/// hours is where a long agent turn lives, so neither end is rounded away.
pub fn duration(ms: i64) -> String {
    let ms = ms.max(0);
    if ms < 1_000 {
        return format!("{ms}ms");
    }
    #[expect(
        clippy::cast_precision_loss,
        reason = "a turn is far below f64's exact range"
    )]
    let seconds = ms as f64 / 1_000.0;
    if seconds < 60.0 {
        return format!("{seconds:.1}s");
    }
    let whole = ms / 1_000;
    let (minutes, seconds) = (whole / 60, whole % 60);
    if minutes < 60 {
        return format!("{minutes}m{seconds:02}s");
    }
    format!("{}h{:02}m", minutes / 60, minutes % 60)
}

/// A line saying something went wrong but the session carries on.
pub fn warning_line(text: &str) -> String {
    prefixed(PrefixKey::Warning, text)
}

/// A connection or session lifecycle line.
pub fn connection_line(text: &str) -> String {
    prefixed(PrefixKey::Connection, text)
}

/// A question the agent is asking the user.
pub fn question_line(text: &str) -> String {
    prefixed(PrefixKey::Question, text)
}

/// A bracketed ASCII marker, for states with no enumerated glyph. A queue
/// position is a number, not a state, so no emoji spells it.
pub fn marker(state: &str) -> String {
    format!("[{state}]")
}

/// What a compaction achieved, or that it did not say.
///
/// The counts are the point: a compaction that freed nothing looks exactly
/// like one that freed half the window unless the numbers are shown.
pub fn compaction_line(answer: &Value) -> String {
    if answer.get("success") == Some(&Value::Bool(false)) {
        let detail = match answer.get("error").and_then(Value::as_str) {
            Some(error) => error.to_owned(),
            None => "the agent refused".to_owned(),
        };
        return connection_line(&format!("compaction did not run: {detail}"));
    }

    let data = answer.get("data").unwrap_or(&Value::Null);
    let before = data.get("tokensBefore").and_then(Value::as_f64);
    let after = data.get("estimatedTokensAfter").and_then(Value::as_f64);

    match (before, after) {
        (Some(before), Some(after)) => connection_line(&format!(
            "compacted the conversation, about {} tokens down to {}",
            tokens(before),
            tokens(after)
        )),
        _ => connection_line("compacted the conversation"),
    }
}

/// A dialog rendered for a thread, numbering options so a reply can pick one.
///
/// The reply is free text from a person, so what an answer may look like is
/// spelled out rather than assumed: a thread has no buttons to press.
pub fn dialog_lines(request: &DialogRequest) -> String {
    let mut lines = vec![request.title.clone()];
    if let Some(message) = &request.message {
        lines.push(message.clone());
    }

    match (request.method, &request.options) {
        (DialogMethod::Select, Some(options)) => {
            for (index, option) in options.iter().enumerate() {
                lines.push(format!("{}. {option}", index + 1));
            }
            lines.push("reply with a number or the option text".to_owned());
        }
        (DialogMethod::Confirm, _) => {
            lines.push("reply yes or no".to_owned());
        }
        _ => lines.push("reply with your answer".to_owned()),
    }

    lines.join("\n")
}

/// A delegation, as one line in a conversation.
///
/// Says which model was asked and about what, so a reader can tell that part
/// of a turn was answered by something other than the session's own model.
/// What it said goes to the agent rather than here: it is working material,
/// and a thread that showed every delegated answer in full would bury the
/// conversation it belongs to.
pub fn delegation_line(delegated: &Delegated) -> String {
    if let Some(refused) = &delegated.refused {
        return prefixed(
            PrefixKey::Warning,
            &format!("a delegated question was not asked: {refused}"),
        );
    }

    let saved = match delegated.kept_out {
        None | Some(0) => String::new(),
        Some(kept_out) => format!(
            ", keeping {} out of this conversation",
            bytes(widen(kept_out as u64))
        ),
    };
    prefixed(
        PrefixKey::Delegated,
        &format!(
            "asked {} about {}{saved}",
            delegated.model.as_deref().unwrap_or(""),
            delegated.describes.as_deref().unwrap_or("")
        ),
    )
}

/// Widens a whole count for the renderer, where a byte count beyond what an
/// f64 carries is beyond any real file.
#[expect(clippy::cast_precision_loss)]
pub(crate) fn widen(count: u64) -> f64 {
    count as f64
}

/// The caption an image or clip the agent made is posted with: where the
/// tool saved it when it did, its size, and in brackets what its server
/// said, such as a fallback to another model, so a reader sees it beside the
/// media. `noun` is what was made, "an image" or "a clip".
///
/// The note is the server's free text, so it goes through [`server_text`]
/// and sits in a code span. The path is made inert, so neither can ping
/// anyone or close the code span.
pub fn media_caption(saved: Option<&str>, size: f64, note: Option<&str>, noun: &str) -> String {
    let mut caption = match saved {
        Some(path) => format!("generated `{}` {}", inert(path), bytes(size)),
        None => format!("generated {noun}, {}", bytes(size)),
    };
    let note = server_text(note.unwrap_or_default());
    if !note.is_empty() {
        let _ = write!(caption, " [`{note}`]");
    }
    caption
}

/// A byte count, in the units a person reading a thread would use.
///
/// Decimal units, because that is what a disk quota and a file manager both
/// report, and a session's budget is written the same way.
pub fn bytes(count: f64) -> String {
    if count < 1000.0 {
        return format!("{count} B");
    }
    let units = ["kB", "MB", "GB", "TB"];
    let mut value = count / 1000.0;
    let mut unit = 0;
    while value >= 1000.0 && unit < units.len() - 1 {
        value /= 1000.0;
        unit += 1;
    }
    format!("{value:.1} {}", units[unit])
}

/// A directory as one fenced block, sizes aligned in a column.
///
/// A fence is shown in a monospaced font, which is the only way the sizes line
/// up for every reader.
pub fn directory_listing(entries: &[Entry], display_path: &str) -> String {
    if entries.is_empty() {
        return format!("`{display_path}/` is empty");
    }

    let shown = &entries[..entries.len().min(MAX_LISTED_ENTRIES)];
    let rows: Vec<(String, String)> = shown
        .iter()
        .map(|entry| {
            (
                if entry.directory {
                    format!("{}/", entry.name)
                } else {
                    entry.name.clone()
                },
                if entry.directory {
                    String::new()
                } else {
                    bytes(widen(entry.size))
                },
            )
        })
        .collect();
    let width = rows
        .iter()
        .map(|(_, size)| size.chars().count())
        .max()
        .unwrap_or(0);
    let body = rows
        .iter()
        .map(|(name, size)| format!("{size:>width$}  {name}"))
        .collect::<Vec<_>>()
        .join("\n");
    let more = if entries.len() > shown.len() {
        format!("\n... {} more", entries.len() - shown.len())
    } else {
        String::new()
    };

    format!(
        "`{display_path}/` {} entries\n```\n{body}{more}\n```",
        entries.len()
    )
}

/// A file as a fenced block, with a note when it was cut or is not text.
pub fn file_view(contents: &FileContents) -> String {
    let size = bytes(widen(contents.size));
    if contents.binary {
        return format!(
            "`{}` is binary, {size}. Use `!file` to download it.",
            contents.path
        );
    }

    let cut = if contents.truncated {
        format!(
            "\n... cut at {} of {size}, use `!file` for all of it",
            bytes(widen(MAX_INLINE_BYTES))
        )
    } else {
        String::new()
    };

    format!(
        "`{path}` {size}\n```{language}\n{text}{cut}\n```",
        path = contents.path,
        size = size,
        language = contents.language,
        text = contents.text,
        cut = cut,
    )
}

#[cfg(test)]
mod tests;
