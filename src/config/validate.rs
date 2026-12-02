//! Turns whatever was on disk into a [`Config`], or refuses with reasons.
//!
//! Every problem is collected before anything is returned, and an unknown key
//! is a problem rather than something quietly ignored: a misspelled setting
//! that takes no effect is worse than one that is rejected, because the daemon
//! then runs with a guarantee somebody believes they configured.

use std::collections::BTreeMap;

use serde_json::{Map, Value};

use super::{is_absolute, resolve};
use crate::config::discover::Discovery;
use crate::config::duration::parse_duration;
use crate::config::redact::MIN_SCRUBBABLE_LENGTH;
use crate::config::route::{Placement, RoutePolicy};
use crate::config::schema::{
    self, AgentConfig, ChatConfig, Config, ConfigError, DelegateConfig, EgressConfig, EgressMode,
    FleetConfig, ForgeAppConfig, ForgeConfig, ForgeKind, ForgeTrigger, IncusConfig, LimitsConfig,
    NetworkMode, NodeConfig, OutputConfig, PluginConfig, PolicyExtraConfig, RequestBudgetConfig,
    RetentionConfig, Role, SandboxBackend, SandboxConfig, ShutdownConfig, StorageConfig,
    StorageRoot, TimeoutsConfig, WebConfig, WebLoginConfig,
};
use crate::config::size::parse_size;
use crate::config::usage::UsageShape;

/// Variables the policy sets itself, and so refuses to take from a file.
const SET_BY_THE_POLICY: [&str; 2] = ["PATH", "HOME"];

const KNOWN_ROOT: [&str; 17] = [
    // Not a setting: it is how an editor finds the schema to check the file
    // against, and refusing it would make the file uncheckable.
    "$schema",
    "role",
    "fleet",
    "chat",
    "agent",
    "forge",
    "github",
    "projectRoot",
    "stateDir",
    "storage",
    "sandbox",
    "output",
    "shutdown",
    "web",
    "limits",
    "timeouts",
    "retention",
];
const KNOWN_STORAGE: [&str; 2] = ["primaryDraining", "roots"];
const KNOWN_STORAGE_ROOT: [&str; 3] = ["projectRoot", "stateDir", "draining"];
const KNOWN_RETENTION: [&str; 3] = ["enabled", "olderThan", "every"];
const KNOWN_CHAT: [&str; 8] = [
    "token",
    "channelId",
    "allowedUserIds",
    "blockedUserIds",
    "operatorUserIds",
    "startOnMention",
    "requestBudget",
    "identifyFloor",
];
const KNOWN_REQUEST_BUDGET: [&str; 4] = ["rate", "burst", "startRate", "invalidRequestThreshold"];
const KNOWN_AGENT: [&str; 17] = [
    "provider",
    "model",
    "visionModel",
    "imageGen",
    "speechGen",
    "delegate",
    "rulesPath",
    "maxProviderRetries",
    "providers",
    "plugins",
    "aliases",
    "fallback",
    "deny",
    "deniedTools",
    // Known so that finding one is answered with where it went, rather than
    // with the spelling check an actual typo gets.
    "credential",
    "credentialName",
    "extensions",
];
const KNOWN_DELEGATE: [&str; 4] = ["model", "perTurn", "deadlineMs", "baseUrl"];
const KNOWN_FORGE: [&str; 7] = [
    "type",
    "url",
    "token",
    "userName",
    "userEmail",
    "trigger",
    "app",
];
// The deprecated spelling of `forge` with "type": "github", still read so an
// existing configuration carries on until it is renamed.
const KNOWN_GITHUB: [&str; 5] = ["token", "userName", "userEmail", "trigger", "app"];
const KNOWN_SANDBOX: [&str; 21] = [
    "backend",
    "requireFullEnforcement",
    "network",
    "egressPorts",
    "egress",
    "hideHostAddress",
    "image",
    "incus",
    "memory",
    "cpus",
    "pids",
    "fileMax",
    "tmpSize",
    "shmSize",
    "diskTmp",
    "disk",
    "diskCheckMs",
    "gracePeriodMs",
    "policyExtra",
    "pathExtra",
    "env",
];
const KNOWN_EGRESS: [&str; 3] = ["mode", "allow", "allowInternal"];
const KNOWN_POLICY_EXTRA: [&str; 3] = ["read", "write", "execute"];
const KNOWN_INCUS: [&str; 5] = ["project", "image", "golden", "rootSize", "guestUid"];
const KNOWN_SHUTDOWN: [&str; 1] = ["allowedUserIds"];
const KNOWN_WEB: [&str; 5] = ["host", "port", "observer", "publicUrl", "login"];
const KNOWN_WEB_LOGIN: [&str; 2] = ["clientId", "clientSecret"];
const KNOWN_OUTPUT: [&str; 9] = [
    "forwardToolOutput",
    "forwardThinking",
    "maxToolOutputChars",
    "maxAttachmentBytes",
    "maxAttachmentsPerMessage",
    "maxUploadBytes",
    "postDiffs",
    "postImages",
    "postAudio",
];
const KNOWN_LIMITS: [&str; 5] = [
    "maxConcurrentTurns",
    "maxLiveSessions",
    "maxQueueLength",
    "maxQueueWaitMs",
    "allowedAttachmentHosts",
];
const KNOWN_TIMEOUTS: [&str; 6] = [
    "idleMs",
    "startupMs",
    "questionMs",
    "abortMs",
    "providerConnectMs",
    "drainMs",
];
const KNOWN_FLEET: [&str; 2] = ["nodes", "epoch"];
const KNOWN_NODE: [&str; 4] = ["name", "address", "identityFile", "limits"];

/// Collects reasons so that a first run reports all of them at once.
#[derive(Default)]
struct Problems {
    found: Vec<String>,
}

impl Problems {
    fn add(&mut self, problem: impl Into<String>) {
        self.found.push(problem.into());
    }
}

/// The section of that name, or an empty one when it is not an object.
fn section(source: &Map<String, Value>, name: &str) -> Map<String, Value> {
    match source.get(name) {
        Some(Value::Object(map)) => map.clone(),
        _ => Map::new(),
    }
}

fn reject_unknown(
    source: &Map<String, Value>,
    known: &[&str],
    place: &str,
    problems: &mut Problems,
) {
    for key in source.keys() {
        if !known.contains(&key.as_str()) {
            problems.add(format!(
                "{place}.{key} is not a setting; check the spelling"
            ));
        }
    }
}

/// A required token, which must also be long enough to be scrubbed from what
/// is posted: a shorter one would pass through every redaction unnoticed.
fn required_token(source: &Map<String, Value>, place: &str, problems: &mut Problems) -> String {
    required_secret(source, "token", place, problems)
}

/// A secret that must be present and long enough to be scrubbed: every
/// scrubber skips a value under [`MIN_SCRUBBABLE_LENGTH`] bytes, which would
/// otherwise be posted as it is.
fn required_secret(
    source: &Map<String, Value>,
    key: &str,
    place: &str,
    problems: &mut Problems,
) -> String {
    let secret = required_string(source, key, place, problems);
    if !secret.is_empty() && secret.len() < MIN_SCRUBBABLE_LENGTH {
        problems.add(format!(
            "{place}.{key} is shorter than {MIN_SCRUBBABLE_LENGTH} bytes, too short to be \
             scrubbed from what is posted, so use the real one"
        ));
    }
    secret
}

fn required_string(
    source: &Map<String, Value>,
    key: &str,
    place: &str,
    problems: &mut Problems,
) -> String {
    match source.get(key) {
        Some(Value::String(value)) if !value.trim().is_empty() => value.trim().to_owned(),
        _ => {
            problems.add(format!(
                "{place}.{key} is required and must be a non-empty string"
            ));
            String::new()
        }
    }
}

fn optional_string(
    source: &Map<String, Value>,
    key: &str,
    place: &str,
    problems: &mut Problems,
) -> Option<String> {
    match source.get(key) {
        None => None,
        Some(Value::String(value)) if !value.trim().is_empty() => Some(value.trim().to_owned()),
        _ => {
            problems.add(format!(
                "{place}.{key} must be a non-empty string when it is set"
            ));
            None
        }
    }
}

fn id_list(
    source: &Map<String, Value>,
    key: &str,
    place: &str,
    problems: &mut Problems,
) -> Vec<String> {
    let Some(Value::Array(entries)) = source.get(key) else {
        if source.get(key).is_some() {
            problems.add(format!("{place}.{key} must be a list of account ids"));
        }
        return Vec::new();
    };
    let mut ids = Vec::new();
    for entry in entries {
        match entry {
            Value::String(id) if !id.trim().is_empty() => ids.push(id.trim().to_owned()),
            _ => problems.add(format!(
                "{place}.{key} contains an entry that is not an account id"
            )),
        }
    }
    ids
}

fn positive(
    source: &Map<String, Value>,
    key: &str,
    fallback: f64,
    place: &str,
    problems: &mut Problems,
) -> f64 {
    match source.get(key) {
        None => fallback,
        Some(value) => match value.as_f64() {
            Some(amount) if amount > 0.0 => amount,
            _ => {
                problems.add(format!("{place}.{key} must be a number greater than zero"));
                fallback
            }
        },
    }
}

/// The integer widths a counted setting is kept as: widened for the check,
/// narrowed after it.
trait Positive: Copy {
    /// The setting as the number the check runs on.
    fn amount(self) -> f64;

    /// The largest count the setting can hold, for naming in a refusal.
    const LIMIT: u64;

    /// The checked amount as the whole number the configuration carries, or
    /// none when the type does not hold it exactly.
    fn from_amount(amount: f64) -> Option<Self>;
}

/// The amount as a whole count of at least one, as the u64 it casts to, or
/// none: a fraction is refused rather than cut, and what a u64 cannot hold
/// is refused rather than saturated. The bound is strict because
/// `u64::MAX as f64` rounds up to 2^64, past anything the cast keeps.
#[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
#[expect(clippy::cast_precision_loss)]
fn whole(amount: f64) -> Option<u64> {
    if !(1.0..u64::MAX as f64).contains(&amount) || amount.fract() != 0.0 {
        return None;
    }
    Some(amount as u64)
}

impl Positive for u16 {
    fn amount(self) -> f64 {
        f64::from(self)
    }
    const LIMIT: u64 = u16::MAX as u64;
    fn from_amount(amount: f64) -> Option<Self> {
        whole(amount).and_then(|counted| u16::try_from(counted).ok())
    }
}

impl Positive for u32 {
    fn amount(self) -> f64 {
        f64::from(self)
    }
    const LIMIT: u64 = u32::MAX as u64;
    fn from_amount(amount: f64) -> Option<Self> {
        whole(amount).and_then(|counted| u32::try_from(counted).ok())
    }
}

impl Positive for u64 {
    #[expect(clippy::cast_precision_loss)]
    fn amount(self) -> f64 {
        self as f64
    }
    const LIMIT: u64 = u64::MAX;
    fn from_amount(amount: f64) -> Option<Self> {
        whole(amount)
    }
}

impl Positive for usize {
    #[expect(clippy::cast_precision_loss)]
    fn amount(self) -> f64 {
        self as f64
    }
    const LIMIT: u64 = usize::MAX as u64;
    fn from_amount(amount: f64) -> Option<Self> {
        whole(amount).and_then(|counted| usize::try_from(counted).ok())
    }
}

/// A positive setting that counts something, taken as the whole number the
/// resolved configuration carries.
///
/// A count that does not fit the width it is carried in is refused rather
/// than clipped or rounded: a port of 70000 must not quietly become 65535,
/// and 0.5 of a retry must not quietly become none.
fn positive_as<P: Positive>(
    source: &Map<String, Value>,
    key: &str,
    fallback: P,
    place: &str,
    problems: &mut Problems,
) -> P {
    let amount = positive(source, key, fallback.amount(), place, problems);
    if let Some(counted) = P::from_amount(amount) {
        return counted;
    }
    problems.add(format!(
        "{place}.{key} must be a whole number between 1 and {}",
        P::LIMIT
    ));
    fallback
}

