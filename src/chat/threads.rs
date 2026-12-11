//! Thread creation, output, and the one case where a thread is closed.
//!
//! The only place that turns session events into calls against the chat
//! service, which is what keeps the session layer free of chat types and
//! testable without a connection.
//!
//! No plain message gets a link preview: a coding agent quotes URLs
//! constantly, and a preview card for each one buries the conversation. The
//! production transport is the only thing that builds a message, and it sets
//! the suppress-embeds flag on every plain message, so a new call site cannot
//! reintroduce previews by forgetting it. A message carrying a card omits the
//! flag, because the flag would hide the card too; a card keeps bare URLs out
//! of itself, so leaving previews unmade costs it nothing.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serenity::builder::{
    CreateAllowedMentions, CreateAttachment, CreateEmbed, CreateEmbedFooter, CreateMessage,
    EditMessage, EditThread,
};
use serenity::model::channel::Channel;
use serenity::model::channel::ChannelType;
use serenity::model::channel::MessageFlags;
use serenity::model::channel::Nonce;
use serenity::model::channel::ReactionType;
use serenity::model::id::{ChannelId, MessageId};
use tokio::sync::{Mutex as AsyncMutex, watch};

pub use crate::chat::budget::BudgetSleep;
use crate::chat::budget::{
    BudgetClass, Decision, Governor, Now, Pending, ResponseCounter, ResponseObserver,
    SharedObserver,
};
use crate::chat::chars::reaction;
use crate::chat::diff::FileDiff;
use crate::chat::diff::render_diff;
use crate::chat::outbox::{self, DEFAULT_MAX_BUFFERED, Outbox, PermanentFailure, TaskError};
use crate::chat::pager::{self, Pager};
use crate::chat::render::{
    MESSAGE_LIMIT, delegation_line, split_message, split_tables, table_card, thought_card,
};
use crate::config::schema::RequestBudgetConfig;
use crate::issues::thread::logins_plainly;
use crate::log::{LogLevel, LogValue, Logger, fields, logger};
use crate::session::event::Card;
use crate::session::event::CardColor;
use crate::session::event::Delegated;
use crate::session::event::NoticeLevel;
use crate::session::event::REFUSAL;
use crate::session::event::ToolResult;
use crate::session::event::{EndReason, ReactionOutcome, SessionEvent};
use crate::session::views::SessionView;
use crate::session::views::ViewError;

/// The service expires a typing indicator after about ten seconds.
pub const TYPING_REFRESH_MS: u64 = 8_000;

/// The longest a run of tool lines waits before its block is drawn.
///
/// Several lines arriving in this window share one edit, so a burst of tool
/// calls does not spend one edit a line against the service's edit limit.
pub const ACTIVITY_COALESCE_WINDOW: Duration = Duration::from_secs(2);

/// Tool lines held back for the next activity edit.
#[derive(Default)]
struct PendingActivity {
    /// The lines joined by newlines, ready to be posted or edited.
    text: String,
    /// When the first held line arrived, or none when the buffer is empty.
    opened_at: Option<std::time::Instant>,
}

/// The most characters a card's body may hold, as the service limits it.
pub const CARD_DESCRIPTION_LIMIT: usize = 4_096;

/// The most messages one post is split into before the rest is attached.
pub const MOST_PIECES_PER_POST: usize = 8;

/// Everything one send or edit leaves behind, for later edits and reactions.
#[derive(Debug, Clone, PartialEq)]
pub struct MessageHandle {
    /// The service's own id for the message, which an edit needs.
    pub id: String,
}

/// Why a call to the chat service failed.
pub type ServiceError = Box<dyn std::error::Error + Send + Sync>;

/// Marks a service failure that running the task again cannot fix, which is
/// a response [`a_service_decision`] accepts or a request the chat library
/// refused before sending it, such as a message over the length limit.
/// Anything else is worth another try.
///
/// The response is reported to `observer` before this decision is made, so a
/// 401, 403 or 429 that reached the daemon is counted even when the decision
/// here turns the error into a permanent failure. The original error is
/// never replaced on the way to the caller: a 429 in particular must still
/// reach serenity's backoff.
pub(crate) fn classified(observer: &dyn ResponseObserver, error: ServiceError) -> TaskError {
    if let Some(serenity::Error::Http(serenity::http::HttpError::UnsuccessfulRequest(response))) =
        error.downcast_ref::<serenity::Error>()
    {
        let (route, ids) = route_and_ids_of(response);
        let ids: Vec<&str> = ids.iter().map(String::as_str).collect();
        observer.observe(&route, &ids, response.status_code.as_u16());
    }
    let permanent = match error.downcast_ref::<serenity::Error>() {
        Some(serenity::Error::Http(serenity::http::HttpError::UnsuccessfulRequest(response))) => {
            a_service_decision(response.status_code.as_u16())
        }
        Some(serenity::Error::Model(_)) => true,
        _ => false,
    };
    if permanent {
        return Box::new(PermanentFailure(error.to_string()));
    }
    error
}

/// The route and the ids it replaces, from the response serenity handed back.
///
/// The ids in a path identify one channel or message, not one kind of
/// request, so every numeric segment is replaced with `{}`. The method is
/// kept because the same path can carry more than one kind of request. The
/// replaced ids are returned with the route so the response is also counted
/// under the channel and thread keys the refusal guard is queried with.
fn route_and_ids_of(response: &serenity::http::ErrorResponse) -> (String, Vec<String>) {
    let mut ids = Vec::new();
    let path = reqwest::Url::parse(&response.url)
        .map(|url| {
            url.path_segments()
                .map(|segments| {
                    segments
                        .map(|segment| {
                            if segment.parse::<u64>().is_ok() {
                                ids.push(segment.to_owned());
                                "{}"
                            } else {
                                segment
                            }
                        })
                        .collect::<Vec<_>>()
                        .join("/")
                })
                .unwrap_or_default()
        })
        .unwrap_or_default();
    let route = format!("{} /{}", response.method, path.trim_start_matches('/'));
    (route, ids)
}

/// Whether that status is the service deciding about the request itself,
/// rather than reporting that it could not get to it.
///
/// A 4xx is a decision, save for the two that name a wait: a request timeout
/// and a rate limit the chat library already queues behind.
fn a_service_decision(status: u16) -> bool {
    (400..500).contains(&status) && !matches!(status, 408 | 429)
}

/// A call to the chat service, as a boxed future.
pub type ServiceCall<T> = Pin<Box<dyn Future<Output = Result<T, ServiceError>> + Send>>;

/// What a thread does against the chat service.
///
/// One production implementation talks to serenity's REST client; a test
/// hands the thread a recording double, which is the seam the original's
/// fake channel sat in.
pub trait ThreadTransport: Send + Sync + 'static {
    /// Sends a message. Returns its id.
    fn send(&self, message: Outgoing) -> ServiceCall<MessageHandle>;

    /// Edits a message's text.
    fn edit(&self, message_id: String, content: String) -> ServiceCall<()>;

    /// Redraws a message as page `page` of `card`, with the buttons that turn
    /// it when it has more than one.
    fn edit_card(&self, message_id: String, card: Card, page: usize) -> ServiceCall<()>;

    /// Deletes a message.
    fn delete(&self, message_id: String) -> ServiceCall<()>;

    /// Reports whether a message still exists.
    fn fetch(&self, message_id: String) -> ServiceCall<Option<MessageHandle>>;

    /// Adds a reaction named by its glyph.
    fn react(&self, message_id: String, glyph: String) -> ServiceCall<()>;

    /// Removes one reaction, the daemon's own, from a message.
    fn remove_reaction(&self, message_id: String, glyph: String) -> ServiceCall<()>;

    /// Archives or reopens the thread.
    fn set_archived(&self, archived: bool) -> ServiceCall<()>;

    /// Shows the typing indicator once; holding it is the caller's job.
    fn send_typing(&self) -> ServiceCall<()>;
}

/// The budget state shared by every outbound call of one daemon.
///
/// Every call submits to the governor before it takes the gate, so the
/// governor can choose between classes while sends are waiting. The gate is
/// held only across the call itself and its completion, which keeps one send
/// in flight at a time without deciding which send goes next. The chat
/// library still owns the retries inside one call, and those cost no token
/// here.
#[derive(Clone)]
pub struct ChatBudget {
    governor: Arc<Governor>,
    gate: Arc<AsyncMutex<()>>,
    sleep: Arc<BudgetSleep>,
    pressure: watch::Receiver<bool>,
    shed: Arc<AtomicUsize>,
    observer: Arc<ResponseCounter>,
    threshold: usize,
    refused_routes: Arc<Mutex<HashSet<String>>>,
}

impl ChatBudget {
    /// A budget over the configured rates, using the host clock and timer.
    pub fn new(config: &RequestBudgetConfig) -> Self {
        let governor = Arc::new(Governor::with_system_clock(config));
        Self::build(governor, config.invalid_request_threshold)
    }

