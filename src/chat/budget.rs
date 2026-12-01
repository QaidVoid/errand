//! Paces the chat sends the daemon starts, so the daemon stays below the
//! service rate without waiting for the service to answer with an error.
//!
//! One bucket is shared by every thread. Four classes decide which of two
//! sends goes first when the bucket cannot serve both, but a thread's own
//! sends always run in the order it queued them, even across classes. A
//! reaction to a thread's post cannot appear before that post, and a typing
//! hint cannot announce work the thread has not yet sent.
//!
//! Work that cannot run is not dropped here. The caller is told how long to
//! wait and keeps the work until the bucket can serve it. Typing is the one
//! class a caller may shed, and that decision belongs to the caller.
//!
//! A Ready decision spends a token at the moment it is returned, and the send
//! it chooses is marked in flight. Two callers cannot spend the same token by
//! both asking before the send completes. Completion only hands the next send
//! of that thread to the front of the queue; it spends no token of its own.

use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::watch;

use crate::config::schema::RequestBudgetConfig;
use crate::session::manager::StartPacer;

/// How the daemon asks for the current time. Injected so a test advances a
/// fake clock rather than sleeping through a real rate.
pub type Now = dyn Fn() -> Instant + Send + Sync;

/// Receives the status of one chat HTTP response after the library has seen
/// the response and taken its own ratelimit decision.
///
/// The observer is injected into the error classifier so a test can supply a
/// counting double without a connection. The original error is always passed
/// on unchanged, which leaves the library's backoff intact.
pub trait ResponseObserver: Send + Sync + 'static {
    /// Records one unsuccessful response with HTTP `status`.
    ///
    /// `route` is the normalized request path. `ids` are the numeric segments
    /// it replaced, which are the channel and thread keys the refusal guard
    /// is queried with. A caller that has no ids passes an empty slice.
    fn observe(&self, route: &str, ids: &[&str], status: u16);
}

/// A shared observer, so every thread's classifier sees the same responses.
pub type SharedObserver = Arc<dyn ResponseObserver>;

/// How long a response stays in the invalid-request window.
pub const INVALID_REQUEST_WINDOW: Duration = Duration::from_secs(600);

/// The share of the configured threshold at which sends are stopped.
///
/// Refusing at 80 percent leaves room for sends already queued and for a
/// burst before the configured count is reached.
pub const REFUSE_AT: f64 = 0.8;

/// The rolling record of invalid responses on one key.
type ResponseWindow = HashMap<String, VecDeque<(Instant, u16)>>;

/// The statuses the budget counts for one route.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RouteStatusCounts {
    /// Responses with HTTP 401, meaning the credential was refused.
    pub unauthorized: usize,
    /// Responses with HTTP 403, meaning the request was not allowed.
    pub forbidden: usize,
    /// Responses with HTTP 429 that reached the daemon as an error.
    pub rate_limited: usize,
    /// Other 4xx responses, excluding 401, 403 and 429.
    pub other_client_error: usize,
}

/// Counts the unsuccessful chat responses the daemon observes, keyed by route.
///
/// The counter is shared by every outbound call of one daemon. It observes
/// only responses that surface to the daemon as a serenity HTTP error: a 401
/// or 403 always does, but serenity handles a 429 inside its own ratelimiter
/// and retries it before the daemon can see it, so a 429 the library retries
/// internally is not counted here. Successful responses are not counted
/// either. This is a record of what reached the daemon, not a total of every
/// response the service sent.
///
/// Alongside the totals it keeps a rolling ten-minute window of the 401, 403
/// and 429 responses, so a call can be refused before a route accumulates so
/// many that the service stops accepting it. The window is pruned on read and
/// on observation using the injected clock.
#[derive(Clone)]
pub struct ResponseCounter {
    by_route: Arc<Mutex<HashMap<String, RouteStatusCounts>>>,
    window: Arc<Mutex<ResponseWindow>>,
    now: Arc<Now>,
}

impl Default for ResponseCounter {
    fn default() -> Self {
        Self::new()
    }
}

