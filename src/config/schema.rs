//! The shape of the daemon's configuration, and its documented defaults.
//!
//! Every optional field on disk is a required field here, filled from
//! [`defaults`], so nothing downstream reasons about absence.
//!
//! This grows with the daemon. A field is added when something reads it, not
//! in anticipation of something that might.

use std::collections::{BTreeMap, BTreeSet};

use serde::Serialize;
use serde_json::Map;

/// Which part of a deployment this daemon runs as.
///
/// A head holds chat and routes sessions to nodes; a node runs sessions and
/// holds the provider credentials. The two roles split the credentials so no
/// host holds both chat and provider keys. A file that names no role keeps
/// the single-daemon shape it always had.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    /// Runs sessions and, when chat is configured, the gateway, in one
    /// daemon. It is the default, so existing files that name no role keep
    /// working.
    #[default]
    Combined,
    /// Holds chat and dispatches sessions to nodes.
    Head,
    /// Runs sessions without ever seeing chat.
    Node,
}

impl std::fmt::Display for Role {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Role::Combined => write!(f, "combined"),
            Role::Head => write!(f, "head"),
            Role::Node => write!(f, "node"),
        }
    }
}

/// Which sandbox confines a session's agent. There is no unsandboxed option.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum SandboxBackend {
    /// Rootless podman containers.
    Podman,
    /// The Landlock and seccomp sandbox, with no container overhead.
    Bailey,
    /// Unprivileged Incus system containers.
    Incus,
}

impl std::fmt::Display for SandboxBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SandboxBackend::Podman => write!(f, "podman"),
            SandboxBackend::Bailey => write!(f, "bailey"),
            SandboxBackend::Incus => write!(f, "incus"),
        }
    }
}

/// How much network a session gets. `none` disables it entirely.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum NetworkMode {
    /// Outbound on the configured ports.
    Restricted,
    /// No network at all.
    None,
}

/// How outbound is bounded for a session that has a network.
///
/// `open` is the port-only rule the bailey backend has always applied: a
/// session may reach any host on an allowed port. `proxy` forces every
/// connection through a broker the daemon runs outside the sandbox, which
/// permits only an allowlist of hosts and injects the provider credential
/// itself, so the key never enters the sandbox.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum EgressMode {
    /// Port-only outbound.
    Open,
    /// Everything through the daemon's broker.
    Proxy,
}

/// What a session may reach outbound, and how that is enforced.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EgressConfig {
    /// Whether egress is port-only or forced through the broker.
    pub mode: EgressMode,
    /// Hosts the broker permits, on top of the provider. A leading `*.`
    /// matches subdomains, and a lone `*` admits any host. A host not named
    /// here is refused, and a thread's owner can grant it with `!grant`.
    pub allow: Vec<String>,
    /// Whether the broker may dial an address on the host's own network.
    ///
    /// Only an address written as a literal: a name that resolves somewhere
    /// internal stays refused, since what it points at is not the operator's
    /// to decide.
    pub allow_internal: bool,
}

/// The daemon's own pacing limits for the chat sends it starts.
///
/// The three amounts are configured defaults, chosen below the chat service's
/// published request rate rather than taken from that external claim. The
/// refusal threshold is likewise a configured default, set low enough to leave
/// room before any limit the service may impose.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RequestBudgetConfig {
    /// Sustained sends per second once the budget is running.
    pub rate: f64,
    /// Sends the bucket may release at once from full.
    pub burst: f64,
    /// Sends per second allowed while sessions start, before the sustained
    /// rate applies.
    ///
    /// Must be at least one start a day, 1/86400.
    pub start_rate: f64,
    /// How many 401, 403 or 429 responses on one route in ten minutes are
    /// enough to stop sending there. Sending stops at 80 percent of this
    /// configured count. The default of 200 is deliberately conservative,
    /// not a claim about a limit the service publishes.
    pub invalid_request_threshold: usize,
}

impl Default for RequestBudgetConfig {
    fn default() -> Self {
        Self {
            rate: defaults::CHAT_REQUEST_BUDGET_RATE,
            burst: defaults::CHAT_REQUEST_BUDGET_BURST,
            start_rate: defaults::CHAT_REQUEST_BUDGET_START_RATE,
            invalid_request_threshold: defaults::INVALID_REQUEST_THRESHOLD,
        }
    }
}

/// Chat connection and who may drive the bot, or none when this daemon serves
/// no chat channel and starts no gateway.
///
/// The whole section is optional. When it is present, token, channelId and
/// allowedUserIds are all required, since a partial gateway cannot be
/// started. Without it, answers go to the web view and forge threads.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatConfig {
    /// Bot token. Secret. Never enters a sandbox. At least 8 bytes, so it can
    /// be scrubbed from what is posted.
    pub token: String,
    /// The single channel the daemon serves. Everything else is ignored.
    pub channel_id: String,
    /// Accounts permitted to drive sessions. Must not be empty.
    pub allowed_user_ids: Vec<String>,
    /// Accounts refused before anything else is considered.
    pub blocked_user_ids: Vec<String>,
    /// Accounts that may control any session, not only their own.
    pub operator_user_ids: Vec<String>,
    /// Require a message to mention the bot before it starts a session.
    pub start_on_mention: bool,
    /// How the daemon paces the chat sends it starts.
    pub request_budget: RequestBudgetConfig,
    /// How many session starts must remain for the daemon to start. Zero
    /// turns the refusal off. The default of 5 is a configured choice, not a
    /// claim about a limit the chat service publishes.
    pub identify_floor: u64,
}

/// A cheaper model the session's model may ask about one artefact.
///
/// Absent means no delegation at all: the session's own model does everything.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DelegateConfig {
    /// The model asked. Must be one the provider serves under the same key.
    pub model: String,
    /// How many delegations one turn may make before the rest stay at home.
    pub per_turn: u32,
    /// How long one delegation may take before it is abandoned.
    pub deadline_ms: u64,
    /// Where the provider is reached, when the model store does not say.
    pub base_url: Option<String>,
}