fn size(
    source: &Map<String, Value>,
    key: &str,
    fallback: &str,
    place: &str,
    problems: &mut Problems,
) -> String {
    match source.get(key) {
        None => fallback.to_owned(),
        Some(Value::String(value)) if parse_size(value).is_some() => value.trim().to_owned(),
        _ => {
            problems.add(format!("{place}.{key} must be a size such as 512m or 4g"));
            fallback.to_owned()
        }
    }
}

/// Reads a list of outbound ports.
///
/// A port is a whole number in the range a socket accepts, so anything outside
/// it is refused rather than clamped. An empty list would leave a session that
/// has a network unable to open anything, which is a mistake worth naming.
fn ports(
    source: &Map<String, Value>,
    key: &str,
    fallback: Vec<u16>,
    place: &str,
    problems: &mut Problems,
) -> Vec<u16> {
    let Some(Value::Array(entries)) = source.get(key) else {
        if source.get(key).is_some() {
            problems.add(format!("{place}.{key} must be a list of port numbers"));
        }
        return fallback;
    };
    let mut found = Vec::new();
    for entry in entries {
        let in_range = entry
            .as_f64()
            .is_some_and(|p| p.fract() == 0.0 && (1.0..=65_535.0).contains(&p));
        if in_range {
            #[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let port = entry.as_f64().unwrap_or_default() as u16;
            found.push(port);
        } else {
            problems.add(format!(
                "{place}.{key} contains {}, which is not a port between 1 and 65535",
                render_value(entry)
            ));
        }
    }
    if found.is_empty() {
        problems.add(format!(
            "{place}.{key} names no port; remove it for the default, or name one"
        ));
        return fallback;
    }
    found
}

fn flag(
    source: &Map<String, Value>,
    key: &str,
    fallback: bool,
    place: &str,
    problems: &mut Problems,
) -> bool {
    match source.get(key) {
        None => fallback,
        Some(Value::Bool(value)) => *value,
        Some(_) => {
            problems.add(format!("{place}.{key} must be true or false"));
            fallback
        }
    }
}

/// A choice among written names: absent reads as the default, and a written
/// value that is not one of the names is a problem the default cannot fix.
fn one_of<T>(
    source: &Map<String, Value>,
    key: &str,
    parse: impl Fn(&str) -> Option<T>,
    names: &str,
    default: T,
    place: &str,
    problems: &mut Problems,
) -> T {
    let written = source.get(key);
    let chosen = written.and_then(Value::as_str).and_then(parse);
    match (written, chosen) {
        (_, Some(chosen)) => chosen,
        (None, _) => default,
        (Some(_), None) => {
            problems.add(format!("{place}.{key} must be one of {names}"));
            default
        }
    }
}

/// Whether one path is the other, or sits inside it.
///
/// Compared by component, so `/srv/work` does not read as containing
/// `/srv/workspace`. Both are already resolved and absolute here.
/// Where a path really is: through every link when it exists, and with
/// `.` and `..` worked out when it does not.
fn real_path(path: &str) -> String {
    if path.is_empty() {
        return String::new();
    }
    std::fs::canonicalize(path).map_or_else(
        |_| resolve(path),
        |real| real.to_string_lossy().into_owned(),
    )
}

fn nests(one: &str, other: &str) -> bool {
    let one = std::path::Path::new(one);
    let other = std::path::Path::new(other);
    one.starts_with(other) || other.starts_with(one)
}

fn directory(source: &Map<String, Value>, key: &str, problems: &mut Problems) -> String {
    directory_in(source, key, key, problems)
}

/// A required absolute directory, named in a refusal by `label` rather than
/// by the bare key, so a path inside a list says which entry it belongs to.
fn directory_in(
    source: &Map<String, Value>,
    key: &str,
    label: &str,
    problems: &mut Problems,
) -> String {
    match source.get(key) {
        Some(Value::String(value)) if !value.trim().is_empty() => {
            let path = value.trim();
            if is_absolute(path) {
                resolve(path)
            } else {
                problems.add(format!("{label} must be an absolute path, got {path}"));
                String::new()
            }
        }
        _ => {
            problems.add(format!("{label} is required and must be an absolute path"));
            String::new()
        }
    }
}

/// An optional path that must be absolute when it is given at all.
///
/// Absolute because the daemon's working directory is not the operator's, so a
/// relative path names a different file depending on where the daemon was
/// started. Whether the file is actually there is checked at startup, where a
/// refusal can say so; this stays free of the filesystem so it remains a pure
/// reading of the configuration.
fn optional_absolute_path(
    source: &Map<String, Value>,
    key: &str,
    place: &str,
    problems: &mut Problems,
) -> Option<String> {
    match source.get(key) {
        None => None,
        Some(Value::String(value)) if !value.trim().is_empty() => {
            let path = value.trim();
            if is_absolute(path) {
                Some(resolve(path))
            } else {
                problems.add(format!(
                    "{place}.{key} must be an absolute path, got {path}"
                ));
                None
            }
        }
        _ => {
            problems.add(format!("{place}.{key} must be an absolute path"));
            None
        }
    }
}

/// Reads a list of absolute paths.
///
/// A relative path in a policy is meaningless: there is no working directory to
/// resolve it against once the session has pivoted, so it is refused rather
/// than resolved against whatever the daemon happened to be started from.
fn path_list(
    source: &Map<String, Value>,
    key: &str,
    place: &str,
    problems: &mut Problems,
) -> Vec<String> {
    let Some(Value::Array(entries)) = source.get(key) else {
        if source.get(key).is_some() {
            problems.add(format!("{place}.{key} must be a list of absolute paths"));
        }
        return Vec::new();
    };
    let mut paths = Vec::new();
    for entry in entries {
        match entry {
            Value::String(value) if !value.trim().is_empty() => {
                let path = value.trim();
                if is_absolute(path) {
                    paths.push(resolve(path));
                } else {
                    problems.add(format!(
                        "{place}.{key} entry {path} must be an absolute path"
                    ));
                }
            }
            _ => problems.add(format!(
                "{place}.{key} contains an entry that is not a path"
            )),
        }
    }
    paths
}

/// The authoritative epoch of a fleet, which must name a finite whole count.
///
/// Written as a JSON integer it is read exactly. A written float is accepted
/// only when it holds a whole count that fits, so an infinity or a fraction
/// cannot become an epoch that tells two heads they agree when they do not.
fn fleet_epoch(source: &Map<String, Value>, problems: &mut Problems) -> u64 {
    let Some(value) = source.get("epoch") else {
        return schema::defaults::FLEET_EPOCH;
    };
    if let Some(epoch) = value.as_u64() {
        return epoch;
    }
    if let Some(amount) = value.as_f64() {
        if amount == 0.0 {
            return 0;
        }
        if let Some(counted) = whole(amount) {
            return counted;
        }
    }
    problems.add(format!(
        "fleet.epoch must be a finite whole number of at least zero and at most {}",
        u64::MAX
    ));
    schema::defaults::FLEET_EPOCH
}

/// The fleet a head places sessions on, or none when the file names none.
///
/// A section that is present must name at least one node, and every node must
/// carry a name, an address and a key that can be used: an entry that cannot
/// identify or reach a node would leave placement choosing nothing. Names are
/// unique because status and placement both speak of a node by its name.
fn validate_fleet(raw: &Map<String, Value>, problems: &mut Problems) -> Option<FleetConfig> {
    let value = raw.get("fleet")?;
    let Some(source) = value.as_object() else {
        problems.add("fleet must be an object with nodes and epoch");
        return None;
    };
    reject_unknown(source, &KNOWN_FLEET, "fleet", problems);

    let epoch = fleet_epoch(source, problems);
    let mut nodes = Vec::new();
    let mut names = std::collections::BTreeSet::new();
    match source.get("nodes") {
        None => problems.add("fleet.nodes is required and must be a non-empty list of nodes"),
        Some(Value::Array(entries)) => {
            for (index, entry) in entries.iter().enumerate() {
                let place = format!("fleet.nodes[{index}]");
                let Some(fields) = entry.as_object() else {
                    problems.add(format!("{place} must be an object naming a node"));
                    continue;
                };
                reject_unknown(fields, &KNOWN_NODE, &place, problems);
                let name = required_string(fields, "name", &place, problems);
                if !name.is_empty() && !names.insert(name.clone()) {
                    problems.add(format!(
                        "fleet.nodes.{name} repeats a node name; every node needs its own name"
                    ));
                }
                if fields
                    .get("limits")
                    .is_some_and(|limits| !limits.is_object())
                {
                    problems.add(format!(
                        "{place}.limits must be an object of advertised limits"
                    ));
                }
                let address = required_string(fields, "address", &place, problems);
                if address.trim_start().starts_with('-') {
                    problems.add(format!(
                        "{place}.address must not start with '-', which ssh would read as an \
                         option; write ssh://user@host:port"
                    ));
                }
                nodes.push(NodeConfig {
                    name,
                    address,
                    identity_file: required_string(fields, "identityFile", &place, problems),
                    limits: limits_from(
                        &section(fields, "limits"),
                        &format!("{place}.limits"),
                        problems,
                    ),
                });
            }
            if entries.is_empty() {
                problems.add("fleet.nodes is empty; a fleet must name at least one node");
            }
        }
        Some(_) => problems.add("fleet.nodes must be a list of nodes"),
    }

    Some(FleetConfig { nodes, epoch })
}

/// The chat section, or none when the file names none.
///
/// A file without chat serves no gateway. A file that names one is held to
/// every rule the channel needs, since a partial gateway cannot be started.
fn validate_chat(raw: &Map<String, Value>, problems: &mut Problems) -> Option<ChatConfig> {
    let value = raw.get("chat")?;
    let Some(source) = value.as_object() else {
        problems.add("chat must be an object with token, channelId and allowedUserIds");
        return None;
    };
    reject_unknown(source, &KNOWN_CHAT, "chat", problems);

    let allowed = id_list(source, "allowedUserIds", "chat", problems);
    if allowed.is_empty() {
        problems.add(
            "chat.allowedUserIds is required and must list at least one account; there is no \
             allow-everyone default",
        );
    }

    Some(ChatConfig {
        token: required_token(source, "chat", problems),
        channel_id: required_string(source, "channelId", "chat", problems),
        allowed_user_ids: allowed,
        blocked_user_ids: id_list(source, "blockedUserIds", "chat", problems),
        operator_user_ids: id_list(source, "operatorUserIds", "chat", problems),
        start_on_mention: flag(
            source,
            "startOnMention",
            schema::defaults::START_ON_MENTION,
            "chat",
            problems,
        ),
        request_budget: validate_request_budget(source, problems),
        identify_floor: count_or_zero(
            source,
            "identifyFloor",
            schema::defaults::IDENTIFY_FLOOR,
            "chat",
            problems,
        ),
    })
}

/// A count that may be zero to turn a guard off, and otherwise must be a
/// whole number that fits the count.
fn count_or_zero(
    source: &Map<String, Value>,
    key: &str,
    fallback: u64,
    place: &str,
    problems: &mut Problems,
) -> u64 {
    let Some(value) = source.get(key) else {
        return fallback;
    };
    let Some(amount) = value.as_f64() else {
        problems.add(format!(
            "{place}.{key} must be a whole number of at least zero"
        ));
        return fallback;
    };
    if amount == 0.0 {
        return 0;
    }
    if let Some(counted) = whole(amount) {
        return counted;
    }
    problems.add(format!(
        "{place}.{key} must be a whole number between 0 and {}",
        u64::MAX
    ));
    fallback
}

