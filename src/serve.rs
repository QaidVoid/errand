//! Starting the daemon: what runs, and in what order.
//!
//! Order matters. Configuration is validated, the lock is taken, the backend
//! is probed and its gaps reported, leftover sandboxes are swept, and only
//! then does the connection open. Nothing that could start an agent happens
//! before the isolation contract has been checked and reported.

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use futures_util::future::join_all;
use serenity::client::Context;
use serenity::client::EventHandler as SerenityEventHandler;
use serenity::model::application::Interaction;
use serenity::model::channel::Channel;
use serenity::model::id::ChannelId;

use crate::agent::protocol::AgentImage;
use crate::chat::budget::BudgetClass;
use crate::chat::budget::ResponseCounter;
use crate::chat::commands::TranslatedCommand;
use crate::chat::commands::register_commands;
use crate::chat::gateway::{GIVE_UP_AFTER_MS, GIVE_UP_POLL_MS, Gateway, GatewayHandlers};
use crate::chat::gateway_budget::{
    HttpGatewayFetch, Refusal as BudgetRefusal, check as check_gateway_budget,
};
use crate::chat::inbound::{InboundDecision, RawMessage};
use crate::chat::pager::Pager;
use crate::chat::render::{
    MESSAGE_LIMIT, split_message, usage_card, when_relative, when_relative_plain,
};
use crate::chat::threads::card as card_message;
use crate::chat::threads::plain;
use crate::chat::threads::{ChatBudget, ChatThreadFactory};
use crate::config::discover::Discovery;
use crate::config::live::LiveConfig;
use crate::config::load::Environment;
use crate::config::redact::{contains_secret, redact_text, secret_values};
use crate::config::route::RoutePolicy;
use crate::config::schema::{
    AgentConfig, CREDENTIAL_VAR_PREFIX, Config, EgressMode, ForgeConfig, ForgeTrigger, Role,
    SandboxConfig, TimeoutsConfig,
};
use crate::config::usage::UsageShape;
use crate::config::watch::{AfterReload, POLL, watch};
use crate::daemon::SlashCommand;
use crate::daemon::StartError;
use crate::daemon::maintenance::Restarter;
use crate::daemon::{Daemon, DaemonOptions, RefreshModels, ReplyInChannel, ReplyWithFile};
use crate::daemon::{create_sandbox, probe_sandbox};
use crate::fleet::head::{
    COMMAND_ANSWER_TIMEOUT, HEARTBEAT_EVERY, Head, HeadOptions, LINK_TIMEOUT, REDIAL_FIRST,
    START_ANSWER_TIMEOUT,
};
use crate::fleet::placement::Placer;
use crate::fleet::registry::{HeadCounters, NodeRegistry};
use crate::forge;
use crate::issues::cursor::{Cursor, disk::Disk, load as load_cursor, save as save_cursor};
use crate::issues::poll::timing::{BASE_SECS, SystemClock, SystemRandom};
use crate::issues::poll::{PollCounters, Poller, decide};
use crate::issues::route::{ByThread, LINKS_FILENAME};
use crate::issues::thread::issue_of;
use crate::issues::view::IssueThreads;
use crate::lock::DaemonLock;
use crate::lock::acquire_lock;
use crate::log::{LogValue, Logger, fields};
use crate::log::{chained, now_ms};
use crate::memory::handle::{HeadMemory, Memory};
use crate::memory::store::MemoryStore;
use crate::net::public_address::{LOOKUP_TIMEOUT, NoAddress, public_addresses};
use crate::node::daemon::{Admission, NodeDaemon, NodeDaemonOptions, NodeName, SessionOps};
use crate::node::protocol::Limits;
use crate::node::runtime::{NodeThreads, SessionManagerOps};
use crate::node::server as node_server;
use crate::node::socket;
use crate::node::ssh::SshDial;
use crate::provider::discover::{
    Catalog, Outcome, ProviderRefresh, ProviderRefreshResult, discover,
};
use crate::provider::gateway::fetch_gateway_usage;
use crate::provider::images::{Drawn, Endpoint as ImageEndpoint, HttpPost as HttpImagePost, draw};
use crate::provider::mapped::fetch_mapped;
use crate::provider::models::{
    AvailableModel, agent_directory, common_base_url, model_by_id, read_models, read_store,
    store_entries,
};
use crate::provider::speech::{
    Endpoint as SpeechEndpoint, HttpPost as HttpSpeechPost, Spoken, speak,
};
use crate::provider::usage::Fetch;
use crate::provider::usage::HttpRequest;
use crate::provider::usage::HttpResponse;
use crate::provider::usage::QUOTA_TTL_MS;
use crate::provider::usage::Quota;
use crate::provider::usage::Window;
use crate::provider::usage::{
    FetchError, QuotaGate, SpentAccounts, UsageSource, is_spent, spent_message, usage_status,
};
use crate::provider::vision::HttpPost;
use crate::provider::vision::image_describer;
use crate::provider::zai::fetch_quota;
use crate::sandbox::backend::{LaunchSettings, LiveSettings};
use crate::sandbox::broker::ProviderUpstream;
use crate::sandbox::broker::upstream_url;
use crate::sandbox::broker::{BrokerTemplate, RECEIPTS_FILENAME, ReceiptStore};
use crate::sandbox::egress::provider_prefix;
use crate::sandbox::paths;
use crate::session::event::Answer;
use crate::session::event::Card;
use crate::session::event::CardPage;
use crate::session::manager::{CreatedThread, FoundView, ThreadFactory};
use crate::session::model::{configured_model, split_level};
use crate::session::pr::ApiCall;
use crate::session::session::DescribeImages;
use crate::session::session::DrawImage;
use crate::session::session::FetchLinked;
use crate::session::session::IncomingMessage;
use crate::session::session::SpeakText;
use crate::session::session::Unavailable;
use crate::session::views::SessionView;
use crate::storage::Plan;
use crate::web::login::{DiscordApi, Logins};
use crate::web::server::WEB_ACTOR;
use crate::web::server::WebServer;
use crate::web::view::NameLookup;

/// Filename of the memory database inside the state directory.
pub const MEMORY_FILENAME: &str = "memory.db";

/// Writes the head's own counters into the fleet registry at every
/// heartbeat round, so fleet status shows what the head has counted.
fn keep_head_counters(
    registry: Arc<std::sync::Mutex<NodeRegistry>>,
    responses: Arc<ResponseCounter>,
    gateway: Arc<Gateway>,
    polled: Arc<std::sync::Mutex<PollCounters>>,
) {
    tokio::spawn(async move {
        loop {
            let counters = HeadCounters {
                chat429: responses.rate_limited_total(),
                identifies: gateway.identify_count(),
                poll: *polled.lock().expect("the poll counters lock"),
            };
            registry
                .lock()
                .expect("the registry lock")
                .record_head(counters);
            tokio::time::sleep(HEARTBEAT_EVERY).await;
        }
    });
}

/// How long the chat service has to answer a login.
const READY_TIMEOUT_MS: u64 = 30_000;

/// Whether a chat thread still has a session that answers it.
type Answers = Arc<dyn Fn(&str) -> bool + Send + Sync>;

/// Hands one message heard on the forge to whatever runs the sessions.
type HandleHeard = Arc<
    dyn Fn(RawMessage, InboundDecision) -> Pin<Box<dyn Future<Output = ()> + Send>> + Send + Sync,
>;

/// Starts hearing what is said to the bot on the forge, for as long as the
/// daemon runs.
///
/// Whose token it is decides whose mentions count, so the login is asked for
/// first. A token that cannot say whose it is leaves the forge unheard, and
/// the log says so, rather than stopping a daemon that still serves the chat.
/// A combined daemon hands what it hears to its own sessions, and a head to
/// the nodes it places them on. After each poll its counters are copied to
/// `poll_counters`, for whoever reports them.
#[allow(
    clippy::too_many_arguments,
    reason = "each is a separate input the two daemons wire differently"
)]
async fn listen_on_forge(
    forge: &ForgeConfig,
    trigger: &ForgeTrigger,
    state_dir: &str,
    answers: Answers,
    handle: HandleHeard,
    router: Arc<ByThread>,
    poll_counters: Arc<std::sync::Mutex<PollCounters>>,
    log: &Logger,
) {
    let name = forge::display(forge.kind);
    let api = crate::session::pr::api_for(forge);
    let me = api(
        "/user".to_owned(),
        ApiCall {
            headers: Vec::new(),
            method: "GET".to_owned(),
            token: forge.token.clone(),
            body: None,
        },
    )
    .await;
    let Some(bot) = me.body["login"].as_str().filter(|_| me.status == 200) else {
        log.error(
            &format!("{name} did not say whose token this is, so nothing said there is heard"),
            &fields([("status", LogValue::from(i64::from(me.status)))]),
        );
        return;
    };
    log.info(
        &format!("listening on {name}"),
        &fields([
            ("as", LogValue::from(bot)),
            ("allowed", LogValue::from(trigger.allowed_users.join(", "))),
        ]),
    );
    let cursor_path = std::path::Path::new(state_dir).join(crate::issues::cursor::CURSOR_FILENAME);
    let cursor = load_cursor(&Disk, &cursor_path, jiff::Timestamp::now(), log);
    let mut poller = Poller {
        api,
        kind: forge.kind,
        token: forge.token.clone(),
        bot: bot.to_owned(),
        allowed: trigger.allowed_users.clone(),
        repositories: trigger.repositories.clone(),
        on_mention: trigger.on_mention,
        on_assign: trigger.on_assign,
        since: cursor.since,
        floors: cursor.floors.clone(),
        log: log.clone(),
        etag: cursor.etag.clone(),
        last_modified: cursor.last_modified.clone(),
        poll_interval: None,
        retry_after: None,
        save: {
            let path = cursor_path.clone();
            let log = log.clone();
            Arc::new(move |cursor: Cursor| {
                let path = path.clone();
                let log = log.clone();
                Box::pin(async move { save_cursor(&Disk, &path, &cursor, &log) })
            })
        },
        cursor,
        last_status: None,
        last_poll_at: None,
        poll_count: 0,
        not_modified_count: 0,
        base_interval: BASE_SECS,
        clock: Arc::new(SystemClock),
        random: Arc::new(SystemRandom),
    };
    let log = log.clone();
    tokio::spawn(async move {
        loop {
            let heard = poller.poll().await;
            *poll_counters.lock().expect("the poll counters lock") = poller.counters();
            match heard {
                Ok(heard) => {
                    for heard in heard {
                        let answered_by = router
                            .thread_for(&heard.thread_id)
                            .filter(|thread| answers(thread));
                        if let Some((message, decision)) = decide(heard, answered_by) {
                            handle(message, decision).await;
                        }
                    }
                }
                Err(why) => log.warn(
                    &format!(
                        "{name} could not be asked what was said to the bot; asking again shortly"
                    ),
                    &fields([("detail", LogValue::from(why))]),
                ),
            }
            tokio::time::sleep(poller.poll_delay().wait).await;
        }
    });
}

/// How long a provider may take to answer the daemon once connected.
const ANSWER_TIMEOUT_MS: u64 = 10_000;

/// How long the daemon's own call to a provider, a model listing or a usage
/// check, may take in all: the connect budget the file sets, and the time an
/// answer is given on top of it.
fn provider_fetch_ms(timeouts: &TimeoutsConfig) -> u64 {
    timeouts
        .provider_connect_ms
        .saturating_add(ANSWER_TIMEOUT_MS)
}

/// Asks the providers `ask` names and puts what they said into the catalog.
///
/// The one place the catalog is derived from the configuration, reached by
/// `!models refresh`, by the watcher after a change to the file, and by the
/// auto refresh when a provider's interval runs out. The configuration is
/// read as it is in force rather than from a copy taken at startup, so a
/// provider added or changed in the file is discovered rather than the
/// definition that was there before, and a short name added in the file names
/// a model straight away rather than after the next launch. The names go in
/// beside the models they name, so the two cannot disagree. Returns what each
/// provider asked answered, for the caller to report to whoever asked.
async fn rebuild_catalog(
    agent: &AgentConfig,
    ask: impl Fn(&str) -> bool,
    store: Option<&str>,
    log: &Logger,
    catalog: &Catalog,
    timeout_ms: u64,
) -> Vec<Outcome> {
    let (providers, switchable, outcomes) = discover(
        agent,
        &catalog.providers(),
        ask,
        store,
        &HttpFetch,
        timeout_ms,
    )
    .await;
    report_discovery(log, &outcomes);
    catalog.replace(providers, switchable, agent.aliases.clone());
    outcomes
}

/// What each provider a rebuild asked came to, with what its listing of
/// switchable models gained and lost.
///
/// The diff is over the catalog's models rather than a provider's raw
/// listing, since those are the ones `!model` can name.
fn provider_refreshes(
    before: &[AvailableModel],
    after: &[AvailableModel],
    outcomes: &[Outcome],
) -> Vec<ProviderRefresh> {
    fn ids<'a>(models: &'a [AvailableModel], provider: &str) -> BTreeSet<&'a str> {
        models
            .iter()
            .filter(|model| model.provider == provider)
            .map(|model| model.id.as_str())
            .collect()
    }
    outcomes
        .iter()
        .map(|(provider, outcome)| {
            let result = if let Err(reason) = outcome {
                ProviderRefreshResult::Failed {
                    reason: reason.clone(),
                }
            } else {
                let old = ids(before, provider);
                let new = ids(after, provider);
                ProviderRefreshResult::Listed {
                    total: u32::try_from(new.len()).unwrap_or(u32::MAX),
                    added: u32::try_from(new.difference(&old).count()).unwrap_or(u32::MAX),
                    removed: u32::try_from(old.difference(&new).count()).unwrap_or(u32::MAX),
                }
            };
            ProviderRefresh {
                provider: provider.clone(),
                result,
            }
        })
        .collect()
}