/// One kage plugin handed to every session.
///
/// The file is copied into the agent's own plugin directory at launch, where
/// the sandbox mounts it, and its capabilities are granted in the
/// configuration written for the agent. Capabilities are the operator's
/// grant and are never guessed: a plugin left without the ones it needs
/// disables itself at load.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginConfig {
    /// Host path of the plugin file. Must be an absolute path to a `.lua` file.
    pub path: String,
    /// Capabilities granted to the plugin, by kage's capability names.
    pub capabilities: Vec<String>,
}

/// Which model the agent talks to, and the credential it reaches it with.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentConfig {
    /// Provider id a session starts on, such as `anthropic` or `zai-coding-cn`.
    ///
    /// Only where `model` does not name one of its own, which is the more
    /// specific thing to have written and settles it instead.
    pub provider: String,
    /// Model pattern or id. Omitted to use the provider's default.
    ///
    /// May name its provider as `provider/id`, may carry a thinking level as
    /// `id:max`, and may be a short name from `aliases`. A leading segment is
    /// only read as a provider when it is one this configuration defines, so
    /// a model id holding a slash of its own stays whole.
    pub model: Option<String>,
    /// Model an image is shown to when the working model cannot see one.
    pub vision_model: Option<String>,
    /// Model `!gen-image` draws with, or none.
    ///
    /// Named as `!model` names them: an alias, `provider/id`, or a bare model
    /// id, with the effort to use as a level on the end, as `image:max`. The
    /// level stays on the model, because it is part of the name the images
    /// endpoint is asked for. It is the standing effort: one asked for on the
    /// command, as `--effort <level>` or a level on a model named there,
    /// replaces it for that picture. A name nothing lists is refused when the
    /// command is used, not here.
    ///
    /// The command calls the provider's own `POST /images/generations` with
    /// this model and the prompt, and posts what comes back as an upload. The
    /// provider is the one that lists the model, so its `baseUrl` is where the
    /// request goes, and a name two providers list is refused rather than
    /// guessed at. The provider a session runs on is preferred when it lists
    /// the name too. A provider with no `baseUrl` cannot draw.
    pub image_gen: Option<String>,
    /// Model `!gen-speech` reads aloud with, or none.
    ///
    /// Named as `!model` names them: an alias, `provider/id`, or a bare model
    /// id. It takes no effort level, because the speech tiers are model names
    /// on the server. A name nothing lists is refused when the command is
    /// used, not here.
    pub speech_gen: Option<String>,
    /// A cheaper model to ask about one artefact, or none.
    pub delegate: Option<DelegateConfig>,
    /// File of standing instructions given to every session, or none.
    pub rules_path: Option<String>,
    /// Every provider, the one a session starts on included.
    ///
    /// A provider is named with lowercase letters, digits and dashes, which is
    /// all kage accepts in a provider id. One marked `extension: true` may be
    /// named anything, since errand never writes it into kage's configuration.
    ///
    /// Each entry carries the credential errand reaches that provider with,
    /// optionally the `credentialName` the agent reads it from, and whatever
    /// else locates it: `baseUrl`, `kind`, `models`. A `kind` of `openai` or
    /// `anthropic` says which wire protocol a provider kage does not already
    /// know speaks, in kage's own words; omitted means `openai`. A provider
    /// kage knows needs no `kind`, since its name already says it. Endpoints reach the
    /// agent's own configuration translated, because that schema belongs to
    /// the agent; the credential never enters it, traveling in the
    /// environment instead. Under `egress.mode = proxy`, a provider the
    /// broker routes, unless marked `broker: false`,
    /// is given to the session as a stand-in, `errand-session-` and 64 hex
    /// digits, minted for that session alone and honoured only by its broker
    /// until the session stops. It authenticates the session to its broker,
    /// which puts the real credential on; it is worth nothing to the
    /// provider, and the session's reported text is scrubbed of it. An
    /// entry of `models` naming a model the host's store already defines for
    /// that provider lends its name and context to the declaration, so the
    /// agent can address it.
    ///
    /// `discover` asks the provider which models it serves, at startup, after
    /// a change to this file, and on `!models refresh`, under its `baseUrl`.
    /// `true` reads the usual
    /// `/models` listing. An object moves it: `path`, `list` for where the
    /// array sits, `fields` naming where `id`, `name`, `contextWindow`, and
    /// `maxTokens` sit in an entry, `defaults` for fields every model
    /// found carries, and `everyMs` for how often in milliseconds to ask the
    /// provider again without being told (a minute at the shortest). A
    /// provider that cannot be asked keeps what it listed last. An entry of
    /// `models` naming a model found overrides the
    /// fields it names and keeps the rest.
    ///
    /// `usage` says how to read what is left of the provider's usage window,
    /// for `!usage`, the bot's status, and refusing a session the window
    /// cannot serve: `"zai"` for z.ai's quota endpoint, `"gateway"` for
    /// `/usage` under the `baseUrl`, or an object with `path`, `auth`
    /// (`bearer` or `raw`), `percent` and `percentIs` (`used` or `left`), and
    /// `resets` and `resetsAs` (`iso`, `ms`, or `s`). Several windows go under
    /// `windows`, the one to show first: a missing or stale one gives way to
    /// the next, and a spent one outranks them all. A path may pick a list
    /// entry by a field, as `windows[id=5h].usedPercent`. `spentRefuses:
    /// false` is for a plan that bills past a spent window to a credit
    /// balance: the window still shows, but no longer refuses a session. A
    /// provider without `usage` is not metered, whatever it is called.
    ///
    /// A `defaultThinkingLevel` on a provider says how hard its models think
    /// when nobody says, and one on an entry of `models` says it for that
    /// model alone. Naming a model the host's store already lists says it for
    /// that model without listing it twice.
    ///
    /// A provider kage does not know may set kage's switches for it, each
    /// `true` or `false`: `toolUse` for an endpoint that takes tool
    /// definitions, `thinking` for one that keeps thinking blocks across
    /// turns, `caching` for one that caches prompts, and `inputIncludesCache`
    /// for one that counts cached tokens inside its input. An entry of
    /// `models` may name `interleaved`, the field an `openai` kind model
    /// reads its reasoning back from during a tool loop
    /// (`reasoning_content` or `reasoning_details`), and `cost`, its prices
    /// in dollars per million tokens as `input`, `output`, and optionally
    /// `cacheRead` and `cacheWrite`. A value kage could not read is refused.
    ///
    /// An `images` object on one provider, naming a `model`, gives sessions
    /// kage's `generate_image` tool through it, for an endpoint that answers
    /// `POST /images/generations`. A provider the agent already reaches for
    /// chat lends the tool its endpoint and key. One kage does not know that
    /// lists no models is an images endpoint of its own, written for the tool
    /// alone so its image models are never offered as chat models, and it
    /// needs a `baseUrl`. An `editModel` beside the `model` also gives
    /// sessions kage's `edit_image` tool on the same endpoint, which answers
    /// `POST /images/edits` with that model.
    ///
    /// A `speech` object on one provider, naming a `model` and an optional
    /// `voice`, gives sessions kage's `generate_speech` tool, for an endpoint
    /// that answers `POST /audio/speech`. The three shapes are the same as
    /// for `images`: a provider the agent already reaches for chat lends the
    /// tool its endpoint and key, and one kage does not know that lists no
    /// models is a speech endpoint of its own and needs a `baseUrl`. The
    /// `voice` is the one asked for when the agent names none. It needs a
    /// kage newer than 0.5.1.
    ///
    /// A `music` object on one provider, naming a `model`, gives sessions
    /// kage's `generate_music` tool, for an endpoint that answers
    /// `POST /music/generations`, in the same three shapes. It needs a kage
    /// newer than 0.5.1.
    ///
    /// On a brokered provider, `placement` (`bearer`, `x-api-key`, or
    /// `header:<name>`) says which header its key travels in, following an
    /// explicit `kind` when left out, and `capabilities`, a list of `method`
    /// and `path` or `"*"`, says which calls the key may make. A custom name
    /// must be a valid header name and must not be one the broker uses for its
    /// own, such as `authorization` or a hop-by-hop header. A list only warns
    /// until `strictCapabilities` is `true`; the sandboxing page describes
    /// both. A key that reads as a misspelling of one of these is refused.
    /// Any other key errand does not read is ignored.
    ///
    /// A provider entry may instead be marked `extension: true`, which means
    /// a kage plugin registers it. Errand writes nothing for it into the
    /// agent's configuration and does not broker it: the plugin holds the
    /// endpoint, and a signing plugin needs the real credential, so that
    /// travels whole in the environment under `credentialName`. Its `models`
    /// are read only so a session can list and switch to them.
    pub providers: Map<String, serde_json::Value>,
    /// Kage plugins handed to every session.
    pub plugins: Vec<PluginConfig>,
    /// Short names for models, so a session is started without spelling one.
    pub aliases: BTreeMap<String, String>,
    /// Models to start a session on instead, in order, when the provider it
    /// would start on has spent its usage window. Named as `!model` names
    /// them, aliases included. The first whose provider has room is used; a
    /// session is turned away only when every one is spent too.
    pub fallback: Vec<String>,
    /// Commands the agent may not run, whatever else is permitted.
    ///
    /// Sessions run with every tool allowed, since the chat cannot serve a
    /// prompt the agent waits on and a permission ask nobody sees is a
    /// session that stalls. This is what stands in for that prompt: glob
    /// patterns matched against the command line, the same patterns kage's
    /// own rules use. A match is refused by the agent itself and the reason
    /// reaches the thread, so a refusal is visible rather than silent.
    ///
    /// Patterns are checked against the whole command line, so `rm -rf *`
    /// covers the form that is actually typed. To refuse one tool outright
    /// whatever it is asked to do, use `deniedTools`.
    pub deny: Vec<String>,
    /// Tools the agent may not call at all.
    ///
    /// Named by the tool kage calls it, such as `shell` or `write`. Refused
    /// whatever their input carries, which is the blunt end: `deny` refuses
    /// particular commands, this refuses a whole capability.
    pub denied_tools: Vec<String>,
    /// How many times a transient provider failure is retried before the
    /// agent gives up on it.
    ///
    /// Written into the agent's `[loop]` table as `max_provider_retries`.
    pub max_provider_retries: u32,
}