/// Reads the daemon's chat pacing limits from the `requestBudget` object.
fn validate_request_budget(
    source: &Map<String, Value>,
    problems: &mut Problems,
) -> RequestBudgetConfig {
    let Some(raw) = source.get("requestBudget") else {
        return RequestBudgetConfig::default();
    };
    let Some(section) = raw.as_object() else {
        problems.add(
            "chat.requestBudget must be an object with rate, burst, startRate and \
             invalidRequestThreshold",
        );
        return RequestBudgetConfig::default();
    };
    reject_unknown(
        section,
        &KNOWN_REQUEST_BUDGET,
        "chat.requestBudget",
        problems,
    );

    RequestBudgetConfig {
        rate: positive_finite(
            section,
            "rate",
            schema::defaults::CHAT_REQUEST_BUDGET_RATE,
            "chat.requestBudget",
            problems,
        ),
        burst: positive_finite(
            section,
            "burst",
            schema::defaults::CHAT_REQUEST_BUDGET_BURST,
            "chat.requestBudget",
            problems,
        ),
        start_rate: start_rate(section, problems),
        invalid_request_threshold: positive_as(
            section,
            "invalidRequestThreshold",
            schema::defaults::INVALID_REQUEST_THRESHOLD,
            "chat.requestBudget",
            problems,
        ),
    }
}

/// The session start rate, at least one start a day.
///
/// The gate waits the inverse of the rate between starts, and a rate small
/// enough makes that wait longer than any instant can hold, which would
/// stop pacing rather than slow it.
fn start_rate(section: &Map<String, Value>, problems: &mut Problems) -> f64 {
    let fallback = schema::defaults::CHAT_REQUEST_BUDGET_START_RATE;
    let rate = positive_finite(
        section,
        "startRate",
        fallback,
        "chat.requestBudget",
        problems,
    );
    if rate < 1.0 / 86_400.0 {
        problems.add(
            "chat.requestBudget.startRate must be at least one start a day, 1/86400".to_owned(),
        );
        return fallback;
    }
    rate
}

/// A positive, finite number. JSON has no spelling for infinity or NaN, but a
/// number too large for `f64` still parses as infinity, which no bucket can
/// pace against.
fn positive_finite(
    source: &Map<String, Value>,
    key: &str,
    fallback: f64,
    place: &str,
    problems: &mut Problems,
) -> f64 {
    match source.get(key) {
        None => fallback,
        Some(value) => match value.as_f64() {
            Some(amount) if amount.is_finite() && amount > 0.0 => amount,
            _ => {
                problems.add(format!(
                    "{place}.{key} must be a finite number greater than zero"
                ));
                fallback
            }
        },
    }
}

/// Refuses a provider id kage would not accept: anything but lowercase ASCII
/// letters, digits and dashes. kage refuses the whole configuration over one
/// id it cannot take, which would end every session rather than the one
/// provider. A provider a plugin registers is never written into kage's
/// configuration, so kage never reads its id.
fn validate_provider_id(name: &str, definition: &Value, problems: &mut Problems) {
    let id = name.trim();
    let takes = !id.is_empty()
        && id
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-');
    if !takes && definition.get("extension").and_then(Value::as_bool) != Some(true) {
        problems.add(format!(
            "agent.providers.{name} must be named with lowercase letters, digits and dashes \
             only, which is all kage accepts in a provider id"
        ));
    }
}

/// The keys of a provider definition that hold its brokered route back.
const ROUTE_KEYS: [&str; 3] = ["placement", "capabilities", "strictCapabilities"];

/// The route key a written one stands for by starting with the word the key
/// turns on: `strict` for `strictCapabilities`, `place` for `placement`, and
/// `capab` for `capabilities`, as `strictness`, `place` or `capability` do.
///
/// The whole word, not merely the same few letters, since an operator's own
/// key may begin like a route key by chance, as `platform` or `capacity` do,
/// and such a key is not a misspelling.
fn shortened(written: &str) -> Option<&'static str> {
    let written = written.to_ascii_lowercase();
    [
        ("strict", "strictCapabilities"),
        ("place", "placement"),
        ("capab", "capabilities"),
    ]
    .into_iter()
    .find(|(stem, _)| written.starts_with(stem))
    .map(|(_, key)| key)
}

/// Whether `written` reads as a misspelling of `key`: the same apart from
/// case, or at most two letters added, dropped or changed.
fn near_miss(written: &str, key: &str) -> bool {
    let (written, key) = (written.to_ascii_lowercase(), key.to_ascii_lowercase());
    let (a, b): (Vec<char>, Vec<char>) = (written.chars().collect(), key.chars().collect());
    if a.len().abs_diff(b.len()) > 2 {
        return false;
    }
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, left) in a.iter().enumerate() {
        let mut diagonal = row[0];
        row[0] = i + 1;
        for (j, right) in b.iter().enumerate() {
            let above = row[j + 1];
            row[j + 1] = (above + 1)
                .min(row[j] + 1)
                .min(diagonal + usize::from(left != right));
            diagonal = above;
        }
    }
    row[b.len()] <= 2
}

/// Checks what a provider's brokered route allows, and that it is set only on
/// a provider the broker fronts.
fn validate_route(name: &str, definition: &Value, problems: &mut Problems) {
    // A definition may carry keys errand does not read, so an unknown one is
    // not refused in general. One that reads as a misspelling of a key that
    // holds a route back is, since leaving that key out quietly lets
    // everything through.
    if let Some(fields) = definition.as_object() {
        for written in fields.keys() {
            if ROUTE_KEYS.contains(&written.as_str()) {
                continue;
            }
            if let Some(meant) = ROUTE_KEYS
                .into_iter()
                .find(|key| near_miss(written, key))
                .or_else(|| shortened(written))
            {
                problems.add(format!(
                    "agent.providers.{name}.{written} is not something errand reads; did you \
                     mean {meant}? Left as it is, the route is not held to it"
                ));
            }
        }
    }
    let brokered = schema::definition_is_brokered(Some(definition));
    match RoutePolicy::of(name, definition) {
        Err(found) => {
            for problem in found {
                problems.add(problem);
            }
        }
        // The media tools borrow the provider's route and always send their
        // key as a bearer token, so a route that takes it in x-api-key or a
        // custom header alone would refuse every one of their calls. A
        // placement derived from `kind: anthropic` is not checked here, since
        // media on such a provider is refused for its kind already.
        Ok(policy) if brokered && definition.get("placement").is_some() => {
            let takes = match &policy.placement {
                Placement::ApiKey => Some("x-api-key".to_owned()),
                Placement::Header(header) => Some(format!("the {header} header")),
                Placement::Bearer | Placement::Either => None,
            };
            if let Some(takes) = takes
                && let Some((entry, ..)) = MEDIA_ENTRIES
                    .iter()
                    .find(|(entry, ..)| definition.get(*entry).is_some())
            {
                problems.add(format!(
                    "agent.providers.{name}.{entry} borrows this provider's brokered route, \
                     which takes its key in {takes}, and the {entry} tool sends it as \
                     Authorization: Bearer"
                ));
            }
        }
        Ok(_) => {}
    }
    if !brokered
        && let Some(key) = ROUTE_KEYS
            .into_iter()
            .find(|key| definition.get(*key).is_some())
    {
        problems.add(format!(
            "agent.providers.{name}.{key} applies to a brokered route, and this provider is \
             not brokered, so its key crosses whole"
        ));
    }
}

/// Reads the operator's provider definitions, which are passed through as they
/// are written.
///
/// Each value is handed to the agent unread, so only the shape this depends on
/// is checked: a name mapping to an object, `kind` and `images`, which errand
/// translates into the agent's own configuration, and `discover` and `usage`,
/// which errand reads itself. Naming the fields here would mean
/// refusing one the agent had just learned, and this is not the schema's owner.
fn validate_providers(source: &Map<String, Value>, problems: &mut Problems) -> Map<String, Value> {
    let Some(raw) = source.get("providers") else {
        return Map::new();
    };
    let Some(definitions) = raw.as_object() else {
        problems.add("agent.providers must be an object of provider definitions, keyed by name");
        return Map::new();
    };

    let mut defined = Map::new();
    for (name, definition) in definitions {
        if name.trim().is_empty() {
            problems.add("agent.providers has a definition with no name");
            continue;
        }
        if !definition.is_object() {
            problems.add(format!(
                "agent.providers.{name} must be an object describing the provider"
            ));
            continue;
        }
        validate_provider_id(name, definition, problems);
        if let Some(flag) = definition.get("broker")
            && !flag.is_boolean()
        {
            problems.add(format!(
                "agent.providers.{name}.broker must be true or false"
            ));
        }
        if let Some(kind) = definition.get("kind") {
            let known = kind
                .as_str()
                .is_some_and(|kind| schema::defaults::CUSTOM_PROVIDER_KINDS.contains(&kind));
            if !known {
                problems.add(format!(
                    "agent.providers.{name}.kind must be one of: {}",
                    schema::defaults::CUSTOM_PROVIDER_KINDS.join(", ")
                ));
            }
        }
        validate_route(name, definition, problems);
        validate_kage_options(name, definition, problems);
        // A named variable is filled from the credential, so one without it
        // has nothing to carry, and a session started with it cannot launch.
        let filled = |key: &str| {
            definition
                .get(key)
                .and_then(Value::as_str)
                .is_some_and(|value| !value.trim().is_empty())
        };
        if filled("credentialName") && !filled("credential") {
            problems.add(format!(
                "agent.providers.{name}.credentialName names a variable, but there is no \
                 credential to put in it: add agent.providers.{name}.credential or remove \
                 credentialName"
            ));
        }
        for (entry, optional, words) in MEDIA_ENTRIES {
            validate_media(name, definition, entry, optional, words, problems);
        }
        match Discovery::of(name, definition) {
            Err(found) => {
                for problem in found {
                    problems.add(problem);
                }
            }
            Ok(Some(_)) if definition.get("baseUrl").and_then(Value::as_str).is_none() => {
                problems.add(format!(
                    "agent.providers.{name}.discover needs a baseUrl to ask under"
                ));
            }
            Ok(_) => {}
        }
        match UsageShape::of(name, definition) {
            Err(found) => {
                for problem in found {
                    problems.add(problem);
                }
            }
            Ok(Some(shape)) => {
                let has = |key: &str| definition.get(key).and_then(Value::as_str).is_some();
                if !has("credential") {
                    problems.add(format!(
                        "agent.providers.{name}.usage needs a credential to ask with"
                    ));
                }
                if shape != UsageShape::Zai && !has("baseUrl") {
                    problems.add(format!(
                        "agent.providers.{name}.usage needs a baseUrl to ask under"
                    ));
                }
            }
            Ok(None) => {}
        }
        defined.insert(name.trim().to_owned(), definition.clone());
    }
    for (entry, ..) in MEDIA_ENTRIES {
        validate_single_carrier(&defined, entry, problems);
    }
    defined
}

/// Refuses a provider switch or a model option kage would not read.
///
/// The writer leaves out what it cannot pass on rather than have kage refuse
/// the whole file, so a value it cannot read would otherwise be dropped
/// without a word and look as though it took.
fn validate_kage_options(name: &str, definition: &Value, problems: &mut Problems) {
    for (spelled, _) in schema::defaults::CUSTOM_PROVIDER_FLAGS {
        if definition
            .get(spelled)
            .is_some_and(|flag| !flag.is_boolean())
        {
            problems.add(format!(
                "agent.providers.{name}.{spelled} must be true or false"
            ));
        }
    }
    let models = definition.get("models").and_then(Value::as_array);
    for (index, model) in models.into_iter().flatten().enumerate() {
        validate_model_entry(
            &format!("agent.providers.{name}.models[{index}]"),
            model,
            problems,
        );
    }
    if let Some(defaults) = definition
        .get("discover")
        .and_then(|found| found.get("defaults"))
    {
        validate_model_entry(
            &format!("agent.providers.{name}.discover.defaults"),
            defaults,
            problems,
        );
    }
}