    /// A budget over the configured rates with an injected clock and timer.
    #[allow(
        dead_code,
        reason = "used by tests to inject a clock and timer instead of sleeping"
    )]
    pub fn with_clock(
        config: &RequestBudgetConfig,
        now: Box<Now>,
        sleep: Arc<BudgetSleep>,
    ) -> Self {
        let governor = Arc::new(Governor::with_clock(config, now, sleep));
        Self::build(governor, config.invalid_request_threshold)
    }

    fn build(governor: Arc<Governor>, threshold: usize) -> Self {
        let pressure = governor.pressure();
        let sleep = governor.sleep();
        let observer = Arc::new(ResponseCounter::with_clock(Box::new({
            let clock = governor.clock();
            move || clock()
        })));
        Self {
            governor,
            gate: Arc::new(AsyncMutex::new(())),
            sleep,
            pressure,
            shed: Arc::new(AtomicUsize::new(0)),
            observer,
            threshold,
            refused_routes: Arc::new(Mutex::new(HashSet::new())),
        }
    }

    /// How many typing tasks were shed while the bucket was under pressure.
    ///
    /// A task is shed either when a busy signal arrives under pressure or
    /// when pressure begins while its typing loop is running. Posts and
    /// thread creation are never shed.
    #[allow(
        dead_code,
        reason = "read by tests that assert on shedding; the daemon does not need to report it yet"
    )]
    pub fn shed_typing(&self) -> usize {
        self.shed.load(Ordering::SeqCst)
    }

    /// The shared observer every classifier of this budget uses.
    fn observer(&self) -> SharedObserver {
        Arc::clone(&self.observer) as SharedObserver
    }

    /// The response counts this budget has observed, by route.
    ///
    /// See [`ResponseCounter`] for what is and is not counted. The snapshot
    /// is a copy, so a caller can report it without holding the counter.
    #[allow(
        dead_code,
        reason = "read by tests that assert on observed responses; the daemon reports these later"
    )]
    pub fn responses(&self) -> Arc<ResponseCounter> {
        Arc::clone(&self.observer)
    }

    /// The refusal for one route, when its invalid-request window is full.
    ///
    /// Callers that submit work through the governor directly, rather than
    /// through a wrapped transport, use this before sending so the same guard
    /// applies to every outbound call.
    pub fn refusal(&self, route: &str) -> Option<ServiceError> {
        refusal(&self.observer, self.threshold, &self.refused_routes, route)
    }

    /// A signal that changes while the bucket is under pressure.
    fn pressure_receiver(&self) -> watch::Receiver<bool> {
        self.pressure.clone()
    }

    /// True while a queued send cannot get a token.
    fn under_pressure(&self) -> bool {
        *self.pressure.borrow()
    }

    /// The governor that orders this budget's sends.
    pub fn governor(&self) -> Arc<Governor> {
        Arc::clone(&self.governor)
    }

    /// Wraps a transport so each of its calls spends one token.
    ///
    /// `thread` is the key the governor uses to keep one thread's sends in
    /// the order they were submitted.
    pub fn wrap<T: ThreadTransport>(
        &self,
        inner: Arc<T>,
        thread: String,
    ) -> Arc<GovernedTransport<T>> {
        Arc::new(GovernedTransport {
            inner,
            governor: Arc::clone(&self.governor),
            gate: Arc::clone(&self.gate),
            sleep: Arc::clone(&self.sleep),
            observer: Arc::clone(&self.observer),
            threshold: self.threshold,
            refused_routes: Arc::clone(&self.refused_routes),
            thread,
        })
    }

    /// Runs one outbound call once a token is reserved for it.
    ///
    /// The call submits before taking the gate, so a more urgent send from
    /// another thread can take the next token ahead of it. The gate is held
    /// only across the call and its completion. A call cancelled while
    /// waiting drops its queued entry; one cancelled after a token was
    /// reserved completes that entry so the thread can send again. Callers
    /// check [`ChatBudget::refusal`] before submitting so a full route spends
    /// no token.
    pub async fn call<Fut, R>(&self, thread: &str, class: BudgetClass, call: Fut) -> R
    where
        Fut: Future<Output = R> + Send,
        R: Send,
    {
        governed_call(
            Arc::clone(&self.governor),
            Arc::clone(&self.gate),
            Arc::clone(&self.sleep),
            thread.to_owned(),
            class,
            call,
        )
        .await
    }
}

struct CallGuard {
    governor: Arc<Governor>,
    sequence: u64,
    reserved: bool,
}

/// Cancels a queued send, or completes a reserved one, when the caller goes
/// away. A cancelled send that already holds a token must complete it so the
/// next send of its thread can become eligible.
impl Drop for CallGuard {
    fn drop(&mut self) {
        if self.reserved {
            self.governor.complete_sequence(self.sequence);
        } else {
            self.governor.cancel(self.sequence);
        }
    }
}

/// Checks the invalid-request window for one route and returns the refusal
/// to hand back instead of sending, logging once while the guard stays on.
fn refusal(
    observer: &ResponseCounter,
    threshold: usize,
    refused_routes: &Mutex<HashSet<String>>,
    route: &str,
) -> Option<ServiceError> {
    refusal_logged(
        observer,
        threshold,
        refused_routes,
        route,
        &logger(LogLevel::Warn),
    )
}

/// The refusal check with an injected logger, so a test can count the lines.
pub(crate) fn refusal_logged(
    observer: &ResponseCounter,
    threshold: usize,
    refused_routes: &Mutex<HashSet<String>>,
    route: &str,
    log: &Logger,
) -> Option<ServiceError> {
    if !observer.should_refuse(route, threshold) {
        let mut routes = refused_routes.lock().expect("the refusal flag lock");
        routes.remove(route);
        return None;
    }
    let first = {
        let mut routes = refused_routes.lock().expect("the refusal flag lock");
        routes.insert(route.to_owned())
    };
    if first {
        let counts = observer.counts_for(route);
        log.warn(
            &format!(
                "chat sends refused on route {route}: {} unauthorized, {} forbidden, \
                 {} rate limited in ten minutes",
                counts.unauthorized, counts.forbidden, counts.rate_limited
            ),
            &fields([]),
        );
    }
    Some(Box::new(PermanentFailure(format!(
        "chat sends refused on route {route}: too many invalid responses in ten minutes"
    ))))
}

async fn governed_call<Fut, R>(
    governor: Arc<Governor>,
    gate: Arc<AsyncMutex<()>>,
    sleep: Arc<BudgetSleep>,
    thread: String,
    class: BudgetClass,
    call: Fut,
) -> R
where
    Fut: Future<Output = R> + Send,
    R: Send,
{
    let (sequence, _decision) = governor.submit(Pending { thread, class });
    let mut guard = CallGuard {
        governor: Arc::clone(&governor),
        sequence,
        reserved: false,
    };
    while let Decision::Wait(delay) = governor.decision_for(sequence) {
        sleep(delay).await;
        governor.release();
    }
    guard.reserved = true;
    let gate_guard = gate.lock().await;
    let result = call.await;
    governor.complete_sequence(sequence);
    guard.reserved = false;
    drop(gate_guard);
    result
}

/// A transport whose calls are paced by one shared governor.
///
/// Each method reserves one token before it calls the wrapped transport and
/// releases it when the call ends. Retries the chat library makes inside a
/// call are invisible here, so they are not counted as new sends.
#[derive(Clone)]
pub struct GovernedTransport<T: ThreadTransport> {
    inner: Arc<T>,
    governor: Arc<Governor>,
    gate: Arc<AsyncMutex<()>>,
    sleep: Arc<BudgetSleep>,
    observer: Arc<ResponseCounter>,
    threshold: usize,
    refused_routes: Arc<Mutex<HashSet<String>>>,
    thread: String,
}

impl<T: ThreadTransport> GovernedTransport<T> {
    fn governed<Fut, R>(&self, call: Fut, class: BudgetClass) -> ServiceCall<R>
    where
        Fut: Future<Output = Result<R, ServiceError>> + Send + 'static,
        R: Send + 'static,
    {
        if let Some(refusal) = refusal(
            &self.observer,
            self.threshold,
            &self.refused_routes,
            &self.thread,
        ) {
            return Box::pin(async move { Err(refusal) });
        }
        Box::pin(governed_call(
            Arc::clone(&self.governor),
            Arc::clone(&self.gate),
            Arc::clone(&self.sleep),
            self.thread.clone(),
            class,
            call,
        ))
    }
}

impl<T: ThreadTransport> ThreadTransport for GovernedTransport<T> {
    fn send(&self, message: Outgoing) -> ServiceCall<MessageHandle> {
        let inner = Arc::clone(&self.inner);
        self.governed(async move { inner.send(message).await }, BudgetClass::Post)
    }

    fn edit(&self, message_id: String, content: String) -> ServiceCall<()> {
        let inner = Arc::clone(&self.inner);
        self.governed(
            async move { inner.edit(message_id, content).await },
            BudgetClass::ActivityEdit,
        )
    }

    fn edit_card(&self, message_id: String, card: Card, page: usize) -> ServiceCall<()> {
        let inner = Arc::clone(&self.inner);
        self.governed(
            async move { inner.edit_card(message_id, card, page).await },
            BudgetClass::ActivityEdit,
        )
    }

    fn delete(&self, message_id: String) -> ServiceCall<()> {
        let inner = Arc::clone(&self.inner);
        self.governed(
            async move { inner.delete(message_id).await },
            BudgetClass::ActivityEdit,
        )
    }

    fn fetch(&self, message_id: String) -> ServiceCall<Option<MessageHandle>> {
        let inner = Arc::clone(&self.inner);
        self.governed(
            async move { inner.fetch(message_id).await },
            BudgetClass::ActivityEdit,
        )
    }

    fn react(&self, message_id: String, glyph: String) -> ServiceCall<()> {
        let inner = Arc::clone(&self.inner);
        self.governed(
            async move { inner.react(message_id, glyph).await },
            BudgetClass::Reaction,
        )
    }