impl AgentConfig {
    /// Whether a provider is registered by an extension rather than described
    /// here, and so needs no credential and is left out of what errand writes.
    pub fn is_extension_provider(&self, provider: &str) -> bool {
        self.providers
            .get(provider)
            .and_then(|definition| definition.get("extension"))
            .and_then(serde_json::Value::as_bool)
            == Some(true)
    }

    /// Whether a provider's credential is swapped for a broker's nonce.
    ///
    /// One marked `broker: false` is not: its key crosses whole. One a plugin
    /// registers is not either, by default, since a signing plugin needs the
    /// real credential and cannot sign with a nonce; `broker: true` puts it
    /// back on the broker for a plugin that reads the nonce and does not
    /// sign. Everything else is brokered when the broker can route it.
    pub fn is_brokered(&self, provider: &str) -> bool {
        definition_is_brokered(self.providers.get(provider))
    }

    /// What one provider is reached with, or nothing when it is not defined.
    pub fn credential_of(&self, provider: &str) -> Option<&str> {
        self.providers
            .get(provider)?
            .get("credential")?
            .as_str()
            .filter(|credential| !credential.trim().is_empty())
    }

    /// The `baseUrl` a provider's own API is reached at, when it names one
    /// that is not blank.
    pub fn base_url_of(&self, provider: &str) -> Option<&str> {
        self.providers
            .get(provider)
            .and_then(|definition| definition.get("baseUrl"))
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|url| !url.is_empty())
    }

    /// The variable each provider's key is read from, by provider name.
    ///
    /// A provider the operator names a variable for is read from that one.
    /// One that names none is read from a variable errand picks, since kage
    /// never takes a key from its own configuration file: it reads it from
    /// the environment, and registers no provider whose variable is unset.
    /// Only a provider that has a key gets a variable.
    ///
    /// Picked names carry a prefix errand owns, so they cannot be shadowed
    /// by a variable meant for something else, and are kept apart from each
    /// other: two provider ids that differ only in characters a variable
    /// cannot hold get different variables rather than sharing one.
    pub fn credential_vars(&self) -> BTreeMap<String, String> {
        let named: BTreeMap<&String, &str> = self
            .providers
            .iter()
            .filter_map(|(provider, fields)| {
                Some((provider, fields.get("credentialName")?.as_str()?.trim()))
            })
            .filter(|(_, name)| !name.is_empty())
            .collect();
        let mut taken: BTreeSet<String> = named.values().map(|name| (*name).to_owned()).collect();
        let mut vars = BTreeMap::new();
        for provider in self.providers.keys() {
            if let Some(name) = named.get(provider) {
                vars.insert(provider.clone(), (*name).to_owned());
                continue;
            }
            if self.credential_of(provider).is_none() {
                continue;
            }
            let stem = credential_var_stem(provider);
            let mut var = format!("{CREDENTIAL_VAR_PREFIX}{stem}");
            for attempt in 2.. {
                if taken.insert(var.clone()) {
                    break;
                }
                var = format!("{CREDENTIAL_VAR_PREFIX}{stem}_{attempt}");
            }
            vars.insert(provider.clone(), var);
        }
        vars
    }

    /// What the provider a session starts on is reached with.
    pub fn credential(&self) -> &str {
        self.credential_of(&self.provider).unwrap_or_default()
    }
}