/// Refuses a model's `interleaved` or `cost` that kage would not read.
fn validate_model_entry(place: &str, model: &Value, problems: &mut Problems) {
    if let Some(field) = model.get("interleaved")
        && !field
            .as_str()
            .is_some_and(|field| schema::defaults::INTERLEAVED_FIELDS.contains(&field))
    {
        problems.add(format!(
            "{place}.interleaved must be one of: {}",
            schema::defaults::INTERLEAVED_FIELDS.join(", ")
        ));
    }
    if let Some(cost) = model.get("cost") {
        validate_cost(place, cost, problems);
    }
}

/// Refuses a model's prices unless input and output are both given, and
/// every price given is a number no less than zero.
fn validate_cost(place: &str, cost: &Value, problems: &mut Problems) {
    let Some(cost) = cost.as_object() else {
        problems.add(format!(
            "{place}.cost must be an object of prices per million tokens"
        ));
        return;
    };
    for (index, (spelled, kage)) in schema::defaults::MODEL_COSTS.into_iter().enumerate() {
        match cost.get(spelled).or_else(|| cost.get(kage)) {
            None if index < 2 => problems.add(format!(
                "{place}.cost needs {spelled}, since kage prices a model only with both \
                 input and output"
            )),
            None => {}
            Some(price) if price.as_f64().is_some_and(|price| price >= 0.0) => {}
            Some(_) => problems.add(format!(
                "{place}.cost.{spelled} must be a price in dollars per million tokens, \
                 no less than zero"
            )),
        }
    }
}

/// The media entries a provider may carry: the entry, its optional keys,
/// and the tool and endpoint a message names. `editModel` is the model
/// kage's `edit_image` asks for, since an edit server often names its
/// models apart from the images it draws.
const MEDIA_ENTRIES: [(&str, &[&str], (&str, &str)); 3] = [
    ("images", &["editModel"], ("image", "images")),
    ("speech", &["voice"], ("speech", "speech")),
    ("music", &[], ("music", "music")),
];

/// Refuses more than one provider carrying `entry`, naming them all, since
/// the agent can be pointed at only one endpoint per tool.
fn validate_single_carrier(defined: &Map<String, Value>, entry: &str, problems: &mut Problems) {
    let carriers: Vec<&str> = defined
        .iter()
        .filter(|(_, definition)| definition.get(entry).is_some())
        .map(|(name, _)| name.as_str())
        .collect();
    if carriers.len() > 1 {
        problems.add(format!(
            "agent.providers: only one provider may carry {entry}, and {} do",
            carriers.join(", ")
        ));
    }
}

/// Reads what one of kage's media tools needs from a provider, which errand
/// translates into the agent's own configuration: an object named `entry`
/// naming the model every call asks for, plus the `optional` keys the entry
/// may carry. `tool` names the tool and `api` the endpoint in a message.
///
/// The endpoint must speak an `OpenAI`-shaped API, which an `anthropic` kind
/// does not, and errand must be able to name it, which it cannot for a
/// provider a plugin registers. Which of kage's own providers speak it is
/// kage's to say, so that is checked against its list once the backend is
/// probed. One provider may carry several entries.
fn validate_media(
    name: &str,
    definition: &Value,
    entry: &str,
    optional: &[&str],
    (tool, api): (&str, &str),
    problems: &mut Problems,
) {
    let Some(media) = definition.get(entry) else {
        return;
    };
    let place = format!("agent.providers.{name}.{entry}");
    let Some(fields) = media.as_object() else {
        problems.add(format!("{place} must be an object naming a model"));
        return;
    };
    let known: Vec<&str> = std::iter::once("model")
        .chain(optional.iter().copied())
        .collect();
    reject_unknown(fields, &known, &place, problems);
    let _ = required_string(fields, "model", &place, problems);
    for key in optional {
        let _ = optional_string(fields, key, &place, problems);
    }
    if definition.get("extension").and_then(Value::as_bool) == Some(true) {
        problems.add(format!(
            "{place} needs an endpoint errand writes for the agent, and a provider a plugin \
             registers has none"
        ));
    }
    if definition.get("extension").and_then(Value::as_bool) != Some(true)
        && !["baseUrl", "credential"].iter().any(|field| {
            definition
                .get(*field)
                .and_then(Value::as_str)
                .is_some_and(|value| !value.trim().is_empty())
        })
    {
        problems.add(format!(
            "{place} needs a baseUrl, or a credential when kage already knows the provider; \
             otherwise sessions run without the {tool} tool"
        ));
    }
    if definition.get("kind").and_then(Value::as_str) == Some("anthropic") {
        problems.add(format!(
            "{place} needs a provider that speaks the OpenAI API: the Anthropic API has no \
             {api} endpoint"
        ));
    }
}

/// Reads the models a session falls back to, each a name for one.
fn validate_fallback(source: &Map<String, Value>, problems: &mut Problems) -> Vec<String> {
    let Some(raw) = source.get("fallback") else {
        return Vec::new();
    };
    let Some(entries) = raw.as_array() else {
        problems.add("agent.fallback must be a list of models, in the order to try them");
        return Vec::new();
    };
    let mut models = Vec::new();
    for entry in entries {
        match entry.as_str().map(str::trim) {
            Some(model) if !model.is_empty() => models.push(model.to_owned()),
            _ => problems.add("agent.fallback contains an entry that does not name a model"),
        }
    }
    models
}

/// Reads a list of command patterns the agent may not run.
///
/// Each is checked as a glob here rather than left to the agent, which would
/// only refuse a pattern that fails to compile when a tool call happens to
/// reach it. An unusable pattern is a guard the operator believes is up.
fn validate_deny(source: &Map<String, Value>, problems: &mut Problems) -> Vec<String> {
    let Some(raw) = source.get("deny") else {
        return Vec::new();
    };
    let Some(entries) = raw.as_array() else {
        problems.add("agent.deny must be a list of command patterns");
        return Vec::new();
    };
    let mut patterns = Vec::new();
    for entry in entries {
        let Some(pattern) = entry.as_str().map(str::trim) else {
            problems.add("agent.deny contains an entry that does not name a command pattern");
            continue;
        };
        if pattern.is_empty() {
            problems.add("agent.deny contains an empty pattern, which would refuse everything");
            continue;
        }
        if !compiles_as_glob(pattern) {
            problems.add(format!(
                "agent.deny entry {pattern:?} is not a usable pattern: a bracket, brace or \
                 parenthesis is left open"
            ));
            continue;
        }
        patterns.push(pattern.to_owned());
    }
    patterns
}

/// Whether a glob's grouping is balanced.
///
/// A full glob compiler is not worth a dependency for one check, and this is
/// the mistake worth catching: a pattern with an unclosed group is refused
/// by the agent at launch, which ends the session rather than the command.
/// Anything subtler is left to the agent, which refuses a pattern it cannot
/// use the same way.
fn compiles_as_glob(pattern: &str) -> bool {
    let (mut square, mut curly, mut round) = (0_i32, 0_i32, 0_i32);
    let mut characters = pattern.chars();
    while let Some(character) = characters.next() {
        match character {
            // An escaped bracket is a literal one, not a group.
            '\\' => {
                characters.next();
            }
            '[' => square += 1,
            ']' => square -= 1,
            '{' => curly += 1,
            '}' => curly -= 1,
            '(' => round += 1,
            ')' => round -= 1,
            _ => {}
        }
    }
    square == 0 && curly == 0 && round == 0
}

/// Reads the tools the agent may not call at all.
///
/// Named as the agent calls them, so the set is checked against the tools
/// this build of the agent registers. A typo would otherwise write a rule
/// for a tool that does not exist and read as one that does.
fn validate_denied_tools(source: &Map<String, Value>, problems: &mut Problems) -> Vec<String> {
    let Some(raw) = source.get("deniedTools") else {
        return Vec::new();
    };
    let Some(entries) = raw.as_array() else {
        problems.add("agent.deniedTools must be a list of tool names");
        return Vec::new();
    };
    let mut tools = Vec::new();
    for entry in entries {
        match entry.as_str().map(str::trim) {
            Some(tool) if !tool.is_empty() => tools.push(tool.to_owned()),
            _ => problems.add("agent.deniedTools contains an entry that does not name a tool"),
        }
    }
    tools
}

/// Reads the short names for models, which must be names standing for text.
fn validate_aliases(
    source: &Map<String, Value>,
    problems: &mut Problems,
) -> BTreeMap<String, String> {
    let Some(raw) = source.get("aliases") else {
        return BTreeMap::new();
    };
    let Some(entries) = raw.as_object() else {
        problems.add("agent.aliases must be an object of short names to models");
        return BTreeMap::new();
    };

    let mut aliases = BTreeMap::new();
    for (name, target) in entries {
        let short = name.trim();
        if short.is_empty() {
            problems.add("agent.aliases has a name that is empty");
            continue;
        }
        // A name with a colon in it could never be typed: the colon is where
        // the thinking level starts, so the name would be read as ending
        // before it.
        if short.contains(':') {
            problems.add(format!(
                "agent.aliases.{name} cannot hold a colon, which starts the thinking level"
            ));
            continue;
        }
        match target {
            Value::String(text) if !text.trim().is_empty() => {
                aliases.insert(short.to_owned(), text.trim().to_owned());
            }
            _ => problems.add(format!("agent.aliases.{name} must name a model")),
        }
    }
    aliases
}

fn validate_agent(
    raw: &Map<String, Value>,
    starts_sessions: bool,
    problems: &mut Problems,
) -> AgentConfig {
    let source = section(raw, "agent");
    reject_unknown(&source, &KNOWN_AGENT, "agent", problems);

    // Said before the unknown-key refusal would call them typos: they were
    // real keys until a provider became one thing described in one place.
    for moved in ["credential", "credentialName"] {
        if source.contains_key(moved) {
            let provider = source
                .get("provider")
                .and_then(Value::as_str)
                .unwrap_or("<provider>");
            problems.add(format!(
                "agent.{moved} has moved into the provider it belongs to. Write it as \
                 agent.providers.{provider}.{moved} instead"
            ));
        }
    }
    // Same courtesy for the pi-era key: answered with where the idea went.
    if source.contains_key("extensions") {
        problems.add(
            "agent.extensions is gone with pi. Name kage plugin files with agent.plugins instead",
        );
    }

    let agent = AgentConfig {
        provider: required_string(&source, "provider", "agent", problems),
        model: optional_string(&source, "model", "agent", problems),
        vision_model: optional_string(&source, "visionModel", "agent", problems),
        image_gen: optional_string(&source, "imageGen", "agent", problems),
        speech_gen: optional_string(&source, "speechGen", "agent", problems),
        delegate: validate_delegate(&source, problems),
        rules_path: optional_absolute_path(&source, "rulesPath", "agent", problems),
        max_provider_retries: positive_as(
            &source,
            "maxProviderRetries",
            schema::defaults::MAX_PROVIDER_RETRIES,
            "agent",
            problems,
        ),
        providers: validate_providers(&source, problems),
        plugins: validate_plugins(&source, problems),
        aliases: validate_aliases(&source, problems),
        fallback: validate_fallback(&source, problems),
        deny: validate_deny(&source, problems),
        denied_tools: validate_denied_tools(&source, problems),
    };

    // A provider a session starts on that nothing describes is a session that
    // cannot reach a model, which is worth saying here rather than at launch.
    if !agent.provider.is_empty() && !agent.providers.contains_key(&agent.provider) {
        let named = agent
            .providers
            .keys()
            .map(String::as_str)
            .collect::<Vec<_>>()
            .join(", ");
        problems.add(if named.is_empty() {
            format!(
                "agent.provider is {} but agent.providers describes none",
                agent.provider
            )
        } else {
            format!(
                "agent.provider is {} but agent.providers describes only {named}",
                agent.provider
            )
        });
    }
    // A head starts no session and holds no key, so the provider it names is
    // only a definition to pass on. A daemon that starts sessions needs the
    // provider it starts on to be reachable. Another may be described without
    // a credential: the agent is given the description and no route, which is
    // the operator's business rather than a refusal.
    if starts_sessions
        && !agent.provider.is_empty()
        && agent.providers.contains_key(&agent.provider)
        && !agent.is_extension_provider(&agent.provider)
        && agent.credential_of(&agent.provider).is_none()
    {
        problems.add(format!(
            "agent.providers.{}.credential is required: it is the provider a session starts on",
            agent.provider
        ));
    }
    agent
}