impl ResponseObserver for ResponseCounter {
    fn observe(&self, route: &str, ids: &[&str], status: u16) {
        let mut by_route = self.by_route.lock().expect("the response counter lock");
        for key in std::iter::once(route).chain(ids.iter().copied()) {
            let counts = by_route.entry(key.to_owned()).or_default();
            match status {
                401 => counts.unauthorized += 1,
                403 => counts.forbidden += 1,
                429 => counts.rate_limited += 1,
                400..=499 => counts.other_client_error += 1,
                _ => {}
            }
        }
        drop(by_route);
        if matches!(status, 401 | 403 | 429) {
            let mut window = self.window.lock().expect("the response window lock");
            let at = (self.now)();
            for key in std::iter::once(route).chain(ids.iter().copied()) {
                let entries = window.entry(key.to_owned()).or_default();
                Self::prune(entries, at);
                entries.push_back((at, status));
            }
        }
    }
}

impl ResponseCounter {
    /// A new, empty counter on the host clock.
    pub fn new() -> Self {
        Self::with_clock(Box::new(Instant::now))
    }

    /// A new, empty counter on an injected clock.
    ///
    /// A test advances the clock instead of waiting out the window.
    pub fn with_clock(now: Box<Now>) -> Self {
        Self {
            by_route: Arc::new(Mutex::new(HashMap::new())),
            window: Arc::new(Mutex::new(HashMap::new())),
            now: Arc::from(now),
        }
    }

    fn prune(entries: &mut VecDeque<(Instant, u16)>, at: Instant) {
        while entries
            .front()
            .is_some_and(|(seen, _)| at.saturating_duration_since(*seen) >= INVALID_REQUEST_WINDOW)
        {
            entries.pop_front();
        }
    }

    /// Whether `key` is close to `threshold` invalid responses in the window.
    ///
    /// Only 401, 403 and 429 count toward the refusal. A response exactly ten
    /// minutes old has left the window. Sending stops at [`REFUSE_AT`] of the
    /// configured threshold, not at the threshold itself, so work already
    /// queued and a burst have room before the configured count is reached.
    pub fn should_refuse(&self, key: &str, threshold: usize) -> bool {
        let mut window = self.window.lock().expect("the response window lock");
        let Some(entries) = window.get_mut(key) else {
            return false;
        };
        Self::prune(entries, (self.now)());
        #[expect(clippy::cast_precision_loss, reason = "thresholds are small counts")]
        let close_to = (threshold as f64 * REFUSE_AT).ceil();
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "a non-negative fraction of a small count stays in range"
        )]
        let close_to = (close_to as usize).max(1);
        entries.len() >= close_to
    }

    /// The counts recorded for `route`, or zero counts when none were seen.
    #[allow(
        dead_code,
        reason = "read by tests that assert on observed responses; the daemon reports these later"
    )]
    pub fn counts_for(&self, route: &str) -> RouteStatusCounts {
        self.by_route
            .lock()
            .expect("the response counter lock")
            .get(route)
            .copied()
            .unwrap_or_default()
    }

    /// How many 429 responses have been observed on every route.
    ///
    /// A response is counted once per route and once per id it carries, so
    /// this is the number of observations rather than the number of service
    /// responses. The head reports it as the count it has seen.
    #[must_use]
    pub fn rate_limited_total(&self) -> u64 {
        self.by_route
            .lock()
            .expect("the response counter lock")
            .values()
            .map(|counts| u64::try_from(counts.rate_limited).unwrap_or(u64::MAX))
            .sum()
    }

    /// A copy of every route's counts, for reporting.
    #[allow(
        dead_code,
        reason = "read by tests that assert on observed responses; the daemon reports these later"
    )]
    pub fn snapshot(&self) -> HashMap<String, RouteStatusCounts> {
        self.by_route
            .lock()
            .expect("the response counter lock")
            .clone()
    }
}

/// How the daemon waits out a delay. Injected so a test advances a fake
/// clock instead of sleeping through a real rate.
pub type BudgetSleep = dyn Fn(Duration) -> Pin<Box<dyn Future<Output = ()> + Send>> + Send + Sync;

/// The priority of one outbound chat send, from most to least urgent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum BudgetClass {
    /// A new thread or a post in one. These carry the session's actual
    /// output, so nothing may take their place ahead of them.
    Post,
    /// A reaction to a message. Visible, but a post that has not gone out
    /// yet comes first so the reaction has something to attach to.
    Reaction,
    /// An edit to the activity card while a turn runs. Useful while the
    /// turn is live, but a post tells the person what the turn produced.
    ActivityEdit,
    /// A typing hint. Purely decorative, so it is the first work to shed
    /// when the bucket is under pressure.
    Typing,
}

