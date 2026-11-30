//! The agent protocol: JSON-RPC frames on the wire and the shapes rendering
//! consumes.
//!
//! The agent is `kage rpc`, spoken to over newline-delimited JSON-RPC 2.0 on
//! its stdin and stdout. Requests the daemon sends carry a numeric id;
//! answers repeat it. Server requests (permission asks) arrive with an id and
//! must be answered; `session/update` notifications carry turn progress.

use serde_json::{Value, json};

/// A record read from the agent, before it is classified.
pub type AgentRecord = Value;

/// How a prompt behaves when a turn is already running.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamingBehavior {
    /// Redirect the running turn.
    #[allow(
        dead_code,
        reason = "the protocol names both spellings; steering has its own command"
    )]
    Steer,
    /// Queue for after the running turn.
    FollowUp,
}

impl StreamingBehavior {
    /// The `session/prompt` delivery, or nothing when the prompt queues.
    pub fn delivery(self) -> Option<&'static str> {
        match self {
            StreamingBehavior::Steer => Some("steer"),
            StreamingBehavior::FollowUp => None,
        }
    }
}

/// An image a chat message carried, as it is handed to the agent.
#[derive(Debug, Clone, PartialEq)]
pub struct AgentImage {
    /// Always `image`; the field mirrors the content-block shape.
    pub r#type: String,
    /// The image bytes, base64 encoded.
    pub data: String,
    /// What the bytes are, such as `image/png`, read from the bytes
    /// themselves rather than from what a sender declared.
    pub mime_type: String,
}

/// A dialog request the agent is waiting on.
#[derive(Debug, Clone, PartialEq)]
pub struct DialogRequest {
    /// The request id, which the reply names.
    pub id: String,
    /// What kind of answer is wanted.
    pub method: DialogMethod,
    /// The question, shown as the dialog's title.
    pub title: String,
    /// Anything said below the title, or nothing.
    pub message: Option<String>,
    /// The choices, for a select.
    pub options: Option<Vec<String>>,
    /// The placeholder a text surface shows, or nothing.
    pub placeholder: Option<String>,
    /// The prefill a text surface starts from, or nothing.
    pub prefill: Option<String>,
}

/// The kinds of dialog the agent can block a turn on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DialogMethod {
    /// Pick one of a list.
    Select,
    /// Yes or no.
    Confirm,
    /// Free text. None arrive over this protocol; the thread still renders
    /// them, so the shape stays.
    #[allow(
        dead_code,
        reason = "no input dialogs arrive over ACP; the thread still renders them"
    )]
    Input,
    /// A surface this chat cannot serve; always answered by cancellation.
    Editor,
}

impl DialogMethod {
    /// The method as threads and logs name it.
    pub fn as_str(self) -> &'static str {
        match self {
            DialogMethod::Select => "select",
            DialogMethod::Confirm => "confirm",
            DialogMethod::Input => "input",
            DialogMethod::Editor => "editor",
        }
    }
}

/// One JSON-RPC frame, classified by which keys it carries.
#[derive(Debug, Clone, PartialEq)]
pub enum FrameKind {
    /// A server request: an id, a method, and params. Answer it.
    Request { id: u64, method: String },
    /// A server notification: a method and params. No answer is wanted.
    Notification { method: String },
    /// An answer to a request this client sent.
    Success { id: u64 },
    /// A refusal of a request this client sent.
    Failure { id: u64 },
    /// Neither a frame shape nor anything worth answering.
    Unknown,
}

/// Sorts one parsed line into its frame shape.
///
/// Ids are numbers on this wire; a string id is not a frame the agent speaks,
/// so it reads as unknown rather than as somebody's answer.
pub fn classify_frame(record: &Value) -> FrameKind {
    let id = record.get("id").and_then(Value::as_u64);
    let method = record.get("method").and_then(Value::as_str);
    match (id, method) {
        (Some(id), Some(method)) => FrameKind::Request {
            id,
            method: method.to_owned(),
        },
        (None, Some(method)) => FrameKind::Notification {
            method: method.to_owned(),
        },
        (Some(id), None) if record.get("result").is_some() => FrameKind::Success { id },
        (Some(id), None) if record.get("error").is_some() => FrameKind::Failure { id },
        _ => FrameKind::Unknown,
    }
}