/// Marks a variable errand picked for itself, so it cannot collide with one
/// the operator named for something else.
pub(crate) const CREDENTIAL_VAR_PREFIX: &str = "ERRAND_PROVIDER_";

/// A provider id as the tail of a variable name.
///
/// Every character a variable name cannot hold becomes an underscore, and
/// the whole is uppercased so the name reads as one.
fn credential_var_stem(provider: &str) -> String {
    let mut stem = provider
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() {
                character.to_ascii_uppercase()
            } else {
                '_'
            }
        })
        .collect::<String>();
    if stem.is_empty() {
        stem.push('_');
    }
    stem.push_str("_API_KEY");
    stem
}

/// Whether a provider with this definition is brokered, as
/// [`AgentConfig::is_brokered`] describes. A provider with no definition is.
pub fn definition_is_brokered(definition: Option<&serde_json::Value>) -> bool {
    match definition.and_then(|definition| definition.get("broker")) {
        Some(serde_json::Value::Bool(says)) => *says,
        _ => {
            definition
                .and_then(|definition| definition.get("extension"))
                .and_then(serde_json::Value::as_bool)
                != Some(true)
        }
    }
}

/// Which forge the daemon works with. One at a time: everything a forge
/// drives, from where notifications are read to where a pull request is
/// opened, belongs to the one configured forge.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ForgeKind {
    /// GitHub, which is always github.com.
    Github,
    /// A Forgejo or Gitea instance, at the address `url` names.
    Forgejo,
}

impl std::fmt::Display for ForgeKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ForgeKind::Github => write!(f, "github"),
            ForgeKind::Forgejo => write!(f, "forgejo"),
        }
    }
}

/// The forge identity a session works with, when one is configured.
///
/// A session with no forge configuration still runs, and simply has no
/// credential to reach a repository with.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ForgeConfig {
    /// Which forge this is. GitHub unless `type` says otherwise, so the
    /// section reads the same as the `github` spelling it replaces.
    #[serde(rename = "type")]
    pub kind: ForgeKind,
    /// The instance's address, such as `https://forge.example.com`. Forgejo
    /// is the only forge configured by one: GitHub is always github.com, and
    /// naming a `url` there is refused.
    pub url: Option<String>,
    /// The daemon's token, which it reads notifications, composes pull
    /// requests and pushes with. A session holds it too unless `app` is set,
    /// which only GitHub has. Secret, and at least 8 bytes, so it can be
    /// scrubbed from what is posted.
    pub token: String,
    /// Name commits are authored with.
    pub user_name: String,
    /// Email commits are authored with.
    pub user_email: String,
    /// Who may start a session from the forge, by mentioning the bot's
    /// account on an issue or pull request or assigning one to it. Absent
    /// means the forge is only where work is sent, never where it is asked
    /// for.
    pub trigger: Option<ForgeTrigger>,
    /// A GitHub App each session's credential is minted from, so a session
    /// holds a short-lived installation token in place of `token`. `appId`
    /// and `installationId` name the App and its installation,
    /// `privateKeyPath` is the absolute path of the App's private key as
    /// GitHub gave it, read again at every mint, `permissions` maps a
    /// permission to `read` or `write` for each token to ask for, and
    /// `repositories` names the repositories each token covers. Left out,
    /// either of the last two asks for everything the installation was
    /// granted. GitHub only, since Forgejo has no App mechanism to mint
    /// from: naming one there is refused. Absent means a session holds
    /// `token` itself.
    pub app: Option<ForgeAppConfig>,
}

/// Who may ask for work from the forge.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ForgeTrigger {
    /// The forge logins whose mentions and assignments start a session, and
    /// whose comments continue one. Nobody else is heard: on a public
    /// repository anyone can comment, and every session runs code.
    pub allowed_users: Vec<String>,
    /// The repositories listened to, as `owner/repo`, or `owner/*` for every
    /// one an account or organisation holds. Absent means wherever the bot is
    /// mentioned or assigned.
    pub repositories: Vec<String>,
    /// Whether a mention of the bot starts a session. On unless `on` leaves
    /// `mention` out.
    pub on_mention: bool,
    /// Whether assigning an issue or pull request to the bot starts one. On
    /// unless `on` leaves `assign` out.
    pub on_assign: bool,
}

/// The GitHub App a session's credential is minted from.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ForgeAppConfig {
    /// The App's id.
    pub app_id: u64,
    /// The installation tokens are minted for.
    pub installation_id: u64,
    /// The absolute path of the App's private key, as GitHub
    /// gave it.
    pub private_key_path: String,
    /// What each token may do, by permission, as `read` or
    /// `write`. Empty asks for everything the installation was granted.
    pub permissions: BTreeMap<String, String>,
    /// The repositories each token covers, by name without
    /// their owner. Empty covers every repository of the installation.
    pub repositories: Vec<String>,
}