    fn remove_reaction(&self, message_id: String, glyph: String) -> ServiceCall<()> {
        let inner = Arc::clone(&self.inner);
        self.governed(
            async move { inner.remove_reaction(message_id, glyph).await },
            BudgetClass::Reaction,
        )
    }

    fn set_archived(&self, archived: bool) -> ServiceCall<()> {
        let inner = Arc::clone(&self.inner);
        self.governed(
            async move { inner.set_archived(archived).await },
            BudgetClass::ActivityEdit,
        )
    }

    fn send_typing(&self) -> ServiceCall<()> {
        let inner = Arc::clone(&self.inner);
        self.governed(
            async move { inner.send_typing().await },
            BudgetClass::Typing,
        )
    }
}
/// One message on its way out: words, maybe a file, maybe a card.
///
/// Words always ride along, so a transport that cannot draw a card still
/// delivers the same content; a card is the layout those words deserve when
/// the surface has one.
#[derive(Debug, Clone, Default)]
pub struct Outgoing {
    /// The words themselves, kept inside the service's per-message limit by
    /// the caller.
    pub content: String,
    /// The card drawn beside or instead of the words, when there is one.
    pub card: Option<Card>,
    /// A named file carried by the message, when there is one.
    pub attachment: Option<(String, Vec<u8>)>,
}

impl Outgoing {
    /// Words alone, the way most messages travel.
    pub fn plain(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            ..Default::default()
        }
    }

    /// Words with the card that lays them out.
    pub fn with_card(content: impl Into<String>, card: Card) -> Self {
        Self {
            content: content.into(),
            card: Some(card),
            attachment: None,
        }
    }
}
/// The daemon addresses a person on purpose, to say a turn they asked for has
/// settled, so user mentions are parsed. Nothing it posts ever means to reach
/// everyone or a role, and most of what it posts is the agent's words or a
/// person's own: without this, text that merely happens to contain the
/// everyone or a role syntax would notify them.
fn addressed_to_people() -> CreateAllowedMentions {
    CreateAllowedMentions::new()
        .all_users(true)
        .all_roles(false)
        .everyone(false)
}

/// The message options for an ordinary message, for the production transport.
///
/// The one way a plain message is built, so neither the suppress-embeds flag
/// nor the mention rule can be lost at a new call site.
pub fn plain(content: &str) -> CreateMessage {
    CreateMessage::new()
        .content(content.to_owned())
        .flags(MessageFlags::SUPPRESS_EMBEDS)
        .allowed_mentions(addressed_to_people())
}

/// The message options for a message carrying a card.
///
/// The suppress-embeds flag is left off, because the flag would hide the card
/// with the previews; a card keeps bare URLs out of itself, which is what
/// keeps previews from being made.
///
/// A card of several pages shows its first, with the buttons that turn it.
pub fn card(message: &Card) -> CreateMessage {
    let mut built = CreateMessage::new()
        .embed(embed(&message.page(0)))
        .allowed_mentions(addressed_to_people());
    if message.page_count() > 1 {
        built = built.components(pager::buttons(0, message.page_count()));
    }
    built
}

/// One page of a card, as the service draws it.
pub fn embed(message: &Card) -> CreateEmbed {
    let mut embed = CreateEmbed::new().title(&message.title);
    embed = embed.color(color_of(message.color));
    // An empty body is left off rather than drawn as nothing: a card of
    // fields alone, or of a line saying there is nothing, has no body.
    if !message.description.is_empty() {
        embed = embed.description(&message.description);
    }
    if !message.fields.is_empty() {
        // Inline only when asked: an inline field sits beside the next two,
        // which packs distinct things, like one provider per row, into
        // shared rows.
        embed = embed.fields(
            message
                .fields
                .iter()
                .map(|field| (field.name.clone(), field.value.clone(), field.inline)),
        );
    }
    if let Some(footer) = &message.footer {
        embed = embed.footer(CreateEmbedFooter::new(footer.as_str()));
    }
    embed
}

/// The color a state is drawn in, on the service's own palette.
fn color_of(color: CardColor) -> u32 {
    match color {
        CardColor::Ready => 0x3B_A5_5D,
        CardColor::Working => 0x58_65_F2,
        CardColor::Warning => 0xE6_7E_22,
        CardColor::Refused => 0xED_42_45,
        CardColor::Settled => 0x99_AA_B5,
    }
}

/// The card a notice is drawn as: its level colors it and names it.
///
/// The text keeps the words every surface shows, markers included, so a
/// thread with cards and a transcript without them tell the same story.
fn notice_card(text: &str, level: NoticeLevel) -> Card {
    let (color, title) = match level {
        NoticeLevel::Started => (CardColor::Working, "session started"),
        NoticeLevel::Warning => (CardColor::Warning, "warning"),
        NoticeLevel::Done => (CardColor::Ready, "turn done"),
        NoticeLevel::Ended => (CardColor::Settled, "session ended"),
    };
    Card {
        color,
        title: title.to_owned(),
        description: text.to_owned(),
        fields: Vec::new(),
        footer: None,
        pages: Vec::new(),
    }
}

/// The card a refusal is drawn as: red, because the answer is a stop.
fn refused_card(text: &str) -> Card {
    Card {
        color: CardColor::Refused,
        title: "refused".to_owned(),
        description: text.to_owned(),
        fields: Vec::new(),
        footer: None,
        pages: Vec::new(),
    }
}

/// Parses one message id and one reaction glyph, or fails trying.
fn prepare_reaction(
    message_id: &str,
    glyph: String,
) -> Result<(u64, ReactionType), std::num::ParseIntError> {
    let id = message_id.parse::<u64>()?;
    let glyph = ReactionType::try_from(glyph.as_str()).unwrap_or(ReactionType::Unicode(glyph));
    Ok((id, glyph))
}

/// A call that failed before it could be made.
fn parse_failure(error: std::num::ParseIntError) -> ServiceCall<()> {
    Box::pin(async move { Err(Box::new(error) as ServiceError) })
}

/// The production transport, over serenity's REST client.
#[derive(Clone)]
pub struct SerenityThread {
    thread_id: ChannelId,
    http: Arc<serenity::http::Http>,
    /// Where a paged card it posts is remembered, so its buttons turn it.
    pager: Arc<Pager>,
}

impl SerenityThread {
    /// A transport for one thread channel.
    pub fn new(thread_id: ChannelId, http: Arc<serenity::http::Http>, pager: Arc<Pager>) -> Self {
        Self {
            thread_id,
            http,
            pager,
        }
    }
}

impl ThreadTransport for SerenityThread {
    fn send(&self, message: Outgoing) -> ServiceCall<MessageHandle> {
        let thread_id = self.thread_id;
        let http = Arc::clone(&self.http);
        let pager = Arc::clone(&self.pager);
        Box::pin(async move {
            let mut sent_message = match &message.card {
                Some(built) => {
                    let mut built = card(built);
                    // Words beside the card, like the line that introduces a
                    // drawn table, ride as the message's content; words the
                    // card itself says are left to it.
                    if !message.content.is_empty() {
                        built = built.content(message.content.clone());
                    }
                    built
                }
                None => plain(&message.content),
            };
            // The service keeps the first message a nonce created for a few
            // minutes and hands it back for a repeat, so a retry of a send
            // whose answer was lost does not post the message twice.
            let card_words = message
                .card
                .as_ref()
                .map(|card| serde_json::to_string(card).unwrap_or_default());
            if let Some(key) =
                outbox::message_key(&(&message.content, &card_words, &message.attachment))
            {
                sent_message = sent_message
                    .nonce(Nonce::String(format!("{key:016x}")))
                    .enforce_nonce(true);
            }
            if let Some((name, bytes)) = message.attachment {
                sent_message = sent_message.files(vec![CreateAttachment::bytes(bytes, name)]);
            }
            let sent = thread_id.send_message(&http, sent_message).await?;
            if let Some(card) = &message.card {
                pager.hold(sent.id.get(), card);
            }
            Ok(MessageHandle {
                id: sent.id.get().to_string(),
            })
        })
    }

    fn edit_card(&self, message_id: String, card: Card, page: usize) -> ServiceCall<()> {
        let thread_id = self.thread_id;
        let http = Arc::clone(&self.http);
        let pager = Arc::clone(&self.pager);
        let id = match message_id.parse::<u64>() {
            Ok(id) => id,
            Err(error) => return parse_failure(error),
        };
        Box::pin(async move {
            let count = card.page_count();
            let buttons = if count > 1 {
                pager::buttons(page, count)
            } else {
                Vec::new()
            };
            let edited = EditMessage::new()
                .embed(embed(&card.page(page)))
                .components(buttons);
            thread_id
                .edit_message(&http, MessageId::new(id), edited)
                .await?;
            pager.hold_at(id, &card, page);
            Ok(())
        })
    }

    fn edit(&self, message_id: String, content: String) -> ServiceCall<()> {
        let thread_id = self.thread_id;
        let http = Arc::clone(&self.http);
        let id = match message_id.parse::<u64>() {
            Ok(id) => id,
            Err(error) => return parse_failure(error),
        };
        Box::pin(async move {
            let edited = EditMessage::new()
                .content(content)
                .flags(MessageFlags::SUPPRESS_EMBEDS)
                .allowed_mentions(addressed_to_people());
            thread_id
                .edit_message(&http, MessageId::new(id), edited)
                .await?;
            Ok(())
        })
    }

    fn delete(&self, message_id: String) -> ServiceCall<()> {
        let thread_id = self.thread_id;
        let http = Arc::clone(&self.http);
        let id = match message_id.parse::<u64>() {
            Ok(id) => id,
            Err(error) => return parse_failure(error),
        };
        Box::pin(async move {
            thread_id.delete_message(&http, MessageId::new(id)).await?;
            Ok(())
        })
    }