/// Says in the log what asking each provider for its models came to.
fn report_discovery(log: &Logger, outcomes: &[Outcome]) {
    for (provider, outcome) in outcomes {
        match outcome {
            Ok(count) => log.info(
                "a provider listed its models",
                &fields([
                    ("provider", LogValue::from(provider.as_str())),
                    ("models", LogValue::from(*count)),
                ]),
            ),
            Err(why) => log.warn(
                "a provider could not be asked for its models; keeping what it listed last",
                &fields([
                    ("provider", LogValue::from(provider.as_str())),
                    ("detail", LogValue::from(why.as_str())),
                ]),
            ),
        }
    }
}

/// The longest the auto refresh sleeps before reading the configuration
/// again, so a changed `everyMs` is in force by then at the latest.
const AUTO_REFRESH_CAP: std::time::Duration = std::time::Duration::from_secs(60);

/// Spawns the loop that asks providers again when their own interval runs out.
///
/// A provider is on the cadence its `discover.everyMs` names and is asked
/// again only when it is due, so a slow one is not carried along by a fast
/// one. The configuration is read afresh every wake: a provider added to the
/// file joins without a restart, and one whose interval changed is honoured
/// at the next wake at the latest. What a round came to is said in the log
/// rather than in the channel, since nobody asked for it.
fn auto_refresh(live: LiveConfig, catalog: Catalog, store: Option<String>, log: Logger) {
    tokio::spawn(async move {
        // Startup has just asked every provider there is, so each begins its
        // interval now rather than being asked again at once.
        let mut last_asked: BTreeMap<String, i64> = intervals(&live.get().agent)
            .into_iter()
            .map(|(name, _)| (name, now_ms()))
            .collect();
        loop {
            let config = live.get();
            let agent = config.agent;
            let now = now_ms();
            let due: BTreeSet<String> = due_providers(&agent, &last_asked, now)
                .into_iter()
                .collect();
            if !due.is_empty() {
                let outcomes = rebuild_catalog(
                    &agent,
                    |name| due.contains(name),
                    store.as_deref(),
                    &log,
                    &catalog,
                    provider_fetch_ms(&config.timeouts),
                )
                .await;
                for (name, _) in &outcomes {
                    last_asked.insert(name.clone(), now);
                }
            }
            let wait = next_wake(&agent, &last_asked, now);
            tokio::time::sleep(wait.min(AUTO_REFRESH_CAP)).await;
        }
    });
}

/// The providers that ask to be asked again, with the interval each names.
fn intervals(agent: &AgentConfig) -> Vec<(String, u64)> {
    agent
        .providers
        .iter()
        .filter_map(|(name, definition)| {
            let discovery = Discovery::of(name, definition).ok()??;
            Some((name.clone(), discovery.every_ms?))
        })
        .collect()
}

/// The providers whose interval has run out, by name.
///
/// One the loop has never noted is due at once, which is how a provider
/// added to the file after startup gets asked without a restart.
fn due_providers(agent: &AgentConfig, last_asked: &BTreeMap<String, i64>, now: i64) -> Vec<String> {
    intervals(agent)
        .into_iter()
        .filter(|(name, every)| {
            let every = i64::try_from(*every).unwrap_or(i64::MAX);
            now >= last_asked
                .get(name)
                .copied()
                .unwrap_or(i64::MIN)
                .saturating_add(every)
        })
        .map(|(name, _)| name)
        .collect()
}

/// How long until some provider is next due, or the cap when none is.
fn next_wake(
    agent: &AgentConfig,
    last_asked: &BTreeMap<String, i64>,
    now: i64,
) -> std::time::Duration {
    intervals(agent)
        .into_iter()
        .map(|(name, every)| {
            let every = i64::try_from(every).unwrap_or(i64::MAX);
            let asked_at = last_asked.get(&name).copied().unwrap_or(now);
            asked_at
                .saturating_add(every)
                .saturating_sub(now)
                .max(1_000)
                .unsigned_abs()
        })
        .min()
        .map_or(AUTO_REFRESH_CAP, std::time::Duration::from_millis)
}

/// The one real fetch of a provider endpoint, over HTTPS.
struct HttpFetch;

impl Fetch for HttpFetch {
    async fn fetch(&self, url: String, request: HttpRequest) -> Result<HttpResponse, FetchError> {
        let client = reqwest::Client::new();
        let mut sent = client.get(&url);
        for (name, value) in &request.headers {
            sent = sent.header(name.as_str(), value.as_str());
        }
        let answer = sent
            .timeout(std::time::Duration::from_millis(request.timeout_ms))
            .send()
            .await
            .map_err(|error| FetchError(chained(&error)))?;
        let status = answer.status().as_u16();
        let body = answer.json::<serde_json::Value>().await.ok();
        Ok(HttpResponse { status, body })
    }
}

/// Powers off through logind, which is what a desktop session uses.
///
/// Its policy allows an active local session and asks for authentication
/// otherwise, so this works when the daemon was started from a logged-in seat
/// and fails with a reason when it was not.
async fn power_off() -> Option<String> {
    let output = tokio::process::Command::new("loginctl")
        .arg("poweroff")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .output()
        .await
        .ok()?;
    if output.status.code() == Some(0) {
        return None;
    }

    let said = String::from_utf8_lossy(&output.stderr);
    let said = said.trim().lines().next().unwrap_or_default();
    let code = output.status.code().unwrap_or(-1);
    Some(if said.is_empty() {
        format!("could not power off: it exited with {code}")
    } else {
        format!("could not power off: {said}")
    })
}

/// Renders a reset time, or nothing where the provider did not give one.
fn when(at: Option<i64>, render: fn(i64) -> String) -> Option<String> {
    at.map(render)
}

/// Reads one provider's window.
type BoxedGateRead =
    Box<dyn Fn() -> Pin<Box<dyn Future<Output = Option<Quota>> + Send>> + Send + Sync>;

/// Reads every provider's window, one row each, in the order they are listed.
///
/// The providers are asked all at once: each is a round trip of its own, and
/// the lock on the sources is held until the last one answers, so one slow
/// provider would otherwise hold up every reading after it.
///
/// A refresh drops what each gate is holding before it is read again, which is
/// what a provider that resets or tops a window up early needs: the gate would
/// otherwise keep answering from what it last saw, since nothing about a spent
/// window can change before it rolls over.
async fn read_usage(
    sources: &mut [UsageSource<BoxedGateRead>],
    refresh: bool,
) -> Vec<(String, Option<Quota>)> {
    join_all(sources.iter_mut().map(|source| async move {
        if refresh {
            source.gate.forget();
        }
        (source.provider.clone(), source.gate.current().await)
    }))
    .await
}

/// Why a session on `provider` cannot start, or nothing when it can.
///
/// A provider whose spent window does not refuse is not asked at all: it bills
/// past the window to a credit balance, so the window says nothing about
/// whether the turn will be served.
async fn refusal(sources: &mut [UsageSource<BoxedGateRead>], provider: &str) -> Option<String> {
    let source = sources
        .iter_mut()
        .find(|candidate| candidate.provider == provider && candidate.spent_refuses)?;
    let window = source.gate.current().await;
    window
        .filter(is_spent)
        .map(|window| spent_message(provider, when(window.resets_at, when_relative).as_deref()))
}

/// Every provider on this host whose window can be asked about.
///
/// A z.ai provider is asked at z.ai's quota endpoint, whether or not it is the
/// one sessions start on. Any other is asked only where it says it serves a
/// gateway usage endpoint: a base URL that does not is simply not asked,
/// rather than probed. The configured one comes first, because it is what a
/// session runs on unless the opening message says otherwise, and so it is
/// the one worth putting under the bot's name.
fn usage_sources(config: &Config) -> Vec<UsageSource<BoxedGateRead>> {
    let mut sources = Vec::new();
    for (name, definition) in &config.agent.providers {
        let (Ok(Some(shape)), Some(credential)) = (
            UsageShape::of(name, definition),
            config.agent.credential_of(name),
        ) else {
            continue;
        };
        let credential = credential.to_owned();
        let spent_refuses = shape.spent_refuses();
        let timeout_ms = provider_fetch_ms(&config.timeouts);
        let base_url = definition
            .get("baseUrl")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let read: BoxedGateRead = Box::new(move || {
            let (shape, base_url, credential) =
                (shape.clone(), base_url.clone(), credential.clone());
            Box::pin(async move {
                match &shape {
                    UsageShape::Zai => fetch_quota(&credential, &HttpFetch, timeout_ms).await,
                    UsageShape::Gateway => {
                        fetch_gateway_usage(&base_url, &credential, &HttpFetch, timeout_ms).await
                    }
                    UsageShape::Mapped(mapping) => {
                        fetch_mapped(&base_url, &credential, mapping, &HttpFetch, timeout_ms).await
                    }
                }
            })
        });
        sources.push(UsageSource {
            provider: name.clone(),
            gate: QuotaGate::new(read, now_ms),
            spent_refuses,
        });
    }
    sources.sort_by_key(|source| source.provider != config.agent.provider);
    sources
}

/// The configured model's provider, and where the host's store says that
/// model is reached.
///
/// The model may name its provider, so it is looked up under that one rather
/// than the provider a session would otherwise start on. A thinking level is
/// taken off first: it is not part of what the store calls a model.
fn configured_base_url(agent: &AgentConfig, store: Option<&str>) -> Option<(String, String)> {
    let configured = configured_model(agent);
    let provider = configured
        .as_ref()
        .and_then(|model| model.provider.as_deref())
        .unwrap_or(agent.provider.as_str());
    let named = configured.as_ref().map(|model| split_level(&model.model).0);
    let url = model_by_id(&read_models(store, provider), named.as_deref())?
        .base_url
        .clone()?;
    Some((provider.to_owned(), url))
}

/// The defined providers the daemon can stand in front of, and where each is.
///
/// A provider is brokerable when the daemon holds its key and knows where it
/// is: the definition's `baseUrl`, or, for a provider the agent has built in,
/// where the host's store serves its models from. Such a provider needs no
/// `baseUrl` in the configuration, and one left unbrokered has no key inside
/// the sandbox, so the agent refuses to switch to it.
fn brokerable_providers(agent: &AgentConfig, store: Option<&str>) -> Vec<(String, String, String)> {
    let configured = configured_base_url(agent, store);
    agent
        .providers
        .iter()
        .filter_map(|(name, definition)| {
            // A provider whose key crosses whole has no route: the broker is
            // not asked to front what the session holds anyway.
            if !agent.is_brokered(name) {
                return None;
            }
            let credential = agent.credential_of(name)?;
            let upstream = definition
                .get("baseUrl")
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|upstream| !upstream.is_empty())
                .map(str::to_owned)
                .or_else(|| {
                    configured
                        .as_ref()
                        .filter(|(provider, _)| provider == name)
                        .map(|(_, url)| url.clone())
                })
                .or_else(|| common_base_url(&read_models(store, name)))?;
            Some((name.clone(), upstream, credential.to_owned()))
        })
        .collect()
}

/// The broker's route for each provider it can stand in front of.
///
/// The credential is held back from the session and put on at the broker
/// instead. Each session's broker mints its own nonce for every route, so
/// what a sandbox carries is worth nothing anywhere else.
fn provider_upstreams(agent: &AgentConfig, store: Option<&str>) -> Vec<ProviderUpstream> {
    brokerable_providers(agent, store)
        .into_iter()
        .map(|(name, upstream, credential)| ProviderUpstream {
            prefix: provider_prefix(&name),
            policy: agent
                .providers
                .get(&name)
                .map(|definition| RoutePolicy::of(&name, definition).expect("validated at load"))
                .unwrap_or_default(),
            name,
            upstream,
            credential,
        })
        .collect()
}

/// The host store's definitions of each defined provider's models, by
/// provider, leaving out those it has none for.
fn built_in_models(
    agent: &AgentConfig,
    store: Option<&str>,
) -> BTreeMap<String, Vec<serde_json::Value>> {
    agent
        .providers
        .keys()
        .map(|name| (name.clone(), store_entries(store, name)))
        .filter(|(_, models)| !models.is_empty())
        .collect()
}

/// What a reload cannot reach that differs between the configuration the
/// daemon started on and the one now in force, named as the file names it.
///
/// The connection and the interface are up, the state directory holds the
/// lock and every session's files, and the backend's probe is what decided
/// the daemon could run at all.
fn fixed_until_restart(started: &Config, now: &Config) -> Vec<&'static str> {
    [
        (
            "chat.token",
            started.chat.as_ref().map(|chat| &chat.token)
                != now.chat.as_ref().map(|chat| &chat.token),
        ),
        (
            "chat.channelId",
            started.chat.as_ref().map(|chat| &chat.channel_id)
                != now.chat.as_ref().map(|chat| &chat.channel_id),
        ),
        (
            "chat.requestBudget",
            started.chat.as_ref().map(|chat| &chat.request_budget)
                != now.chat.as_ref().map(|chat| &chat.request_budget),
        ),
        (
            "chat.identifyFloor",
            started.chat.as_ref().map(|chat| chat.identify_floor)
                != now.chat.as_ref().map(|chat| chat.identify_floor),
        ),
        ("role", started.role != now.role),
        ("fleet", started.fleet != now.fleet),
        ("web", started.web != now.web),
        ("forge", started.forge != now.forge),
        ("stateDir", started.state_dir != now.state_dir),
        ("projectRoot", started.project_root != now.project_root),
        ("storage.roots", roots_changed(started, now)),
        (
            "sandbox.backend",
            started.sandbox.backend != now.sandbox.backend,
        ),
        ("sandbox.image", started.sandbox.image != now.sandbox.image),
    ]
    .into_iter()
    .filter(|(_, changed)| *changed)
    .map(|(name, _)| name)
    .collect()
}