/// Paths granted to a session on top of what the daemon already grants.
///
/// Additive only. Every path is absolute, since a relative one in a policy
/// means nothing.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PolicyExtraConfig {
    /// Directories or files a session may read.
    pub read: Vec<String>,
    /// Directories or files a session may write.
    pub write: Vec<String>,
    /// Directories a session may execute from.
    pub execute: Vec<String>,
}

/// How the Incus backend starts a session's system container.
///
/// Inert under any other backend.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct IncusConfig {
    /// The Incus project instances and images live in.
    pub project: String,
    /// The image alias a session starts from when no golden is set.
    pub image: String,
    /// A stopped instance to copy for each session, or none to create from
    /// the image each time.
    pub golden: Option<String>,
    /// The size of a session's root filesystem, in size syntax such as
    /// `20g`.
    pub root_size: String,
    /// The uid the agent runs as inside the guest.
    pub guest_uid: u32,
}

impl Default for IncusConfig {
    fn default() -> Self {
        Self {
            project: defaults::INCUS_PROJECT.to_owned(),
            image: defaults::INCUS_IMAGE.to_owned(),
            golden: None,
            root_size: defaults::INCUS_ROOT_SIZE.to_owned(),
            guest_uid: defaults::INCUS_GUEST_UID,
        }
    }
}

/// What a session may consume, and what the backend enforces.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SandboxConfig {
    /// Which backend confines sessions.
    pub backend: SandboxBackend,
    /// Refuse to start when the backend cannot enforce every configured
    /// guarantee on this host, rather than reporting the gap and continuing.
    pub require_full_enforcement: bool,
    /// Network exposure granted to a session.
    pub network: NetworkMode,
    /// Ports a session may open outbound, when the network is not `none`.
    pub egress_ports: Vec<u16>,
    /// What a session may reach outbound, and whether it is brokered.
    pub egress: EgressConfig,
    /// Container image the podman backend runs. Inert under bailey and
    /// incus.
    pub image: String,
    /// How the Incus backend starts a session. Inert under the others.
    pub incus: IncusConfig,
    /// Memory ceiling per session, in size syntax such as `4g`.
    pub memory: String,
    /// CPU ceiling per session, in cores.
    pub cpus: f64,
    /// Process count ceiling per session.
    pub pids: u32,
    /// Largest single file a session may write, in size syntax.
    pub file_max: String,
    /// Size of a session's private `/tmp`, in size syntax such as `512m`.
    ///
    /// Backed by memory, so it is charged against `memory` when used, not
    /// against the host disk. The backend's small default starves a build
    /// that unpacks or compiles under `/tmp`, which is most of them.
    pub tmp_size: String,
    /// Size of a session's private `/dev/shm`, in size syntax.
    pub shm_size: String,
    /// Put a session's `/tmp` on disk instead of the memory-backed tmpfs, so
    /// a build's scratch is bounded by `disk` rather than by `memory`.
    ///
    /// The backend binds a directory under `/state` at `/tmp`, which still
    /// masks the host's `/tmp` as the tmpfs did, so the whole of `/tmp` is on
    /// disk, not only what honours `TMPDIR`. Replaces the tmpfs, so `tmpSize`
    /// has no effect while this is on. The directory is emptied at every
    /// launch, so a continued session starts on a clean `/tmp`.
    pub disk_tmp: bool,
    /// How much a session may add to its project and state together.
    ///
    /// Measured rather than enforced, because no backend caps what a process
    /// tree writes in aggregate without root. Passing it ends the session.
    pub disk: String,
    /// How often a session's disk use is measured, in milliseconds.
    pub disk_check_ms: u64,
    /// How long a sandbox may take to stop before it is killed.
    pub grace_period_ms: u64,
    /// Hide the host's network identity from a session, when it has a network.
    pub hide_host_address: bool,
    /// Paths granted on top of the generated policy, or none.
    pub policy_extra: Option<PolicyExtraConfig>,
    /// Directories added to a session's PATH, or none.
    pub path_extra: Option<Vec<String>>,
    /// Variables set in every session's environment, or none. Every value is
    /// blanked in the startup log. Values of eight bytes or more are also
    /// scrubbed from what the session posts.
    pub env: Option<BTreeMap<String, String>>,
}

/// Who may power off the host from a chat message.
///
/// Off unless the list has somebody in it. This is the one command that acts
/// on the machine rather than on a session, so it is not covered by any
/// session role.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ShutdownConfig {
    /// Account ids permitted to power off the host.
    pub allowed_user_ids: Vec<String>,
}

/// How much of the agent's activity reaches the thread.
#[expect(
    clippy::struct_excessive_bools,
    reason = "each flag stands for one configuration key"
)]
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OutputConfig {
    /// Whether tool output bodies are posted, not just that a tool ran.
    pub forward_tool_output: bool,
    /// Whether a thread shows the agent's reasoning as it happens: a card per
    /// run of it, redrawn while the agent thinks and turned a page at a time
    /// once it acts. Only for threads started after the daemon reads it.
    pub forward_thinking: bool,
    /// Longest tool output posted before it is truncated and marked as such.
    pub max_tool_output_chars: usize,
    /// Largest attached file taken into a session, in bytes.
    pub max_attachment_bytes: u64,
    /// Most attached files taken from one message. The rest are refused.
    pub max_attachments_per_message: usize,
    /// Largest file uploaded, on request with `!file` or as an image the agent
    /// generated, in bytes.
    pub max_upload_bytes: u64,
    /// Post a diff after the agent changes a file.
    pub post_diffs: bool,
    /// Post each image the agent generates to the thread, as an upload with a
    /// caption. A turn posts at most four, and generating a fifth stops the
    /// turn, whether or not images are posted.
    pub post_images: bool,
    /// Post each clip the agent generates to the thread, as an upload with a
    /// caption.
    pub post_audio: bool,
}

