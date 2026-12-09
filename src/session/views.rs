//! One session, presented through any number of surfaces at once.
//!
//! A session reports what it is doing by sending [`SessionEvent`]s here, and
//! the fan-out delivers each one to every attached view, so a chat thread and
//! a browser are two views of the same session rather than two sessions.
//!
//! It also keeps a bounded record of what was reported, so a view that
//! attaches to a session already in progress is shown what it missed instead
//! of an empty pane. The record holds what was said, not the state around it:
//! state is kept separately and applied as it currently stands, because
//! replaying every queue position a session ever had would be noise rather
//! than history.

use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use futures_util::future::join_all;

use crate::log::{LogValue, Logger, fields, now_ms};
use crate::session::event::{REFUSAL, ReactionOutcome, SessionEvent, SessionUsage};
use crate::session::event_log::{EventLog, EventRecord, Recorded};

/// How much of a session's output is kept for a view that attaches later.
pub const DEFAULT_TRANSCRIPT_LIMIT: usize = 400;

/// What stands in for a withdrawn turn, so a reader is not left guessing.
pub const WITHDRAWN_NOTE: &str = "[withdrawn by the person who sent it]";

/// What to show for a recorded prompt or aside.
///
/// A withdrawn entry keeps its place and loses its words. Showing the empty
/// text would read as somebody having said nothing, which is a different and
/// untrue thing.
pub fn shown_text(withdrawn: bool, text: &str) -> &str {
    if withdrawn { WITHDRAWN_NOTE } else { text }
}

/// One recorded thing and the turn it belongs to.
#[derive(Debug, Clone, PartialEq)]
pub struct Held {
    /// The turn, when one was being recorded. None for anything recorded
    /// before turns were kept, which is why a transcript written by an older
    /// daemon still reads.
    pub turn: Option<u32>,
    /// When it happened, in milliseconds since the epoch.
    pub at: i64,
    /// The event itself, as a replaying view receives it.
    pub entry: SessionEvent,
}

/// Where output is written down so it outlives the session.
///
/// A trait rather than the transcript itself, so this module knows nothing
/// about files and a test needs none.
pub trait Recorder: Send + Sync {
    fn append(&self, entry: &SessionEvent, turn: u32);

    /// Keeps a file the session posted beside the record, and says the name
    /// it was kept under, or nothing when it was not kept.
    fn keep(&self, name: &str, bytes: &[u8]) -> Option<String> {
        let _ = (name, bytes);
        None
    }
}

/// What a failed delivery said.
pub type ViewError = Box<dyn std::error::Error + Send + Sync>;

/// One surface showing one session.
///
/// The session sends events; a view matches exhaustively and shows what each
/// one means for its surface. A delivery may fail, and a failing view is
/// skipped: the session carries on without it.
pub trait SessionView: Send + Sync {
    fn observe<'a>(
        &'a self,
        event: &'a SessionEvent,
    ) -> Pin<Box<dyn Future<Output = Result<(), ViewError>> + Send + 'a>>;

    /// Shows an event that happened at `at` rather than now, as a replay
    /// does. Only a view that draws times needs more than [`Self::observe`].
    fn observe_at<'a>(
        &'a self,
        event: &'a SessionEvent,
        _at: i64,
    ) -> Pin<Box<dyn Future<Output = Result<(), ViewError>> + Send + 'a>> {
        self.observe(event)
    }

    /// A wait for everything this view was shown before this call to reach
    /// its surface, or to be given up on there.
    ///
    /// What was shown is fixed when this is called, so the wait can be held
    /// apart from showing and does not hold showing up. A view that shows
    /// everything before `observe` returns has nothing to wait for.
    fn delivered(&self) -> Pin<Box<dyn Future<Output = ()> + Send + 'static>> {
        Box::pin(std::future::ready(()))
    }

    /// Sees an event as the session's log numbers it.
    ///
    /// Called under the fan-out's lock, in log order, before any view is
    /// shown the event. Only a view that forwards the log's own numbering
    /// needs it, and it must not block.
    fn logged(&self, _seq: u64, _event: &SessionEvent) {}
}