    fn fetch(&self, message_id: String) -> ServiceCall<Option<MessageHandle>> {
        let thread_id = self.thread_id;
        let http = Arc::clone(&self.http);
        let Ok(id) = message_id.parse::<u64>() else {
            return Box::pin(async { Ok(None) });
        };
        Box::pin(async move {
            match thread_id.message(&http, MessageId::new(id)).await {
                Ok(found) => Ok(Some(MessageHandle {
                    id: found.id.get().to_string(),
                })),
                Err(_) => Ok(None),
            }
        })
    }

    fn react(&self, message_id: String, glyph: String) -> ServiceCall<()> {
        let thread_id = self.thread_id;
        let http = Arc::clone(&self.http);
        let (id, glyph) = match prepare_reaction(&message_id, glyph) {
            Ok(pair) => pair,
            Err(error) => return parse_failure(error),
        };
        Box::pin(async move {
            thread_id
                .create_reaction(&http, MessageId::new(id), glyph)
                .await?;
            Ok(())
        })
    }

    fn remove_reaction(&self, message_id: String, glyph: String) -> ServiceCall<()> {
        let thread_id = self.thread_id;
        let http = Arc::clone(&self.http);
        let (id, glyph) = match prepare_reaction(&message_id, glyph) {
            Ok(pair) => pair,
            Err(error) => return parse_failure(error),
        };
        Box::pin(async move {
            thread_id
                .delete_reaction(&http, MessageId::new(id), None, glyph)
                .await?;
            Ok(())
        })
    }

    fn set_archived(&self, archived: bool) -> ServiceCall<()> {
        let thread_id = self.thread_id;
        let http = Arc::clone(&self.http);
        Box::pin(async move {
            thread_id
                .edit_thread(&http, EditThread::new().archived(archived))
                .await?;
            Ok(())
        })
    }

    fn send_typing(&self) -> ServiceCall<()> {
        let thread_id = self.thread_id;
        let http = Arc::clone(&self.http);
        Box::pin(async move {
            // Not `start_typing`: that returns a guard which stops the
            // indicator when it is dropped, so a caller that wants one
            // moment of typing and repeats it gets none at all. This posts
            // the one moment, which the service expires on its own.
            http.broadcast_typing(thread_id).await?;
            Ok(())
        })
    }
}

/// One gap announcement, as a boxed future.
pub type Announce =
    dyn Fn(usize) -> Pin<Box<dyn Future<Output = Result<(), TaskError>> + Send>> + Send + Sync;

/// One notice that a piece of output was dropped for good, as a boxed future.
pub type AnnounceFailure =
    dyn Fn(String) -> Pin<Box<dyn Future<Output = Result<(), TaskError>> + Send>> + Send + Sync;

/// The thread's mutable side: what it is showing and holding.
struct ThreadState {
    waiting_message_id: Option<String>,
    reactions: HashMap<String, String>,
    activity_message_id: Option<String>,
    activity_text: String,
    /// Lines waiting for the end of the coalescing window or the turn.
    pending_activity: PendingActivity,
    /// Incremented whenever pending activity is drawn early by a flush.
    flush_generation: u64,
    typing: Option<tokio::task::JoinHandle<()>>,
    /// The run of reasoning being shown, until the agent acts.
    thought: Option<Live>,
    /// The answer being shown as it is written, until the agent does
    /// something else.
    speech: Option<Live>,
}

/// One message that grows as the agent goes: a run of its reasoning, or of
/// its answer.
struct Live {
    /// The message, once it has been posted.
    message_id: Option<String>,
    /// Everything in this run so far.
    text: String,
    /// What the message last showed, so a finished run is redrawn only when
    /// it has grown since.
    shown: String,
    /// When the message was last drawn, so a fast stream does not outrun the
    /// service's limit on edits.
    drawn_at: std::time::Instant,
}

impl Live {
    fn new() -> Self {
        Self {
            message_id: None,
            text: String::new(),
            shown: String::new(),
            drawn_at: std::time::Instant::now(),
        }
    }
}

/// How long a growing message waits between redraws. The service allows
/// about five edits in five seconds on a channel, and the thread's other
/// messages need some of them.
const LIVE_REDRAW: std::time::Duration = std::time::Duration::from_secs(3);

/// A thread a session posts to.
///
/// Reactions are replaced rather than accumulated: a scrolled-back thread
/// should read as final state, not as a history of transitions.
pub struct ChatThread<T: ThreadTransport> {
    transport: Arc<GovernedTransport<T>>,
    budget: ChatBudget,
    log: Logger,
    forward_tool_output: bool,
    /// Whether the agent's reasoning is shown as it happens.
    forward_thinking: bool,
    outbox: Outbox,
    state: Arc<Mutex<ThreadState>>,
    /// The coalesced-line counter, shared with the timer task.
    coalesced: Arc<AtomicUsize>,
}

impl<T: ThreadTransport> ChatThread<T> {
    /// The shared observer this thread's calls report their responses to.
    fn observer(&self) -> SharedObserver {
        self.budget.observer()
    }

    /// A thread over `transport`, with every call paced by `budget`.
    ///
    /// The transport is wrapped before any task can hold it, so a send from
    /// the outbox, a reaction, or a typing hint all spend a token. `thread`
    /// is the key that keeps one thread's sends in the order they were made.
    pub fn new(
        transport: Arc<T>,
        budget: &ChatBudget,
        thread: String,
        log: Logger,
        forward_tool_output: bool,
        forward_thinking: bool,
    ) -> Self {
        let transport = budget.wrap(transport, thread);
        let observer = budget.observer();
        let announcer: Arc<Announce> = {
            let transport = transport.clone();
            let observer = Arc::clone(&observer);
            Arc::new(move |count| {
                let transport = transport.clone();
                let observer = Arc::clone(&observer);
                Box::pin(async move {
                    transport
                        .send(Outgoing::plain(format!(
                            "[{count} earlier message(s) dropped while disconnected]"
                        )))
                        .await
                        .map(|_| ())
                        .map_err(|error| classified(&*observer, error))
                })
            })
        };
        let failure_reporter: Arc<AnnounceFailure> = {
            let transport = transport.clone();
            Arc::new(move |detail| {
                let transport = transport.clone();
                Box::pin(async move {
                    transport
                        .send(Outgoing::plain(format!(
                            "[a message could not be delivered: {detail}]"
                        )))
                        .await
                        .map(|_| ())
                })
            })
        };
        Self {
            transport,
            budget: budget.clone(),
            outbox: Outbox::new(
                log.clone(),
                announcer,
                failure_reporter,
                DEFAULT_MAX_BUFFERED,
            ),
            log,
            forward_tool_output,
            forward_thinking,
            state: Arc::new(Mutex::new(ThreadState {
                waiting_message_id: None,
                reactions: HashMap::new(),
                activity_message_id: None,
                thought: None,
                speech: None,
                activity_text: String::new(),
                pending_activity: PendingActivity::default(),
                flush_generation: 0,
                typing: None,
            })),
            coalesced: Arc::new(AtomicUsize::new(0)),
        }
    }