impl BudgetClass {
    /// All classes in release order, most urgent first.
    #[allow(
        dead_code,
        reason = "enumerated by tests; the ordered variants are the production contract"
    )]
    pub const ALL: [Self; 4] = [Self::Post, Self::Reaction, Self::ActivityEdit, Self::Typing];
}

/// A send wanting a token from the bucket.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pending {
    /// The thread this send belongs to. Order is kept within one thread.
    pub thread: String,
    /// How urgent this send is relative to other threads' work.
    pub class: BudgetClass,
}

/// What the governor tells the caller about one queued send.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    /// A token was reserved for the chosen send. It may go now.
    Ready,
    /// No token is available. Wait this long before asking again.
    Wait(Duration),
}

#[derive(Debug)]
struct Entry {
    pending: Pending,
    sequence: u64,
    head: bool,
    in_flight: bool,
}

/// Lower means sent sooner: thread heads first, then the more urgent
/// class, then the older send.
fn priority(entry: &Entry) -> (bool, u8, u64) {
    let rank = match entry.pending.class {
        BudgetClass::Post => 0,
        BudgetClass::Reaction => 1,
        BudgetClass::ActivityEdit => 2,
        BudgetClass::Typing => 3,
    };
    (!entry.head, rank, entry.sequence)
}

struct State {
    tokens: f64,
    updated: Instant,
    next_sequence: u64,
    heads: HashMap<String, u64>,
    waiting: Vec<Entry>,
    pressured: bool,
}

/// One token bucket and the queue of sends waiting for it.
pub struct Governor {
    rate: f64,
    burst: f64,
    start_rate: f64,
    now: Arc<Now>,
    state: Mutex<State>,
    start: Arc<StartGate>,
    pressure_tx: watch::Sender<bool>,
}

/// Spaces session starts at the configured rate, before admission is
/// reserved. The delay is claimed under one lock so a burst cannot fire
/// together at the next tick.
struct StartGate {
    /// The interval between starts, from the configured rate.
    interval: Duration,
    /// The instant the next start may claim, under a lock shared by callers.
    state: Mutex<Option<Instant>>,
    now: Arc<Now>,
    sleep: Arc<BudgetSleep>,
}

impl std::fmt::Debug for Governor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Governor")
            .field("rate", &self.rate)
            .field("burst", &self.burst)
            .field("start_rate", &self.start_rate)
            .finish_non_exhaustive()
    }
}