/// The state a view needs in order to look right the moment it attaches.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ViewState {
    /// Whether a turn is running now.
    pub busy: bool,
    /// How many background agents are at work now.
    pub background_agents: usize,
    /// What the session is waiting on, when it is waiting.
    pub waiting: Option<String>,
    /// Whether the session is over.
    pub ended: bool,
    /// What it has cost so far, once anything has.
    pub usage: Option<SessionUsage>,
}

/// The fan-out's whole state, guarded by one lock.
#[derive(Default)]
struct Inner {
    views: Vec<Arc<dyn SessionView>>,
    held: Vec<Held>,
    reactions: Vec<(String, ReactionOutcome)>,
    busy: bool,
    background_agents: usize,
    waiting: Option<String>,
    ended: bool,
    dropped: usize,
    usage: Option<SessionUsage>,
    /// The turn being recorded. Zero is everything before the first prompt,
    /// which is where a session's opening notices live.
    turn: u32,
}

impl Inner {
    fn state(&self) -> ViewState {
        ViewState {
            busy: self.busy,
            background_agents: self.background_agents,
            waiting: self.waiting.clone(),
            ended: self.ended,
            usage: self.usage.clone(),
        }
    }
}

/// What a replay needs, taken under one lock.
struct Snapshot {
    dropped: usize,
    held: Vec<Held>,
    reactions: Vec<(String, ReactionOutcome)>,
    state: ViewState,
    turn: u32,
}

/// Applies a recorded withdrawal to the held history, in sequence order.
///
/// A view attaching after the withdrawal must not be shown the words again.
/// Blanking here, rather than rewriting the stored transcript, leaves the
/// event and its sequence where they were and keeps the audit trail intact.
fn apply_record(inner: &mut Inner, record: &EventRecord) {
    match &record.entry {
        Recorded::Event { .. } => {}
        Recorded::Withdraw { message_id } => ViewFanOut::mark_withdrawn(inner, message_id),
    }
}

/// What a failure was about, named as the event is.
fn label_of(event: &SessionEvent) -> &'static str {
    match event {
        SessionEvent::Post { .. } => "post",
        SessionEvent::Question { .. } => "question",
        SessionEvent::Prompt { .. } => "prompt",
        SessionEvent::Aside { .. } => "aside",
        SessionEvent::Notice { .. } => "notice",
        SessionEvent::Thinking { .. } => "thinking",
        SessionEvent::Reply { .. } => "reply",
        SessionEvent::ToolResult { .. } => "toolResult",
        SessionEvent::Activity { .. } => "activity",
        SessionEvent::Delegation { .. } => "delegation",
        SessionEvent::Diff { .. } => "diff",
        SessionEvent::Attachment { .. } => "attachment",
        SessionEvent::Upload { .. } => "upload",
        SessionEvent::Usage { .. } => "usage",
        SessionEvent::Waiting { .. } => "waiting",
        SessionEvent::Reaction { .. } => "reaction",
        SessionEvent::Busy { .. } => "busy",
        SessionEvent::BackgroundAgents { .. } => "backgroundAgents",
        SessionEvent::BeginTurn { .. } => "turn",
        SessionEvent::Hush => "hush",
        SessionEvent::Close { .. } => "close",
    }
}

/// Replaces a message's outcome, keeping the place it was first set in.
fn set_reaction(
    reactions: &mut Vec<(String, ReactionOutcome)>,
    message_id: &str,
    outcome: ReactionOutcome,
) {
    for (existing, value) in reactions.iter_mut() {
        if existing == message_id {
            *value = outcome;
            return;
        }
    }
    reactions.push((message_id.to_owned(), outcome));
}

/// Delivers a session's output to every attached view.
///
/// The event log, when one is attached, is owned here: every event is
/// appended under the fan-out's lock, before the transcript and the views see
/// it. Nothing else holds the log, so an append and a later withdrawal cannot
/// interleave.
pub struct ViewFanOut {
    log: Logger,
    limit: usize,
    recorder: Option<Arc<dyn Recorder>>,
    event_log: Option<Mutex<EventLog>>,
    now: fn() -> i64,
    inner: Mutex<Inner>,
}

impl ViewFanOut {
    /// Creates a fan-out keeping the default amount of history.
    #[allow(dead_code, reason = "the daemon builds every fan-out with_recorder")]
    pub fn new(log: Logger) -> Self {
        Self::with_recorder(log, DEFAULT_TRANSCRIPT_LIMIT, None)
    }