/// The local web interface.
///
/// Absent means no listener at all. The address it binds to is always checked
/// rather than trusted. Without `login` that address is the whole access
/// control; with it, changing anything takes a Discord login. A `login` needs
/// the chat section, since membership is checked through the bot there.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WebConfig {
    /// Address to bind to. Must be loopback, private, or a tailnet address.
    pub host: String,
    /// Port to listen on.
    pub port: u16,
    /// When true the interface may watch and read but not start, prompt, or
    /// control anything.
    pub observer: bool,
    /// Where the interface is reachable from outside, such as behind a tunnel.
    /// Set, it needs `login` or `observer`.
    pub public_url: Option<String>,
    /// Discord login, which makes a visitor act as their own account.
    pub login: Option<WebLoginConfig>,
}

/// The Discord application a visitor logs in through.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WebLoginConfig {
    /// The application's `OAuth2` client id.
    pub client_id: String,
    /// The application's `OAuth2` client secret. Secret, and at least 8
    /// bytes, so it can be scrubbed from what is posted.
    pub client_secret: String,
}

/// Bounds on how much work exists at once.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LimitsConfig {
    /// Sessions that may have a model turn in flight simultaneously.
    ///
    /// A turn the agent starts on its own, to read a background agent's
    /// result, is counted even past this cap, because it is already running:
    /// queued prompts wait behind it, and a drain waits for it.
    pub max_concurrent_turns: u32,
    /// Sessions that may exist at all.
    pub max_live_sessions: u32,
    /// Prompts that may wait for a turn slot.
    pub max_queue_length: u32,
    /// How long a queued prompt may wait before it expires unsent.
    pub max_queue_wait_ms: u64,
    /// Hosts an attachment may be fetched from.
    ///
    /// The URL comes from the chat service, not from the agent. The host is
    /// parsed out of it and compared with these names, so a URL that only
    /// starts with an allowed name does not pass. An empty list refuses every
    /// attachment.
    ///
    /// No redirect is followed: a 3xx answer is refused and its target named,
    /// so a deliberate refetch is a separate request. The body is streamed up
    /// to `output.maxAttachmentBytes` and read no further, because a
    /// compromised service or a redirect can point at a private address. The
    /// resolved address is checked before the request and pinned for it, so a
    /// second lookup cannot reach that address.
    pub allowed_attachment_hosts: Vec<String>,
}

/// Deadlines that end or unblock a session.
#[expect(
    clippy::struct_field_names,
    reason = "the names carry the configuration keys they stand for"
)]
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TimeoutsConfig {
    /// No message and no agent activity for this long ends the session.
    ///
    /// A tool call in flight is activity, however long it runs and whatever
    /// it says: a `swarm` or `agent` call reports nothing to the session
    /// until it returns, so silence during one is not idleness. A background
    /// agent still at work counts the same way, between turns too.
    pub idle_ms: u64,
    /// How long the agent has to become ready before it is abandoned.
    pub startup_ms: u64,
    /// How long a question posted to a thread waits for an answer.
    pub question_ms: u64,
    /// How long an abort waits for the agent before it is forced.
    pub abort_ms: u64,
    /// How long a call to a provider may take to connect, name lookup and
    /// TLS included.
    ///
    /// A call the egress broker makes for a session fails with a 502 past it.
    /// A model listing or usage check the daemon makes itself is given this
    /// long on top of the 10 seconds it allows for the answer. Raise it on a
    /// host with a slow route to its providers, since opening a TLS
    /// connection costs two or three round trips.
    pub provider_connect_ms: u64,
    /// How long `!restart` waits for running turns before it restarts
    /// anyway.
    ///
    /// A turn still running then is stopped, and continued once the daemon
    /// is back. `!restart <time>` and `!restart now` say otherwise for one
    /// restart.
    pub drain_ms: u64,
}

/// When what a cold session left on disk is collected.
///
/// A session that has not been used for `olderThan` loses its state
/// directory, its record, its index entry and the receipts of its provider
/// calls, and its own project too. A project named by hand in an older
/// errand is never collected. A live session is never collected, however
/// old.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RetentionConfig {
    /// Whether the daemon collects at all. `errand threads gc` works either
    /// way.
    pub enabled: bool,
    /// How long a session goes unused before it is collected, such as `30d`,
    /// `2w` or `7d 12h`. A month is 30 days and a year 365.
    pub older_than: String,
    /// How often the daemon looks, as well as once when it starts.
    pub every: String,
}

/// Storage beyond the primary `projectRoot` and `stateDir` pair.
///
/// Absent means no extra root and no draining of the primary pair. An extra
/// root is storage the operator has already prepared; the daemon never
/// creates one.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StorageConfig {
    /// Whether the primary `projectRoot` and `stateDir` pair takes no new
    /// sessions. Sessions already on it keep running until they end.
    pub primary_draining: bool,
    /// Extra project and state root pairs. Each must already exist, and the
    /// daemon never creates one.
    pub roots: Vec<StorageRoot>,
}

/// One extra project and state root pair.
///
/// Both paths name storage the operator has prepared, and the daemon never
/// creates this pair. Neither path may duplicate or sit inside any other
/// root's project or state directory.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StorageRoot {
    /// Absolute path under which this root's session project directories
    /// live.
    pub project_root: String,
    /// Where this root's per-session state directories live.
    pub state_dir: String,
    /// Whether this root takes no new sessions. Sessions already on it keep
    /// running until they end.
    pub draining: bool,
}

/// The static list of nodes a head may place sessions on.
///
/// Absent means no nodes are configured. When the section is present it must
/// name at least one node: a head with no nodes can place nothing, and an
/// empty list is a mistake worth naming rather than a fleet that silently
/// refuses every session. The epoch is the operator's own account of which
/// list is current, and is reported unchanged rather than picked by the
/// daemon.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FleetConfig {
    /// The nodes a head may place sessions on, each with its own name.
    ///
    /// Every name must be non-empty and unique: two entries with one name
    /// would leave placement unable to tell which node it had chosen.
    pub nodes: Vec<NodeConfig>,
    /// Which version of this list is authoritative.
    ///
    /// A whole, finite count the operator advances whenever the list changes.
    /// It is reported as written and is not derived from the node states.
    pub epoch: u64,
}

impl Default for FleetConfig {
    fn default() -> Self {
        Self {
            nodes: Vec::new(),
            epoch: defaults::FLEET_EPOCH,
        }
    }
}