/// The `initialize` handshake: protocol version 1, like every other
/// client.
pub fn initialize_frame(id: u64) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "initialize",
        "params": {
            "protocolVersion": 1,
            "clientCapabilities": {},
        },
    })
}

/// What every session this client opens asks of kage.
///
/// A background agent's result wakes the idle session into a run of its own,
/// rather than waiting for whatever the thread says next, so the agent acts
/// on the result when it lands. The run's `_kage/run` updates are how the
/// thread learns that run started and ended.
fn session_meta() -> Value {
    json!({ "kage": { "background": "wake" } })
}

/// Opens the agent's session in `cwd`, with no MCP servers attached.
pub fn new_session_frame(id: u64, cwd: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "session/new",
        "params": { "cwd": cwd, "mcpServers": [], "_meta": session_meta() },
    })
}

/// Reopens a session the agent recorded earlier, continuing its history.
pub fn resume_session_frame(id: u64, session_id: &str, cwd: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "session/resume",
        "params": {
            "sessionId": session_id,
            "cwd": cwd,
            "mcpServers": [],
            "_meta": session_meta(),
        },
    })
}

/// One text block, the only prompt content this chat sends.
pub fn text_block(text: &str) -> Value {
    json!({ "type": "text", "text": text })
}

/// An image block in the shape the agent reads.
pub fn image_block(data: &str, mime_type: &str) -> Value {
    json!({ "type": "image", "data": data, "mimeType": mime_type })
}

/// Runs one prompt on the session, steering when `delivery` says so.
pub fn prompt_frame(id: u64, session_id: &str, blocks: &[Value], delivery: Option<&str>) -> Value {
    let mut params = json!({
        "sessionId": session_id,
        "prompt": blocks,
    });
    if let Some(delivery) = delivery {
        params["delivery"] = Value::String(delivery.to_owned());
    }
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "session/prompt",
        "params": params,
    })
}

/// Stops the run in flight. A notification: no answer comes back.
pub fn cancel_frame(session_id: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "method": "session/cancel",
        "params": { "sessionId": session_id },
    })
}

/// Changes one session option, such as the model.
pub fn set_config_option_frame(id: u64, session_id: &str, key: &str, value: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "session/set_config_option",
        "params": {
            "sessionId": session_id,
            "configId": key,
            "value": value,
        },
    })
}

/// Asks the agent to summarise the conversation so far.
pub fn compact_frame(id: u64, session_id: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "_kage/session/compact",
        "params": { "sessionId": session_id },
    })
}

/// Answers a permission ask by picking one offered option.
pub fn select_option_frame(id: u64, option_id: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": { "outcome": { "outcome": "selected", "optionId": option_id } },
    })
}

/// Answers a permission ask by cancelling the tool call.
pub fn cancel_ask_frame(id: u64) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": { "outcome": { "outcome": "cancelled" } },
    })
}

/// Refuses a server request this client does not serve, so the agent is never
/// left waiting on an answer that will not come.
pub fn method_not_found_frame(id: u64, method: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": { "code": -32601, "message": format!("method not found: {method}") },
    })
}

/// What the agent's reply or a tool call carried, as its content block
/// named it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaKind {
    /// A picture, from an `image` block.
    Image,
    /// A clip, from an `audio` block.
    Audio,
}