/// Reads the delegation settings, which the whole section may omit.
///
/// Naming no model is the same as having no section: there is nothing to ask,
/// so nothing is offered to the agent.
fn validate_delegate(
    source: &Map<String, Value>,
    problems: &mut Problems,
) -> Option<DelegateConfig> {
    source.get("delegate")?;
    let section = section(source, "delegate");
    reject_unknown(&section, &KNOWN_DELEGATE, "agent.delegate", problems);

    Some(DelegateConfig {
        model: required_string(&section, "model", "agent.delegate", problems),
        per_turn: positive_as(
            &section,
            "perTurn",
            schema::defaults::DELEGATE_PER_TURN,
            "agent.delegate",
            problems,
        ),
        deadline_ms: positive_as(
            &section,
            "deadlineMs",
            schema::defaults::DELEGATE_DEADLINE_MS,
            "agent.delegate",
            problems,
        ),
        base_url: optional_string(&section, "baseUrl", "agent.delegate", problems),
    })
}

/// Reads the forge identity, which the whole section may omit.
///
/// Present but incomplete is a problem rather than a partial identity: a
/// session that pushes as half of somebody is worse than one that cannot push.
/// The `github` spelling is still read, as a forge of the `github` type, and
/// naming both spellings is a refusal rather than a shadowing.
fn validate_forge(raw: &Map<String, Value>, problems: &mut Problems) -> Option<ForgeConfig> {
    let named = raw.get("forge").is_some();
    let deprecated = raw.get("github").is_some();
    if named && deprecated {
        problems.add(
            "forge and github cannot both be set: `github` is the deprecated spelling of `forge` \
             with \"type\": \"github\"",
        );
    }
    if !named && !deprecated {
        return None;
    }
    let key = if named { "forge" } else { "github" };
    let source = section(raw, key);
    if named {
        reject_unknown(&source, &KNOWN_FORGE, "forge", problems);
    } else {
        reject_unknown(&source, &KNOWN_GITHUB, "github", problems);
    }

    let kind = read_forge_kind(&source, key, problems);
    let url = kind.and_then(|kind| read_forge_url(&source, key, kind, problems));
    let app = kind.and_then(|kind| validate_forge_app(&source, key, kind, problems));

    Some(ForgeConfig {
        kind: kind.unwrap_or(ForgeKind::Github),
        url,
        token: required_token(&source, key, problems),
        user_name: forge_identity(&source, "userName", key, problems),
        user_email: forge_identity(&source, "userEmail", key, problems),
        trigger: validate_forge_trigger(&source, key, problems),
        app,
    })
}

fn forge_identity(
    source: &Map<String, Value>,
    field: &str,
    key: &str,
    problems: &mut Problems,
) -> String {
    let value = required_string(source, field, key, problems);
    // These values are written unquoted into a git configuration file.
    if source
        .get(field)
        .and_then(Value::as_str)
        .is_some_and(|raw| {
            raw.chars()
                .any(|c| c.is_control() || matches!(c, '"' | '\\' | '#' | ';'))
        })
    {
        problems.add(format!(
            "{key}.{field} contains characters that cannot safely be written to git configuration"
        ));
    }
    value
}

/// Reads which forge the section names, GitHub when it names none.
fn read_forge_kind(
    source: &Map<String, Value>,
    key: &str,
    problems: &mut Problems,
) -> Option<ForgeKind> {
    match source.get("type") {
        None => Some(ForgeKind::Github),
        Some(Value::String(kind)) => match kind.as_str() {
            "github" => Some(ForgeKind::Github),
            "forgejo" => Some(ForgeKind::Forgejo),
            other => {
                problems.add(format!(
                    "{key}.type is `{other}`; a forge is `github` or `forgejo`"
                ));
                None
            }
        },
        Some(_) => {
            problems.add(format!("{key}.type must be \"github\" or \"forgejo\""));
            None
        }
    }
}

/// Reads the instance's address, which only a Forgejo forge has.
///
/// Kept as a scheme, a host with an optional port, and any path the instance
/// is mounted under: every address the daemon builds later, from the API to a
/// clone URL, is that address with a suffix on, so anything else accepted
/// here would be misbuilt there.
fn read_forge_url(
    source: &Map<String, Value>,
    key: &str,
    kind: ForgeKind,
    problems: &mut Problems,
) -> Option<String> {
    let written = match (kind, source.get("url")) {
        (ForgeKind::Github, None) => return None,
        (ForgeKind::Github, Some(_)) => {
            problems.add(format!(
                "{key}.url names nothing errand can reach: GitHub is always github.com, and \
                 `type: \"forgejo\"` is what chooses an instance"
            ));
            return None;
        }
        (ForgeKind::Forgejo, None) => {
            problems.add(format!(
                "{key}.url is required for a Forgejo forge: the instance's address, as \
                 \"https://forge.example.com\""
            ));
            return None;
        }
        (ForgeKind::Forgejo, Some(Value::String(written))) => written,
        (ForgeKind::Forgejo, Some(_)) => {
            problems.add(format!(
                "{key}.url must be the instance's address, as \"https://forge.example.com\""
            ));
            return None;
        }
    };
    if written
        .chars()
        .any(|c| c.is_control() || matches!(c, '"' | '\\'))
    {
        problems.add(format!(
            "{key}.url contains characters that cannot safely be used in a URL or git configuration"
        ));
        return None;
    }
    let written = written.trim();
    if written.chars().any(char::is_whitespace) {
        problems.add(format!("{key}.url must not contain whitespace"));
        return None;
    }
    let Some((scheme, rest)) = written.split_once("://") else {
        problems.add(format!(
            "{key}.url must start with its scheme, as \"https://forge.example.com\""
        ));
        return None;
    };
    if scheme != "http" && scheme != "https" {
        problems.add(format!(
            "{key}.url must be an http or https address, not \"{scheme}://\""
        ));
        return None;
    }
    let rest = rest.trim_end_matches('/');
    if rest.contains('?') || rest.contains('#') {
        problems.add(format!(
            "{key}.url is the instance's address alone: a query or a fragment has no place in \"https://forge.example.com\""
        ));
        return None;
    }
    let authority = rest.split('/').next().unwrap_or("");
    let parsed = reqwest::Url::parse(written);
    let valid = parsed.as_ref().is_ok_and(|url| {
        url.host().is_some()
            && url.username().is_empty()
            && url.password().is_none()
            && url.port() != Some(0)
    });
    if !valid || authority.is_empty() || authority.contains('@') || authority.ends_with(':') {
        problems.add(format!(
            "{key}.url must name a valid instance host and port, as \"https://forge.example.com\""
        ));
        return None;
    }
    Some(format!("{scheme}://{rest}"))
}

/// Reads the forge App a session's credential is minted from, if one is
/// named. A GitHub App is the only kind there is, so naming one for a
/// Forgejo forge is refused rather than read and ignored.
fn validate_forge_app(
    source: &Map<String, Value>,
    key: &str,
    kind: ForgeKind,
    problems: &mut Problems,
) -> Option<ForgeAppConfig> {
    source.get("app")?;
    if kind == ForgeKind::Forgejo {
        problems.add(format!(
            "{key}.app mints GitHub App installation tokens, which Forgejo has no equivalent of, \
             so there is nothing to mint from there; leave it out and sessions hold {key}.token"
        ));
        return None;
    }
    let app = section(source, "app");
    reject_unknown(
        &app,
        &[
            "appId",
            "installationId",
            "privateKeyPath",
            "permissions",
            "repositories",
        ],
        &format!("{key}.app"),
        problems,
    );
    let id = |field: &str, problems: &mut Problems| {
        let read = match app.get(field) {
            Some(Value::Number(number)) => number.as_u64(),
            Some(Value::String(written)) => written.trim().parse::<u64>().ok(),
            _ => None,
        };
        match read {
            Some(id) if id > 0 => id,
            _ => {
                problems.add(format!(
                    "{key}.app.{field} must be the number GitHub shows for it"
                ));
                0
            }
        }
    };
    let app_id = id("appId", problems);
    let installation_id = id("installationId", problems);
    let private_key_path = required_string(&app, "privateKeyPath", &format!("{key}.app"), problems);
    if !private_key_path.is_empty() && !is_absolute(&private_key_path) {
        problems.add(format!("{key}.app.privateKeyPath must be an absolute path"));
    }
    let mut permissions = BTreeMap::new();
    match app.get("permissions") {
        None => {}
        Some(Value::Object(written)) => {
            for (name, level) in written {
                match level.as_str() {
                    Some(level @ ("read" | "write")) if !name.trim().is_empty() => {
                        permissions.insert(name.clone(), level.to_owned());
                    }
                    _ => problems.add(format!(
                        "{key}.app.permissions.{name} must be \"read\" or \"write\""
                    )),
                }
            }
        }
        Some(_) => problems.add(format!(
            "{key}.app.permissions must map a permission to \"read\" or \"write\", as \
             {{ \"contents\": \"write\" }}"
        )),
    }
    let repositories = id_list(&app, "repositories", &format!("{key}.app"), problems);
    for repository in &repositories {
        if repository.contains('/') {
            problems.add(format!(
                "{key}.app.repositories names `{repository}`, but a repository is named here \
                 without its owner, which is the installation's"
            ));
        }
    }
    Some(ForgeAppConfig {
        app_id,
        installation_id,
        private_key_path,
        permissions,
        repositories,
    })
}

/// Reads who may ask for work from the forge, if anybody.
///
/// A wildcard is refused rather than read: on a public repository anyone can
/// comment, so "anyone" would mean running whatever a stranger wrote.
fn validate_forge_trigger(
    source: &Map<String, Value>,
    key: &str,
    problems: &mut Problems,
) -> Option<ForgeTrigger> {
    source.get("trigger")?;
    let trigger = section(source, "trigger");
    reject_unknown(
        &trigger,
        &["allowedUsers", "repositories", "on"],
        &format!("{key}.trigger"),
        problems,
    );
    let allowed_users = id_list(
        &trigger,
        "allowedUsers",
        &format!("{key}.trigger"),
        problems,
    );
    let repositories = id_list(
        &trigger,
        "repositories",
        &format!("{key}.trigger"),
        problems,
    );
    for repository in &repositories {
        let named = repository.split_once('/').is_some_and(|(owner, name)| {
            !owner.is_empty() && !name.is_empty() && !name.contains('/')
        });
        if !named {
            problems.add(format!(
                "{key}.trigger.repositories names `{repository}`, which is not `owner/repo` or \
                 `owner/*`"
            ));
        }
    }
    let on = match trigger.get("on") {
        None => vec!["mention".to_owned(), "assign".to_owned()],
        Some(_) => id_list(&trigger, "on", &format!("{key}.trigger"), problems),
    };
    for starts in &on {
        if starts != "mention" && starts != "assign" {
            problems.add(format!(
                "{key}.trigger.on names `{starts}`; what starts a session is `mention` or `assign`"
            ));
        }
    }
    if on.is_empty() {
        problems.add(format!(
            "{key}.trigger.on names nothing, so nothing would ever start a session"
        ));
    }
    if allowed_users.is_empty() {
        problems.add(format!(
            "{key}.trigger.allowedUsers must name the logins that may ask for work"
        ));
    }
    if allowed_users.iter().any(|login| login == "*") {
        problems.add(format!(
            "{key}.trigger.allowedUsers cannot be \"*\": anyone can comment on a public \
             repository, and every session runs code"
        ));
    }
    Some(ForgeTrigger {
        allowed_users,
        repositories,
        on_mention: on.iter().any(|starts| starts == "mention"),
        on_assign: on.iter().any(|starts| starts == "assign"),
    })
}