/// One node in the fleet, with how a head reaches and identifies it.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NodeConfig {
    /// The node's name, which identifies it in placement and fleet status.
    ///
    /// Must be non-empty and unique within the fleet.
    pub name: String,
    /// Where the head reaches this node, such as `ssh://node.example`.
    ///
    /// Must be non-empty: without an address the head cannot open the link.
    pub address: String,
    /// The head's private key for this node, passed to `ssh -i`.
    ///
    /// Must be non-empty, must exist at startup, and must not be readable by
    /// group or others.
    pub identity_file: String,
    /// What this node advertises it can carry.
    ///
    /// These are the node's own limits, read on the head at enrolment rather
    /// than learned from a heartbeat, so placement can decide before a node
    /// answers.
    pub limits: LimitsConfig,
}

/// The fully resolved configuration the daemon runs on.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Config {
    /// Which part of the deployment this daemon serves. `combined` is one
    /// daemon that runs sessions and, when chat is configured, the gateway,
    /// the shape existing configurations already have. `head` and `node`
    /// split the two.
    pub role: Role,
    /// The nodes a head may place sessions on, or none when no fleet is
    /// configured. Inert on a node, which is described by its own file.
    pub fleet: Option<FleetConfig>,
    /// Chat connection and who may drive the bot, or none when this daemon
    /// serves no chat channel and starts no gateway.
    pub chat: Option<ChatConfig>,
    /// Which model the agent talks to, and the credential it reaches it with.
    pub agent: AgentConfig,
    /// How a session reaches its forge, GitHub or a Forgejo instance, or none
    /// when unconfigured.
    pub forge: Option<ForgeConfig>,
    /// Absolute path under which every session's project directory lives.
    pub project_root: String,
    /// Where per-session state directories are created on the host.
    ///
    /// Neither this nor `projectRoot` may sit inside the other. A session may
    /// write both, and the transcript is kept beside this directory precisely
    /// so that it cannot.
    pub state_dir: String,
    /// Extra project and state roots, or none when only the primary pair is
    /// used. The daemon never creates an extra root.
    pub storage: Option<StorageConfig>,
    /// What a session may consume, and what the backend enforces.
    pub sandbox: SandboxConfig,
    /// How much of the agent's activity reaches the thread.
    pub output: OutputConfig,
    /// Who may power off the host. Empty means nobody, which is the default.
    pub shutdown: ShutdownConfig,
    /// The web interface, or none when one is not served.
    pub web: Option<WebConfig>,
    /// Bounds on how much work exists at once.
    pub limits: LimitsConfig,
    /// Deadlines that end or unblock a session.
    pub timeouts: TimeoutsConfig,
    /// When what a cold session left on disk is collected.
    pub retention: RetentionConfig,
}

/// Allowlist entry that admits everyone who can post in the served channel.
///
/// Anyone admitted can run code in a sandbox with write access to the project
/// root, so this is only reasonable when the channel itself is the boundary.
pub const ALLOW_EVERY_USER: &str = "*";

/// Field paths whose values must never be logged, posted, or reported.
pub const SECRET_PATHS: [&str; 3] = ["chat.token", "forge.token", "web.login.clientSecret"];

/// Values used for any optional field the configuration file omits.
pub mod defaults {
    use super::{EgressMode, NetworkMode, SandboxBackend};

    /// Whether a top-level message must mention the bot to start a session.
    pub const START_ON_MENTION: bool = false;

    /// The authoritative epoch when a fleet section names none.
    ///
    /// Zero says this list is the first one; it carries no claim about how
    /// often the operator changes it.
    pub const FLEET_EPOCH: u64 = 0;

    /// Configured sustained sends per second for the chat request budget.
    pub const CHAT_REQUEST_BUDGET_RATE: f64 = 40.0;
    /// Configured burst the chat request budget may release from full.
    pub const CHAT_REQUEST_BUDGET_BURST: f64 = 80.0;
    /// Configured sends per second while sessions start.
    pub const CHAT_REQUEST_BUDGET_START_RATE: f64 = 5.0;
    /// Configured count of invalid responses on one route in ten minutes that
    /// stops further sends there. Set to 200 as a configured default rather
    /// than a claim about any limit the chat service publishes. The guard
    /// engages at four fifths of this count.
    pub const INVALID_REQUEST_THRESHOLD: usize = 200;

    /// Configured session starts that must remain for the daemon to start.
    /// Zero disables the refusal. Five is a configured choice, not a claim
    /// about a limit the chat service publishes.
    pub const IDENTIFY_FLOOR: u64 = 5;

    /// The sandbox backend sessions run under.
    pub const BACKEND: SandboxBackend = SandboxBackend::Bailey;
    /// Whether a gap in enforcement is a refusal to start.
    pub const REQUIRE_FULL_ENFORCEMENT: bool = true;
    /// The network exposure sessions get.
    pub const NETWORK: NetworkMode = NetworkMode::Restricted;
    /// The ports a session may open outbound.
    pub const EGRESS_PORTS: [u16; 1] = [443];
    /// How outbound is bounded.
    pub const EGRESS_MODE: EgressMode = EgressMode::Proxy;
    /// The broker's allowlist, when none is written.
    pub const EGRESS_ALLOW: [&str; 1] = ["*"];
    /// Whether the broker may dial the host's own network.
    pub const EGRESS_ALLOW_INTERNAL: bool = false;
    /// Whether a session sees the host's network identity.
    pub const HIDE_HOST_ADDRESS: bool = false;
    /// The image the podman backend runs.
    pub const IMAGE: &str = "localhost/errand-agent:latest";

    /// The Incus project sessions and images live in.
    pub const INCUS_PROJECT: &str = "errand";

    /// The Incus image alias a session starts from when no golden is set.
    pub const INCUS_IMAGE: &str = "errand-agent";

    /// The size of a session's Incus root filesystem.
    pub const INCUS_ROOT_SIZE: &str = "20g";