/// One `session/update` notification, classified for the turn it belongs to.
#[derive(Debug, Clone, PartialEq)]
pub enum AcpUpdate {
    /// Assistant text, to report as it arrives.
    AgentText(String),
    /// Media the model drew or spoke into its reply.
    AgentMedia(ProducedMedia),
    /// Reasoning text, to report as it arrives.
    ThoughtText(String),
    /// A tool call started, with its raw input for the target line.
    ToolStart {
        id: String,
        title: String,
        raw_input: Option<Value>,
    },
    /// A tool call began running, its input now complete. The start line
    /// waits for this: a streaming call names nothing before it.
    ToolExecute {
        id: String,
        raw_input: Option<Value>,
    },
    /// A running tool call reported where it has got to, or what an agent it
    /// started is doing. Carries no status: the call is still running.
    ///
    /// The one thing that arrives during a long call. A `swarm` reports
    /// nothing else until it returns, and a `shell` command says nothing
    /// between its start and its exit.
    ToolProgress { id: String, text: String },
    /// A tool call finished, with whether it failed, what it said, and the
    /// media it returned.
    ToolEnd {
        id: String,
        title: Option<String>,
        failed: bool,
        output: String,
        media: Vec<ProducedMedia>,
    },
    /// Context usage, for the usage line and the window size.
    UsageInfo { usage: Usage, size: f64 },
    /// The running prompt began.
    TurnStart,
    /// The running prompt ended.
    TurnEnd,
    /// A run of the session began, prompted or not. Unlike [`Self::TurnStart`]
    /// it comes once per run, which is what tells a run the session woke into
    /// on its own from an iteration of a prompted one.
    RunStart,
    /// A run of the session ended, with why it failed when it did.
    RunEnd { failure: Option<String> },
    /// A user message joined the conversation: one this client sent, or a
    /// background agent's result the agent read.
    UserText(String),
    /// Older turns were summarised, with tokens before and after.
    CompactionInfo { before: f64, after: f64 },
    /// A message for the user outside the conversation.
    Notice(String),
    /// Anything else: plans, modes, notices, subagent and swarm traffic, and
    /// shapes this build does not know. Subagents arrive in a later change.
    Ignored,
}

/// Media the agent produced: one a tool call returned, such as kage's
/// `generate_image`, `edit_image`, `generate_speech` or `generate_music`, or
/// one the model drew or spoke into its reply.
///
/// Everything here is the agent's word. The daemon reads the bytes' type
/// from the bytes themselves before anything is posted.
#[derive(Debug, Clone, PartialEq)]
pub struct ProducedMedia {
    /// What the media is, as its content block named it.
    pub kind: MediaKind,
    /// The media's bytes. Empty when the tool handed over only a [`Self::link`].
    pub bytes: Vec<u8>,
    /// What the media's server said about it, such as a fallback to another
    /// model, when it said anything.
    pub note: Option<String>,
    /// Where the tool also saved it, as a path on the agent's side.
    pub path: Option<String>,
    /// Where the media's server keeps it, when the tool could not fetch it
    /// and handed over the link instead, as kage's `generate_music` does for
    /// a song linked on a host it does not reach.
    pub link: Option<String>,
}

/// The media a completed tool call returned.
///
/// Each `image` and `audio` block in its content, in order, which is how
/// kage hands a client what a tool made. The `note` and `path` an object
/// `rawOutput` carries ride on each, so they can be shown beside it. A call
/// with no media block whose `rawOutput` names a `link` returned one clip
/// held there.
fn produced_media(update: &Value) -> Vec<ProducedMedia> {
    let raw = |field: &str| {
        update
            .get("rawOutput")
            .and_then(|raw| raw.get(field))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
    };
    let (note, path) = (raw("note"), raw("path"));
    let media: Vec<ProducedMedia> = update
        .get("content")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|part| part.get("content"))
        .filter_map(|block| {
            let (kind, bytes) = media_bytes(block)?;
            Some(ProducedMedia {
                kind,
                bytes,
                note: note.clone(),
                path: path.clone(),
                link: None,
            })
        })
        .collect();
    match raw("link") {
        Some(link) if media.is_empty() => vec![ProducedMedia {
            kind: MediaKind::Audio,
            bytes: Vec::new(),
            note,
            path,
            link: Some(link),
        }],
        _ => media,
    }
}

/// The bytes of an `image` or `audio` content block with its kind, or
/// nothing for another block or data that is not base64.
fn media_bytes(block: &Value) -> Option<(MediaKind, Vec<u8>)> {
    let kind = match block.get("type").and_then(Value::as_str) {
        Some("image") => MediaKind::Image,
        Some("audio") => MediaKind::Audio,
        _ => return None,
    };
    let bytes = decode_base64(block.get("data")?.as_str()?)?;
    Some((kind, bytes))
}