/// Reads the paths granted on top of the generated policy, if any.
fn validate_policy_extra(
    source: &Map<String, Value>,
    problems: &mut Problems,
) -> Option<PolicyExtraConfig> {
    source.get("policyExtra")?;
    let extra = section(source, "policyExtra");
    reject_unknown(&extra, &KNOWN_POLICY_EXTRA, "sandbox.policyExtra", problems);

    let read = path_list(&extra, "read", "sandbox.policyExtra", problems);
    let write = path_list(&extra, "write", "sandbox.policyExtra", problems);
    let execute = path_list(&extra, "execute", "sandbox.policyExtra", problems);

    if read.is_empty() && write.is_empty() && execute.is_empty() {
        problems.add("sandbox.policyExtra is set but grants nothing; remove it, or name a path");
    }
    Some(PolicyExtraConfig {
        read,
        write,
        execute,
    })
}

/// Reads the kage plugins named for every session, if any.
///
/// Each entry names one `.lua` file on the host and the capabilities the
/// operator grants it. A missing grant is not refused: a plugin left without
/// what it needs disables itself at load, saying so.
fn validate_plugins(source: &Map<String, Value>, problems: &mut Problems) -> Vec<PluginConfig> {
    let Some(Value::Array(entries)) = source.get("plugins") else {
        if source.get("plugins").is_some() {
            problems.add("agent.plugins must be a list of plugin entries");
        }
        return Vec::new();
    };
    let mut plugins = Vec::new();
    for (index, entry) in entries.iter().enumerate() {
        let Some(fields) = entry.as_object() else {
            problems.add(format!(
                "agent.plugins[{index}] must be an object with a path"
            ));
            continue;
        };
        reject_unknown(
            fields,
            &["path", "capabilities"],
            &format!("agent.plugins[{index}]"),
            problems,
        );
        let Some(Value::String(path)) = fields.get("path") else {
            problems.add(format!("agent.plugins[{index}].path is required"));
            continue;
        };
        let path = path.trim();
        if !is_absolute(path) {
            problems.add(format!(
                "agent.plugins[{index}].path must be an absolute path, got {path}"
            ));
            continue;
        }
        if std::path::Path::new(path).extension() != Some(std::ffi::OsStr::new("lua")) {
            problems.add(format!(
                "agent.plugins[{index}].path must name a .lua file, got {path}"
            ));
            continue;
        }
        let mut capabilities = Vec::new();
        match fields.get("capabilities") {
            None => {}
            Some(Value::Array(grants)) => {
                for grant in grants {
                    match grant
                        .as_str()
                        .map(str::trim)
                        .filter(|name| !name.is_empty())
                    {
                        Some(name) => capabilities.push(name.to_owned()),
                        None => problems.add(format!(
                            "agent.plugins[{index}].capabilities contains an entry that is not a \
                             capability name"
                        )),
                    }
                }
            }
            Some(_) => problems.add(format!(
                "agent.plugins[{index}].capabilities must be a list of capability names"
            )),
        }
        plugins.push(PluginConfig {
            path: resolve(path),
            capabilities,
        });
    }
    plugins
}

fn validate_path_extra(
    source: &Map<String, Value>,
    problems: &mut Problems,
) -> Option<Vec<String>> {
    source.get("pathExtra")?;
    let paths = path_list(source, "pathExtra", "sandbox", problems);
    if paths.is_empty() && problems.found.is_empty() {
        problems.add("sandbox.pathExtra is set but names nothing; remove it, or name a directory");
    }
    Some(paths)
}

/// Reads the variables set in every session's environment, if any.
///
/// `PATH` and `HOME` are refused rather than merged: the policy sets both to
/// paths it places, and a session pointed at anything else would be naming
/// paths no grant covers.
fn validate_sandbox_env(
    source: &Map<String, Value>,
    problems: &mut Problems,
) -> Option<BTreeMap<String, String>> {
    source.get("env")?;
    let entries = section(source, "env");

    let mut env = BTreeMap::new();
    for (name, value) in &entries {
        if !is_env_name(name) {
            problems.add(format!("sandbox.env.{name} is not a variable name"));
            continue;
        }
        if SET_BY_THE_POLICY.contains(&name.as_str()) {
            problems.add(format!(
                "sandbox.env must not set {name}, which the policy sets itself"
            ));
            continue;
        }
        match value {
            Value::String(text) => {
                env.insert(name.clone(), text.clone());
            }
            _ => problems.add(format!("sandbox.env.{name} must be a string")),
        }
    }

    if env.is_empty() && problems.found.is_empty() {
        problems.add("sandbox.env is set but names nothing; remove it, or name a variable");
    }
    Some(env)
}

#[expect(clippy::too_many_lines, reason = "one field per sandbox setting")]
fn validate_sandbox(raw: &Map<String, Value>, problems: &mut Problems) -> SandboxConfig {
    let source = section(raw, "sandbox");
    reject_unknown(&source, &KNOWN_SANDBOX, "sandbox", problems);

    let backend = one_of(
        &source,
        "backend",
        parse_backend,
        "podman, bailey, incus",
        schema::defaults::BACKEND,
        "sandbox",
        problems,
    );
    let network = one_of(
        &source,
        "network",
        parse_network,
        "restricted, none",
        schema::defaults::NETWORK,
        "sandbox",
        problems,
    );

    SandboxConfig {
        backend,
        require_full_enforcement: flag(
            &source,
            "requireFullEnforcement",
            schema::defaults::REQUIRE_FULL_ENFORCEMENT,
            "sandbox",
            problems,
        ),
        network,
        egress_ports: ports(
            &source,
            "egressPorts",
            Vec::from(schema::defaults::EGRESS_PORTS),
            "sandbox",
            problems,
        ),
        egress: validate_egress(&source, problems),
        hide_host_address: flag(
            &source,
            "hideHostAddress",
            schema::defaults::HIDE_HOST_ADDRESS,
            "sandbox",
            problems,
        ),
        image: optional_string(&source, "image", "sandbox", problems)
            .unwrap_or_else(|| schema::defaults::IMAGE.to_owned()),
        incus: validate_incus(&source, problems),
        memory: size(
            &source,
            "memory",
            schema::defaults::MEMORY,
            "sandbox",
            problems,
        ),
        cpus: positive(&source, "cpus", schema::defaults::CPUS, "sandbox", problems),
        pids: positive_as(&source, "pids", schema::defaults::PIDS, "sandbox", problems),
        file_max: size(
            &source,
            "fileMax",
            schema::defaults::FILE_MAX,
            "sandbox",
            problems,
        ),
        tmp_size: size(
            &source,
            "tmpSize",
            schema::defaults::TMP_SIZE,
            "sandbox",
            problems,
        ),
        shm_size: size(
            &source,
            "shmSize",
            schema::defaults::SHM_SIZE,
            "sandbox",
            problems,
        ),
        disk_tmp: flag(
            &source,
            "diskTmp",
            schema::defaults::DISK_TMP,
            "sandbox",
            problems,
        ),
        disk: size(&source, "disk", schema::defaults::DISK, "sandbox", problems),
        disk_check_ms: positive_as(
            &source,
            "diskCheckMs",
            schema::defaults::DISK_CHECK_MS,
            "sandbox",
            problems,
        ),
        grace_period_ms: positive_as(
            &source,
            "gracePeriodMs",
            schema::defaults::GRACE_PERIOD_MS,
            "sandbox",
            problems,
        ),
        policy_extra: validate_policy_extra(&source, problems),
        path_extra: validate_path_extra(&source, problems),
        env: validate_sandbox_env(&source, problems),
    }
}

/// The Incus settings, defaulted when the block is absent.
fn validate_incus(source: &Map<String, Value>, problems: &mut Problems) -> IncusConfig {
    let Some(raw) = source.get("incus") else {
        return IncusConfig::default();
    };
    let Some(incus) = raw.as_object() else {
        problems.add("sandbox.incus must be an object");
        return IncusConfig::default();
    };
    reject_unknown(incus, &KNOWN_INCUS, "sandbox.incus", problems);

    let guest_uid = positive_as(
        incus,
        "guestUid",
        schema::defaults::INCUS_GUEST_UID,
        "sandbox.incus",
        problems,
    );
    if guest_uid > u32::from(u16::MAX) {
        problems.add("sandbox.incus.guestUid must be a uid a guest can hold");
    }

    IncusConfig {
        project: optional_string(incus, "project", "sandbox.incus", problems)
            .unwrap_or_else(|| schema::defaults::INCUS_PROJECT.to_owned()),
        image: optional_string(incus, "image", "sandbox.incus", problems)
            .unwrap_or_else(|| schema::defaults::INCUS_IMAGE.to_owned()),
        golden: optional_string(incus, "golden", "sandbox.incus", problems),
        root_size: size(
            incus,
            "rootSize",
            schema::defaults::INCUS_ROOT_SIZE,
            "sandbox.incus",
            problems,
        ),
        guest_uid,
    }
}

/// The egress bounding, defaulting to the brokered pass-through.
///
/// An allowlist entry that is not a hostname is refused rather than passed to
/// the broker, since a broker told to permit a malformed host either permits
/// nothing or, worse, permits more than was meant.
fn validate_egress(source: &Map<String, Value>, problems: &mut Problems) -> EgressConfig {
    let Some(raw) = source.get("egress") else {
        return default_egress();
    };
    let Some(egress) = raw.as_object() else {
        problems.add("sandbox.egress must be an object with mode and allow");
        return default_egress();
    };
    reject_unknown(egress, &KNOWN_EGRESS, "sandbox.egress", problems);

    let mode = one_of(
        egress,
        "mode",
        parse_egress_mode,
        "open, proxy",
        schema::defaults::EGRESS_MODE,
        "sandbox.egress",
        problems,
    );

    let mut allow = Vec::new();
    match egress.get("allow") {
        None => {}
        Some(Value::Array(entries)) => {
            for entry in entries {
                match entry {
                    Value::String(text) => {
                        let value = text.trim();
                        if value == "*" {
                            allow.push(value.to_owned());
                        } else if is_egress_host(value) {
                            allow.push(value.to_lowercase());
                        } else {
                            problems.add(format!(
                                "sandbox.egress.allow entry {} is not a hostname",
                                json_of(entry)
                            ));
                        }
                    }
                    other => problems.add(format!(
                        "sandbox.egress.allow entry {} is not a hostname",
                        json_of(other)
                    )),
                }
            }
        }
        Some(_) => problems.add("sandbox.egress.allow must be a list of hostnames"),
    }

    let allow_internal = match egress.get("allowInternal") {
        None => schema::defaults::EGRESS_ALLOW_INTERNAL,
        Some(Value::Bool(value)) => *value,
        Some(_) => {
            problems.add("sandbox.egress.allowInternal must be true or false");
            schema::defaults::EGRESS_ALLOW_INTERNAL
        }
    };

    EgressConfig {
        mode,
        allow,
        allow_internal,
    }
}

fn default_egress() -> EgressConfig {
    EgressConfig {
        mode: schema::defaults::EGRESS_MODE,
        allow: schema::defaults::EGRESS_ALLOW
            .iter()
            .map(|host| (*host).to_owned())
            .collect(),
        allow_internal: schema::defaults::EGRESS_ALLOW_INTERNAL,
    }
}