    /// Creates a fan-out with its own limit and somewhere to write output
    /// down, so it survives the session.
    pub fn with_recorder(log: Logger, limit: usize, recorder: Option<Arc<dyn Recorder>>) -> Self {
        Self {
            log,
            limit,
            recorder,
            event_log: None,
            now: now_ms,
            inner: Mutex::new(Inner::default()),
        }
    }

    /// Attaches a sequenced event log owned by this fan-out.
    ///
    /// Every event sent afterwards is appended under the fan-out's lock, in
    /// the order it is sent, before any view is told about it.
    pub fn with_event_log(mut self, event_log: EventLog) -> Self {
        self.event_log = Some(Mutex::new(event_log));
        self
    }

    /// Records a withdrawal, patches the transcript, and applies it to what a
    /// later view will be shown.
    ///
    /// The log owner and the fan-out are taken together, in that order, before
    /// the transcript is patched. A send waits for both, so a withdrawal and
    /// an append cannot interleave: the held copy is marked in the same turn
    /// the record is written, and the text is gone from both before a view
    /// can attach.
    pub fn withdraw(
        &self,
        message_id: &str,
        patch_transcript: impl FnOnce() -> io::Result<Option<String>>,
    ) -> io::Result<Option<String>> {
        let Some(event_log) = &self.event_log else {
            return patch_transcript();
        };
        let mut inner = self.inner.lock().expect("the view fan-out lock");
        let mut owner = event_log.lock().expect("the event log lock");
        let said = owner.withdraw(message_id, patch_transcript)?;
        if said.is_some() {
            Self::mark_withdrawn(&mut inner, message_id);
        }
        Ok(said)
    }

    /// Blanks a held entry in place, keeping its position in the history.
    fn mark_withdrawn(inner: &mut Inner, message_id: &str) {
        for held in &mut inner.held {
            let blanked = match &mut held.entry {
                SessionEvent::Prompt {
                    id: Some(id),
                    text,
                    withdrawn,
                    ..
                }
                | SessionEvent::Aside {
                    id: Some(id),
                    text,
                    withdrawn,
                    ..
                } if id == message_id => {
                    text.clear();
                    *withdrawn = true;
                    true
                }
                _ => false,
            };
            if blanked {
                break;
            }
        }
    }

    /// The same fan-out, reading the time from `now`.
    #[cfg(test)]
    pub fn with_clock(mut self, now: fn() -> i64) -> Self {
        self.now = now;
        self
    }

    /// Seeds the record from a stored transcript, for a resumed session.
    ///
    /// Replaces what is held rather than adding to it, so restoring twice
    /// cannot double a session's history.
    pub fn restore(&self, entries: &[Held], dropped: usize) {
        let mut inner = self.inner.lock().expect("the view fan-out lock");
        let kept_from = entries.len().saturating_sub(self.limit);
        inner.held = entries[kept_from..]
            .iter()
            .filter(|held| !matches!(held.entry, SessionEvent::Usage { .. }))
            .cloned()
            .collect();
        inner.dropped = dropped + kept_from;

        // State, not history: the last one stands and none of them is replayed
        // as an event, or a reader would watch the cost climb through every
        // turn the session ever ran.
        inner.usage = entries.iter().rev().find_map(|held| match &held.entry {
            SessionEvent::Usage { usage } => Some(usage.clone()),
            _ => None,
        });

        // Counted over everything restored rather than over what is kept:
        // usage is dropped from the record, and a turn whose only surviving
        // entry was its cost would otherwise be forgotten and its number
        // handed out twice.
        inner.turn = entries
            .iter()
            .map(|held| held.turn.unwrap_or(0))
            .max()
            .unwrap_or(0);
    }

    /// The turn the recorded history has reached.
    ///
    /// Read when a session resumes, so its own counter carries on rather than
    /// restarting at one and labelling a new exchange with a number the stored
    /// history already used.
    pub fn current_turn(&self) -> u32 {
        self.inner.lock().expect("the view fan-out lock").turn
    }