/// Decodes standard base64, padded or not. Nothing for any other character.
fn decode_base64(text: &str) -> Option<Vec<u8>> {
    let value = |c: u8| match c {
        b'A'..=b'Z' => Some(c - b'A'),
        b'a'..=b'z' => Some(c - b'a' + 26),
        b'0'..=b'9' => Some(c - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    };
    let digits = text.trim_end_matches('=').as_bytes();
    let mut out = Vec::with_capacity(digits.len() / 4 * 3 + 2);
    for chunk in digits.chunks(4) {
        if chunk.len() == 1 {
            return None;
        }
        let mut combined = 0u32;
        for (at, &c) in chunk.iter().enumerate() {
            combined |= u32::from(value(c)?) << (18 - 6 * at);
        }
        let [_, a, b, c] = combined.to_be_bytes();
        out.extend_from_slice(&[a, b, c][..chunk.len() - 1]);
    }
    Some(out)
}

/// Reads the text of a content block, or nothing when it carries no words.
fn block_text(block: &Value) -> Option<String> {
    if block.get("type").and_then(Value::as_str) != Some("text") {
        return None;
    }
    block.get("text").and_then(Value::as_str).map(str::to_owned)
}

/// Reads the text carried by tool output content: text chunks in order, with
/// diffs named rather than pasted.
fn tool_output_text(content: Option<&Value>) -> String {
    let Some(parts) = content.and_then(Value::as_array) else {
        return String::new();
    };
    let mut out = String::new();
    for part in parts {
        if let Some(text) = part.get("content").and_then(|chunk| {
            if chunk.get("type").and_then(Value::as_str) == Some("text") {
                chunk.get("text").and_then(Value::as_str)
            } else {
                None
            }
        }) {
            out.push_str(text);
            continue;
        }
        if let Some(text) = block_text(part) {
            out.push_str(&text);
            continue;
        }
        if part.get("sessionUpdate").and_then(Value::as_str) == Some("diff")
            && let Some(path) = part.get("path").and_then(Value::as_str)
        {
            let _ = std::fmt::Write::write_fmt(&mut out, format_args!("[diff {path}]"));
        }
    }
    out
}

/// A piece of the agent's reply: its words, or media the model drew or
/// spoke into it.
///
/// A chunk that is only whitespace is kept: a stream splits runs of spaces
/// and newlines into deltas of their own, and dropping one would glue the
/// words either side of it together.
fn message_chunk(content: Option<&Value>) -> AcpUpdate {
    if let Some((kind, bytes)) = content.and_then(media_bytes) {
        return AcpUpdate::AgentMedia(ProducedMedia {
            kind,
            bytes,
            note: None,
            path: None,
            link: None,
        });
    }
    content
        .and_then(block_text)
        .filter(|text| !text.is_empty())
        .map_or(AcpUpdate::Ignored, AcpUpdate::AgentText)
}

/// Classifies a tool call's execution, progress, or final result.
fn tool_call_update(update: &Value) -> AcpUpdate {
    let id = update
        .get("toolCallId")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    if id.is_empty() {
        return AcpUpdate::Ignored;
    }
    let status = update.get("status").and_then(Value::as_str);
    if status == Some("in_progress") {
        return AcpUpdate::ToolExecute {
            id,
            raw_input: update.get("rawInput").cloned(),
        };
    }
    let finished = matches!(status, Some("completed" | "failed"));
    if !finished {
        // No status and something to say is a call still running:
        // a tool's own progress, or a child agent's activity
        // reported on the call that started it.
        let text = tool_output_text(update.get("content"));
        return if text.trim().is_empty() {
            AcpUpdate::Ignored
        } else {
            AcpUpdate::ToolProgress { id, text }
        };
    }
    let failed = status == Some("failed");
    AcpUpdate::ToolEnd {
        id,
        title: update
            .get("title")
            .and_then(Value::as_str)
            .map(str::to_owned),
        failed,
        output: tool_output_text(update.get("content"))
            + update
                .get("rawOutput")
                .and_then(Value::as_str)
                .unwrap_or_default(),
        media: if failed {
            Vec::new()
        } else {
            produced_media(update)
        },
    }
}

/// Classifies one `session/update` notification body.
pub fn classify_update(update: &Value) -> AcpUpdate {
    let kind = update.get("sessionUpdate").and_then(Value::as_str);
    match kind {
        Some("agent_message_chunk") => message_chunk(update.get("content")),
        Some("agent_thought_chunk") => update
            .get("content")
            .and_then(block_text)
            // Whitespace is kept, for the same reason message_chunk keeps it.
            .filter(|text| !text.is_empty())
            .map_or(AcpUpdate::Ignored, AcpUpdate::ThoughtText),
        Some("tool_call") => {
            let id = update
                .get("toolCallId")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            if id.is_empty() {
                return AcpUpdate::Ignored;
            }
            AcpUpdate::ToolStart {
                id,
                title: update
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or("tool")
                    .to_owned(),
                raw_input: update.get("rawInput").cloned(),
            }
        }
        Some("tool_call_update") => tool_call_update(update),
        Some("usage_update") => match usage_of(update) {
            Some(usage) => {
                let size = update.get("size").and_then(Value::as_f64).unwrap_or(0.0);
                AcpUpdate::UsageInfo { usage, size }
            }
            None => AcpUpdate::Ignored,
        },
        Some("_kage/turn") => match update.get("phase").and_then(Value::as_str) {
            Some("start") => AcpUpdate::TurnStart,
            Some("end") => AcpUpdate::TurnEnd,
            _ => AcpUpdate::Ignored,
        },
        Some("_kage/run") => match update.get("phase").and_then(Value::as_str) {
            Some("start") => AcpUpdate::RunStart,
            Some("end") => AcpUpdate::RunEnd {
                failure: update
                    .get("error")
                    .and_then(Value::as_str)
                    .map(|error| format!("the run failed: {error}"))
                    .or_else(|| stop_failure(update)),
            },
            _ => AcpUpdate::Ignored,
        },
        Some("user_message_chunk") => update
            .get("content")
            .and_then(block_text)
            .filter(|text| !text.is_empty())
            .map_or(AcpUpdate::Ignored, AcpUpdate::UserText),
        Some("_kage/compaction") => {
            let before = update.get("before").and_then(Value::as_f64);
            let after = update.get("after").and_then(Value::as_f64);
            match (before, after) {
                (Some(before), Some(after)) => AcpUpdate::CompactionInfo { before, after },
                _ => AcpUpdate::Ignored,
            }
        }
        Some("_kage/notice") => update
            .get("text")
            .and_then(Value::as_str)
            .filter(|text| !text.trim().is_empty())
            .map_or(AcpUpdate::Ignored, |text| {
                AcpUpdate::Notice(text.to_owned())
            }),
        _ => AcpUpdate::Ignored,
    }
}

/// A permission ask as a dialog the thread can answer.
///
/// Every ask becomes a select over the offered option names: the thread
/// already answers selects by number or by name, and the chosen name maps
/// back to its option id on reply. Only options carrying both a name and an
/// option id are offered, so every offered answer has a reply. A plan review
/// carries a document rather than options and has no thread equivalent, so it
/// reads as nothing here and the caller takes the unsupported path.
pub fn as_permission_ask(request_id: u64, params: &Value) -> Option<DialogRequest> {
    if params
        .get("_meta")
        .and_then(|meta| meta.get("kage"))
        .and_then(|kage| kage.get("planReview"))
        .is_some()
    {
        return None;
    }
    let call = params.get("toolCall")?;
    let title = call
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or("the agent wants to run a tool")
        .to_owned();
    let message = subject_of(call).map(|subject| format!("about {subject}"));
    let options = params.get("options").and_then(Value::as_array)?;
    let names: Vec<String> = options
        .iter()
        .filter(|option| {
            option.get("name").and_then(Value::as_str).is_some()
                && option.get("optionId").and_then(Value::as_str).is_some()
        })
        .filter_map(|option| option.get("name").and_then(Value::as_str))
        .map(str::to_owned)
        .collect();
    if names.is_empty() {
        return None;
    }
    Some(DialogRequest {
        id: request_id.to_string(),
        method: DialogMethod::Select,
        title,
        message,
        options: Some(names),
        placeholder: None,
        prefill: None,
    })
}

/// The option ids behind a permission ask, in the same order as its names.
///
/// Only options carrying both a name and an option id are listed, matching
/// [`as_permission_ask`], so zipping the two answers the right option.
pub fn ask_option_ids(params: &Value) -> Vec<String> {
    params
        .get("options")
        .and_then(Value::as_array)
        .map(|options| {
            options
                .iter()
                .filter(|option| {
                    option.get("name").and_then(Value::as_str).is_some()
                        && option.get("optionId").and_then(Value::as_str).is_some()
                })
                .filter_map(|option| option.get("optionId").and_then(Value::as_str))
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

/// The primary argument of a tool call, for the dialog's message line.
fn subject_of(call: &Value) -> Option<String> {
    let input = call.get("rawInput")?;
    tool_target(Some(input))
}

/// Pulls a readable target out of a tool call's arguments, when there is one.
pub fn tool_target(args: Option<&Value>) -> Option<String> {
    let record = args?.as_object()?;
    for key in [
        "command",
        "path",
        "file_path",
        "filePath",
        "pattern",
        "query",
        "url",
    ] {
        if let Some(Value::String(value)) = record.get(key)
            && !value.trim().is_empty()
        {
            return Some(value.trim().to_owned());
        }
    }
    None
}

/// What a session has spent so far, as the agent last reported it.
///
/// Every figure is the session's running total rather than one request's
/// share, so a later report replaces an earlier one instead of adding to it.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Usage {
    /// Input tokens charged uncached.
    pub input: f64,
    /// Output tokens.
    pub output: f64,
    /// Input tokens served from the provider's cache.
    pub cache_read: f64,
    /// Input tokens written to the provider's cache.
    pub cache_write: f64,
    /// Everything charged, or zero where the agent does not split it.
    pub total_tokens: f64,
    /// Tokens the conversation carries now.
    pub context: f64,
    /// What the session has cost.
    pub cost: f64,
    /// The model that charged it, when the agent named it.
    pub model: Option<String>,
}

/// Reads usage off a `usage_update` body, when it carries any.
///
/// `used` is how full the context is, not what was charged. The charged
/// tokens ride under `_meta.kage`, split the way providers bill them, and an
/// agent that does not send them leaves every count at zero rather than
/// passing the context fill off as spend.
pub fn usage_of(record: &Value) -> Option<Usage> {
    let used = record.get("used")?.as_f64()?;
    let cost = record
        .get("cost")
        .and_then(|cost| cost.get("amount"))
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let totals = record.get("_meta").and_then(|meta| meta.get("kage"));
    let count = |key: &str| {
        totals
            .and_then(|totals| totals.get(key))
            .and_then(Value::as_f64)
            .unwrap_or(0.0)
    };
    let (input, output, cache_read, cache_write) = (
        count("input"),
        count("output"),
        count("cacheRead"),
        count("cacheWrite"),
    );
    Some(Usage {
        input,
        output,
        cache_read,
        cache_write,
        total_tokens: input + output + cache_read + cache_write,
        context: used,
        cost,
        model: None,
    })
}

/// Why a command failed, in one line.
pub fn detail_of(record: &Value) -> String {
    if let Some(error) = record.get("error")
        && let Some(message) = error.get("message").and_then(Value::as_str)
        && !message.is_empty()
    {
        return message.to_owned();
    }
    for key in ["errorMessage", "error", "message", "reason"] {
        if let Some(Value::String(detail)) = record.get(key)
            && !detail.is_empty()
        {
            return detail.clone();
        }
    }
    record
        .get("method")
        .and_then(Value::as_str)
        .or_else(|| record.get("type").and_then(Value::as_str))
        .unwrap_or("unknown")
        .to_owned()
}

/// What a provider failure says about the turn it interrupted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(
    dead_code,
    reason = "the spend cap reporting path consumes this classification"
)]
pub enum FailureClass {
    /// The provider is busy and the turn may settle on its own.
    Transient,
    /// Spend is exhausted, so retrying on this provider cannot help.
    PermanentQuota,
    /// Nothing in the detail names either condition.
    Other,
}

/// Permanent phrases outrank status codes: an exhausted spend cap arrives on
/// a 429, so a quota word in the detail wins over the status code.
#[allow(
    dead_code,
    reason = "the spend cap reporting path consumes this classification"
)]
const PERMANENT_MARKERS: [&str; 5] = [
    "spend",
    "quota",
    "insufficient credit",
    "insufficient_quota",
    "billing",
];