    /// True once closed, after which nothing more will ever be sent.
    ///
    /// Closing closes the outbox, which is correct for a session that is over
    /// and fatal for one that is starting: a reused closed port accepts posts
    /// and silently drops every one of them.
    #[allow(
        dead_code,
        reason = "read by this module's tests, which assert on state the daemon never asks for"
    )]
    pub fn is_closed(&self) -> bool {
        self.outbox.is_closed()
    }

    /// Waits for queued work to run. Used by tests, which have no connection.
    #[allow(
        dead_code,
        reason = "read by this module's tests, which assert on state the daemon never asks for"
    )]
    pub async fn flush(&self) {
        self.outbox.flush().await;
    }

    /// How many tool lines were folded into a later activity edit.
    ///
    /// The first line of a window opens a block and is not counted. Every
    /// line that joins it before the edit goes out is one coalesced task.
    #[allow(
        dead_code,
        reason = "read by tests that assert on coalescing; the daemon does not report it yet"
    )]
    pub fn coalesced_activity(&self) -> usize {
        self.coalesced.load(Ordering::SeqCst)
    }

    /// Shows a typing indicator while the agent is working.
    ///
    /// The service expires the indicator after about ten seconds, so holding
    /// it means repeating it. This is the only signal during a long tool loop
    /// that the session is alive rather than stuck. A typing loop is shed
    /// rather than started, or stopped once running, while the bucket is
    /// under pressure; each shed is counted.
    pub fn set_busy(&self, busy: bool) {
        let mut state = self.state.lock().expect("the thread state lock");
        if busy {
            if let Some(running) = state.typing.take()
                && !running.is_finished()
            {
                state.typing = Some(running);
                return;
            }
            if self.budget.under_pressure() {
                self.budget.shed.fetch_add(1, Ordering::SeqCst);
                return;
            }
            let transport = Arc::clone(&self.transport);
            let log = self.log.clone();
            tokio::spawn(async move {
                if let Err(error) = transport.send_typing().await {
                    log.warn(
                        "the typing indicator could not be shown",
                        &fields([("detail", LogValue::from(error.to_string()))]),
                    );
                }
            });
            let shed = Arc::clone(&self.budget.shed);
            let pressure = self.budget.pressure_receiver();
            state.typing = Some(tokio::spawn(typing_loop(
                Arc::clone(&self.transport),
                pressure,
                shed,
            )));
            return;
        }

        if let Some(running) = state.typing.take() {
            running.abort();
        }
        drop(state);
        self.flush_activity();
    }

    /// Posts the message, split into pieces the service will take.
    ///
    /// A message too long for [`MOST_PIECES_PER_POST`] pieces posts that many
    /// and attaches the whole of it. A model that loops can write hundreds of
    /// thousands of characters in one message, and split up, that would bury
    /// the thread and everything queued behind it.
    pub fn post(&self, text: &str) {
        // The agent speaking ends the current run of tool calls, so the next
        // one starts a fresh block rather than being appended below prose.
        self.flush_activity();
        self.reset_activity();
        // A session asked for on a forge names its owner as a forge account,
        // which the chat cannot mention, so the login is written bare.
        let text = logins_plainly(text);
        let pieces = split_message(&text, MESSAGE_LIMIT);
        if pieces.len() <= MOST_PIECES_PER_POST {
            for piece in pieces {
                self.send_plain(piece);
            }
            return;
        }
        let cut: usize = pieces[MOST_PIECES_PER_POST..]
            .iter()
            .map(|piece| piece.chars().count())
            .sum();
        for piece in pieces.into_iter().take(MOST_PIECES_PER_POST) {
            self.send_plain(piece);
        }
        self.upload(
            "message.md",
            text.into_bytes(),
            &format!("{cut} more characters did not fit here; the whole message is attached"),
        );
    }

    /// Drops what the thread has queued and not posted yet, and says how much.
    fn hush(&self) {
        let dropped = self.outbox.discard();
        if dropped == 0 {
            return;
        }
        self.log.info(
            "a thread's queued output was dropped, as asked",
            &fields([("dropped", LogValue::from(dropped))]),
        );
        self.send_plain(format!(
            "dropped {dropped} updates that were still waiting to be posted"
        ));
    }

    /// Queues one piece of plain text that already fits in a message.
    fn send_plain(&self, piece: String) {
        let transport = Arc::clone(&self.transport);
        let observer = self.observer();
        self.outbox.enqueue(Box::new(move || {
            let transport = Arc::clone(&transport);
            let observer = Arc::clone(&observer);
            let piece = piece.clone();
            Box::pin(async move {
                transport
                    .send(Outgoing::plain(piece))
                    .await
                    .map(|_| ())
                    .map_err(|error| classified(&*observer, error))
            }) as Pin<Box<dyn Future<Output = Result<(), TaskError>> + Send>>
        }));
    }

    /// Posts a message that may draw itself as a card.
    ///
    /// A card travels as one message and is never split: the words were
    /// written to fit a card, and the same words are what a surface without
    /// cards shows. Should the body outgrow a card, the card is left behind
    /// and the words go out the ordinary way.
    pub fn post_card(&self, text: &str, card: Option<&Card>) {
        let Some(card) = card else {
            self.post(text);
            return;
        };
        // Words the card itself carries (a session card's body) are said
        // once, by the card; only words beside the card, like the line that
        // introduces a drawn table, ride as the content.
        let said = if text.is_empty() || text == card.title || card.description.contains(text) {
            String::new()
        } else {
            text.to_owned()
        };
        self.send_card(text, said, card);
    }

    /// Posts a notice as a card, naming whoever it addresses beside it.
    ///
    /// The service notifies only for a mention in a message's text, never for
    /// one inside a card. A notice is how a person is told their turn
    /// settled, so its mentions ride as the message's text and are left out
    /// of the card, where they would only be shown twice. Other cards name
    /// people to show them, as `!status` does, and must not notify anybody.
    fn post_notice(&self, text: &str, level: NoticeLevel, card: Option<&Card>) {
        let (mentions, words) = split_mentions(text);
        let card = card.cloned().unwrap_or_else(|| notice_card(&words, level));
        self.send_card(text, mentions.join(" "), &card);
    }

    /// Sends `card` with `said` as the message's text, or `text` the ordinary
    /// way should the body outgrow a card.
    fn send_card(&self, text: &str, said: String, card: &Card) {
        if card.description.encode_utf16().count() > CARD_DESCRIPTION_LIMIT {
            self.post(text);
            return;
        }
        // The agent speaking ends the current run of tool calls, so the next
        // one starts a fresh block rather than being appended below prose.
        self.flush_activity();
        self.reset_activity();
        let transport = Arc::clone(&self.transport);
        let observer = self.observer();
        let card = card.clone();
        self.outbox.enqueue(Box::new(move || {
            let transport = Arc::clone(&transport);
            let observer = Arc::clone(&observer);
            let card = card.clone();
            let said = said.clone();
            Box::pin(async move {
                transport
                    .send(Outgoing::with_card(said, card))
                    .await
                    .map(|_| ())
                    .map_err(|error| classified(&*observer, error))
            }) as Pin<Box<dyn Future<Output = Result<(), TaskError>> + Send>>
        }));
    }

    /// Renders a change as a fenced diff, which is all a thread can show.
    pub fn post_diff(&self, path: &str, added: u64, removed: u64, body: &str) {
        #[expect(
            clippy::cast_possible_truncation,
            reason = "diff line counts sit far below any pointer-width limit"
        )]
        let diff = FileDiff {
            empty: false,
            added: added as usize,
            removed: removed as usize,
            body: body.to_owned(),
        };
        self.post(&render_diff(path, &diff));
    }

    /// Shows that a cheaper model was asked something.
    ///
    /// One line, not the answer: the answer goes to the agent, and what a
    /// reader needs is that part of this turn was not the session's own
    /// model.
    pub fn note_delegation(&self, delegated: &Delegated) {
        self.post(&delegation_line(delegated));
    }

    /// Posts what a tool produced, when the thread is configured to forward
    /// it.
    ///
    /// A thread cannot attach output to the call above it, so forwarding is
    /// the only way to show it there, and it stays off by default because it
    /// is a lot of text in a conversation. An output that is one markdown
    /// table is drawn as a card of labeled cells, titled with the tool that
    /// produced it; a failed call is never dressed up, because its output is
    /// an error to read, so it stays fenced.
    pub fn note_tool_result(&self, result: &ToolResult) {
        if !self.forward_tool_output {
            return;
        }
        let body = result.output.trim();
        if body.is_empty() {
            return;
        }
        if !result.failed
            && let Some(card) = table_card(&result.name, body)
        {
            self.post_card("", Some(&card));
            return;
        }
        self.post(&format!("```\n{body}\n```"));
    }

    /// Adds a line of tool activity, drawing a run of them as one block.
    ///
    /// Lines arriving inside [`ACTIVITY_COALESCE_WINDOW`] are held together
    /// and sent in one edit when the window ends or the turn settles. The
    /// window starts with the first line, so a slow stream keeps appearing
    /// rather than waiting for a turn that may not end soon. The last line
    /// of a turn flushes immediately, and every line after the first in a
    /// window is counted as coalesced.
    pub fn append_activity(&self, line: &str) {
        let at = self.budget.governor.now();
        let first = {
            let mut state = self.state.lock().expect("the thread state lock");
            let pending = &mut state.pending_activity;
            let first = pending.opened_at.is_none();
            if first {
                pending.opened_at = Some(at);
                line.clone_into(&mut pending.text);
            } else {
                pending.text.push('\n');
                pending.text.push_str(line);
                self.coalesced.fetch_add(1, Ordering::SeqCst);
            }
            first
        };
        if first {
            self.enqueue_activity_flush(at);
        }
    }

    /// Waits out a coalescing window in the outbox, then draws the block.
    ///
    /// The window is measured from the first line, so lines arriving during
    /// it join the same block. A turn ending takes the block through
    /// [`ChatThread::flush_activity`] and advances the generation, which
    /// tells this task that its block is already on its way.
    fn enqueue_activity_flush(&self, opened_at: std::time::Instant) {
        let state = Arc::clone(&self.state);
        let transport = Arc::clone(&self.transport);
        let observer = self.observer();
        let sleep = Arc::clone(&self.budget.sleep);
        self.outbox.enqueue(Box::new(move || {
            let state = Arc::clone(&state);
            let transport = Arc::clone(&transport);
            let observer = Arc::clone(&observer);
            let sleep = Arc::clone(&sleep);
            Box::pin(async move {
                let generation = state
                    .lock()
                    .expect("the thread state lock")
                    .flush_generation;
                let wait = ACTIVITY_COALESCE_WINDOW.saturating_sub(opened_at.elapsed());
                sleep(wait).await;
                let (flushed, text) = {
                    let mut state = state.lock().expect("the thread state lock");
                    let flushed = state.flush_generation != generation
                        || state.pending_activity.opened_at != Some(opened_at);
                    if flushed {
                        (true, String::new())
                    } else {
                        state.pending_activity.opened_at = None;
                        (false, std::mem::take(&mut state.pending_activity.text))
                    }
                };
                if !flushed && !text.is_empty() {
                    return draw_activity(&*transport, &*observer, &state, text).await;
                }
                Ok(())
            })
        }));
    }

    /// Draws the lines held for this turn immediately, without waiting out
    /// the rest of the window. The next piece of output needs the thread.
    fn flush_activity(&self) {
        let text = {
            let mut state = self.state.lock().expect("the thread state lock");
            if state.pending_activity.text.is_empty() {
                return;
            }
            state.flush_generation += 1;
            state.pending_activity.opened_at = None;
            std::mem::take(&mut state.pending_activity.text)
        };
        enqueue_activity_draw(
            &self.transport,
            self.observer(),
            &self.outbox,
            &self.state,
            text,
        );
    }

    /// Buffers while the gateway is down and drains when it comes back.
    pub fn follow(&self, connection: watch::Receiver<bool>) {
        self.outbox.follow(connection);
    }

    /// Creates, updates, or takes away the one message reporting queue
    /// position.
    pub async fn set_waiting(&self, text: Option<&str>) {
        match text {
            None => {
                let id = self
                    .state
                    .lock()
                    .expect("the thread state lock")
                    .waiting_message_id
                    .take();
                if let Some(id) = id
                    && let Err(error) = self.transport.delete(id).await
                {
                    // A missing waiting message is cosmetic; the session
                    // continues.
                    self.warn_waiting(&error);
                }
            }
            Some(text) => {
                let shown = format!("[{text}]");
                let existing = self
                    .state
                    .lock()
                    .expect("the thread state lock")
                    .waiting_message_id
                    .clone();
                match existing {
                    None => match self.transport.send(Outgoing::plain(shown)).await {
                        Ok(sent) => {
                            self.state
                                .lock()
                                .expect("the thread state lock")
                                .waiting_message_id = Some(sent.id);
                        }
                        Err(error) => self.warn_waiting(&error),
                    },
                    Some(id) => {
                        if let Err(error) = self.transport.edit(id, shown).await {
                            self.warn_waiting(&error);
                            self.state
                                .lock()
                                .expect("the thread state lock")
                                .waiting_message_id = None;
                        }
                    }
                }
            }
        }
    }

    fn warn_waiting(&self, error: &dyn std::fmt::Display) {
        self.log.warn(
            "could not update the waiting message",
            &fields([("detail", LogValue::from(error.to_string()))]),
        );
    }

    /// Sets the outcome reaction on a message, replacing any earlier one.
    pub async fn set_reaction(&self, message_id: &str, outcome: ReactionOutcome) {
        let glyph = reaction(outcome.into());
        let previous = {
            let state = self.state.lock().expect("the thread state lock");
            state.reactions.get(message_id).cloned()
        };
        if previous.as_deref() == Some(glyph.as_str()) {
            return;
        }

        let found = self
            .transport
            .fetch(message_id.to_owned())
            .await
            .ok()
            .flatten();
        let Some(_) = found else { return };

        if let Some(previous) = &previous
            && let Err(error) = self
                .transport
                .remove_reaction(message_id.to_owned(), previous.clone())
                .await
        {
            // A reaction is an acknowledgement, not the work. Losing one
            // must not disturb the session it was acknowledging.
            self.warn_reaction(&error);
            return;
        }
        match self
            .transport
            .react(message_id.to_owned(), glyph.clone())
            .await
        {
            Ok(()) => {
                self.state
                    .lock()
                    .expect("the thread state lock")
                    .reactions
                    .insert(message_id.to_owned(), glyph);
            }
            Err(error) => self.warn_reaction(&error),
        }
    }

    fn warn_reaction(&self, error: &dyn std::fmt::Display) {
        self.log.warn(
            "could not set a reaction",
            &fields([("detail", LogValue::from(error.to_string()))]),
        );
    }

    /// Uploads a file with its caption.
    ///
    /// The bytes are taken by value and cloned into the queued task, so the
    /// caller keeps what it passed.
    pub fn upload(&self, name: &str, bytes: Vec<u8>, caption: &str) {
        self.flush_activity();
        self.reset_activity();
        let transport = Arc::clone(&self.transport);
        let observer = self.observer();
        let name = name.to_owned();
        let caption = caption.to_owned();
        self.outbox.enqueue(Box::new(move || {
            let transport = Arc::clone(&transport);
            let observer = Arc::clone(&observer);
            let name = name.clone();
            let bytes = bytes.clone();
            let caption = caption.clone();
            Box::pin(async move {
                transport
                    .send(Outgoing {
                        content: caption,
                        card: None,
                        attachment: Some((name, bytes)),
                    })
                    .await
                    .map(|_| ())
                    .map_err(|error| classified(&*observer, error))
            })
        }));
    }

    /// Finishes with the thread, archiving it only when somebody said to.
    ///
    /// A thread archived because its session idled out drops off the sidebar,
    /// and the people who were in it have to go hunting for it. Every reason
    /// but a deliberate stop can also be resumed, so the thread is left where
    /// it is and the last notice in it says what happened.
    pub async fn close(&self, reason: EndReason) {
        self.set_busy(false);
        self.state
            .lock()
            .expect("the thread state lock")
            .activity_message_id = None;
        self.outbox.flush().await;
        self.outbox.close();

        if reason != EndReason::Stopped {
            return;
        }
        if let Err(error) = self.transport.set_archived(true).await {
            self.log.warn(
                "could not archive the thread",
                &fields([("detail", LogValue::from(error.to_string()))]),
            );
        }
    }

    /// Adds what the agent just reasoned to the card showing this run of it,
    /// posting the card when the run starts.
    ///
    /// The card is redrawn on its newest page at most every
    /// [`LIVE_REDRAW`]; what arrives between redraws is drawn when the run
    /// is finished. A tool block above the card is over, so the next tool
    /// line starts a block below it.
    fn append_thought(&self, text: &str) {
        let text = text.to_owned();
        let transport = Arc::clone(&self.transport);
        let observer = self.observer();
        let state = Arc::clone(&self.state);
        self.outbox.enqueue(Box::new(move || {
            let transport = Arc::clone(&transport);
            let observer = Arc::clone(&observer);
            let state = Arc::clone(&state);
            let text = text.clone();
            Box::pin(async move {
                let (message_id, whole, due) = {
                    let mut state = state.lock().expect("the thread state lock");
                    let thought = state.thought.get_or_insert_with(Live::new);
                    thought.text.push_str(&text);
                    (
                        thought.message_id.clone(),
                        thought.text.clone(),
                        thought.drawn_at.elapsed() >= LIVE_REDRAW,
                    )
                };
                let card = thought_card(&whole, true);
                let drawn = match message_id {
                    None => {
                        let sent = transport
                            .send(Outgoing::with_card(String::new(), card))
                            .await
                            .map_err(|error| classified(&*observer, error))?;
                        let mut state = state.lock().expect("the thread state lock");
                        state.activity_message_id = None;
                        state.activity_text.clear();
                        if let Some(thought) = state.thought.as_mut() {
                            thought.message_id = Some(sent.id);
                        }
                        true
                    }
                    Some(id) if due => {
                        let last = card.page_count() - 1;
                        transport
                            .edit_card(id, card, last)
                            .await
                            .map_err(|error| classified(&*observer, error))?;
                        true
                    }
                    Some(_) => false,
                };
                if drawn
                    && let Some(thought) = state
                        .lock()
                        .expect("the thread state lock")
                        .thought
                        .as_mut()
                {
                    thought.drawn_at = std::time::Instant::now();
                }
                Ok(())
            })
        }));
    }

    /// Finishes the run of reasoning being shown, when there is one: its card
    /// is drawn whole, on its last page, and says what it was rather than
    /// that it is going on.
    fn close_thought(&self) {
        let transport = Arc::clone(&self.transport);
        let observer = self.observer();
        let state = Arc::clone(&self.state);
        self.outbox.enqueue(Box::new(move || {
            let transport = Arc::clone(&transport);
            let observer = Arc::clone(&observer);
            let state = Arc::clone(&state);
            Box::pin(async move {
                let thought = state.lock().expect("the thread state lock").thought.take();
                let Some(Live {
                    message_id: Some(id),
                    text,
                    ..
                }) = thought
                else {
                    return Ok(());
                };
                let card = thought_card(&text, false);
                let last = card.page_count() - 1;
                transport
                    .edit_card(id, card, last)
                    .await
                    .map_err(|error| classified(&*observer, error))
            })
        }));
    }

    /// Adds a paragraph of the answer to the message showing it as it is
    /// written, posting the message when the answer starts.
    ///
    /// The message is redrawn at most every [`LIVE_REDRAW`]. A paragraph that
    /// would take it past one message's length finishes it and starts the
    /// next, so an answer of any length reads in order, a message at a time.
    fn append_speech(&self, paragraph: &str) {
        if paragraph.trim().is_empty() {
            return;
        }
        let paragraph = paragraph.to_owned();
        let transport = Arc::clone(&self.transport);
        let observer = self.observer();
        let state = Arc::clone(&self.state);
        self.outbox.enqueue(Box::new(move || {
            let transport = Arc::clone(&transport);
            let observer = Arc::clone(&observer);
            let state = Arc::clone(&state);
            let paragraph = paragraph.clone();
            Box::pin(async move {
                let run = async {
                    let (finished, message_id, whole, due) = {
                        let mut state = state.lock().expect("the thread state lock");
                        let speech = state.speech.get_or_insert_with(Live::new);
                        // Joined as they arrived: each piece keeps the space or
                        // the break it was cut at, so nothing is added here.
                        let joined = if speech.text.is_empty() {
                            paragraph.trim_start().to_owned()
                        } else {
                            format!("{}{paragraph}", speech.text)
                        };
                        let finished = if joined.encode_utf16().count() > MESSAGE_LIMIT
                            && !speech.text.is_empty()
                        {
                            // The message is full. It ends where a message is
                            // best cut, and the rest carries on in the next.
                            let mut pieces = split_message(&joined, MESSAGE_LIMIT).into_iter();
                            let first = pieces.next().unwrap_or_default();
                            let rest: Vec<String> = pieces.collect();
                            let mut full = std::mem::replace(speech, Live::new());
                            full.text = first;
                            speech.text = rest.join("\n");
                            Some(full)
                        } else {
                            speech.text = joined;
                            None
                        };
                        (
                            finished,
                            speech.message_id.clone(),
                            speech.text.clone(),
                            speech.drawn_at.elapsed() >= LIVE_REDRAW,
                        )
                    };
                    if let Some(full) = finished {
                        finish_speech(&*transport, full).await?;
                    }
                    match message_id {
                        None => {
                            // One paragraph can be longer than a message on
                            // its own. It is split, and the run carries on in
                            // the last piece.
                            let pieces = split_message(&whole, MESSAGE_LIMIT);
                            let mut last = None;
                            for piece in &pieces {
                                last = Some(transport.send(Outgoing::plain(piece.clone())).await?);
                            }
                            let mut state = state.lock().expect("the thread state lock");
                            state.activity_message_id = None;
                            state.activity_text.clear();
                            if let Some(speech) = state.speech.as_mut() {
                                speech.message_id = last.map(|sent| sent.id);
                                speech.text = pieces.last().cloned().unwrap_or_default();
                                speech.shown.clone_from(&speech.text);
                                speech.drawn_at = std::time::Instant::now();
                            }
                        }
                        Some(id) if due => {
                            transport.edit(id, whole.clone()).await?;
                            if let Some(speech) =
                                state.lock().expect("the thread state lock").speech.as_mut()
                            {
                                speech.shown = whole;
                                speech.drawn_at = std::time::Instant::now();
                            }
                        }
                        Some(_) => {}
                    }
                    Ok(())
                };
                run.await.map_err(|error| classified(&*observer, error))
            })
        }));
    }

    /// Finishes the answer being shown, when there is one, drawing whatever
    /// it grew since it was last drawn.
    fn close_speech(&self) {
        let transport = Arc::clone(&self.transport);
        let observer = self.observer();
        let state = Arc::clone(&self.state);
        self.outbox.enqueue(Box::new(move || {
            let transport = Arc::clone(&transport);
            let observer = Arc::clone(&observer);
            let state = Arc::clone(&state);
            Box::pin(async move {
                let speech = state.lock().expect("the thread state lock").speech.take();
                match speech {
                    Some(speech) => finish_speech(&*transport, speech)
                        .await
                        .map_err(|error| classified(&*observer, error)),
                    None => Ok(()),
                }
            })
        }));
    }

    fn reset_activity(&self) {
        let state = Arc::clone(&self.state);
        self.outbox.enqueue(Box::new(move || {
            let state = Arc::clone(&state);
            Box::pin(async move {
                let mut state = state.lock().expect("the thread state lock");
                state.activity_message_id = None;
                state.activity_text = String::new();
                state.pending_activity = PendingActivity::default();
                Ok(())
            })
        }));
    }
}