    /// The uid the agent runs as inside an Incus guest.
    pub const INCUS_GUEST_UID: u32 = 1000;
    /// The memory ceiling per session.
    pub const MEMORY: &str = "4g";
    /// The CPU ceiling per session.
    pub const CPUS: f64 = 2.0;
    /// The process count ceiling per session.
    pub const PIDS: u32 = 512;
    /// The largest single file a session may write.
    pub const FILE_MAX: &str = "1g";
    /// Default private `/tmp` size. Larger than the backend's own default, which
    /// is too small for a build that unpacks or compiles under it.
    pub const TMP_SIZE: &str = "512m";
    /// Default private `/dev/shm` size.
    pub const SHM_SIZE: &str = "256m";
    /// Default for backing TMPDIR with disk. Off, to leave the tmpfs default.
    pub const DISK_TMP: bool = false;
    /// How much a session may add to its project and state together.
    pub const DISK: &str = "5g";
    /// How often a session's disk use is measured.
    pub const DISK_CHECK_MS: u64 = 30_000;
    /// How long a sandbox may take to stop before it is killed.
    pub const GRACE_PERIOD_MS: u64 = 10_000;

    /// Whether tool output bodies are posted.
    pub const FORWARD_TOOL_OUTPUT: bool = false;
    /// Whether threads show the agent's reasoning.
    pub const FORWARD_THINKING: bool = false;
    /// Longest tool output posted before it is truncated.
    pub const MAX_TOOL_OUTPUT_CHARS: usize = 1_500;
    /// Largest attached file taken into a session.
    pub const MAX_ATTACHMENT_BYTES: u64 = 5 * 1024 * 1024;
    /// Most attached files taken from one message.
    pub const MAX_ATTACHMENTS_PER_MESSAGE: usize = 4;
    /// Largest file uploaded, on request with `!file` or as an image the agent
    /// generated. Discord refuses more.
    pub const MAX_UPLOAD_BYTES: u64 = 20 * 1024 * 1024;
    /// Whether a diff is posted after the agent changes a file.
    pub const POST_DIFFS: bool = true;
    /// Whether an image the agent generates is posted to the thread.
    pub const POST_IMAGES: bool = true;
    /// Whether a clip the agent generates is posted to the thread.
    pub const POST_AUDIO: bool = true;

    /// Sessions that may have a model turn in flight simultaneously.
    pub const MAX_CONCURRENT_TURNS: u32 = 2;
    /// Sessions that may exist at all.
    pub const MAX_LIVE_SESSIONS: u32 = 4;
    /// Prompts that may wait for a turn slot.
    pub const MAX_QUEUE_LENGTH: u32 = 32;
    /// How long a queued prompt may wait before it expires unsent.
    pub const MAX_QUEUE_WAIT_MS: u64 = 900_000;
    /// Hosts an attachment may be fetched from, when none are written.
    pub const ALLOWED_ATTACHMENT_HOSTS: [&str; 2] = ["cdn.discordapp.com", "media.discordapp.net"];

    /// How many delegations one turn may make.
    pub const DELEGATE_PER_TURN: u32 = 8;
    /// How long one delegation may take before it is abandoned.
    pub const DELEGATE_DEADLINE_MS: u64 = 60_000;
    /// How many times a transient provider failure is retried before the
    /// agent gives up.
    pub const MAX_PROVIDER_RETRIES: u32 = 10;
    /// The wire protocols a custom provider may speak, as kage names them.
    pub const CUSTOM_PROVIDER_KINDS: [&str; 2] = ["openai", "anthropic"];
    /// The wire protocol a custom provider speaks when it names none.
    pub const CUSTOM_PROVIDER_KIND: &str = "openai";
    /// The switches a custom provider may set, as the configuration spells
    /// them and as kage's own configuration does: whether the endpoint takes
    /// tool definitions, keeps thinking blocks across turns, caches prompts,
    /// and counts cached tokens inside its input count.
    pub const CUSTOM_PROVIDER_FLAGS: [(&str, &str); 4] = [
        ("toolUse", "tool_use"),
        ("thinking", "thinking"),
        ("caching", "caching"),
        ("inputIncludesCache", "input_includes_cache"),
    ];
    /// The assistant message fields kage can read a model's reasoning back
    /// from during a tool loop, which a model's `interleaved` names.
    pub const INTERLEAVED_FIELDS: [&str; 2] = ["reasoning_content", "reasoning_details"];
    /// A model's per-million-token prices, as the configuration may spell
    /// them and as kage's own configuration does. The first two are required.
    pub const MODEL_COSTS: [(&str, &str); 4] = [
        ("input", "input"),
        ("output", "output"),
        ("cacheRead", "cache_read"),
        ("cacheWrite", "cache_write"),
    ];

    /// The address the interface binds to.
    pub const WEB_HOST: &str = "127.0.0.1";
    /// The port the interface listens on.
    pub const WEB_PORT: u16 = 8787;
    /// Whether the interface may only watch.
    pub const WEB_OBSERVER: bool = false;

    /// How long a session may sit idle before it ends.
    pub const IDLE_MS: u64 = 1_800_000;
    /// How long the agent has to become ready.
    pub const STARTUP_MS: u64 = 60_000;
    /// How long a question waits for an answer.
    pub const QUESTION_MS: u64 = 300_000;
    /// How long an abort waits for the agent before it is forced.
    pub const ABORT_MS: u64 = 15_000;
    /// How long the broker may take to connect to a provider.
    pub const PROVIDER_CONNECT_MS: u64 = 5_000;
    /// How long `!restart` waits for running turns.
    pub const DRAIN_MS: u64 = 600_000;
    /// Whether the daemon collects cold sessions.
    pub const RETENTION_ENABLED: bool = true;
    /// How long a session goes unused before it is collected.
    pub const RETENTION_OLDER_THAN: &str = "30d";
    /// How often the daemon looks for cold sessions.
    pub const RETENTION_EVERY: &str = "1d";
}

/// Every reason the configuration was rejected, not just the first.
///
/// Reporting one at a time makes a first run a guessing game, so the daemon
/// refuses with the whole list.
#[derive(Debug, Clone, PartialEq)]
pub struct ConfigError {
    /// Every problem found, in the order the checks ran.
    pub problems: Vec<String>,
}

impl std::fmt::Display for ConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "configuration rejected:")?;
        for problem in &self.problems {
            write!(f, "\n  - {problem}")?;
        }
        Ok(())
    }
}

impl std::error::Error for ConfigError {}