impl Governor {
    /// A governor over the configured rates, with an injected clock and the
    /// host timer.
    #[allow(
        dead_code,
        reason = "read by tests that inject only the clock and keep the host timer"
    )]
    pub fn new(config: &RequestBudgetConfig, now: Box<Now>) -> Self {
        let sleep: Arc<BudgetSleep> = Arc::new(|delay| Box::pin(tokio::time::sleep(delay)));
        Self::build(config, now, &sleep)
    }

    /// A governor over the configured rates, using the host clock and timer.
    pub fn with_system_clock(config: &RequestBudgetConfig) -> Self {
        let now: Box<Now> = Box::new(std::time::Instant::now);
        let sleep: Arc<BudgetSleep> = Arc::new(|delay| Box::pin(tokio::time::sleep(delay)));
        Self::build(config, now, &sleep)
    }

    /// A governor over the configured rates with an injected clock and timer.
    #[expect(
        clippy::needless_pass_by_value,
        reason = "callers hand over ownership of the injected timer"
    )]
    pub fn with_clock(
        config: &RequestBudgetConfig,
        now: Box<Now>,
        sleep: Arc<BudgetSleep>,
    ) -> Self {
        Self::build(config, now, &sleep)
    }

    fn build(config: &RequestBudgetConfig, now: Box<Now>, sleep: &Arc<BudgetSleep>) -> Self {
        let now: Arc<Now> = Arc::from(now);
        let at = now();
        let (pressure_tx, _) = watch::channel(false);
        Self {
            rate: config.rate,
            burst: config.burst,
            start_rate: config.start_rate,
            start: Arc::new(StartGate {
                interval: Duration::from_secs_f64(1.0 / config.start_rate),
                state: Mutex::new(None),
                now: Arc::clone(&now),
                sleep: Arc::clone(sleep),
            }),
            now,
            state: Mutex::new(State {
                tokens: config.burst,
                updated: at,
                next_sequence: 0,
                heads: HashMap::new(),
                waiting: Vec::new(),
                pressured: false,
            }),
            pressure_tx,
        }
    }

    /// The current instant on the injected clock.
    pub fn now(&self) -> Instant {
        (self.now)()
    }

    /// The injected clock, shared with the response counter so the refusal
    /// window advances with the same time the governor sees.
    pub fn clock(&self) -> Arc<Now> {
        Arc::clone(&self.now)
    }

    /// The sustained sends per second the bucket refills at.
    #[allow(dead_code, reason = "read by tests, not needed to pace a send")]
    pub fn rate(&self) -> f64 {
        self.rate
    }

    /// The largest number of tokens the bucket holds.
    #[allow(dead_code, reason = "read by tests, not needed to pace a send")]
    pub fn burst(&self) -> f64 {
        self.burst
    }

    /// The sends per second allowed while sessions start.
    #[allow(dead_code, reason = "read by tests, not needed to pace a send")]
    pub fn start_rate(&self) -> f64 {
        self.start_rate
    }

    /// The pacer used to space session starts before admission is reserved.
    pub fn start_pacer(&self) -> Arc<dyn StartPacer> {
        Arc::clone(&self.start) as Arc<dyn StartPacer>
    }

    /// The timer this governor uses to wait out a delay.
    pub fn sleep(&self) -> Arc<BudgetSleep> {
        Arc::clone(&self.start.sleep)
    }

    /// Tokens currently available, after refill up to this instant.
    #[allow(dead_code, reason = "read by tests, not needed to pace a send")]
    pub fn available(&self) -> f64 {
        let mut state = self.state.lock().expect("the budget lock");
        self.refill(&mut state);
        state.tokens
    }

    /// Queues a send and returns its sequence with the decision for it.
    ///
    /// Only the oldest unsent send of a thread can be at the head. Later
    /// sends from that thread stay behind it even when they are more
    /// urgent, so a reply cannot overtake the post it replies to. A Ready
    /// decision reserves a token for the chosen send in the same lock as
    /// the refill, so a second caller cannot spend that token. Ready here
    /// means the submitter's own send was chosen; a token spent on another
    /// thread's send still leaves the submitter waiting.
    pub fn submit(&self, pending: Pending) -> (u64, Decision) {
        let mut state = self.state.lock().expect("the budget lock");
        let at = (self.now)();
        self.refill_at(&mut state, at);

        let head = !state.heads.contains_key(&pending.thread);
        let sequence = state.next_sequence;
        state.next_sequence += 1;
        if head {
            state.heads.insert(pending.thread.clone(), sequence);
        }
        state.waiting.push(Entry {
            pending,
            sequence,
            head,
            in_flight: false,
        });
        let decision = self.take(&mut state, at);
        self.update_pressure(&mut state, at);
        (sequence, decision)
    }

    /// Reserves a token for the next queued send, or says how long to wait.
    ///
    /// Returns [`Decision::Ready`] when a token was reserved for the chosen
    /// send. The caller then sends that work and calls [`Governor::complete`]
    /// to release the next send of the same thread.
    pub fn release(&self) -> Decision {
        let mut state = self.state.lock().expect("the budget lock");
        let at = (self.now)();
        let decision = self.take(&mut state, at);
        self.update_pressure(&mut state, at);
        decision
    }

    /// How long until the bucket can serve the next queued send, or nothing
    /// when there is no queued send.
    #[allow(dead_code, reason = "read by tests, not needed to pace a send")]
    pub fn next_wait(&self) -> Option<Duration> {
        let state = self.state.lock().expect("the budget lock");
        let at = (self.now)();
        if state.waiting.is_empty() {
            return None;
        }
        Some(self.wait_for(&state, at))
    }

    /// How many sends are waiting for a token.
    #[allow(dead_code, reason = "read by tests, not needed to pace a send")]
    pub fn pending(&self) -> usize {
        self.state.lock().expect("the budget lock").waiting.len()
    }

    /// Whether a queued send cannot get a token yet.
    ///
    /// A caller may stop decorative work while this is true. Posts and
    /// thread creation still queue and keep their place; only the caller
    /// decides to shed optional work such as typing.
    #[allow(dead_code, reason = "read by tests that assert on pressure")]
    pub fn pressured(&self) -> bool {
        self.state.lock().expect("the budget lock").pressured
    }

    /// A signal that changes whenever [`Governor::pressured`] changes.
    ///
    /// A typing loop waits on this to stop as soon as the bucket comes under
    /// pressure, rather than waiting for its next refresh tick.
    pub fn pressure(&self) -> watch::Receiver<bool> {
        self.pressure_tx.subscribe()
    }

    /// Recomputes the pressure signal after a change to the queue or bucket.
    /// The state lock must be held, and the clock read at `at`.
    fn update_pressure(&self, state: &mut State, at: Instant) {
        let chooseable = state
            .waiting
            .iter()
            .any(|entry| entry.head && !entry.in_flight);
        let pressured = chooseable && !self.can_send(state, at);
        if state.pressured != pressured {
            state.pressured = pressured;
            self.pressure_tx.send_replace(pressured);
        }
    }

    /// Whether a token has been reserved for the send with this sequence.
    ///
    /// A caller waits until this is true before making its send. A token
    /// reserved for another thread's send does not let this caller go.
    #[allow(dead_code, reason = "read by tests, not needed to pace a send")]
    pub fn reserved(&self, sequence: u64) -> bool {
        self.state
            .lock()
            .expect("the budget lock")
            .waiting
            .iter()
            .any(|entry| entry.sequence == sequence && entry.in_flight)
    }

    /// The decision for one queued send: Ready once its token is reserved.
    ///
    /// While a send waits behind an in-flight one from the same thread, no
    /// token can serve it yet, so the wait has a floor that keeps a caller
    /// from spinning on an otherwise empty bucket.
    pub fn decision_for(&self, sequence: u64) -> Decision {
        let state = self.state.lock().expect("the budget lock");
        let at = (self.now)();
        if state
            .waiting
            .iter()
            .any(|entry| entry.sequence == sequence && entry.in_flight)
        {
            return Decision::Ready;
        }
        let wait = self.wait_for(&state, at);
        Decision::Wait(if wait.is_zero() {
            Duration::from_millis(1)
        } else {
            wait
        })
    }

    /// Marks the in-flight send with this sequence as done, so the next one
    /// from its thread becomes eligible. Returns its class, or nothing when
    /// the entry is gone. Spends no token: that happened when the send was
    /// reserved.
    pub fn complete_sequence(&self, sequence: u64) -> Option<BudgetClass> {
        let mut state = self.state.lock().expect("the budget lock");
        let chosen = state
            .waiting
            .iter()
            .position(|entry| entry.sequence == sequence && entry.in_flight)?;
        let entry = state.waiting.remove(chosen);
        state.heads.remove(&entry.pending.thread);
        if let Some(next) = state
            .waiting
            .iter()
            .filter(|next| next.pending.thread == entry.pending.thread)
            .min_by_key(|next| next.sequence)
            .map(|next| next.sequence)
        {
            state.heads.insert(entry.pending.thread.clone(), next);
            let promoted = state
                .waiting
                .iter_mut()
                .find(|candidate| {
                    candidate.pending.thread == entry.pending.thread && candidate.sequence == next
                })
                .expect("the next send is still queued");
            promoted.head = true;
        }
        let at = (self.now)();
        self.update_pressure(&mut state, at);
        Some(entry.pending.class)
    }

    /// Marks the most urgent in-flight send as done.
    ///
    /// Kept for callers that drive the queue without per-send sequences,
    /// such as the tests that drain a batch of reserved sends.
    #[allow(dead_code, reason = "read by tests, not needed to pace a send")]
    pub fn complete(&self) -> Option<BudgetClass> {
        let sequence = self
            .state
            .lock()
            .expect("the budget lock")
            .waiting
            .iter()
            .filter(|entry| entry.in_flight)
            .min_by_key(|entry| priority(entry))
            .map(|entry| entry.sequence)?;
        self.complete_sequence(sequence)
    }

    /// Removes a queued send that its caller no longer wants, by sequence.
    ///
    /// A send waiting for a token must not spend one after its caller is
    /// gone. Only an entry that has not been reserved can be cancelled:
    /// once a token is spent, the owner must finish or complete the send so
    /// the next one from that thread can become eligible. Returns true when
    /// an entry was removed. When the cancelled entry was its thread's head,
    /// the oldest remaining send of that thread takes its place so the
    /// thread keeps making progress.
    pub fn cancel(&self, sequence: u64) -> bool {
        let mut state = self.state.lock().expect("the budget lock");
        let Some(chosen) = state
            .waiting
            .iter()
            .position(|entry| entry.sequence == sequence && !entry.in_flight)
        else {
            return false;
        };
        let entry = state.waiting.remove(chosen);
        if state.heads.get(&entry.pending.thread) == Some(&sequence) {
            state.heads.remove(&entry.pending.thread);
            if let Some(next) = state
                .waiting
                .iter()
                .filter(|next| next.pending.thread == entry.pending.thread)
                .min_by_key(|next| next.sequence)
                .map(|next| next.sequence)
            {
                state.heads.insert(entry.pending.thread.clone(), next);
                let promoted = state
                    .waiting
                    .iter_mut()
                    .find(|candidate| {
                        candidate.pending.thread == entry.pending.thread
                            && candidate.sequence == next
                    })
                    .expect("the next send is still queued");
                promoted.head = true;
            }
        }
        let at = (self.now)();
        self.update_pressure(&mut state, at);
        true
    }

    #[allow(dead_code, reason = "read by tests, not needed to pace a send")]
    fn refill(&self, state: &mut State) {
        let at = (self.now)();
        self.refill_at(state, at);
    }

    fn refill_at(&self, state: &mut State, at: Instant) {
        let elapsed = at.saturating_duration_since(state.updated).as_secs_f64();
        if elapsed > 0.0 {
            state.tokens = (state.tokens + elapsed * self.rate).min(self.burst);
            state.updated = at;
        }
    }

    fn can_send(&self, state: &State, at: Instant) -> bool {
        state.tokens + at.saturating_duration_since(state.updated).as_secs_f64() * self.rate >= 1.0
    }

    fn wait_for(&self, state: &State, at: Instant) -> Duration {
        let since = at.saturating_duration_since(state.updated).as_secs_f64();
        if state.tokens + since * self.rate >= 1.0 {
            return Duration::ZERO;
        }
        let shortfall = 1.0 - state.tokens - since * self.rate;
        Duration::from_secs_f64(shortfall / self.rate)
    }

    fn take(&self, state: &mut State, at: Instant) -> Decision {
        let chosen = state
            .waiting
            .iter()
            .enumerate()
            .filter(|(_, entry)| entry.head && !entry.in_flight)
            .min_by_key(|(_, entry)| priority(entry))
            .map(|(index, _)| index);
        let Some(chosen) = chosen else {
            return Decision::Ready;
        };
        if !self.can_send(state, at) {
            return Decision::Wait(self.wait_for(state, at));
        }
        self.refill_at(state, at);
        state.tokens -= 1.0;
        state.waiting[chosen].in_flight = true;
        Decision::Ready
    }
}