/// Whether a reload changes the set of roots the daemon placed its plan on.
///
/// Draining is live and is not part of this: a root that starts or stops
/// draining keeps its place. Adding or removing the storage section is a
/// change even with no roots, because it changes whether placement probes
/// and applies the shared reserve.
fn roots_changed(started: &Config, now: &Config) -> bool {
    match (&started.storage, &now.storage) {
        (None, None) => false,
        (Some(_), None) | (None, Some(_)) => true,
        (Some(started), Some(now)) => {
            started.roots.len() != now.roots.len()
                || started.roots.iter().zip(&now.roots).any(|(started, now)| {
                    started.project_root != now.project_root || started.state_dir != now.state_dir
                })
        }
    }
}

/// Puts the reloaded file's sandbox section, broker routes, and store models
/// in force for every session launched after this.
///
/// The backend and image stay as the probe found them, since nothing else
/// has checked that another one can run here. A broker the new file cannot
/// have leaves sessions launching under the one from before, which is said.
async fn reload_launch_settings(
    config: &Config,
    settings: &LiveSettings,
    store: Option<&str>,
    log: &Logger,
) {
    let current = settings.get();
    let receipts = current
        .broker
        .as_ref()
        .and_then(|broker| broker.receipts.clone());
    let Ok(broker) = broker_template(config, log, receipts).await else {
        log.warn(
            "sessions keep launching under the sandbox and broker settings from before, since \
             the new ones cannot be used",
            &fields([]),
        );
        return;
    };
    settings.replace(LaunchSettings {
        sandbox: SandboxConfig {
            backend: current.sandbox.backend,
            image: current.sandbox.image.clone(),
            ..config.sandbox.clone()
        },
        broker,
        built_in: built_in_models(&config.agent, store),
    });
}

/// The provider variables the broker rewrites or strips, by provider.
///
/// Every brokered provider with a credential. A provider whose key crosses
/// whole (`broker: false`, or a plugin provider by default) is not the
/// broker's to manage: its named variable is neither nonce-swapped here nor
/// stripped as one the broker cannot route.
fn brokering_credential_names(agent: &AgentConfig) -> BTreeMap<String, String> {
    agent
        .credential_vars()
        .into_iter()
        .filter(|(provider, _)| agent.is_brokered(provider))
        .collect()
}

/// Warns at startup about a brokered provider this host cannot resolve.
///
/// The broker resolves names on this host, with this host's resolver, so a
/// host whose resolver answers nothing leaves every session unable to reach
/// the provider. Said now, naming the resolver, rather than first seen as a
/// failed turn. Startup goes on: the resolver may come up after the daemon.
async fn check_provider_names(providers: &[ProviderUpstream], allow_internal: bool, log: &Logger) {
    for provider in providers {
        let url = match upstream_url(&provider.upstream) {
            Ok(url) => url,
            Err(why) => {
                log.warn(
                    "a provider's base URL is one the broker will not dial, so its calls \
                     will fail",
                    &fields([
                        ("provider", LogValue::from(provider.prefix.as_str())),
                        ("detail", LogValue::from(why)),
                    ]),
                );
                continue;
            }
        };
        let Some(host) = url_host(&url) else {
            continue;
        };
        let lookup = public_addresses(&host, allow_internal, None);
        let why = match tokio::time::timeout(LOOKUP_TIMEOUT, lookup).await {
            Ok(Err(NoAddress::Unresolved(why))) => why,
            Err(_) => "the lookup did not finish in time".to_owned(),
            Ok(Err(NoAddress::Internal)) => {
                log.warn(
                    "a provider is at a host-internal address, so the broker refuses its \
                     calls; set sandbox.egress.allowInternal for an address written as a \
                     literal",
                    &fields([
                        ("provider", LogValue::from(provider.prefix.as_str())),
                        ("host", LogValue::from(host)),
                    ]),
                );
                continue;
            }
            Ok(Ok(_)) => continue,
        };
        log.warn(
            "this host cannot resolve a provider, and the broker resolves names with this \
             host's resolver; check /etc/resolv.conf",
            &fields([
                ("provider", LogValue::from(provider.prefix.as_str())),
                ("host", LogValue::from(host)),
                ("detail", LogValue::from(why)),
            ]),
        );
    }
}

/// The lower-cased host of a base URL, for the egress allowlist.
///
/// Read with the same URL parser the broker dials with, whatever the scheme:
/// a provider the session reaches directly is allowlisted by host alone.
fn host_of(base_url: &str) -> Option<String> {
    url_host(&reqwest::Url::parse(base_url.trim()).ok()?)
}

/// A URL's host, lower-cased and without the brackets of an IPv6 literal.
fn url_host(url: &reqwest::Url) -> Option<String> {
    let host = url.host_str()?.trim_matches(['[', ']']).to_lowercase();
    (!host.is_empty()).then_some(host)
}

/// Refuses to start when the gateway has too few session starts left.
///
/// Names the service's own numbers, so the operator can tell whether to wait
/// for the window to reset or to raise the configured floor.
fn refuse_gateway_budget(refusal: &BudgetRefusal, log: &Logger) -> Exit {
    log.error(
        "the chat gateway has too few session starts left to start; wait for the window to \
         reset or lower chat.identifyFloor",
        &fields([
            ("remaining", LogValue::from(refusal.remaining)),
            ("resetAfterMs", LogValue::from(refusal.reset_after)),
        ]),
    );
    Exit::GatewayBudget
}

/// What the daemon reports when it stops.
///
/// These are a contract with whoever runs the daemon: the table in
/// `docs/operations/service.md` names them, so a service can tell a refusal from a crash.
/// The numbers are chosen rather than incidental.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(i32)]
pub enum Exit {
    /// Served, and stopped when it was asked to.
    Served = 0,
    /// Something failed while running that was not a refusal.
    Failed = 1,
    /// The configuration, the sandbox backend, or the token was refused.
    Refused = 2,
    /// The backend cannot enforce a guarantee the configuration demands.
    EnforcementGap = 3,
    /// Another daemon already holds this state directory.
    AlreadyRunning = 4,
    /// The chat gateway has too few session starts left to start safely.
    GatewayBudget = 5,
}

impl Exit {
    /// The number the process exits with.
    pub fn code(self) -> i32 {
        self as i32
    }
}

/// Runs the daemon until it is told to stop.
///
/// Serving is the steady state, so this returns only on a signal or when the
/// connection has been lost for good.
///
/// The path is the file the configuration came from, kept so it can be watched
/// for the rest of the run. A change to it is applied without a restart; a
/// change that cannot be read is logged and carried on from, since the
/// configuration in force was valid when it was read and a half-written file
/// has not made it otherwise.
pub async fn serve(config: Config, path: String, env: Environment, log: Logger) -> Exit {
    // Taken before anything connects or spawns, so a second daemon fails fast
    // instead of racing the first one for every message that arrives.
    let _ = std::fs::create_dir_all(&config.state_dir);
    let pid =
        i32::try_from(std::process::id()).expect("a pid fits an i32 everywhere the daemon runs");
    let mut lock = match acquire_lock(&config.state_dir, pid) {
        Ok(lock) => lock,
        Err(error) => {
            log.error(&error.to_string(), &fields([]));
            return Exit::AlreadyRunning;
        }
    };

    // ChannelId rejects zero, and a node has no chat to name a channel from.
    // The value is never read without a chat: reply_callbacks returns before
    // touching it.
    let mut served_channel = config
        .chat
        .as_ref()
        .and_then(|chat| chat.channel_id.parse().ok())
        .map_or(ChannelId::new(1), ChannelId::new);
    let deployment =
        match crate::fleet::registry::NodeRegistry::deployment_id_for(&config.state_dir, &log) {
            Ok(deployment) => deployment,
            Err(why) => {
                log.error(
                    &format!("{why}; the daemon will not start without the id its sandboxes carry"),
                    &fields([]),
                );
                lock.release();
                return Exit::Refused;
            }
        };
    let live = LiveConfig::new(config);
    let code = run(
        &live,
        &deployment,
        &path,
        &env,
        &log,
        &mut lock,
        &mut served_channel,
    )
    .await;
    // Released on every path, including a startup that never got as far as
    // connecting. A lock left behind is taken over next time because its
    // holder is gone, but leaving one is still a puzzle for whoever finds it.
    lock.release();
    code
}

/// Checks that every configured node's identity file can be used.
///
/// sshd authenticates the head, and `ssh -i` needs a private key that exists
/// and that only this user can read. Refusing at startup names the node and
/// the path, so a missing or over-shared key is a startup error rather than a
/// failed link when the first session is placed.
fn check_fleet_identity_files(config: &Config, log: &Logger) -> Result<(), Exit> {
    if config.role != Role::Head {
        return Ok(());
    }
    let Some(fleet) = &config.fleet else {
        return Ok(());
    };
    for node in &fleet.nodes {
        if let Err(reason) = identity_file_problem(&node.identity_file) {
            log.error(
                &format!(
                    "fleet.nodes.{}.identityFile cannot be used: {} {}",
                    node.name, node.identity_file, reason
                ),
                &fields([("path", LogValue::from(node.identity_file.as_str()))]),
            );
            return Err(Exit::Refused);
        }
    }
    Ok(())
}

/// Why an identity file cannot be used, or none when it can.
fn identity_file_problem(path: &str) -> Result<(), String> {
    let metadata = std::fs::metadata(path).map_err(|error| format!("cannot be read: {error}"))?;
    if !metadata.is_file() {
        return Err("is not a file".to_owned());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = metadata.permissions().mode();
        if mode & 0o044 != 0 {
            return Err(format!(
                "is readable by group or others (mode {:03o})",
                mode & 0o777
            ));
        }
    }
    Ok(())
}

/// Refuses to start when house rules were named but cannot be read.
///
/// Named but unreadable is a refusal, not a warning. An operator who
/// configured house rules believes every session carries them, and a typo that
/// only ever showed up as a line in a log would leave that belief standing
/// while no session actually got them.
fn check_house_rules(config: &Config, log: &Logger) -> Result<(), Exit> {
    let Some(rules_path) = &config.agent.rules_path else {
        return Ok(());
    };
    match std::fs::read_to_string(rules_path) {
        Ok(_) => {
            log.info(
                "house rules will be given to every session",
                &fields([("path", LogValue::from(rules_path.as_str()))]),
            );
            Ok(())
        }
        Err(error) => {
            log.error(
                &format!("agent.rulesPath cannot be read: {rules_path}"),
                &fields([]),
            );
            log.error(&error.to_string(), &fields([]));
            Err(Exit::Refused)
        }
    }
}

/// Whether a variable's name reads as a provider credential.
///
/// The variable does not have to belong to a configured provider: a key set
/// under any provider-shaped name reaches the head all the same. Names errand
/// picks carry its own prefix, and an operator-named one conventionally ends
/// in a key or token suffix, so either shape is enough to refuse a head.
pub(crate) fn looks_like_credential_var(name: &str) -> bool {
    name.starts_with(CREDENTIAL_VAR_PREFIX)
        || ["_API_KEY", "_TOKEN", "_KEY"]
            .iter()
            .any(|suffix| name.ends_with(suffix))
}