impl<T: ThreadTransport> SessionView for ChatThread<T> {
    fn observe<'a>(
        &'a self,
        event: &'a SessionEvent,
    ) -> Pin<Box<dyn Future<Output = Result<(), ViewError>> + Send + 'a>> {
        Box::pin(async move {
            if self.forward_thinking && ends_thought(event) {
                self.close_thought();
            }
            let spoken = spoken_paragraph(event);
            let thinks = matches!(event, SessionEvent::Thinking { .. }) && self.forward_thinking;
            if spoken.is_none() && (ends_thought(event) || thinks) {
                self.close_speech();
            }
            if let Some(paragraph) = spoken {
                self.append_speech(paragraph);
                return Ok(());
            }
            match event {
                // A thread has one voice, so a notice is posted like
                // anything else; so is a reply, whose command already sits
                // above it in the thread. A post or reply carrying a card
                // shows the card, whose text is the same words. A notice and
                // a refusal are drawn from what they mean: their level and
                // their mark color the card.
                SessionEvent::Reply { text, command, .. } if command == REFUSAL => {
                    self.post_card(text, Some(&refused_card(text)));
                }
                SessionEvent::Post { text, card } | SessionEvent::Reply { text, card, .. } => {
                    match card {
                        // The card is the same words laid out, and the text
                        // is what a surface without cards shows, so only
                        // the card goes out.
                        Some(card) => self.send_card(text, String::new(), card),
                        // The words are the transcript and are never
                        // rewritten; only what the thread draws is taken
                        // apart, so a table in the answer draws as a card
                        // and the words around it go out as they were
                        // written.
                        None => {
                            for (words, table) in split_tables(text) {
                                self.post_card(&words, table.as_ref());
                            }
                        }
                    }
                }
                SessionEvent::Notice { text, level, card } => {
                    self.post_notice(text, *level, card.as_ref());
                }
                SessionEvent::Question { text, .. } => {
                    self.post(text);
                }
                SessionEvent::Diff {
                    path,
                    added,
                    removed,
                    body,
                    ..
                } => self.post_diff(path, *added, *removed, body),
                SessionEvent::Activity { line, .. } => self.append_activity(line),
                SessionEvent::ToolResult { result } => self.note_tool_result(result),
                SessionEvent::Delegation { delegated } => self.note_delegation(delegated),
                SessionEvent::Waiting { text } => {
                    self.set_waiting(text.as_deref()).await;
                }
                SessionEvent::Reaction {
                    message_id,
                    outcome,
                } => self.set_reaction(message_id, *outcome).await,
                SessionEvent::Upload { name, bytes, caption } => {
                    self.upload(name, bytes.clone(), caption);
                }
                SessionEvent::Busy { busy } => self.set_busy(*busy),
                SessionEvent::Hush => self.hush(),
                SessionEvent::Close { reason } => self.close(*reason).await,
                // Said in the interface, so nobody in the thread has seen it.
                SessionEvent::Prompt {
                    author,
                    text,
                    from_interface: true,
                    ..
                }
                | SessionEvent::Aside {
                    author,
                    text,
                    from_interface: true,
                    ..
                } => self.post(&format!("**{author}** via the web:\n{text}")),
                SessionEvent::Thinking { text } if self.forward_thinking => {
                    self.append_thought(text);
                }
                // Otherwise the prompt is already in the thread, posted by the
                // person who wrote it, and an aside likewise. Reasoning is
                // shown only where the operator asked for it. Usage is a
                // dashboard thing, and turn boundaries are plain from the
                // messages themselves.
                SessionEvent::Prompt { .. }
                | SessionEvent::Aside { .. }
                | SessionEvent::Thinking { .. }
                | SessionEvent::Usage { .. }
                | SessionEvent::BeginTurn { .. }
                // The done line already says how many are still running.
                | SessionEvent::BackgroundAgents { .. }
                // An attachment is recorded for surfaces that can show one;
                // the upload event above already carried the file.
                | SessionEvent::Attachment { .. } => {}
            }
            Ok(())
        })
    }

    fn delivered(&self) -> Pin<Box<dyn Future<Output = ()> + Send + 'static>> {
        Box::pin(self.outbox.settled())
    }
}