/// The gate's own helpers, used only by tests that advance the clock.
#[cfg(test)]
impl StartGate {
    /// A gate over the configured start rate, with an injected clock and
    /// timer. Tests advance the clock instead of sleeping through the rate.
    fn new(config: &RequestBudgetConfig, now: Box<Now>, sleep: Arc<BudgetSleep>) -> Self {
        Self {
            interval: Duration::from_secs_f64(1.0 / config.start_rate),
            state: Mutex::new(None),
            now: Arc::from(now),
            sleep,
        }
    }

    /// The instant this gate reads from its injected clock.
    fn now(&self) -> Instant {
        (self.now)()
    }
}

impl StartPacer for StartGate {
    fn pace(&self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        let delay = {
            let mut claimed = self.state.lock().expect("the start gate lock");
            let at = (self.now)();
            // A claim from long ago must not let a burst through: the next
            // start is never earlier than now.
            let earliest = claimed
                .and_then(|last| last.checked_add(self.interval))
                .map_or(at, |next| next.max(at));
            let delay = earliest.saturating_duration_since(at);
            *claimed = Some(earliest);
            delay
        };
        let sleep = Arc::clone(&self.sleep);
        Box::pin(async move {
            if !delay.is_zero() {
                sleep(delay).await;
            }
        })
    }
}

#[cfg(test)]
mod live_tests;
#[cfg(test)]
mod tests;