/// Checks that a head holds no provider credential at startup.
///
/// Validation refuses a head whose configuration file declares a credential.
/// A key can still reach the process through its environment, under a name
/// that belongs to a configured provider or one that merely looks like a
/// provider credential. Both are read here before anything is built, so a
/// head cannot keep a provider key in its memory or environment. The
/// environment is injected, as it is in the loader, so a test never touches
/// the process's own variables. A node runs sessions and needs its
/// credentials, so no check applies to one.
pub(crate) fn check_no_provider_credentials(
    config: &Config,
    env: &Environment,
    log: &Logger,
) -> Result<(), Exit> {
    if config.role != Role::Head {
        return Ok(());
    }

    let in_config: Vec<String> = config
        .agent
        .providers
        .iter()
        .filter(|(_, definition)| {
            definition
                .get("credential")
                .and_then(serde_json::Value::as_str)
                .is_some_and(|value| !value.trim().is_empty())
        })
        .map(|(name, _)| name.clone())
        .collect();
    let in_env: Vec<String> = env
        .keys()
        .filter(|name| looks_like_credential_var(name))
        .cloned()
        .collect();

    if in_config.is_empty() && in_env.is_empty() {
        return Ok(());
    }

    let mut detail = Vec::new();
    if !in_config.is_empty() {
        detail.push(format!(
            "credentials are set for {}",
            in_config
                .iter()
                .map(|name| format!("agent.providers.{name}.credential"))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    if !in_env.is_empty() {
        detail.push(format!("the environment sets {}", in_env.join(", ")));
    }
    log.error(
        &format!(
            "a head must not hold a provider credential: {}; move the provider definition to a \
             node, or set config.role to combined to run chat and sessions in one daemon",
            detail.join(" and ")
        ),
        &fields([]),
    );
    Err(Exit::Refused)
}

/// Keeps the usage window shown under the bot's name up to date.
///
/// A reconnect resets the presence, so the status is put back by the same call
/// that first set it rather than only at startup. The gate holds its answer
/// for `QUOTA_TTL_MS` and stops asking entirely once the window is spent, so
/// refreshing on that same interval adds no requests the daemon was not
/// already making. A window that cannot be read clears the status rather than
/// leaving a stale number under the bot's name.
/// Reads every provider's usage window on the same period presence does,
/// and keeps the last reading where a node's heartbeat can report it.
///
/// A heartbeat is answered at once, so it reports this copy rather than
/// waiting on a provider.
fn keep_usage(
    sources: &Arc<tokio::sync::Mutex<Vec<UsageSource<BoxedGateRead>>>>,
) -> Arc<std::sync::Mutex<Vec<crate::node::protocol::UsageWindow>>> {
    let kept = Arc::new(std::sync::Mutex::new(Vec::new()));
    let sources = Arc::clone(sources);
    let writing = Arc::clone(&kept);
    tokio::spawn(async move {
        loop {
            let rows = read_usage(&mut sources.lock().await, false).await;
            *writing.lock().expect("the usage lock") = rows
                .into_iter()
                .map(|(provider, quota)| crate::node::protocol::UsageWindow {
                    provider,
                    percentage: quota.as_ref().map(|quota| quota.percentage),
                    resets_at: quota.and_then(|quota| quota.resets_at),
                })
                .collect();
            tokio::time::sleep(std::time::Duration::from_millis(QUOTA_TTL_MS as u64)).await;
        }
    });
    kept
}

fn refresh_presence(
    sources: &Arc<tokio::sync::Mutex<Vec<UsageSource<BoxedGateRead>>>>,
    gateway: &Arc<Gateway>,
) {
    let status_sources = Arc::clone(sources);
    let status_gateway = Arc::clone(gateway);
    tokio::spawn(async move {
        loop {
            let rows = read_usage(&mut status_sources.lock().await, false).await;
            let windows: Vec<Window> = rows
                .into_iter()
                .filter_map(|(provider, quota)| {
                    let quota = quota?;
                    let relative = quota.resets_at.map(|at| when_relative_plain(at, now_ms()));
                    Some(Window {
                        provider,
                        quota,
                        relative,
                    })
                })
                .collect();
            if let Some(status) = usage_status(&windows) {
                status_gateway.set_status(Some(&status));
            } else {
                status_gateway.set_status(None);
            }
            tokio::time::sleep(std::time::Duration::from_millis(QUOTA_TTL_MS as u64)).await;
        }
    });
}

/// Collects cold sessions now, then every `retention.every`, off the async
/// workers. Each round reads the retention settings as the file says then,
/// so a change to any of them takes effect without a restart.
fn collect_cold_sessions(daemon: Arc<Daemon>, live: LiveConfig, log: Logger) {
    tokio::spawn(async move {
        loop {
            let swept = daemon.collect_cold().await;
            if swept.collected > 0 || !swept.kept.is_empty() {
                log.info(
                    "swept for cold sessions",
                    &fields([
                        ("collected", LogValue::from(swept.collected)),
                        ("freed_bytes", LogValue::from(swept.freed)),
                        ("kept", LogValue::from(swept.kept.len())),
                    ]),
                );
            }
            let every = crate::config::duration::parse_duration(&live.get().retention.every)
                .and_then(|ms| u64::try_from(ms).ok())
                .expect("validated as a length of time");
            tokio::time::sleep(std::time::Duration::from_millis(every)).await;
        }
    });
}

/// Works out what each session's egress broker is built from.
///
/// Under `egress.mode = proxy` every session's outbound is forced through a
/// broker the daemon runs here on the host, one per session, started when its
/// sandbox launches. Its allowlist is the provider, which a session cannot
/// work without, plus whatever the operator named. The provider host is read
/// from the model store the agent would reach it at.
///
/// Returns nothing when the mode asks for no broker, and an exit code when
/// one was asked for and could not be had. `receipts` is a store already
/// open, which is opened here when there is none.
async fn broker_template(
    config: &Config,
    log: &Logger,
    receipts: Option<Arc<ReceiptStore>>,
) -> Result<Option<BrokerTemplate>, Exit> {
    if config.sandbox.egress.mode != EgressMode::Proxy {
        return Ok(None);
    }
    let env = host_environment();
    let store = agent_directory(&env);
    let provider_host =
        configured_base_url(&config.agent, store.as_deref()).and_then(|(_, url)| host_of(&url));
    let mut allow: Vec<String> = provider_host
        .as_ref()
        .map(|host| vec![host.clone()])
        .unwrap_or_default();
    allow.extend(config.sandbox.egress.allow.iter().cloned());
    if allow.is_empty() {
        log.error(
            "egress.mode is proxy but no host is allowed: name the provider host or set egress.allow",
            &fields([]),
        );
        return Err(Exit::Refused);
    }
    let providers = provider_upstreams(&config.agent, store.as_deref());
    check_provider_names(&providers, config.sandbox.egress.allow_internal, log).await;
    log.info(
        "egress is brokered",
        &fields([
            ("allow", LogValue::from(allow.join(", "))),
            (
                "providers",
                LogValue::from(
                    providers
                        .iter()
                        .map(|provider| provider.prefix.as_str())
                        .collect::<Vec<_>>()
                        .join(", "),
                ),
            ),
        ]),
    );
    if providers.is_empty() {
        log.warn(
            "the model store does not say where the provider is, so the credential is given to the session",
            &fields([]),
        );
    } else {
        log.info(
            "provider credentials stay outside the sandbox",
            &fields([("providers", LogValue::from(providers.len()))]),
        );
    }
    Ok(Some(BrokerTemplate {
        allow,
        ports: config.sandbox.egress_ports.clone(),
        allow_internal: config.sandbox.egress.allow_internal,
        log: log.clone(),
        providers,
        credential_names: brokering_credential_names(&config.agent),
        receipts: receipts.or_else(|| open_receipts(&config.state_dir, log)),
        now: Arc::new(crate::log::now_ms),
        connect_timeout: std::time::Duration::from_millis(config.timeouts.provider_connect_ms),
    }))
}

/// The store each session's broker records its provider calls in.
///
/// A store that cannot be opened leaves calls unrecorded rather than stopping
/// the daemon, and says so: the record is for looking back, and the calls
/// themselves still work.
fn open_receipts(state_dir: &str, log: &Logger) -> Option<Arc<ReceiptStore>> {
    if let Err(error) = std::fs::create_dir_all(state_dir) {
        log.warn(
            "provider calls will not be recorded: the state directory could not be made",
            &fields([("detail", LogValue::from(error.to_string()))]),
        );
        return None;
    }
    let path = std::path::Path::new(state_dir).join(RECEIPTS_FILENAME);
    match ReceiptStore::open(&path) {
        Ok(store) => Some(Arc::new(store)),
        Err(error) => {
            log.warn(
                "provider calls will not be recorded: the receipt store could not be opened",
                &fields([
                    ("path", LogValue::from(path.display().to_string())),
                    ("detail", LogValue::from(error.to_string())),
                ]),
            );
            None
        }
    }
}

/// Runs a head: chat and placement, with no local sandbox or session runtime.
///
/// The head holds the gateway, the thread factory and the fleet placer. It
/// builds no sandbox, no broker and no session manager; every session is
/// placed on a node and driven over the link that admitted it.
#[expect(clippy::too_many_lines, reason = "the chat startup order is linear")]
async fn run_head(
    live: &LiveConfig,
    path: &str,
    env: &Environment,
    log: &Logger,
    lock: &mut DaemonLock,
    served_channel: &mut ChannelId,
) -> Exit {
    let config = live.get();
    if let Err(code) = check_no_provider_credentials(&config, env, log) {
        return code;
    }
    if let Err(code) = check_fleet_identity_files(&config, log) {
        return code;
    }
    let Some(chat) = config.chat.clone() else {
        log.error(
            "a head requires chat: add chat, or set config.role to combined",
            &fields([]),
        );
        return Exit::Refused;
    };

    let (connection, watching) = tokio::sync::watch::channel(true);
    let connection = Arc::new(connection);
    let (stopped_tx, stopped_rx) = tokio::sync::mpsc::unbounded_channel::<&'static str>();
    let (_restart_tx, restart_rx) = tokio::sync::mpsc::unbounded_channel::<()>();
    let pager = Arc::new(Pager::new(now_ms));
    let holder: Arc<std::sync::OnceLock<Arc<Head>>> = Arc::new(std::sync::OnceLock::new());

    let gateway = Gateway::new(
        chat.clone(),
        GatewayHandlers {
            on_message: {
                let holder = Arc::clone(&holder);
                Arc::new(move |raw, decision| {
                    let holder = Arc::clone(&holder);
                    tokio::spawn(async move {
                        if let Some(head) = holder.get() {
                            head.handle(raw, decision).await;
                        }
                    });
                })
            },
            on_command: {
                let holder = Arc::clone(&holder);
                Arc::new(
                    move |command: TranslatedCommand, ack: Arc<dyn Fn(&str) + Send + Sync>| {
                        let holder = Arc::clone(&holder);
                        tokio::spawn(async move {
                            let answer = match holder.get() {
                                Some(head) => {
                                    head.run_command(&SlashCommand {
                                        thread_id: command.thread_id.clone(),
                                        user_id: command.user_id.clone(),
                                        user_name: command.user_name.clone(),
                                        content: command.content.clone(),
                                    })
                                    .await
                                }
                                None => "the head is not ready".to_owned(),
                            };
                            ack(&answer);
                        });
                    },
                )
            },
            on_thread_closed: {
                let holder = Arc::clone(&holder);
                Arc::new(move |thread_id| {
                    let holder = Arc::clone(&holder);
                    tokio::spawn(async move {
                        if let Some(head) = holder.get() {
                            head.thread_closed(&thread_id).await;
                        }
                    });
                })
            },
            on_withdrawn: {
                let holder = Arc::clone(&holder);
                Arc::new(move |message_id, thread_id| {
                    let holder = Arc::clone(&holder);
                    tokio::spawn(async move {
                        if let Some(head) = holder.get() {
                            head.withdraw(&message_id, thread_id.as_deref()).await;
                        }
                    });
                })
            },
            on_connected: {
                let log = log.clone();
                let connection = Arc::clone(&connection);
                Arc::new(move || {
                    let _ = connection.send(true);
                    log.info("connected", &fields([]));
                })
            },
            on_disconnected: {
                let log = log.clone();
                let connection = Arc::clone(&connection);
                Arc::new(move || {
                    let _ = connection.send(false);
                    log.warn("disconnected; the head keeps its node links", &fields([]));
                })
            },
            on_gave_up: {
                let stopped = stopped_tx.clone();
                Arc::new(move || {
                    let _ = stopped.send("the chat connection gave up");
                })
            },
        },
        log.clone(),
        Arc::clone(&pager),
    );

    let http = match Gateway::http(&chat.token) {
        Ok(http) => http,
        Err(detail) => {
            log.error(
                "the head failed to start",
                &fields([("detail", LogValue::from(detail))]),
            );
            return Exit::Failed;
        }
    };
    let mut client = match serenity::client::ClientBuilder::new_with_http(http, Gateway::intents())
        .event_handler(GatewayHandler(Arc::clone(&gateway)))
        .await
    {
        Ok(client) => client,
        Err(error) => {
            if Gateway::login_is_permanent(&error) {
                log.error(
                    "the chat service rejected the bot token or the intents; set chat.token and enable the Message Content intent",
                    &fields([]),
                );
                return Exit::Refused;
            }
            log.error(
                "the head failed to start",
                &fields([("detail", LogValue::from(error.to_string()))]),
            );
            return Exit::Failed;
        }
    };
    let http = Arc::clone(&client.http);
    if let Some(refusal) = check_gateway_budget(
        &HttpGatewayFetch(Arc::clone(&http)),
        chat.identify_floor,
        log,
    )
    .await
    {
        return refuse_gateway_budget(&refusal, log);
    }
    let stopped_for_connection = stopped_tx.clone();
    let connection_log = log.clone();
    tokio::spawn(async move {
        if let Err(error) = client.start().await {
            connection_log.error(
                "the chat connection ended",
                &fields([("detail", LogValue::from(error.to_string()))]),
            );
            let _ = stopped_for_connection.send("the chat connection ended");
        }
    });
    let watchdog = Arc::clone(&gateway);
    tokio::spawn(async move {
        watchdog
            .watch_connection(
                std::time::Duration::from_millis(GIVE_UP_AFTER_MS),
                std::time::Duration::from_millis(GIVE_UP_POLL_MS),
            )
            .await;
    });
    if let Err(error) = gateway.wait_ready(READY_TIMEOUT_MS).await {
        log.error(
            &format!("{error}; the chat service did not answer"),
            &fields([]),
        );
        return Exit::Refused;
    }

    let budget = ChatBudget::new(&chat.request_budget);
    if let Ok(Channel::Guild(guild)) = served_channel.to_channel(&http).await
        && let Err(error) = register_commands(&http, guild.guild_id, log).await
    {
        log.warn(&error.to_string(), &fields([]));
        log.warn(
            "slash commands are unavailable; the ! commands still work",
            &fields([]),
        );
    }
    let factory = ChatThreadFactory::new(
        *served_channel,
        Arc::clone(&http),
        log.clone(),
        config.output.forward_tool_output,
        config.output.forward_thinking,
        watching,
        Arc::clone(&pager),
        budget.clone(),
    );
    let chat_threads: Arc<dyn ThreadFactory> = Arc::new(ChatThreads(Arc::new(factory)));
    let forge = config
        .forge
        .as_ref()
        .and_then(|forge| forge.trigger.as_ref().map(|trigger| (forge, trigger)));
    let issue_router = forge.map(|(forge, _)| {
        Arc::new(ByThread::new(
            Arc::clone(&chat_threads),
            Arc::new(IssueThreads {
                kind: forge.kind,
                api: crate::session::pr::api_for(forge),
                token: forge.token.clone(),
                log: log.clone(),
            }),
            forge::display(forge.kind),
            &forge::site_base(forge),
            std::path::Path::new(&config.state_dir).join(LINKS_FILENAME),
            log.clone(),
        ))
    });
    let threads = match &issue_router {
        Some(router) => Arc::clone(router) as Arc<dyn ThreadFactory>,
        None => chat_threads,
    };
    let responses = budget.responses();
    let (reply_in_channel, reply_with_file) = reply_callbacks(
        Some(&http),
        budget,
        *served_channel,
        &pager,
        live.clone(),
        log.clone(),
    );

    let mut registry = NodeRegistry::new(
        &config.state_dir,
        config.fleet.as_ref(),
        Box::new(crate::fleet::registry::disk::Disk),
        Arc::new(crate::fleet::registry::SystemClock),
        log.clone(),
    );
    registry.load();
    let registry = Arc::new(std::sync::Mutex::new(registry));
    // The configured model may be an alias or name its own provider, so it
    // is resolved here the way a combined daemon resolves it: the node is
    // sent a provider and model it can look up, not the raw config values.
    let (provider, model) = match configured_model(&config.agent) {
        Some(chosen) => (
            chosen
                .provider
                .unwrap_or_else(|| config.agent.provider.clone()),
            chosen.model,
        ),
        None => (config.agent.provider.clone(), String::new()),
    };
    let head_memory =
        match MemoryStore::open(std::path::Path::new(&config.state_dir).join(MEMORY_FILENAME)) {
            Ok(store) => Arc::new(store),
            Err(error) => {
                log.error(
                    "the fleet's memory store could not be opened",
                    &fields([("detail", LogValue::from(error.to_string()))]),
                );
                return Exit::Refused;
            }
        };
    let head = Arc::new(Head::new(HeadOptions {
        config: live.clone(),
        placer: Arc::new(Placer::new(config.fleet.as_ref())),
        dial: Arc::new(SshDial::new(&config.state_dir, log.clone())),
        threads,
        reply_in_channel,
        reply_with_file,
        registry: Arc::clone(&registry),
        provider,
        model,
        answer_timeout: START_ANSWER_TIMEOUT,
        redial_first: REDIAL_FIRST,
        link_timeout: LINK_TIMEOUT,
        heartbeat_every: HEARTBEAT_EVERY,
        memory: head_memory,
        command_timeout: COMMAND_ANSWER_TIMEOUT,
        log: log.clone(),
    }));
    head.resume();
    let _ = holder.set(Arc::clone(&head));
    let polled = Arc::new(std::sync::Mutex::new(PollCounters::default()));
    let _ = path;

    if config.web.is_some() {
        log.warn(
            "a head does not serve the web interface; remove web or run a combined daemon",
            &fields([]),
        );
    }
    if let (Some((forge, trigger)), Some(router)) = (forge, issue_router) {
        let answers: Answers = {
            let head = Arc::clone(&head);
            Arc::new(move |thread: &str| head.places(thread))
        };
        let handle: HandleHeard = {
            let head = Arc::clone(&head);
            Arc::new(move |message, decision| {
                let head = Arc::clone(&head);
                Box::pin(async move { head.handle(message, decision).await })
            })
        };
        listen_on_forge(
            forge,
            trigger,
            &config.state_dir,
            answers,
            handle,
            router,
            Arc::clone(&polled),
            log,
        )
        .await;
    }
    keep_head_counters(registry, responses, Arc::clone(&gateway), polled);

    log.info(
        "accepting messages",
        &fields([("channel", LogValue::from(chat.channel_id.as_str()))]),
    );
    let stopped = stop_request(stopped_rx, restart_rx).await;
    log.info(
        "shutting down",
        &fields([("reason", LogValue::from(stopped.reason()))]),
    );
    head.shutdown().await;
    lock.release();
    stopped.exit()
}

/// Everything between taking the lock and giving it back.
///
/// Wiring is linear and each piece names itself, so the length is the
/// startup order, not a tangle; splitting it would hide that order.
///
/// Takes the configuration as a shared handle, because a change to the file
/// replaces what is in it while the daemon is already running. The copy read
/// here is what startup committed to; the handle is what a later change to
/// the file reaches. What was committed to cannot be rewound: the connection
/// is already up, and a running session keeps what it was launched with.
/// What the next session launches under is replaced after each reload.
#[expect(clippy::too_many_lines)]
async fn run(
    live: &LiveConfig,
    deployment: &str,
    path: &str,
    env: &Environment,
    log: &Logger,
    lock: &mut DaemonLock,
    served_channel: &mut ChannelId,
) -> Exit {
    // What startup committed to. The handle beside it is what a later change
    // to the file reaches, and nothing here reads that: what is already
    // connected cannot be rewired underneath a live session.
    let config = live.get();
    let config = &config;

    // A head that holds a provider key would defeat the split even if every
    // session were placed on a node, so refuse before building the runtime
    // rather than keep the key in this process's memory and environment.
    if let Err(code) = check_no_provider_credentials(config, env, log) {
        return code;
    }

    // Asked before anything starts: without it the daemon runs but cannot
    // read a session's own files, which is a puzzle rather than a failure.
    if !paths::containment_is_enforced() {
        log.error(
            "this kernel does not support openat2, which is how a session's files are kept \
             inside its project; Linux 5.6 or newer is required",
            &fields([]),
        );
        return Exit::Refused;
    }

    if let Err(code) = check_house_rules(config, log) {
        return code;
    }

    if let Err(code) = check_fleet_identity_files(config, log) {
        return code;
    }

    if config.role == Role::Head {
        return run_head(live, path, env, log, lock, served_channel).await;
    }

    // A visitor's membership is checked through the bot in the served
    // channel. No chat means no bot and no channel, so a login here would
    // either be refused or, worse, let everybody through as the operator.
    if config.chat.is_none() && config.web.as_ref().is_some_and(|web| web.login.is_some()) {
        log.error(
            "web.login needs chat: set chat, or remove web.login",
            &fields([]),
        );
        return Exit::Refused;
    }

    let broker = match broker_template(config, log, None).await {
        Ok(broker) => broker,
        Err(code) => return code,
    };

    // The sandbox is checked before the chat service is touched, so a missing
    // image or an unenforceable guarantee fails immediately rather than after
    // a login round trip.
    let store = agent_directory(&host_environment());
    let built_in = built_in_models(&config.agent, store.as_deref());
    let storage = Arc::new(Plan::for_host(config));
    let sandbox = Arc::new(create_sandbox(
        config,
        log.clone(),
        broker,
        built_in,
        Arc::clone(&storage),
    ));
    let launch_settings = sandbox.settings();
    let report = match probe_sandbox(sandbox.as_ref(), config, log).await {
        Ok(report) => report,
        Err(error) => {
            log.error(&error.to_string(), &fields([]));
            return match error {
                StartError::Unavailable(_)
                | StartError::Refused(_)
                | StartError::ForeignSandbox(_) => Exit::Refused,
                StartError::EnforcementGap(_) => Exit::EnforcementGap,
            };
        }
    };

    // The connection signals readiness during connect, before the thread
    // factory and the daemon exist, so the handlers reach them through
    // holders rather than closing over bindings that are not initialised
    // yet.
    let sessions_holder: Arc<tokio::sync::Mutex<Option<Arc<Daemon>>>> =
        Arc::new(tokio::sync::Mutex::new(None));

    // Every thread's outbox follows this one flag, so a reconnect drains what
    // buffered while the gateway was down without the daemon having to keep a
    // register of which threads are live.
    let (connection, watching) = tokio::sync::watch::channel(true);
    let connection = Arc::new(connection);

    // How something inside says the run is over. A give-up must end the run
    // by unwinding, not by leaving the process where it stands: the shutdown
    // below is what stops the web server, ends the sessions, and frees the
    // sandboxes, and a process that vanishes skips all of it.
    let (stopped_tx, stopped_rx) = tokio::sync::mpsc::unbounded_channel::<&'static str>();

    // Where `!restart` starts the daemon again from, read now: once the file
    // is replaced, this process's own path names a file that is gone.
    let exe = std::env::current_exe();
    if let Err(error) = &exe {
        log.warn(
            "`!restart` is not offered: the daemon cannot tell which binary it runs",
            &fields([("detail", LogValue::from(error.to_string()))]),
        );
    }
    let (restart_tx, restart_rx) = tokio::sync::mpsc::unbounded_channel::<()>();

    // Where every paged card the daemon posts is remembered, so a click on
    // its buttons, which the gateway receives, finds its pages.
    let pager = Arc::new(Pager::new(now_ms));
    let gateway = config.chat.as_ref().map(|chat| {
        Gateway::new(
            chat.clone(),
            GatewayHandlers {
                on_message: {
                    let holder = Arc::clone(&sessions_holder);
                    Arc::new(move |raw, decision| {
                        let holder = Arc::clone(&holder);
                        tokio::spawn(async move {
                            let guard = holder.lock().await;
                            if let Some(daemon) = guard.as_ref() {
                                daemon.handle(raw, decision).await;
                            }
                        });
                    })
                },
                on_command: {
                    let holder = Arc::clone(&sessions_holder);
                    Arc::new(
                        move |command: TranslatedCommand, ack: Arc<dyn Fn(&str) + Send + Sync>| {
                            let holder = Arc::clone(&holder);
                            tokio::spawn(async move {
                                let answer = match guard_sessions(&holder).await {
                                    Some(daemon) => {
                                        daemon
                                            .run_command(&SlashCommand {
                                                thread_id: command.thread_id.clone(),
                                                user_id: command.user_id.clone(),
                                                user_name: command.user_name.clone(),
                                                content: command.content.clone(),
                                            })
                                            .await
                                    }
                                    None => "the daemon is not ready".to_owned(),
                                };
                                // The interaction was claimed before this ran, so
                                // the answer lands in a response that is already
                                // waiting for it however long the command took.
                                ack(&answer);
                            });
                        },
                    )
                },
                on_thread_closed: {
                    let holder = Arc::clone(&sessions_holder);
                    Arc::new(move |thread_id| {
                        let holder = Arc::clone(&holder);
                        tokio::spawn(async move {
                            if let Some(daemon) = guard_sessions(&holder).await {
                                daemon.thread_closed(&thread_id).await;
                            }
                        });
                    })
                },
                on_withdrawn: {
                    let holder = Arc::clone(&sessions_holder);
                    Arc::new(move |message_id, thread_id| {
                        let holder = Arc::clone(&holder);
                        tokio::spawn(async move {
                            if let Some(daemon) = guard_sessions(&holder).await {
                                daemon.withdraw(&message_id, thread_id.as_deref()).await;
                            }
                        });
                    })
                },
                on_connected: {
                    let log = log.clone();
                    let connection = Arc::clone(&connection);
                    Arc::new(move || {
                        let _ = connection.send(true);
                        log.info("connected", &fields([]));
                    })
                },
                on_disconnected: {
                    let log = log.clone();
                    let connection = Arc::clone(&connection);
                    Arc::new(move || {
                        let _ = connection.send(false);
                        log.warn(
                            "disconnected; sessions keep running and output is buffered",
                            &fields([]),
                        );
                    })
                },
                on_gave_up: {
                    let stopped = stopped_tx.clone();
                    Arc::new(move || {
                        // The gateway has already said what it waited through;
                        // what is left is ending the run by unwinding, so the
                        // shutdown below stops the web server, ends the
                        // sessions, and frees the sandboxes.
                        let _ = stopped.send("the chat connection gave up");
                    })
                },
            },
            log.clone(),
            Arc::clone(&pager),
        )
    });

    // Without chat there is no connection to hold open and no gateway to
    // watch. The sessions and any interface still start below, but nothing
    // listens on a channel and no token is needed.
    let (http, chat_budget, thread_factory) = if let Some(chat) = config.chat.as_ref() {
        let gateway = gateway.as_ref().expect("a gateway was built from chat");
        // A real serenity client owns the socket; the gateway is its handler.
        let http = match Gateway::http(&chat.token) {
            Ok(http) => http,
            Err(detail) => {
                log.error(
                    "the daemon failed to start",
                    &fields([("detail", LogValue::from(detail))]),
                );
                return Exit::Failed;
            }
        };
        let mut client = match serenity::client::ClientBuilder::new_with_http(
            http,
            Gateway::intents(),
        )
        .event_handler(GatewayHandler(Arc::clone(gateway)))
        .await
        {
            Ok(client) => client,
            Err(error) => {
                if Gateway::login_is_permanent(&error) {
                    log.error(
                        "the chat service rejected the bot token or the intents; set chat.token and enable the Message Content intent",
                        &fields([]),
                    );
                    return Exit::Refused;
                }
                log.error(
                    "the daemon failed to start",
                    &fields([("detail", LogValue::from(error.to_string()))]),
                );
                return Exit::Failed;
            }
        };
        let http = Arc::clone(&client.http);
        // Asked before the socket opens, so the budget is logged once while
        // the daemon can still act on it. A failed reading is a warning and
        // does not keep the library from connecting; a budget under the floor
        // is a refusal.
        if let Some(refusal) = check_gateway_budget(
            &HttpGatewayFetch(Arc::clone(&http)),
            chat.identify_floor,
            log,
        )
        .await
        {
            return refuse_gateway_budget(&refusal, log);
        }
        let stopped_for_connection = stopped_tx.clone();
        let connection_log = log.clone();
        tokio::spawn(async move {
            if let Err(error) = client.start().await {
                connection_log.error(
                    "the chat connection ended",
                    &fields([("detail", LogValue::from(error.to_string()))]),
                );
                let _ = stopped_for_connection.send("the chat connection ended");
            }
        });
        // Started beside the connection: the give-up is timed, and the
        // library works a drop silently, so nothing else would notice an
        // outage that lasts. The window is long enough for the library's own
        // retrying to have its chance, and shorter than a session left
        // running unattended is worth.
        let watchdog = Arc::clone(gateway);
        tokio::spawn(async move {
            watchdog
                .watch_connection(
                    std::time::Duration::from_millis(GIVE_UP_AFTER_MS),
                    std::time::Duration::from_millis(GIVE_UP_POLL_MS),
                )
                .await;
        });
        if let Err(error) = gateway.wait_ready(READY_TIMEOUT_MS).await {
            log.error(
                &format!("{error}; the chat service did not answer"),
                &fields([]),
            );
            return Exit::Refused;
        }
        let budget = ChatBudget::new(&chat.request_budget);
        let factory = ChatThreadFactory::new(
            *served_channel,
            Arc::clone(&http),
            log.clone(),
            config.output.forward_tool_output,
            config.output.forward_thinking,
            watching,
            Arc::clone(&pager),
            budget.clone(),
        );
        (Some(http), budget, Some(factory))
    } else {
        (
            None,
            ChatBudget::new(&crate::config::schema::RequestBudgetConfig::default()),
            None,
        )
    };
    // The interface, slash commands and replies post through the one client
    // when chat is connected. Without chat the client stays absent and every
    // path that would use it is left out below.

    // Only when somebody may ask for work there: otherwise the forge stays
    // where work is sent, and nothing about it is started.
    let issue_threads = config
        .forge
        .as_ref()
        .filter(|forge| forge.trigger.is_some() && config.role != Role::Node)
        .map(|forge| {
            Arc::new(IssueThreads {
                kind: forge.kind,
                api: crate::session::pr::api_for(forge),
                token: forge.token.clone(),
                log: log.clone(),
            })
        });

    let memory = Arc::new(
        MemoryStore::open(std::path::Path::new(&config.state_dir).join(MEMORY_FILENAME))
            .expect("the memory store opens"),
    );
    // A fleet remembers in one place, the head, so a node asks it rather
    // than keeping facts the other nodes would never see.
    let head_memory = (config.role == Role::Node).then(|| Arc::new(HeadMemory::default()));
    let node_name = (config.role == Role::Node).then(NodeName::default);
    let session_memory = head_memory.as_ref().map_or_else(
        || Memory::Local(Arc::clone(&memory)),
        |head| Memory::Head(Arc::clone(head)),
    );

    // Every provider this host can ask about, because somebody deciding what
    // to start wants to know which one has room.
    // Rebuilt when the file changes, so everything below reads them through
    // the lock rather than deciding once whether there are any.
    let sources = usage_sources(config);
    let sources = Arc::new(tokio::sync::Mutex::new(sources));
    if let Some(gateway) = &gateway {
        refresh_presence(&sources, gateway);
    }

    // The host's own environment, which is where the agent's store lives. Not
    // the environment the configuration was resolved from: that one names the
    // places a missing file is reported as having been looked in, so it is
    // what the watcher is handed instead.
    let host = host_environment();
    let store = agent_directory(&host);
    let read = read_store(store.as_deref(), config.agent.provider.as_str());
    if read.skipped > 0 {
        // Said once, at startup: the store is written by something other than
        // errand, and an operator can only fix what they are told about.
        log.warn(
            "the model store holds entries that are not models, and they were skipped",
            &fields([
                ("provider", LogValue::from(config.agent.provider.as_str())),
                ("skipped", LogValue::from(read.skipped)),
            ]),
        );
    }
    let models = read.models;

    let delegate = config.agent.delegate.clone();
    let delegate_base_url = delegate.as_ref().and_then(|delegate| {
        delegate
            .base_url
            .clone()
            .or_else(|| {
                model_by_id(&models, Some(&delegate.model)).and_then(|model| model.base_url.clone())
            })
            .or_else(|| {
                config.agent.model.as_deref().and_then(|model| {
                    model_by_id(&models, Some(model)).and_then(|m| m.base_url.clone())
                })
            })
    });
    if let Some(delegate) = &delegate
        && delegate_base_url.is_none()
    {
        log.warn(
            "delegation is configured but there is nowhere to send it",
            &fields([("model", LogValue::from(delegate.model.clone()))]),
        );
    }

    let (providers, switchable, outcomes) = discover(
        &config.agent,
        &serde_json::Map::new(),
        |_| true,
        store.as_deref(),
        &HttpFetch,
        provider_fetch_ms(&config.timeouts),
    )
    .await;
    report_discovery(log, &outcomes);
    let catalog = Catalog::new(providers, switchable, config.agent.aliases.clone());

    let describer = image_describer(&config.agent, store.as_deref(), HttpPost);
    if let Some(describer) = &describer {
        log.info(
            "images will be described for this model",
            &fields([
                (
                    "model",
                    LogValue::from(config.agent.model.clone().unwrap_or_default()),
                ),
                ("by", LogValue::from(describer.model.clone())),
            ]),
        );
    }

    // A request from the interface acts as an operator, which is the
    // authority that reaching a private listener already implies. An observer
    // gets none.
    let web_operates = config.web.as_ref().is_some_and(|web| !web.observer);
    let mut operator_ids = config
        .chat
        .as_ref()
        .map_or_else(Vec::new, |chat| chat.operator_user_ids.clone());
    if web_operates {
        operator_ids.push(WEB_ACTOR.to_owned());
    }

    let spent_accounts = SpentAccounts::default();
    let provider429 = crate::provider::usage::Provider429Counter::default();
    let unavailable: Option<Unavailable> = {
        let sources = Arc::clone(&sources);
        let spent_accounts = spent_accounts.clone();
        // Wrapping gates in Arc needs interior mutability per gate; the gates
        // are per provider and their caching is internal, so they are driven
        // through a mutex.
        Some(Arc::new(move |provider: &str| {
            if let Some(spent) = spent_accounts.is_spent(provider) {
                return Box::pin(async move { Some(spent) });
            }
            let sources = Arc::clone(&sources);
            let provider = provider.to_owned();
            Box::pin(async move { refusal(&mut sources.lock().await, &provider).await })
        }))
    };

    let chat_threads = thread_factory
        .map(|factory| Arc::new(ChatThreads(Arc::new(factory))) as Arc<dyn ThreadFactory>);
    // Work asked for on a forge runs in a chat thread like any other, and
    // the issue it came from is answered beside it. With no chat there is no
    // thread to post into, so no issue route is built either.
    let issue_router =
        chat_threads
            .as_ref()
            .zip(issue_threads.as_ref())
            .map(|(threads, issues)| {
                let forge = config.forge.as_ref().expect("the issues name their forge");
                Arc::new(ByThread::new(
                    Arc::clone(threads),
                    Arc::clone(issues),
                    forge::display(forge.kind),
                    &forge::site_base(forge),
                    std::path::Path::new(&config.state_dir).join(LINKS_FILENAME),
                    log.clone(),
                ))
            });
    let node_threads = (config.role == Role::Node).then(|| Arc::new(NodeThreads::new()));
    let threads: Arc<dyn ThreadFactory> = if let Some(node_threads) = &node_threads {
        Arc::clone(node_threads) as Arc<dyn ThreadFactory>
    } else {
        match &issue_router {
            Some(router) => Arc::clone(router) as Arc<dyn ThreadFactory>,
            None => match chat_threads {
                Some(ref threads) => Arc::clone(threads) as Arc<dyn ThreadFactory>,
                None => Arc::new(NoThreads) as Arc<dyn ThreadFactory>,
            },
        }
    };

    let (reply_in_channel, reply_with_file) = reply_callbacks(
        http.as_ref(),
        chat_budget.clone(),
        *served_channel,
        &pager,
        live.clone(),
        log.clone(),
    );
    // Cloned here rather than moved into this closure, because the
    // watcher below derives the catalog from the same values when the
    // file changes. The node daemon holds the same ask, so a head's
    // `!models refresh` reaches the providers through either role.
    let refresh_models: RefreshModels = {
        let store = store.clone();
        let catalog = catalog.clone();
        let live = live.clone();
        let log = log.clone();
        Arc::new(move || {
            let (live, store, log, catalog) =
                (live.clone(), store.clone(), log.clone(), catalog.clone());
            Box::pin(async move {
                let config = live.get();
                let before = catalog.models();
                let outcomes = rebuild_catalog(
                    &config.agent,
                    |_| true,
                    store.as_deref(),
                    &log,
                    &catalog,
                    provider_fetch_ms(&config.timeouts),
                )
                .await;
                provider_refreshes(&before, &catalog.models(), &outcomes)
            }) as Pin<Box<dyn Future<Output = Vec<ProviderRefresh>> + Send>>
        })
    };
    let daemon = Arc::new(Daemon::new(DaemonOptions {
        config: live.clone(),
        deployment: deployment.to_owned(),
        storage,
        sandbox,
        threads: Arc::clone(&threads),
        log: log.clone(),
        reply_in_channel,
        reply_with_file,
        memory: Some(session_memory),
        node_name: node_name.clone(),
        power_off: Some(Arc::new(|| {
            Box::pin(power_off()) as Pin<Box<dyn Future<Output = Option<String>> + Send>>
        })),
        describe_usage: {
            let sources = Arc::clone(&sources);
            Some(Arc::new(move |refresh: bool| {
                let sources = Arc::clone(&sources);
                Box::pin(async move {
                    let mut held = sources.lock().await;
                    let rows = read_usage(&mut held, refresh).await;
                    usage_card(&rows)
                })
            }))
        },
        describe_images: describer.map(|describer| {
            let describer = Arc::new(describer);
            Arc::new(move |images: Vec<AgentImage>, question: String| {
                let describer = Arc::clone(&describer);
                Box::pin(async move {
                    describer
                        .describe(images, &question)
                        .await
                        .map_err(|error| error.to_string())
                }) as Pin<Box<dyn Future<Output = Result<String, String>> + Send>>
            }) as DescribeImages
        }),
        draw_image: Some(Arc::new(|endpoint: ImageEndpoint, prompt: String| {
            Box::pin(async move {
                draw(&endpoint, &prompt, &HttpImagePost)
                    .await
                    .map_err(|error| error.to_string())
            }) as Pin<Box<dyn Future<Output = Result<Drawn, String>> + Send>>
        }) as DrawImage),
        speak_text: Some(Arc::new(
            |endpoint: SpeechEndpoint,
             text: String,
             voice: Option<String>,
             language: Option<String>| {
                Box::pin(async move {
                    speak(
                        &endpoint,
                        &text,
                        voice.as_deref(),
                        language.as_deref(),
                        &HttpSpeechPost,
                    )
                    .await
                    .map_err(|error| error.to_string())
                }) as Pin<Box<dyn Future<Output = Result<Spoken, String>> + Send>>
            },
        ) as SpeakText),
        fetch_linked: Some(Arc::new(|link: String| {
            Box::pin(crate::provider::music::fetch_song(link))
                as Pin<Box<dyn Future<Output = Result<Vec<u8>, String>> + Send>>
        }) as FetchLinked),
        public_url: config.web.as_ref().and_then(|web| web.public_url.clone()),
        operator_ids: Some(operator_ids),
        catalog: catalog.clone(),
        refresh_models: Some(refresh_models.clone()),
        delegate_base_url,
        unavailable,
        spent_accounts,
        provider429: provider429.clone(),
        restart: exe.as_ref().ok().map(|exe| {
            Restarter::new(
                exe.clone(),
                Arc::new(move || {
                    let _ = restart_tx.send(());
                }),
            )
        }),
        chat_budget: Arc::new(chat_budget.clone()),
    }));
    *sessions_holder.lock().await = Some(Arc::clone(&daemon));

    let kage_providers = report.kage_providers.clone();
    if let Err(error) = daemon.start(Some(report)).await {
        log.error(&error.to_string(), &fields([]));
        return match error {
            StartError::ForeignSandbox(_) | StartError::Refused(_) => Exit::Refused,
            StartError::Unavailable(_) | StartError::EnforcementGap(_) => Exit::Failed,
        };
    }
    collect_cold_sessions(Arc::clone(&daemon), live.clone(), log.clone());
    let node_server = if let Some(node_threads) = &node_threads {
        let ops: Arc<dyn SessionOps> = Arc::new(SessionManagerOps::new(
            daemon.sessions(),
            Arc::clone(node_threads),
            log.clone(),
        ));
        let node_daemon = Arc::new(NodeDaemon::new(NodeDaemonOptions {
            node: std::env::var("HOSTNAME").unwrap_or_else(|_| "node".to_owned()),
            ops: Arc::clone(&ops),
            limits: Limits {
                max_concurrent_turns: config.limits.max_concurrent_turns,
                max_live_sessions: config.limits.max_live_sessions,
                max_queue_length: config.limits.max_queue_length,
            },
            provider429: provider429.clone(),
            admission: Arc::new(Admission::from_config(config)),
            catalog: catalog.clone(),
            usage: keep_usage(&sources),
            refresh_models: Some(refresh_models),
            memory: head_memory.clone(),
            name: node_name.clone().unwrap_or_default(),
            host_command: Some({
                let daemon = Arc::clone(&daemon);
                Arc::new(move |message: crate::node::protocol::Message| {
                    let daemon = Arc::clone(&daemon);
                    Box::pin(async move {
                        daemon
                            .answer_for_head(IncomingMessage {
                                id: message.id,
                                author_id: message.author_id,
                                channel_id: String::new(),
                                author_name: message.author_name,
                                content: message.content,
                                attachments: Vec::new(),
                                from_interface: false,
                            })
                            .await
                    })
                        as crate::node::daemon::BoxFuture<'static, crate::node::protocol::Relayed>
                })
            }),
            log: log.clone(),
        }));
        let listener = match socket::listen(&config.state_dir, log) {
            Ok(listener) => listener,
            Err(error) => {
                log.error(&error, &fields([]));
                return Exit::Refused;
            }
        };
        log.info(
            "the node listens for one head",
            &fields([(
                "socket",
                LogValue::from(node_server::served_path(&config.state_dir)),
            )]),
        );
        Some(tokio::spawn(node_server::serve(
            listener,
            node_daemon,
            ops,
            log.clone(),
        )))
    } else {
        None
    };
    if let Some(forge) = config.forge.as_ref() {
        if forge.kind == crate::config::schema::ForgeKind::Github && forge.app.is_none() {
            log.warn(
                "sessions hold the daemon's own GitHub token, since forge.app is not set. An App \
                 narrows what a session holds to one installation for an hour at a time",
                &fields([]),
            );
        }
        if let (Some(router), Some(trigger)) = (&issue_router, &forge.trigger) {
            let answers: Answers = {
                let daemon = Arc::clone(&daemon);
                Arc::new(move |thread: &str| {
                    let sessions = daemon.sessions();
                    sessions.for_thread(thread).is_some() || sessions.can_resume(thread)
                })
            };
            let handle: HandleHeard = {
                let daemon = Arc::clone(&daemon);
                Arc::new(move |message, decision| {
                    let daemon = Arc::clone(&daemon);
                    Box::pin(async move { daemon.handle(message, decision).await })
                })
            };
            listen_on_forge(
                forge,
                trigger,
                &config.state_dir,
                answers,
                handle,
                Arc::clone(router),
                Arc::default(),
                log,
            )
            .await;
        }
    }

    // Registered after startup, so a bot invited without the commands scope
    // reports that clearly instead of failing before it can serve anything.
    // With no chat there is no channel to ask and no commands to register.
    let guild_id =
        match &http {
            Some(http) => served_channel
                .to_channel(http)
                .await
                .ok()
                .and_then(|channel| match channel {
                    Channel::Guild(guild) => Some(guild.guild_id),
                    _ => None,
                }),
            None => None,
        };
    if let (Some(http), Some(guild_id)) = (http.as_ref(), guild_id) {
        daemon.set_guild(guild_id.get().to_string());
        match register_commands(http, guild_id, log).await {
            Ok(()) => {}
            Err(error) => {
                log.warn(&error.to_string(), &fields([]));
                log.warn(
                    "slash commands are unavailable; the ! commands still work",
                    &fields([]),
                );
            }
        }
    }

    // Started after the daemon is accepting, so the interface never lists a
    // session the daemon is not yet ready to act on.
    let mut web: Option<Arc<WebServer>> = None;
    if let Some(web_config) = config.web.clone() {
        // Resolved lazily per name, so a mention reads as the person it names.
        let memory_for_names = Arc::clone(&memory);
        let names: NameLookup =
            Arc::new(move |id| memory_for_names.display_name(id).ok().flatten());
        let logins = match (web_config.login.as_ref(), http.as_ref()) {
            (Some(login), Some(http)) => {
                let base = web_config
                    .public_url
                    .clone()
                    .unwrap_or_else(|| format!("http://{}:{}", web_config.host, web_config.port));
                Some(Logins::new(
                    login,
                    &base,
                    Arc::new(DiscordApi::new(login, Arc::clone(http))),
                    live.clone(),
                    Arc::new(now_ms),
                ))
            }
            _ => None,
        };
        let has_login = logins.is_some();
        let web_server = WebServer::new(
            web_config,
            daemon.sessions(),
            crate::web::server::BUILT_INTERFACE,
            log.clone(),
            guild_id.map(|guild| guild.get().to_string()),
            Some(names),
            logins,
            Some(channel_commands(&daemon)),
        );
        match web_server.start().await {
            Ok(()) => {
                if has_login {
                    log.info(
                        "ACCESS: anyone who can reach the interface may read it; changing \
                         anything takes a Discord login and acts as that account",
                        &fields([]),
                    );
                } else {
                    log.info(
                        "ACCESS: anyone who can reach the interface acts with operator authority",
                        &fields([]),
                    );
                }
                log.info(
                    "  the agent's sandbox is unaffected by this; the interface is not sandboxed",
                    &fields([]),
                );
                if web_server.observer() {
                    log.info(
                        "  the interface is an observer and cannot change anything",
                        &fields([]),
                    );
                }
                web = Some(web_server);
            }
            Err(error) => {
                log.error(&error.to_string(), &fields([]));
                log.warn("continuing without the web interface", &fields([]));
            }
        }
    }

    if let Some(chat) = &config.chat {
        log.info(
            "accepting messages",
            &fields([("channel", LogValue::from(chat.channel_id.as_str()))]),
        );
    } else {
        log.info("serving without a chat gateway", &fields([]));
    }

    auto_refresh(live.clone(), catalog.clone(), store.clone(), log.clone());
    {
        let daemon = Arc::clone(&daemon);
        tokio::spawn(async move { daemon.after_restart().await });
    }

    // Started once the daemon is serving, so a change to the file is applied
    // to a daemon that is already answering. A session already running keeps
    // what it was launched with, and the next one launches under the new
    // file: its sandbox section, its broker routes, the store's models, and
    // where each provider's usage window is read are rebuilt here. What startup connected or probed is not rewound, and
    // a change to it is said rather than left to look applied.
    //
    // The catalog is derived from the file as well, so it is derived again
    // after a change. Without that, an edited `models` list would be in force
    // and `!model` would still list the one from before, which looks exactly
    // like the reload not working.
    let after: AfterReload = {
        let live = live.clone();
        let log = log.clone();
        let started = config.clone();
        Arc::new(move || {
            let (live, store, log, catalog, started, launch_settings, sources) = (
                live.clone(),
                store.clone(),
                log.clone(),
                catalog.clone(),
                started.clone(),
                launch_settings.clone(),
                Arc::clone(&sources),
            );
            Box::pin(async move {
                let config = live.get();
                // Built before the lock is taken, since a reading in progress
                // holds it for as long as its provider takes to answer.
                let usage = usage_sources(&config);
                *sources.lock().await = usage;
                for setting in fixed_until_restart(&started, &config) {
                    log.warn(
                        "a setting used by startup components changed, and those components keep \
                         their original settings until the daemon restarts",
                        &fields([("setting", LogValue::from(setting))]),
                    );
                }
                reload_launch_settings(&config, &launch_settings, store.as_deref(), &log).await;
                // What each provider answered is already in the log, from the
                // reporting inside the one place the catalog is built.
                rebuild_catalog(
                    &config.agent,
                    |_| true,
                    store.as_deref(),
                    &log,
                    &catalog,
                    provider_fetch_ms(&config.timeouts),
                )
                .await;
            }) as Pin<Box<dyn Future<Output = ()> + Send>>
        }) as AfterReload
    };
    watch(
        live.clone(),
        path.to_owned(),
        env.clone(),
        kage_providers,
        log.clone(),
        POLL,
        after,
    );

    let stopped = stop_request(stopped_rx, restart_rx).await;

    log.info(
        "shutting down",
        &fields([("reason", LogValue::from(stopped.reason()))]),
    );
    if let Some(gateway) = &gateway {
        gateway.log_identify_count();
    }
    if let Some(web) = &web {
        web.stop();
    }
    if let Some(task) = node_server {
        task.abort();
    }
    daemon.shutdown().await;
    lock.release();
    match (&stopped, &exe) {
        (Stopped::Restart, Ok(exe)) => exec_self(exe, log),
        _ => stopped.exit(),
    }
}

/// Replaces this process with the binary at `exe`, run with the arguments
/// this one was.
///
/// Returns only when that fails, which is said loudly: the daemon has
/// already shut down, so nothing is serving until somebody starts it.
fn exec_self(exe: &std::path::Path, log: &Logger) -> Exit {
    use std::os::unix::process::CommandExt;
    let shown = LogValue::from(exe.display().to_string());
    log.info("restarting", &fields([("binary", shown.clone())]));
    let error = std::process::Command::new(exe)
        .args(std::env::args_os().skip(1))
        .exec();
    log.error(
        "the daemon could not start itself again, and nothing is serving",
        &fields([
            ("binary", shown),
            ("detail", LogValue::from(error.to_string())),
        ]),
    );
    Exit::Failed
}

/// Runs what the interface's home page sends as a command the way a slash
/// command typed at the channel runs, so asking for a picture there draws
/// it into the channel instead of starting a session to answer it.
fn channel_commands(daemon: &Arc<Daemon>) -> crate::web::server::ChannelCommand {
    let daemon = Arc::clone(daemon);
    Arc::new(move |user_id, user_name, content| {
        let daemon = Arc::clone(&daemon);
        Box::pin(async move {
            daemon
                .run_command(&SlashCommand {
                    thread_id: None,
                    user_id,
                    user_name,
                    content,
                })
                .await
        })
    })
}

/// Hands the gateway to the chat library, which holds handlers behind an Arc
/// of its own.
struct GatewayHandler(Arc<Gateway>);

#[serenity::async_trait]
impl SerenityEventHandler for GatewayHandler {
    async fn message(&self, ctx: Context, message: serenity::model::channel::Message) {
        self.0.message(ctx, message).await;
    }

    async fn interaction_create(&self, ctx: Context, interaction: Interaction) {
        self.0.interaction_create(ctx, interaction).await;
    }

    async fn message_delete(
        &self,
        ctx: Context,
        channel_id: ChannelId,
        deleted_message_id: serenity::model::id::MessageId,
        guild_id: Option<serenity::model::id::GuildId>,
    ) {
        self.0
            .message_delete(ctx, channel_id, deleted_message_id, guild_id)
            .await;
    }

    async fn thread_update(
        &self,
        ctx: Context,
        old: Option<serenity::model::channel::GuildChannel>,
        new: serenity::model::channel::GuildChannel,
    ) {
        self.0.thread_update(ctx, old, new).await;
    }

    async fn thread_delete(
        &self,
        ctx: Context,
        thread: serenity::model::channel::PartialGuildChannel,
        full: Option<serenity::model::channel::GuildChannel>,
    ) {
        self.0.thread_delete(ctx, thread, full).await;
    }

    async fn shard_stage_update(
        &self,
        ctx: Context,
        event: serenity::gateway::ShardStageUpdateEvent,
    ) {
        self.0.shard_stage_update(ctx, event).await;
    }

    async fn ready(&self, ctx: Context, ready: serenity::model::gateway::Ready) {
        self.0.ready(ctx, ready).await;
    }
}

/// The chat library's thread factory, as the session manager's interface.
struct ChatThreads(Arc<ChatThreadFactory>);

impl ThreadFactory for ChatThreads {
    fn create(
        self: Arc<Self>,
        message: IncomingMessage,
        name: String,
    ) -> Pin<Box<dyn Future<Output = Result<CreatedThread, String>> + Send>> {
        let starter = reply_to(&message);
        let factory = Arc::clone(&self.0);
        Box::pin(async move {
            let starter = starter
                .ok_or_else(|| "the message has no id a thread could be started from".to_owned())?;
            let (id, thread) = factory.create(starter, &name).await?;
            Ok(CreatedThread {
                id,
                view: Arc::new(thread) as Arc<dyn SessionView>,
            })
        })
    }

    /// Discord gives a thread started from a message that message's id.
    fn id_for(&self, message: &IncomingMessage) -> Option<String> {
        reply_to(message).map(|id| id.get().to_string())
    }

    fn open(
        self: Arc<Self>,
        name: String,
        opener: String,
    ) -> Pin<Box<dyn Future<Output = Result<CreatedThread, String>> + Send>> {
        let factory = Arc::clone(&self.0);
        Box::pin(async move {
            let (id, thread) = factory.open(&name, &opener).await?;
            Ok(CreatedThread {
                id,
                view: Arc::new(thread) as Arc<dyn SessionView>,
            })
        })
    }

    fn port_for(self: Arc<Self>, thread_id: String) -> FoundView {
        let factory = Arc::clone(&self.0);
        Box::pin(async move {
            let id = thread_id.parse().ok()?;
            factory
                .port_for(id)
                .await
                .map(|thread| Arc::new(thread) as Arc<dyn SessionView>)
        })
    }
}

/// A thread factory for a daemon that serves no chat channel.
///
/// No session can be created without a thread to show it in, so this refuses
/// rather than starting an agent nobody could see or stop.
struct NoThreads;

impl ThreadFactory for NoThreads {
    fn create(
        self: Arc<Self>,
        _message: IncomingMessage,
        _name: String,
    ) -> Pin<Box<dyn Future<Output = Result<CreatedThread, String>> + Send>> {
        Box::pin(async { Err("no chat channel is configured".to_owned()) })
    }

    fn open(
        self: Arc<Self>,
        _name: String,
        _opener: String,
    ) -> Pin<Box<dyn Future<Output = Result<CreatedThread, String>> + Send>> {
        Box::pin(async { Err("no chat channel is configured".to_owned()) })
    }

    fn port_for(self: Arc<Self>, _thread_id: String) -> FoundView {
        Box::pin(async { None })
    }
}

/// Reads the daemon's sessions behind the holder, for the gateway callbacks.
async fn guard_sessions(holder: &tokio::sync::Mutex<Option<Arc<Daemon>>>) -> Option<Arc<Daemon>> {
    holder.lock().await.clone()
}

/// The environment the process runs with, as the daemon reads it.
fn host_environment() -> Environment {
    std::env::vars().collect::<BTreeMap<_, _>>()
}

/// What a reply says when there is no chat gateway to post it to.
const NO_CHAT_REPLY: &str =
    "no chat gateway is configured; replies go to the web view and forge threads";

/// Builds the daemon's two reply callbacks around the bot client, when there
/// is one.
///
/// Without chat there is no client to post through. The callbacks then say so
/// in the log, where an operator can see why nothing was posted, and touch no
/// network. The web view and the forge threads remain the places answers go.
fn reply_callbacks(
    http: Option<&Arc<serenity::http::Http>>,
    budget: ChatBudget,
    served: ChannelId,
    pager: &Arc<Pager>,
    live: LiveConfig,
    log: Logger,
) -> (ReplyInChannel, ReplyWithFile) {
    let Some(http) = http else {
        let for_text = log.clone();
        let for_file = log.clone();
        return (
            Arc::new(move |_: IncomingMessage, _: Answer| {
                let log = for_text.clone();
                Box::pin(async move {
                    log.warn(NO_CHAT_REPLY, &fields([]));
                })
            }),
            Arc::new(
                move |_: IncomingMessage, _: String, _: Vec<u8>, _: String| {
                    let log = for_file.clone();
                    Box::pin(async move {
                        log.warn(NO_CHAT_REPLY, &fields([]));
                        false
                    })
                },
            ),
        );
    };

    let http_for_text = Arc::clone(http);
    let http_for_file = Arc::clone(http);
    let live_for_text = live.clone();
    let live_for_file = live;
    let log_for_text = log.clone();
    let log_for_file = log;
    let budget_for_text = budget.clone();
    let budget_for_file = budget;
    let pager = Arc::clone(pager);
    (
        Arc::new(move |message: IncomingMessage, answer: Answer| {
            let http = Arc::clone(&http_for_text);
            let live = live_for_text.clone();
            let log = log_for_text.clone();
            let pager = Arc::clone(&pager);
            let budget = budget_for_text.clone();
            Box::pin(async move {
                // Asked on an issue, but answered in the channel: the
                // issue hears a session's turns, not the daemon turning
                // work away, which is for whoever runs it.
                let answer = match issue_of(&message.channel_id) {
                    Some((repository, number)) => {
                        let name = live
                            .get()
                            .forge
                            .map_or("the forge", |forge| forge::display(forge.kind));
                        let asked = format!(
                            "{} asked on {name}, on {repository}#{number}",
                            message.author_name.as_deref().unwrap_or("somebody")
                        );
                        match answer {
                            Answer::Text(text) => Answer::Text(format!("{asked}, and {text}")),
                            Answer::Card(card) => Answer::Card(Card {
                                description: format!("{asked}\n\n{}", card.description),
                                ..card
                            }),
                        }
                    }
                    None => answer,
                };
                // Read from the configuration in force, so that a
                // credential rotated in the file is scrubbed from the
                // next thing said in the channel.
                let secrets = secret_values(&live.get());
                let reply = Reply {
                    http: &http,
                    log: &log,
                    secrets: &secrets,
                    pager: &pager,
                    budget: &budget,
                    served,
                };
                reply_in_channel(&reply, &message, answer).await;
            })
        }),
        Arc::new(
            move |message: IncomingMessage, name: String, bytes: Vec<u8>, caption: String| {
                let http = Arc::clone(&http_for_file);
                let live = live_for_file.clone();
                let log = log_for_file.clone();
                let budget = budget_for_file.clone();
                Box::pin(async move {
                    let secrets = secret_values(&live.get());
                    send_file_in_channel(
                        &http,
                        &log,
                        &secrets,
                        &budget,
                        served,
                        &message,
                        PostedFile {
                            name: &name,
                            bytes,
                            caption: &caption,
                        },
                    )
                    .await
                })
            },
        ),
    )
}

/// Where an answer belongs: the thread it was asked in, or the served channel.
///
/// A message from somewhere with no channel of its own, the interface among
/// them, names none, and the served channel is the only place left.
fn answer_in(asked_in: &str, served: ChannelId) -> ChannelId {
    asked_in
        .parse::<u64>()
        .ok()
        .filter(|id| *id != 0)
        .map_or(served, ChannelId::new)
}

/// What a reply to the channel is sent with.
#[derive(Clone, Copy)]
struct Reply<'a> {
    http: &'a serenity::http::Http,
    log: &'a Logger,
    secrets: &'a [String],
    pager: &'a Pager,
    budget: &'a ChatBudget,
    served: ChannelId,
}

/// Says the refusal where it was asked, redacted, in pieces the service
/// takes.
///
/// Where it was asked means the thread, when it was asked in one. Answering
/// in the channel instead put `!usage` and "this session has ended" in front
/// of everybody except the person who asked, in a place where neither made
/// any sense. The served channel is only the fallback, for a message from
/// somewhere that has no channel of its own.
///
/// Every step here used to fail into silence, so an answer the daemon had
/// already worked out simply never arrived and nothing said why. A reply
/// that cannot be delivered is worth a line: it is the difference between a
/// command that did nothing and one that was never heard.
///
/// Every write here, including the thread a long answer is moved into, goes
/// through `budget`. The one read of the starter message is a fetch, not a
/// send, so it spends no token.
async fn reply_in_channel(reply_with: &Reply<'_>, message: &IncomingMessage, answer: Answer) {
    let Reply {
        http,
        secrets,
        served,
        ..
    } = *reply_with;
    let channel_id = answer_in(&message.channel_id, served);
    let key = channel_id.get().to_string();
    // A thread cannot hang a thread off itself, so a long answer is only
    // moved out of the way when the answer is going to the channel.
    let may_open_thread = channel_id == served;
    // A notice the daemon posts of its own accord answers no message, and has
    // no id to fetch.
    let starter = match reply_to(message) {
        Some(id) => channel_id.message(http, id).await.ok(),
        None => None,
    };

    match answer {
        // A card is one message, never split and never moved into a thread of
        // its own: it is written to be read at a glance, and its body is
        // checked against the service's limit before it is drawn.
        Answer::Card(card) => {
            send_card_reply(reply_with, channel_id, &key, secrets, starter, card).await;
        }
        Answer::Text(text) => {
            let chunks = split_message(&redact_text(&text, secrets), MESSAGE_LIMIT);
            if chunks.is_empty() {
                return;
            }
            send_text_reply(
                reply_with,
                channel_id,
                &key,
                chunks,
                starter,
                may_open_thread,
            )
            .await;
        }
    }
}

/// Whether the chat budget still admits sends on `key`, saying why when it
/// does not. Every reply path checks this before it spends a token, so a full
/// route stops a card, a file and a text reply alike.
fn reply_allowed(budget: &ChatBudget, key: &str, log: &Logger) -> bool {
    let Some(refusal) = budget.refusal(key) else {
        return true;
    };
    log.warn(
        "a reply was refused by the chat request budget",
        &fields([("detail", LogValue::from(refusal.to_string()))]),
    );
    false
}

/// Posts a card reply through the budget, with paged cards remembered so
/// their buttons turn it.
async fn send_card_reply(
    reply_with: &Reply<'_>,
    channel_id: ChannelId,
    key: &str,
    secrets: &[String],
    starter: Option<serenity::model::channel::Message>,
    card: Card,
) {
    let Reply {
        http,
        budget,
        log,
        pager,
        ..
    } = *reply_with;
    if !reply_allowed(budget, key, log) {
        return;
    }
    let description = redact_text(&card.description, secrets);
    let redacted_pages = card
        .pages
        .iter()
        .map(|page| CardPage {
            description: redact_text(&page.description, secrets),
            ..page.clone()
        })
        .collect();
    let shown = Card {
        description,
        pages: redacted_pages,
        ..card
    };
    let mut reply = card_message(&shown);
    if let Some(starter) = starter {
        reply = reply.reference_message(&starter);
    }
    let sent = budget
        .call(key, BudgetClass::Post, async {
            channel_id.send_message(http, reply).await
        })
        .await;
    if let Ok(sent) = sent {
        pager.hold(sent.id.get(), &shown);
    }
}

/// Posts the pieces of a text reply through the budget, in the channel or in
/// a new thread when the answer is too long for the channel.
async fn send_text_reply(
    reply_with: &Reply<'_>,
    channel_id: ChannelId,
    key: &str,
    chunks: Vec<String>,
    starter: Option<serenity::model::channel::Message>,
    may_open_thread: bool,
) {
    let Reply {
        http, budget, log, ..
    } = *reply_with;
    if !reply_allowed(budget, key, log) {
        return;
    }
    let said = |error: serenity::Error| {
        log.warn(
            "the reply could not be sent",
            &fields([("detail", LogValue::from(error.to_string()))]),
        );
    };
    let Some(starter) = starter else {
        for chunk in chunks {
            let _ = budget
                .call(key, BudgetClass::Post, async {
                    channel_id.send_message(http, plain(&chunk)).await
                })
                .await
                .map_err(said);
        }
        return;
    };

    if chunks.len() == 1 {
        let reply = plain(&chunks[0]).reference_message(&starter);
        let _ = budget
            .call(key, BudgetClass::Post, async {
                channel_id.send_message(http, reply).await
            })
            .await
            .map_err(said);
        return;
    }

    if !may_open_thread {
        for chunk in chunks {
            let _ = budget
                .call(key, BudgetClass::Post, async {
                    channel_id.send_message(http, plain(&chunk)).await
                })
                .await
                .map_err(said);
        }
        return;
    }

    let thread = budget
        .call(key, BudgetClass::Post, async {
            channel_id
                .create_thread_from_message(
                    http,
                    starter.id,
                    serenity::builder::CreateThread::new("answer"),
                )
                .await
        })
        .await;
    let Ok(thread) = thread.map_err(said) else {
        return;
    };
    let thread_key = thread.id.get().to_string();
    for chunk in chunks {
        let _ = budget
            .call(&thread_key, BudgetClass::Post, async {
                thread.send_message(http, plain(&chunk)).await
            })
            .await
            .map_err(said);
    }
}

/// A file on its way to the channel: what to call it, its bytes, and the
/// caption it is posted with.
struct PostedFile<'a> {
    name: &'a str,
    bytes: Vec<u8>,
    caption: &'a str,
}

/// What a posted file says, addressed to whoever asked for it.
///
/// The mention is the difference between a picture that belongs to somebody
/// and one that appeared in a shared channel for no stated reason.
///
/// An account from somewhere other than the chat service is written as its
/// bare login, the way every other message here writes one: a channel cannot
/// mention `github:alice`, and the mention syntax around it would render as
/// literal text.
///
/// A caption opening with a block quote starts on a line of its own, since a
/// quote marker renders only at the start of one.
fn addressed(author_id: &str, caption: &str) -> String {
    let gap = if caption.starts_with('>') { "\n" } else { " " };
    match crate::issues::thread::prefixes()
        .iter()
        .find_map(|prefix| author_id.strip_prefix(prefix))
    {
        Some(login) => format!("{login}{gap}{caption}"),
        None => format!("<@{author_id}>{gap}{caption}"),
    }
}

/// The message a posted file is a reply to, when there is one.
///
/// A message typed at the channel has an id the service knows. One that
/// arrived some other way, as a slash command has, names no message to reply
/// to, and is addressed to the person instead without being a reply.
fn reply_to(message: &IncomingMessage) -> Option<serenity::model::id::MessageId> {
    message
        .id
        .parse::<u64>()
        .ok()
        .filter(|id| *id != 0)
        .map(serenity::model::id::MessageId::new)
}

/// Posts a file into the channel it was asked for, with its caption.
///
/// A picture is an upload rather than a link: the channel shows it, and
/// nobody has to follow anything. The caption is redacted the same way a
/// reply is, so a credential cannot ride out on it.
///
/// It is addressed to whoever asked and hung off their message. A picture
/// posted bare in a shared channel is a thing that happened to nobody: the
/// person who asked it for has no way to tell it is theirs, and nobody else
/// can see what it answers. A message with no id to hang off, as a slash
/// command typed at the channel has, is still addressed to them and simply
/// not a reply.
///
/// The upload goes through `budget`; the fetch of its starter message is a
/// read and spends no token.
async fn send_file_in_channel(
    http: &serenity::http::Http,
    log: &Logger,
    secrets: &[String],
    budget: &ChatBudget,
    served: ChannelId,
    message: &IncomingMessage,
    file: PostedFile<'_>,
) -> bool {
    let PostedFile {
        name,
        bytes,
        caption,
    } = file;
    let channel_id = answer_in(&message.channel_id, served);
    // The bytes cannot be scrubbed as the caption is, so a file holding a
    // secret is held back whole and the person who asked is told.
    let refused = contains_secret(&bytes, secrets);
    let caption = if refused {
        log.warn(
            "a file held a secret and was not posted",
            &fields([("bytes", LogValue::from(bytes.len()))]),
        );
        addressed(
            &message.author_id,
            "the file was not posted, because it holds a secret that is not to be posted",
        )
    } else {
        addressed(&message.author_id, &redact_text(caption, secrets))
    };
    let starter = match reply_to(message) {
        Some(id) => channel_id.message(http, id).await.ok(),
        None => None,
    };
    let mut posted = plain(&caption);
    if !refused {
        posted = posted.files(vec![serenity::builder::CreateAttachment::bytes(
            bytes, name,
        )]);
    }
    if let Some(starter) = starter {
        posted = posted.reference_message(&starter);
    }
    let key = channel_id.get().to_string();
    if !reply_allowed(budget, &key, log) {
        return false;
    }
    let sent = budget
        .call(&key, BudgetClass::Post, async {
            channel_id.send_message(http, posted).await
        })
        .await;
    if let Err(error) = &sent {
        log.warn(
            "the file could not be sent",
            &fields([("detail", LogValue::from(error.to_string()))]),
        );
    }
    !refused && sent.is_ok()
}

/// Why the run ended, which is also the exit it earns.
///
/// A signal is the daemon having done its job. The chat connection ending
/// for good is a failure while running, not a refusal, so it leaves by the
/// code a service is free to restart: the sessions are already shut down
/// and the sandboxes freed, so a restart starts clean.
#[derive(Debug)]
enum Stopped {
    /// A signal asked the daemon to stop.
    Signal,
    /// Something inside gave up; the string says what, for the log.
    GaveUp(&'static str),
    /// An operator asked for a restart into the binary on disk.
    Restart,
}

impl Stopped {
    /// What the shutdown log names as the reason.
    fn reason(&self) -> &'static str {
        match self {
            Stopped::Signal => "signal",
            Stopped::GaveUp(reason) => reason,
            Stopped::Restart => "restart for maintenance",
        }
    }

    /// The exit code the run earns.
    fn exit(self) -> Exit {
        match self {
            Stopped::Signal | Stopped::Restart => Exit::Served,
            Stopped::GaveUp(_) => Exit::Failed,
        }
    }
}

/// Waits for the daemon to be told to stop: by a signal, or from inside.
async fn stop_request(
    mut stopped: tokio::sync::mpsc::UnboundedReceiver<&'static str>,
    mut restart: tokio::sync::mpsc::UnboundedReceiver<()>,
) -> Stopped {
    use tokio::signal::unix::{SignalKind, signal};
    let mut sigterm = signal(SignalKind::terminate()).expect("SIGTERM is supported");
    tokio::select! {
        _ = tokio::signal::ctrl_c() => Stopped::Signal,
        _ = sigterm.recv() => Stopped::Signal,
        Some(()) = restart.recv() => Stopped::Restart,
        reason = stopped.recv() => {
            // Every sender sits in a handler of the connection, and the
            // connection lives as long as the run; a gone channel still
            // means the connection is over.
            Stopped::GaveUp(reason.unwrap_or("the chat connection ended"))
        }
    }
}

#[cfg(test)]
mod live_tests;
#[cfg(test)]
mod tests;