/// The service's mentions in `text`, each once and in order, and the words
/// left without them.
fn split_mentions(text: &str) -> (Vec<String>, String) {
    let mut found: Vec<String> = Vec::new();
    let mut words = String::new();
    let mut rest = text;
    while let Some(start) = rest.find("<@") {
        let after = &rest[start + 2..];
        let digits = after.trim_start_matches('!');
        let length = digits.chars().take_while(char::is_ascii_digit).count();
        if length == 0 || !digits[length..].starts_with('>') {
            words.push_str(&rest[..start + 2]);
            rest = after;
            continue;
        }
        words.push_str(&rest[..start]);
        let mention = format!("<@{}>", &digits[..length]);
        if !found.contains(&mention) {
            found.push(mention);
        }
        rest = &digits[length + 1..];
        if words.is_empty() || words.ends_with(char::is_whitespace) {
            rest = rest.strip_prefix(' ').unwrap_or(rest);
        }
    }
    words.push_str(rest);
    (found, words.trim().to_owned())
}

/// The paragraph of answer `event` carries, when it is one that grows the
/// message showing the answer: plain words, with no card and no table that
/// would draw as one.
///
/// A paragraph longer than [`MOST_PIECES_PER_POST`] messages is posted the
/// ordinary way, which cuts it short. Shown as it is written, it would be
/// sent a piece at a time from one queued task, which nothing can stop once
/// it starts.
fn spoken_paragraph(event: &SessionEvent) -> Option<&str> {
    let SessionEvent::Post { text, card: None } = event else {
        return None;
    };
    if text.len() > MOST_PIECES_PER_POST * MESSAGE_LIMIT {
        return None;
    }
    let pieces = split_tables(text);
    (pieces.len() == 1 && pieces[0].1.is_none()).then_some(text.as_str())
}

/// Draws a finished run of answer, when it grew since it was last drawn.
async fn finish_speech<T: ThreadTransport + ?Sized>(
    transport: &T,
    speech: Live,
) -> Result<(), ServiceError> {
    match speech.message_id {
        Some(id) if speech.text != speech.shown => transport.edit(id, speech.text).await,
        _ => Ok(()),
    }
}