    /// How many views are currently attached.
    #[allow(
        dead_code,
        reason = "read by this module's tests, which assert on state the daemon never asks for"
    )]
    pub fn size(&self) -> usize {
        self.inner
            .lock()
            .expect("the view fan-out lock")
            .views
            .len()
    }

    /// The session's current state, for a view that has just attached.
    pub fn state(&self) -> ViewState {
        self.inner.lock().expect("the view fan-out lock").state()
    }

    /// The recorded events at or after `from_seq`, read from the sequenced log.
    ///
    /// A node replays a session's history from this, so a link that was away
    /// receives every event it missed without depending on memory.
    #[must_use]
    pub fn records_from(&self, from_seq: u64) -> Vec<EventRecord> {
        let Some(event_log) = &self.event_log else {
            return Vec::new();
        };
        let owner = event_log.lock().expect("the event log lock");
        owner.from_seq(from_seq)
    }

    /// The highest sequence the sequenced log holds, or zero when it is empty.
    #[must_use]
    pub fn last_seq(&self) -> u64 {
        let Some(event_log) = &self.event_log else {
            return 0;
        };
        let owner = event_log.lock().expect("the event log lock");
        owner.last_seq()
    }

    /// Everything kept for replay, oldest first.
    #[allow(
        dead_code,
        reason = "read by this module's tests, which assert on state the daemon never asks for"
    )]
    pub fn history(&self) -> Vec<SessionEvent> {
        let inner = self.inner.lock().expect("the view fan-out lock");
        inner.held.iter().map(|held| held.entry.clone()).collect()
    }

    /// Everything kept for replay, with the turn each belongs to.
    #[allow(
        dead_code,
        reason = "read by this module's tests, which assert on state the daemon never asks for"
    )]
    pub fn held(&self) -> Vec<Held> {
        self.inner
            .lock()
            .expect("the view fan-out lock")
            .held
            .clone()
    }

    /// How much was dropped from the record, which a replay must admit to.
    #[allow(
        dead_code,
        reason = "read by this module's tests, which assert on state the daemon never asks for"
    )]
    pub fn dropped_count(&self) -> usize {
        self.inner.lock().expect("the view fan-out lock").dropped
    }

    /// Sends one event to every attached view, and keeps what replay needs.
    ///
    /// An upload is kept by calling [`Recorder::keep`] synchronously, before
    /// the lock and before delivery. That write is on the session path: for a
    /// large upload it copies every byte to local storage before `send`
    /// returns, and local I/O is not free. It runs outside the fan-out lock so
    /// no other view waits on it.
    pub async fn send(&self, event: SessionEvent) {
        // An upload is recorded as what it was kept as, and that is shown
        // after it, to the surfaces that read files from the record rather
        // than carrying the bytes. Kept before the lock is taken, since
        // writing a picture out is the slowest thing here.
        let attachment = match &event {
            SessionEvent::Upload {
                name,
                bytes,
                caption,
            } => Some(SessionEvent::Attachment {
                name: name.clone(),
                size: bytes.len() as u64,
                file: self
                    .recorder
                    .as_ref()
                    .and_then(|recorder| recorder.keep(name, bytes)),
                caption: Some(caption.clone()).filter(|caption| !caption.is_empty()),
            }),
            _ => None,
        };
        // Recorded and the audience read under one lock, so a view attaching
        // now either sees the event in its replay or live, never both and
        // never neither. The sequenced log is written here too, before the
        // transcript and the views, so its order matches the order events
        // were sent in. An upload is logged as itself, with its bytes and
        // caption, rather than as the attachment the transcript keeps.
        let views = {
            let mut inner = self.inner.lock().expect("the view fan-out lock");
            if let Some(event_log) = &self.event_log {
                let mut owner = event_log.lock().expect("the event log lock");
                let seq = owner.append(event.clone());
                for view in &inner.views {
                    view.logged(seq, &event);
                }
            }
            self.record(&mut inner, attachment.as_ref().unwrap_or(&event));
            inner.views.clone()
        };
        self.deliver(&views, &event).await;
        if let Some(attachment) = &attachment {
            self.deliver(&views, attachment).await;
        }
    }

    /// Attaches a view and shows it what it missed.
    pub async fn attach(self: Arc<Self>, view: Arc<dyn SessionView>) -> Attached {
        let snapshot = {
            let mut inner = self.inner.lock().expect("the view fan-out lock");
            if let Some(event_log) = &self.event_log {
                let owner = event_log.lock().expect("the event log lock");
                for record in owner.from_seq(1) {
                    apply_record(&mut inner, &record);
                }
            }
            if !inner
                .views
                .iter()
                .any(|attached| Arc::ptr_eq(attached, &view))
            {
                inner.views.push(Arc::clone(&view));
            }
            Snapshot {
                dropped: inner.dropped,
                held: inner.held.clone(),
                reactions: inner.reactions.clone(),
                state: inner.state(),
                turn: inner.turn,
            }
        };

        if let Err(error) = Self::replay_to(&view, &snapshot).await {
            self.log.warn(
                "replaying to a new view failed",
                &fields([("detail", error.to_string().into())]),
            );
        }
        Attached { fan: self, view }
    }

    /// Detaches a view without affecting the session or the other views.
    pub fn detach(&self, view: &Arc<dyn SessionView>) {
        self.inner
            .lock()
            .expect("the view fan-out lock")
            .views
            .retain(|attached| !Arc::ptr_eq(attached, view));
    }

    /// Records what replay keeps, and tracks the state a new view needs.
    ///
    /// Replies are not kept: a command's answer belongs to whoever ran it, in
    /// the moment they ran it, and is not part of the conversation with the
    /// agent. Usage is written down but not held, because only the latest
    /// total is meaningful.
    fn record(&self, inner: &mut Inner, event: &SessionEvent) {
        match event {
            SessionEvent::BeginTurn { turn } => {
                inner.turn = *turn;
                return;
            }
            SessionEvent::Waiting { text } => {
                inner.waiting.clone_from(text);
                return;
            }
            SessionEvent::Reaction {
                message_id,
                outcome,
            } => {
                set_reaction(&mut inner.reactions, message_id, *outcome);
                return;
            }
            SessionEvent::Busy { busy } => {
                inner.busy = *busy;
                return;
            }
            SessionEvent::BackgroundAgents { running } => {
                inner.background_agents = *running;
                return;
            }
            // An instruction to the views at the moment it is given, not part
            // of the conversation.
            SessionEvent::Hush => return,
            SessionEvent::Close { .. } => {
                inner.ended = true;
                inner.busy = false;
                inner.background_agents = 0;
                return;
            }
            // A refusal is addressed to the person who tripped it, in a
            // conversation their message never joined, so it is not kept.
            SessionEvent::Reply { command, .. } if command == REFUSAL => return,
            SessionEvent::Usage { usage } => {
                inner.usage = Some(usage.clone());
                if let Some(recorder) = &self.recorder {
                    recorder.append(event, inner.turn);
                }
                return;
            }
            _ => {}
        }

        let entry = event.clone();
        if let Some(recorder) = &self.recorder {
            recorder.append(&entry, inner.turn);
        }
        inner.held.push(Held {
            turn: Some(inner.turn),
            at: (self.now)(),
            entry,
        });
        let excess = inner.held.len().saturating_sub(self.limit);
        if excess > 0 {
            inner.held.drain(..excess);
            inner.dropped += excess;
        }
    }

    /// Delivers to every view, and keeps going when one of them fails.
    ///
    /// A browser that closed mid-turn must not stop the chat thread from being
    /// told what happened, so a failing view is logged and skipped rather than
    /// allowed to propagate into the session.
    async fn deliver(&self, views: &[Arc<dyn SessionView>], event: &SessionEvent) {
        let results = join_all(views.iter().map(|view| view.observe(event))).await;
        for result in results {
            if let Err(error) = result {
                self.log.warn(
                    "a view failed and was skipped",
                    &fields([
                        ("what", LogValue::from(label_of(event))),
                        ("detail", LogValue::from(error.to_string())),
                    ]),
                );
            }
        }
    }

    /// Shows a view one held entry, as it was when it happened.
    async fn replay_held(view: &Arc<dyn SessionView>, held: &Held) -> Result<(), ViewError> {
        match &held.entry {
            SessionEvent::Post { .. }
            | SessionEvent::Question { .. }
            | SessionEvent::Notice { .. }
            | SessionEvent::Thinking { .. }
            | SessionEvent::Reply { .. }
            | SessionEvent::ToolResult { .. }
            | SessionEvent::Activity { .. }
            | SessionEvent::Delegation { .. }
            | SessionEvent::Diff { .. }
            // Replayed as itself: a surface that can show the file reads it
            // from the record, and a thread already posted it when it was sent.
            | SessionEvent::Attachment { .. } => view.observe_at(&held.entry, held.at).await?,
            SessionEvent::Prompt {
                author,
                text,
                withdrawn,
                ..
            }
            | SessionEvent::Aside {
                author,
                text,
                withdrawn,
                ..
            } => {
                view.observe_at(
                    &SessionEvent::Prompt {
                        author: author.clone(),
                        text: shown_text(*withdrawn, text).to_owned(),
                        id: None,
                        withdrawn: false,
                        // Replayed into a view that may be a thread, which
                        // was shown it when it was first said.
                        from_interface: false,
                    },
                    held.at,
                )
                .await?;
            }
            // Usage is state, carried below rather than replayed. The rest
            // is never recorded, so it is never held.
            SessionEvent::Upload { .. }
            | SessionEvent::Usage { .. }
            | SessionEvent::Waiting { .. }
            | SessionEvent::Reaction { .. }
            | SessionEvent::Busy { .. }
            | SessionEvent::BackgroundAgents { .. }
            | SessionEvent::BeginTurn { .. }
            | SessionEvent::Hush
            | SessionEvent::Close { .. } => {}
        }
        Ok(())
    }

    /// Shows a view everything it missed, then where things stand now.
    ///
    /// The first failure stops the replay: a view that cannot be told the
    /// beginning cannot be trusted with the end either.
    async fn replay_to(view: &Arc<dyn SessionView>, snapshot: &Snapshot) -> Result<(), ViewError> {
        if snapshot.dropped > 0 {
            view.observe(&SessionEvent::Post {
                text: format!("[{} earlier line(s) not kept]", snapshot.dropped),
                card: None,
            })
            .await?;
        }

        // The turn is re-announced at each boundary rather than passed with
        // every call, so a view stamps what it draws without every event
        // growing an argument that only one surface uses.
        let mut announced: Option<u32> = None;
        for held in &snapshot.held {
            if let Some(turn) = held.turn
                && announced != Some(turn)
            {
                announced = Some(turn);
                view.observe(&SessionEvent::BeginTurn { turn }).await?;
            }

            Self::replay_held(view, held).await?;
        }

        // Anything the view is told after this belongs to the turn in
        // progress, which is not the one the last replayed entry belonged to.
        if announced.is_some() && announced != Some(snapshot.turn) {
            view.observe(&SessionEvent::BeginTurn {
                turn: snapshot.turn,
            })
            .await?;
        }

        for (message_id, outcome) in &snapshot.reactions {
            view.observe(&SessionEvent::Reaction {
                message_id: message_id.clone(),
                outcome: *outcome,
            })
            .await?;
        }

        if let Some(usage) = &snapshot.state.usage {
            view.observe(&SessionEvent::Usage {
                usage: usage.clone(),
            })
            .await?;
        }
        if let Some(text) = &snapshot.state.waiting {
            view.observe(&SessionEvent::Waiting {
                text: Some(text.clone()),
            })
            .await?;
        }
        // Only when it is true: a view that has just attached already assumes
        // a session is not working, so saying so is noise.
        if snapshot.state.busy {
            view.observe(&SessionEvent::Busy { busy: true }).await?;
        }
        if snapshot.state.ended {
            view.observe(&SessionEvent::Post {
                text: "[this session has ended]".to_owned(),
                card: None,
            })
            .await?;
        }
        Ok(())
    }
}

/// One view's attachment to a session.
///
/// Ending it takes the view out of the fan-out and nothing else: detaching
/// never ends the session, however many views are left.
pub struct Attached {
    fan: Arc<ViewFanOut>,
    view: Arc<dyn SessionView>,
}

impl Attached {
    /// Detaches the view without affecting the session or the other views.
    pub fn detach(self) {
        self.fan.detach(&self.view);
    }
}

#[cfg(test)]
mod tests;