const TRANSIENT_MARKERS: [&str; 9] = [
    "429",
    "503",
    "529",
    "rate limit",
    "rate_limit",
    "overloaded",
    "retry",
    "try again",
    "temporar",
];

/// Classifies one failure detail without consulting the outside world.
///
/// Permanent markers are checked first, then the transient ones. A bare
/// status code is transient; a quota phrase on the same 429 is permanent.
#[allow(
    dead_code,
    reason = "the spend cap reporting path consumes this classification"
)]
pub fn classify_failure(detail: &str) -> FailureClass {
    let lowered = detail.to_lowercase();
    if PERMANENT_MARKERS
        .iter()
        .any(|marker| lowered.contains(marker))
    {
        return FailureClass::PermanentQuota;
    }
    if TRANSIENT_MARKERS
        .iter()
        .any(|marker| lowered.contains(marker))
    {
        return FailureClass::Transient;
    }
    FailureClass::Other
}

/// True when a failure means the provider is busy rather than refusing: the
/// turn may still settle on its own, so the caller backs off instead of
/// settling it as dead.
pub fn is_retryable(detail: &str) -> bool {
    let lowered = detail.to_lowercase();
    TRANSIENT_MARKERS
        .iter()
        .any(|marker| lowered.contains(marker))
}

/// The session a background `agent` call started, read from the call's
/// result: kage answers such a call at once with a report whose state is
/// `started`.
pub fn background_agent_started(output: &str) -> Option<String> {
    agent_reports(output)
        .find(|(_, state)| *state == "started")
        .map(|(session, _)| session.to_owned())
}