/// Whether `event` puts something in the thread, which ends the run of
/// reasoning before it.
///
/// Usage and turn bookkeeping arrive in the middle of a run of reasoning and
/// show nothing, so they leave the run open rather than cut it into pieces.
fn ends_thought(event: &SessionEvent) -> bool {
    match event {
        SessionEvent::Post { .. }
        | SessionEvent::Reply { .. }
        | SessionEvent::Notice { .. }
        | SessionEvent::Question { .. }
        | SessionEvent::Diff { .. }
        | SessionEvent::Activity { .. }
        | SessionEvent::ToolResult { .. }
        | SessionEvent::Delegation { .. }
        | SessionEvent::Upload { .. }
        | SessionEvent::Close { .. } => true,
        SessionEvent::Busy { busy } => !busy,
        SessionEvent::Prompt { from_interface, .. }
        | SessionEvent::Aside { from_interface, .. } => *from_interface,
        SessionEvent::Thinking { .. }
        | SessionEvent::Usage { .. }
        | SessionEvent::BeginTurn { .. }
        | SessionEvent::BackgroundAgents { .. }
        | SessionEvent::Waiting { .. }
        | SessionEvent::Reaction { .. }
        | SessionEvent::Hush
        | SessionEvent::Attachment { .. } => false,
    }
}

/// Repeats the typing indicator until pressure arrives or the task is
/// stopped. One shed is counted when pressure ends the loop.
async fn typing_loop<T: ThreadTransport>(
    transport: Arc<T>,
    mut pressure: watch::Receiver<bool>,
    shed: Arc<AtomicUsize>,
) {
    let mut tick = tokio::time::interval(std::time::Duration::from_millis(TYPING_REFRESH_MS));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    // The interval's first tick is immediate, and the ping already went out
    // when the turn started.
    tick.tick().await;
    if *pressure.borrow_and_update() {
        shed.fetch_add(1, Ordering::SeqCst);
        return;
    }
    loop {
        tokio::select! {
            change = pressure.changed() => {
                if change.is_err() || *pressure.borrow() {
                    shed.fetch_add(1, Ordering::SeqCst);
                    return;
                }
            }
            _ = tick.tick() => {
                if transport.send_typing().await.is_err() {
                    return;
                }
            }
        }
    }
}

/// Queues a block of activity lines for the outbox to draw in order.
fn enqueue_activity_draw<T: ThreadTransport>(
    transport: &Arc<GovernedTransport<T>>,
    observer: SharedObserver,
    outbox: &Outbox,
    state: &Arc<Mutex<ThreadState>>,
    text: String,
) {
    let transport = Arc::clone(transport);
    let state = Arc::clone(state);
    outbox.enqueue(Box::new(move || {
        let transport = Arc::clone(&transport);
        let observer = Arc::clone(&observer);
        let state = Arc::clone(&state);
        let text = text.clone();
        Box::pin(async move { draw_activity(&*transport, &*observer, &state, text).await })
    }));
}

/// Draws a block of activity text, extending the current message when it fits
/// and posting a new one when it does not. Nothing in the block is dropped.
async fn draw_activity<T: ThreadTransport + ?Sized>(
    transport: &T,
    observer: &dyn ResponseObserver,
    state: &Mutex<ThreadState>,
    text: String,
) -> Result<(), TaskError> {
    let run = async {
        let editable = {
            let state = state.lock().expect("the thread state lock");
            state
                .activity_message_id
                .clone()
                .filter(|_| text.encode_utf16().count() <= MESSAGE_LIMIT)
        };

        if let Some(id) = editable {
            if let Err(error) = transport.edit(id, text.clone()).await {
                // The block is left behind, so the next one starts a fresh
                // message rather than failing on a message that is gone.
                let mut state = state.lock().expect("the thread state lock");
                state.activity_message_id = None;
                state.activity_text.clear();
                return Err(error);
            }
            state.lock().expect("the thread state lock").activity_text = text;
            return Ok(());
        }

        let pieces = split_message(&text, MESSAGE_LIMIT);
        let mut last: Option<MessageHandle> = None;
        for piece in &pieces {
            last = Some(transport.send(Outgoing::plain(piece.clone())).await?);
        }
        let mut state = state.lock().expect("the thread state lock");
        state.activity_message_id = last.map(|sent| sent.id);
        state.activity_text = pieces.last().cloned().unwrap_or_default();
        Ok(())
    };
    run.await.map_err(|error| classified(observer, error))
}

#[cfg(test)]
mod tests;

/// Creates threads on the served channel, one per session.
pub struct ChatThreadFactory {
    channel_id: ChannelId,
    http: Arc<serenity::http::Http>,
    log: Logger,
    /// Whether a thread shows what tools produced. Off unless configured.
    forward_tool_output: bool,
    /// Whether a thread shows the agent's reasoning. Off unless configured.
    forward_thinking: bool,
    /// Whether the gateway is up, which every port it builds follows.
    connection: watch::Receiver<bool>,
    /// Where the paged cards its threads post are remembered.
    pager: Arc<Pager>,
    /// The one budget every port and creation call spends from.
    budget: ChatBudget,
}

impl ChatThreadFactory {
    /// A factory for the served channel, paced by `budget`.
    #[allow(
        clippy::too_many_arguments,
        reason = "one budget joined the existing settings the factory is built from"
    )]
    pub fn new(
        channel_id: ChannelId,
        http: Arc<serenity::http::Http>,
        log: Logger,
        forward_tool_output: bool,
        forward_thinking: bool,
        connection: watch::Receiver<bool>,
        pager: Arc<Pager>,
        budget: ChatBudget,
    ) -> Self {
        Self {
            channel_id,
            http,
            log,
            forward_tool_output,
            forward_thinking,
            connection,
            pager,
            budget,
        }
    }

    fn adopt(&self, thread_id: ChannelId) -> ChatThread<SerenityThread> {
        let thread = ChatThread::new(
            Arc::new(SerenityThread::new(
                thread_id,
                Arc::clone(&self.http),
                Arc::clone(&self.pager),
            )),
            &self.budget,
            thread_id.get().to_string(),
            self.log.clone(),
            self.forward_tool_output,
            self.forward_thinking,
        );
        thread.follow(self.connection.clone());
        thread
    }

    /// Starts a thread from the message that asked for the session.
    ///
    /// Creating a thread is a post: it spends a token before the call and
    /// completes it after, just like a message in one.
    pub async fn create(
        &self,
        starter: MessageId,
        name: &str,
    ) -> Result<(String, ChatThread<SerenityThread>), String> {
        let channel_id = self.channel_id;
        let http = Arc::clone(&self.http);
        let name = name.to_owned();
        let key = self.channel_id.get().to_string();
        if let Some(refusal) = self.budget.refusal(&key) {
            return Err(refusal.to_string());
        }
        let call = self.budget.call(&key, BudgetClass::Post, async move {
            channel_id
                .create_thread_from_message(
                    &http,
                    starter,
                    serenity::builder::CreateThread::new(&name).auto_archive_duration(
                        serenity::model::channel::AutoArchiveDuration::OneDay,
                    ),
                )
                .await
        });
        let thread = call.await.map_err(|error| error.to_string())?;
        Ok((thread.id.get().to_string(), self.adopt(thread.id)))
    }

    /// Opens a thread with no message to hang it on, by posting one first.
    ///
    /// A thread hangs off a message, so one is posted first. That message is
    /// also what tells the channel that work has started somewhere else.
    /// Both sends spend a token, since neither can start before the other.
    pub async fn open(
        &self,
        name: &str,
        opener: &str,
    ) -> Result<(String, ChatThread<SerenityThread>), String> {
        let channel_id = self.channel_id;
        let http = Arc::clone(&self.http);
        let opener = plain(opener);
        let key = self.channel_id.get().to_string();
        if let Some(refusal) = self.budget.refusal(&key) {
            return Err(refusal.to_string());
        }
        let call = self.budget.call(&key, BudgetClass::Post, async move {
            channel_id.send_message(&http, opener).await
        });
        let starter = call.await.map_err(|error| error.to_string())?;
        self.create(starter.id, name).await
    }

    /// A thread for one that already exists, adopted by id.
    ///
    /// A resumed thread was created by a previous run of the daemon, so it is
    /// fetched rather than read from the cache, which is cold after a
    /// restart. A thread archived by the service's own inactivity is
    /// reopened, since somebody writing in it is asking for exactly that.
    /// Both calls spend a token; neither is a post, so both use the class
    /// for edits.
    pub async fn port_for(&self, thread_id: ChannelId) -> Option<ChatThread<SerenityThread>> {
        let http = Arc::clone(&self.http);
        let key = thread_id.get().to_string();
        if self.budget.refusal(&key).is_some() {
            return None;
        }
        let channel = self
            .budget
            .call(&key, BudgetClass::ActivityEdit, async move {
                thread_id.to_channel(&http).await
            })
            .await
            .ok()?;
        let Channel::Guild(thread) = channel else {
            return None;
        };
        if !matches!(
            thread.kind,
            ChannelType::PublicThread | ChannelType::PrivateThread | ChannelType::NewsThread
        ) {
            return None;
        }
        if thread
            .thread_metadata
            .as_ref()
            .is_some_and(|metadata| metadata.archived)
        {
            let http = Arc::clone(&self.http);
            let key = thread_id.get().to_string();
            if let Some(refusal) = self.budget.refusal(&key) {
                self.log.warn(
                    "could not reopen a thread",
                    &fields([("detail", LogValue::from(refusal.to_string()))]),
                );
                return Some(self.adopt(thread_id));
            }
            let result = self
                .budget
                .call(&key, BudgetClass::ActivityEdit, async move {
                    thread_id
                        .edit_thread(&http, EditThread::new().archived(false))
                        .await
                })
                .await;
            if let Err(error) = result {
                self.log.warn(
                    "could not reopen a thread",
                    &fields([("detail", LogValue::from(error.to_string()))]),
                );
            }
        }
        Some(self.adopt(thread_id))
    }
}