fn validate_output(raw: &Map<String, Value>, problems: &mut Problems) -> OutputConfig {
    let source = section(raw, "output");
    reject_unknown(&source, &KNOWN_OUTPUT, "output", problems);

    OutputConfig {
        forward_tool_output: flag(
            &source,
            "forwardToolOutput",
            schema::defaults::FORWARD_TOOL_OUTPUT,
            "output",
            problems,
        ),
        forward_thinking: flag(
            &source,
            "forwardThinking",
            schema::defaults::FORWARD_THINKING,
            "output",
            problems,
        ),
        max_tool_output_chars: positive_as(
            &source,
            "maxToolOutputChars",
            schema::defaults::MAX_TOOL_OUTPUT_CHARS,
            "output",
            problems,
        ),
        max_attachment_bytes: positive_as(
            &source,
            "maxAttachmentBytes",
            schema::defaults::MAX_ATTACHMENT_BYTES,
            "output",
            problems,
        ),
        max_attachments_per_message: positive_as(
            &source,
            "maxAttachmentsPerMessage",
            schema::defaults::MAX_ATTACHMENTS_PER_MESSAGE,
            "output",
            problems,
        ),
        max_upload_bytes: positive_as(
            &source,
            "maxUploadBytes",
            schema::defaults::MAX_UPLOAD_BYTES,
            "output",
            problems,
        ),
        post_diffs: flag(
            &source,
            "postDiffs",
            schema::defaults::POST_DIFFS,
            "output",
            problems,
        ),
        post_images: flag(
            &source,
            "postImages",
            schema::defaults::POST_IMAGES,
            "output",
            problems,
        ),
        post_audio: flag(
            &source,
            "postAudio",
            schema::defaults::POST_AUDIO,
            "output",
            problems,
        ),
    }
}

/// Reads who may power off the host.
///
/// An absent section means nobody, which is the safe reading of silence for a
/// command that acts on the machine.
fn validate_shutdown(raw: &Map<String, Value>, problems: &mut Problems) -> ShutdownConfig {
    let source = section(raw, "shutdown");
    reject_unknown(&source, &KNOWN_SHUTDOWN, "shutdown", problems);
    ShutdownConfig {
        allowed_user_ids: id_list(&source, "allowedUserIds", "shutdown", problems),
    }
}

/// Reads the interface's settings, when one is configured at all.
///
/// The address is not checked here. Whether it is one worth serving over is
/// the interface's own rule, and it is applied where the listener is opened so
/// that a refusal names the listener.
fn validate_web(raw: &Map<String, Value>, problems: &mut Problems) -> Option<WebConfig> {
    raw.get("web")?;
    let source = section(raw, "web");
    reject_unknown(&source, &KNOWN_WEB, "web", problems);

    let web = WebConfig {
        host: optional_string(&source, "host", "web", problems)
            .unwrap_or_else(|| schema::defaults::WEB_HOST.to_owned()),
        port: positive_as(&source, "port", schema::defaults::WEB_PORT, "web", problems),
        observer: flag(
            &source,
            "observer",
            schema::defaults::WEB_OBSERVER,
            "web",
            problems,
        ),
        public_url: optional_string(&source, "publicUrl", "web", problems),
        login: validate_web_login(&source, problems),
    };

    // The login checks a visitor's membership through the bot in the served
    // channel. Without chat there is neither a guild nor a bot client, so
    // that check could never let anybody in.
    if web.login.is_some() && !raw.contains_key("chat") {
        problems.add(
            "web.login needs chat: a visitor's membership is checked through the bot in the \
             served channel; set chat, or remove web.login and use the interface without a login",
        );
    }

    // The bind check cannot see a tunnel: what arrives through one comes from
    // loopback like everything else. A public address is the operator saying
    // there is one, and without a login everyone who reaches it would act as
    // the operator.
    if web.public_url.is_some() && !web.observer && web.login.is_none() {
        problems.add(
            "web.publicUrl says the interface is reachable from outside, and without web.login \
             anyone who reaches it acts with operator authority; set web.login, or set \
             web.observer to true",
        );
    }
    Some(web)
}

/// Reads the Discord application visitors log in through, if any.
fn validate_web_login(
    source: &Map<String, Value>,
    problems: &mut Problems,
) -> Option<WebLoginConfig> {
    source.get("login")?;
    let section = section(source, "login");
    reject_unknown(&section, &KNOWN_WEB_LOGIN, "web.login", problems);

    Some(WebLoginConfig {
        client_id: required_string(&section, "clientId", "web.login", problems),
        client_secret: required_secret(&section, "clientSecret", "web.login", problems),
    })
}

fn validate_limits(raw: &Map<String, Value>, problems: &mut Problems) -> LimitsConfig {
    let source = section(raw, "limits");
    limits_from(&source, "limits", problems)
}

/// Reads one advertised limit object, named by `place` in any refusal.
fn limits_from(source: &Map<String, Value>, place: &str, problems: &mut Problems) -> LimitsConfig {
    reject_unknown(source, &KNOWN_LIMITS, place, problems);

    LimitsConfig {
        max_concurrent_turns: positive_as(
            source,
            "maxConcurrentTurns",
            schema::defaults::MAX_CONCURRENT_TURNS,
            place,
            problems,
        ),
        max_live_sessions: positive_as(
            source,
            "maxLiveSessions",
            schema::defaults::MAX_LIVE_SESSIONS,
            place,
            problems,
        ),
        max_queue_length: positive_as(
            source,
            "maxQueueLength",
            schema::defaults::MAX_QUEUE_LENGTH,
            place,
            problems,
        ),
        max_queue_wait_ms: positive_as(
            source,
            "maxQueueWaitMs",
            schema::defaults::MAX_QUEUE_WAIT_MS,
            place,
            problems,
        ),
        allowed_attachment_hosts: host_list(
            source,
            "allowedAttachmentHosts",
            &schema::defaults::ALLOWED_ATTACHMENT_HOSTS,
            place,
            problems,
        ),
    }
}

/// A list of host names compared with the host parsed from an attachment URL.
///
/// A scheme, a path, a port or an empty name would match nothing or, worse,
/// match more than was meant, so each entry is a bare host name. Names are
/// kept lower case, which is how a parsed URL host compares with them.
fn host_list(
    source: &Map<String, Value>,
    key: &str,
    fallback: &[&str],
    place: &str,
    problems: &mut Problems,
) -> Vec<String> {
    let Some(raw) = source.get(key) else {
        return fallback.iter().map(|host| (*host).to_owned()).collect();
    };
    let Value::Array(entries) = raw else {
        problems.add(format!("{place}.{key} must be a list of hostnames"));
        return fallback.iter().map(|host| (*host).to_owned()).collect();
    };
    let mut hosts = Vec::new();
    for entry in entries {
        match entry {
            Value::String(text) if is_host_name(text.trim()) => {
                hosts.push(text.trim().to_lowercase());
            }
            other => problems.add(format!(
                "{place}.{key} entry {} is not a hostname",
                json_of(other)
            )),
        }
    }
    hosts
}

/// A bare host name: at least two labels, with no scheme, path, port or space.
fn is_host_name(value: &str) -> bool {
    if value.is_empty() || !value.is_ascii() {
        return false;
    }
    let mut labels = value.split('.');
    if !labels.next().is_some_and(host_label_ok) {
        return false;
    }
    let mut count = 1;
    for label in labels {
        if !host_label_ok(label) {
            return false;
        }
        count += 1;
    }
    count >= 2
}

fn host_label_ok(label: &str) -> bool {
    let bytes = label.as_bytes();
    if bytes.is_empty() || bytes.len() > 63 {
        return false;
    }
    if bytes.len() == 1 {
        return bytes[0].is_ascii_alphanumeric();
    }
    if !bytes[0].is_ascii_alphanumeric() || !bytes[bytes.len() - 1].is_ascii_alphanumeric() {
        return false;
    }
    bytes[1..bytes.len() - 1]
        .iter()
        .all(|byte| byte.is_ascii_alphanumeric() || *byte == b'-')
}

fn validate_timeouts(raw: &Map<String, Value>, problems: &mut Problems) -> TimeoutsConfig {
    let source = section(raw, "timeouts");
    reject_unknown(&source, &KNOWN_TIMEOUTS, "timeouts", problems);

    TimeoutsConfig {
        idle_ms: positive_as(
            &source,
            "idleMs",
            schema::defaults::IDLE_MS,
            "timeouts",
            problems,
        ),
        startup_ms: positive_as(
            &source,
            "startupMs",
            schema::defaults::STARTUP_MS,
            "timeouts",
            problems,
        ),
        question_ms: positive_as(
            &source,
            "questionMs",
            schema::defaults::QUESTION_MS,
            "timeouts",
            problems,
        ),
        abort_ms: positive_as(
            &source,
            "abortMs",
            schema::defaults::ABORT_MS,
            "timeouts",
            problems,
        ),
        provider_connect_ms: positive_as(
            &source,
            "providerConnectMs",
            schema::defaults::PROVIDER_CONNECT_MS,
            "timeouts",
            problems,
        ),
        drain_ms: positive_as(
            &source,
            "drainMs",
            schema::defaults::DRAIN_MS,
            "timeouts",
            problems,
        ),
    }
}

fn validate_retention(raw: &Map<String, Value>, problems: &mut Problems) -> RetentionConfig {
    let source = section(raw, "retention");
    reject_unknown(&source, &KNOWN_RETENTION, "retention", problems);
    let length = |key: &str, default: &str, problems: &mut Problems| {
        let written = optional_string(&source, key, "retention", problems)
            .unwrap_or_else(|| default.to_owned());
        if parse_duration(&written).is_none() {
            problems.add(format!(
                "retention.{key} must be a length of time such as 30d, 2w or 7d 12h"
            ));
            return default.to_owned();
        }
        written
    };
    RetentionConfig {
        enabled: flag(
            &source,
            "enabled",
            schema::defaults::RETENTION_ENABLED,
            "retention",
            problems,
        ),
        older_than: length(
            "olderThan",
            schema::defaults::RETENTION_OLDER_THAN,
            problems,
        ),
        every: length("every", schema::defaults::RETENTION_EVERY, problems),
    }
}

/// Reads the extra storage roots, which the whole section may omit.
///
/// A root is a pair of directories the operator has already prepared, so its
/// paths are resolved as the primary pair is and nothing here checks whether
/// they exist. Validation stays a pure reading of the file: a root that is
/// temporarily unmounted must not stop the daemon from reading its
/// configuration.
fn validate_storage(
    raw: &Map<String, Value>,
    project_root: &str,
    state_dir: &str,
    problems: &mut Problems,
) -> Option<StorageConfig> {
    raw.get("storage")?;
    let source = section(raw, "storage");
    reject_unknown(&source, &KNOWN_STORAGE, "storage", problems);

    let primary_draining = flag(&source, "primaryDraining", false, "storage", problems);

    let mut roots = Vec::new();
    match source.get("roots") {
        None => problems.add(
            "storage.roots is required and must be a list of root pairs; omit storage entirely \
             when it names none",
        ),
        Some(Value::Array(entries)) => {
            for (index, entry) in entries.iter().enumerate() {
                let place = format!("storage.roots[{index}]");
                let Some(fields) = entry.as_object() else {
                    problems.add(format!(
                        "{place} must be an object naming projectRoot and stateDir"
                    ));
                    continue;
                };
                reject_unknown(fields, &KNOWN_STORAGE_ROOT, &place, problems);
                roots.push(StorageRoot {
                    project_root: directory_in(
                        fields,
                        "projectRoot",
                        &format!("{place}.projectRoot"),
                        problems,
                    ),
                    state_dir: directory_in(
                        fields,
                        "stateDir",
                        &format!("{place}.stateDir"),
                        problems,
                    ),
                    draining: flag(fields, "draining", false, &place, problems),
                });
            }
            if entries.is_empty() && !primary_draining {
                problems.add(
                    "storage is set but names nothing; remove it, name a root, or set \
                     storage.primaryDraining",
                );
            }
        }
        Some(_) => problems.add("storage.roots must be a list of root pairs"),
    }

    for (index, root) in roots.iter().enumerate() {
        if !project_root.is_empty()
            && !state_dir.is_empty()
            && root.project_root == project_root
            && root.state_dir == state_dir
        {
            problems.add(format!(
                "storage.roots[{index}] repeats the primary projectRoot and stateDir pair; set \
                 storage.primaryDraining instead of naming it as a root"
            ));
        }
    }

    validate_root_paths(project_root, state_dir, &roots, problems);

    Some(StorageConfig {
        primary_draining,
        roots,
    })
}