/// The sessions of the background agents whose results `text` carries, as
/// kage hands them to the main session: each one a report whose state is
/// final.
pub fn background_agents_reported(text: &str) -> Vec<String> {
    agent_reports(text)
        .filter(|(_, state)| *state != "started")
        .map(|(session, _)| session.to_owned())
        .collect()
}

/// Every agent report head in `text`, a line opening with
/// `<agent name=".." session=".." state=".."`, as its session and state.
fn agent_reports(text: &str) -> impl Iterator<Item = (&str, &str)> {
    text.lines()
        .filter(|line| line.starts_with("<agent "))
        .filter_map(|line| Some((attribute(line, "session")?, attribute(line, "state")?)))
}

/// The value of `name="..."` in an element's head.
fn attribute<'a>(head: &'a str, name: &str) -> Option<&'a str> {
    let marker = format!(" {name}=\"");
    let start = head.find(&marker)? + marker.len();
    let length = head[start..].find('"')?;
    Some(&head[start..start + length])
}

/// Why a prompt turn ended, for the settled report.
pub fn stop_failure(record: &Value) -> Option<String> {
    let reason = record
        .get("stopReason")
        .and_then(Value::as_str)
        .or_else(|| record.get("stop_reason").and_then(Value::as_str))?;
    match reason {
        "end_turn" | "max_tokens" | "max_turn_requests" => None,
        "cancelled" => Some("the turn was cancelled".to_owned()),
        "refusal" => Some("the model refused".to_owned()),
        _ => Some(format!("the turn stopped: {reason}")),
    }
}

#[cfg(test)]
mod tests;