/// Refuses roots that share a path or sit inside one another.
///
/// Compared where each really is, so a `..` or a link cannot hide two roots
/// that would write the same tree. The primary pair is compared with the
/// extras too, so an extra cannot be placed inside it or around it.
fn validate_root_paths(
    project_root: &str,
    state_dir: &str,
    roots: &[StorageRoot],
    problems: &mut Problems,
) {
    struct RootPaths {
        project_label: String,
        state_label: String,
        project: String,
        state: String,
    }

    let mut pairs = Vec::new();
    if !project_root.is_empty() && !state_dir.is_empty() {
        pairs.push(RootPaths {
            project_label: "projectRoot".to_owned(),
            state_label: "stateDir".to_owned(),
            project: real_path(project_root),
            state: real_path(state_dir),
        });
    }

    for (index, root) in roots.iter().enumerate() {
        if root.project_root.is_empty() || root.state_dir.is_empty() {
            continue;
        }
        let place = format!("storage.roots[{index}]");
        let project_label = format!("{place}.projectRoot");
        let state_label = format!("{place}.stateDir");
        let project = real_path(&root.project_root);
        let state = real_path(&root.state_dir);

        if nests(&project, &state) {
            problems.add(format!(
                "{project_label} and {state_label} must be separate directories, neither inside \
                 the other: a session may write both"
            ));
        }

        for other in &pairs {
            compare_root_paths(
                &project_label,
                &project,
                &other.project_label,
                &other.project,
                problems,
            );
            compare_root_paths(
                &project_label,
                &project,
                &other.state_label,
                &other.state,
                problems,
            );
            compare_root_paths(
                &state_label,
                &state,
                &other.project_label,
                &other.project,
                problems,
            );
            compare_root_paths(
                &state_label,
                &state,
                &other.state_label,
                &other.state,
                problems,
            );
        }

        pairs.push(RootPaths {
            project_label,
            state_label,
            project,
            state,
        });
    }
}

/// Refuses two paths that are the same directory or one inside the other.
fn compare_root_paths(
    left_label: &str,
    left: &str,
    right_label: &str,
    right: &str,
    problems: &mut Problems,
) {
    if left == right {
        problems.add(format!(
            "{left_label} and {right_label} are the same directory; every root needs its own path"
        ));
    } else if nests(left, right) {
        problems.add(format!(
            "{left_label} and {right_label} must not sit inside one another"
        ));
    }
}

/// What a configuration that still spells the forge section `github` should
/// be told, as a warning rather than a refusal: the spelling is read, and
/// accepted until it is not. Empty when the file names `forge`, or no forge
/// at all.
pub fn forge_deprecations(parsed: &Value) -> Vec<String> {
    let Some(raw) = parsed.as_object() else {
        return Vec::new();
    };
    if !raw.contains_key("github") || raw.contains_key("forge") {
        return Vec::new();
    }
    vec![
        "`github` is the deprecated spelling of `forge` with \"type\": \"github\"; rename the \
         section to keep following along"
            .to_owned(),
    ]
}

/// Whether this daemon starts sessions. Only a head gives the session
/// runtime up.
fn starts_sessions(role: Role) -> bool {
    role != Role::Head
}

/// Checks the coupling between the role and the chat and credential sections.
///
/// Called after each section is read so a file that violates several rules
/// reports all of them in one pass. A head holds chat but no provider key;
/// a node holds a provider key but no chat. A file that omits the role keeps
/// the combined shape it always had, so nothing is checked for it.
fn validate_role(
    raw: &Map<String, Value>,
    role: Role,
    agent: &AgentConfig,
    problems: &mut Problems,
) {
    match role {
        Role::Combined => {}
        Role::Head => {
            if !raw.contains_key("chat") {
                problems.add(
                    "config.role is head, which requires chat: add chat, or set config.role to \
                     node and leave chat out",
                );
            }
            if let Some(providers) = raw
                .get("agent")
                .and_then(Value::as_object)
                .and_then(|agent| agent.get("providers"))
                .and_then(Value::as_object)
            {
                for (name, definition) in providers {
                    if definition.get("credential").is_some() {
                        problems.add(format!(
                            "config.role is head, which refuses \
                             agent.providers.{name}.credential: remove the credential, set \
                             config.role to node and keep it there, or set config.role to \
                             combined to run chat and sessions in one daemon"
                        ));
                    }
                }
            }
        }
        Role::Node => {
            if raw.contains_key("chat") {
                problems.add(
                    "config.role is node, which refuses chat: remove chat, or set config.role to \
                     head and keep it there",
                );
            }
            if !agent
                .providers
                .values()
                .any(|definition| definition.get("credential").is_some())
            {
                problems.add(
                    "config.role is node, which requires a provider credential: add one under \
                     agent.providers.<name>.credential, or set config.role to head",
                );
            }
        }
    }
}

/// Validates a parsed configuration file.
///
/// Returns a [`ConfigError`] carrying every problem found, so that a first run
/// is fixed in one pass rather than one message at a time.
pub fn validate_config(parsed: &Value) -> Result<Config, ConfigError> {
    let mut problems = Problems::default();
    let Some(raw) = parsed.as_object() else {
        return Err(ConfigError {
            problems: vec!["the configuration file must contain a JSON object".to_owned()],
        });
    };
    reject_unknown(raw, &KNOWN_ROOT, "config", &mut problems);

    let role = one_of(
        raw,
        "role",
        parse_role,
        "combined, head, node",
        Role::default(),
        "config",
        &mut problems,
    );
    let fleet = validate_fleet(raw, &mut problems);
    let chat = validate_chat(raw, &mut problems);
    let agent = validate_agent(raw, starts_sessions(role), &mut problems);
    let forge = validate_forge(raw, &mut problems);
    let project_root = directory(raw, "projectRoot", &mut problems);
    let state_dir = directory(raw, "stateDir", &mut problems);
    let storage = validate_storage(raw, &project_root, &state_dir, &mut problems);
    let sandbox = validate_sandbox(raw, &mut problems);
    let output = validate_output(raw, &mut problems);
    let shutdown = validate_shutdown(raw, &mut problems);
    let web = validate_web(raw, &mut problems);
    let limits = validate_limits(raw, &mut problems);
    let timeouts = validate_timeouts(raw, &mut problems);
    let retention = validate_retention(raw, &mut problems);

    validate_role(raw, role, &agent, &mut problems);

    // Asked once both sections are read, since the name is the operator's own.
    // Shadowing it would authenticate the agent with whatever was set here.
    if let Some(env) = sandbox.env.as_ref() {
        for name in agent.credential_vars().values() {
            if env.contains_key(name) {
                problems.add(format!(
                    "sandbox.env must not set {name}, which carries a provider credential"
                ));
            }
        }
    }

    // A session can read its project and its state, and an App key it could
    // read is the App itself, able to mint any permission it was granted.
    // Compared where each really is, so neither a `..` nor a link moves the
    // key into a root without it showing.
    let mut readable_roots: Vec<&str> = vec![&project_root, &state_dir];
    if let Some(storage) = storage.as_ref() {
        for root in &storage.roots {
            readable_roots.push(&root.project_root);
            readable_roots.push(&root.state_dir);
        }
    }
    if let Some(key) = forge
        .as_ref()
        .and_then(|forge| forge.app.as_ref())
        .map(|app| real_path(&app.private_key_path))
        .filter(|key| !key.is_empty())
        && readable_roots
            .iter()
            .any(|root| !root.is_empty() && nests(&real_path(root), &key))
    {
        problems.add(format!(
            "{}.app.privateKeyPath must lie outside every project and state root, which a \
             session can read",
            if raw.contains_key("forge") {
                "forge"
            } else {
                "github"
            }
        ));
    }

    if !project_root.is_empty() && !state_dir.is_empty() && nests(&project_root, &state_dir) {
        problems.add(
            "projectRoot and stateDir must be separate directories, neither inside the other: a \
             session may write both its project and its state, and the transcript is kept beside \
             the state directory precisely so it cannot",
        );
    }

    if problems.found.is_empty() {
        Ok(Config {
            role,
            fleet,
            chat,
            agent,
            forge,
            project_root,
            state_dir,
            storage,
            sandbox,
            output,
            shutdown,
            web,
            limits,
            timeouts,
            retention,
        })
    } else {
        Err(ConfigError {
            problems: problems.found,
        })
    }
}

/// A hostname the broker may be told to permit: a name, optionally
/// `*.`-prefixed, with at least two labels.
fn is_egress_host(value: &str) -> bool {
    fn label_ok(label: &str) -> bool {
        let bytes = label.as_bytes();
        match bytes.first() {
            None => false,
            Some(first) if !first.is_ascii_alphanumeric() => false,
            // A single character is both the first and the last.
            Some(_) if bytes.len() == 1 => true,
            Some(_) => {
                bytes.len() <= 63
                    && bytes[bytes.len() - 1].is_ascii_alphanumeric()
                    && bytes[1..bytes.len() - 1]
                        .iter()
                        .all(|b| b.is_ascii_alphanumeric() || *b == b'-')
            }
        }
    }

    let rest = value.strip_prefix("*.").unwrap_or(value);
    let mut labels = rest.split('.');
    if !labels.next().is_some_and(label_ok) {
        return false;
    }
    let mut count = 1;
    for label in labels {
        if !label_ok(label) {
            return false;
        }
        count += 1;
    }
    count >= 2
}

fn parse_role(value: &str) -> Option<Role> {
    match value {
        "combined" => Some(Role::Combined),
        "head" => Some(Role::Head),
        "node" => Some(Role::Node),
        _ => None,
    }
}

fn parse_backend(value: &str) -> Option<SandboxBackend> {
    match value {
        "podman" => Some(SandboxBackend::Podman),
        "bailey" => Some(SandboxBackend::Bailey),
        "incus" => Some(SandboxBackend::Incus),
        _ => None,
    }
}

fn parse_network(value: &str) -> Option<NetworkMode> {
    match value {
        "restricted" => Some(NetworkMode::Restricted),
        "none" => Some(NetworkMode::None),
        _ => None,
    }
}

fn parse_egress_mode(value: &str) -> Option<EgressMode> {
    match value {
        "open" => Some(EgressMode::Open),
        "proxy" => Some(EgressMode::Proxy),
        _ => None,
    }
}

/// What a variable may be called, which is what a shell would accept.
fn is_env_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    match bytes.first() {
        None => false,
        Some(first) => {
            (first.is_ascii_alphabetic() || *first == b'_')
                && bytes[1..]
                    .iter()
                    .all(|b| b.is_ascii_alphanumeric() || *b == b'_')
        }
    }
}

/// The value as an operator message would say it, which is what a string
/// interpolation did in the text this replaces.
fn render_value(value: &Value) -> String {
    match value {
        Value::Null => "null".to_owned(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => s.clone(),
        Value::Array(items) => items.iter().map(render_value).collect::<Vec<_>>().join(","),
        Value::Object(_) => "[object Object]".to_owned(),
    }
}

fn json_of(value: &Value) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| render_value(value))
}

#[cfg(test)]
mod tests;
