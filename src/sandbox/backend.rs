//! The narrow contract a sandbox backend implements.
//!
//! Sized to exactly what a backend does: start a confined agent and hand back
//! its pipes, say what it can enforce on this host, tear a session down, and
//! find sandboxes a previous run left behind. It is not a plugin system.

use std::collections::BTreeMap;
use std::sync::{Arc, RwLock};

use serde_json::{Map, Value};

use crate::config::schema::{PluginConfig, SandboxBackend, SandboxConfig, defaults};
use crate::memory::store::BLOCK_FILENAME;
use crate::sandbox::broker::BrokerTemplate;
use crate::sandbox::kage_providers::KageProviders;

/// Where a session's project appears to the agent, under every backend.
///
/// The agent is never shown a host path. A path carries the operator's name
/// and the shape of their machine, which is not access the sandbox can take
/// back once the agent has read it, and it would then appear in anything the
/// agent writes or says.
pub const WORKSPACE_PATH: &str = "/workspace";

/// Where a session's own state directory appears to the agent.
pub const STATE_PATH: &str = "/state";

/// The agent's home, inside the session state it is allowed to write.
pub const AGENT_HOME: &str = "/state/home";

/// The one directory ahead of the system ones on a session's PATH.
///
/// Holds the wrappers a session runs in place of the real program, and nothing
/// else. It is inside the state the agent may write, so a wrapper there is a
/// habit to break rather than a boundary to enforce.
pub const AGENT_BIN: &str = "/state/home/bin";

/// Label marking every sandbox this system owns, for discovery and cleanup.
pub const SYSTEM_LABEL: &str = "errand.system";

/// Label carrying the session a sandbox belongs to.
pub const SESSION_LABEL: &str = "errand.session";

/// Label carrying the deployment a sandbox belongs to.
pub const DEPLOYMENT_LABEL: &str = "errand.deployment";

/// A sandbox a previous run left behind, with the deployment that owned it.
///
/// The deployment is `None` when the backend cannot report one or the sandbox
/// carries no label. An empty label is reported as `None`, so a deployment
/// without an id is treated as the owner of its own sandboxes rather than as
/// a stranger to them, preserving setups created before labels existed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Orphan {
    /// The sandbox name as the backend names it.
    pub name: String,
    /// The deployment named on the sandbox, when it carries one.
    pub deployment: Option<String>,
}

/// Prefix for the name given to a session's sandbox.
pub const SANDBOX_NAME_PREFIX: &str = "errand-";

/// What a backend launches a session under that the configuration file says.
#[derive(Clone)]
pub struct LaunchSettings {
    /// The sandbox section.
    pub sandbox: SandboxConfig,
    /// What each session's egress broker is built from, under
    /// `egress.mode = proxy`.
    pub broker: Option<BrokerTemplate>,
    /// The host store's definitions of each defined provider's models, by
    /// provider, for an entry naming one of them to be laid over.
    pub built_in: BTreeMap<String, Vec<Value>>,
}

/// The [`LaunchSettings`] in force, shared by a backend and the reload that
/// replaces them.
///
/// Replaced whole, so a launch reads one consistent set: the next session
/// starts under the file as it now is, and a running one keeps what it was
/// launched with.
#[derive(Clone)]
pub struct LiveSettings(Arc<RwLock<Arc<LaunchSettings>>>);

impl LiveSettings {
    /// Settings in force, which are the ones given.
    pub fn new(settings: LaunchSettings) -> Self {
        Self(Arc::new(RwLock::new(Arc::new(settings))))
    }

    /// The settings in force, for one launch to work from.
    pub fn get(&self) -> Arc<LaunchSettings> {
        Arc::clone(&self.0.read().expect("the launch settings lock"))
    }

    /// Puts settings in force for every launch after this one.
    pub fn replace(&self, settings: LaunchSettings) {
        *self.0.write().expect("the launch settings lock") = Arc::new(settings);
    }
}

/// Everything a backend needs to start one session.
#[derive(Debug, Clone)]
pub struct SandboxLaunch {
    /// Stable identifier for this session.
    pub session_id: String,
    /// Absolute host path of the project the agent works in.
    pub project_path: String,
    /// Absolute host path of this session's own state directory.
    pub state_dir: String,
    /// Durable id of the deployment this sandbox belongs to, from the
    /// deployment file in the state directory.
    ///
    /// Empty only for launches that carry no sandbox, such as a backend's
    /// probe. The label is what lets a later process tell its own sandboxes
    /// from one another deployment left behind.
    pub deployment: String,
    /// Environment given to the agent, holding the provider credential.
    pub env: BTreeMap<String, String>,
    /// Absolute host path of a file appended to the system prompt.
    pub system_prompt_path: Option<String>,
    /// Provider id the agent is started with.
    pub provider: String,
    /// Model pattern, or none to use the provider's default.
    pub model: Option<String>,
    /// The model the agents a session starts run when nothing more specific
    /// names one, as `provider/model` with an optional `:level`, or none to
    /// run them on the session's own.
    pub subagent_model: Option<String>,
    /// Providers the operator defined, written into the agent's configuration.
    ///
    /// Absent where the operator defined none, which is the ordinary case: the
    /// agent then knows only the providers it ships with.
    pub providers: Map<String, Value>,
    /// The variable each provider's key travels in, by provider, for those
    /// that name one. The agent's configuration points keyless providers at
    /// these variables.
    pub credential_names: BTreeMap<String, String>,
    /// Kage plugins handed to the session: copied into the agent's own
    /// plugin directory, with their capability grants written into the
    /// agent's configuration.
    pub plugins: Vec<PluginConfig>,
    /// Commands and tools the agent may not use, written into the agent's
    /// configuration as rules that refuse them.
    ///
    /// Every tool is allowed otherwise. The agent asks before running one,
    /// and a thread has no way to answer: a chat prompt cannot be a modal
    /// the agent waits on, and a permission ask nobody answers is a session
    /// that stalls until it times out. These are what the prompt was for.
    pub denied: Denials,
    /// How many times a transient provider failure is retried before the
    /// agent gives up, written into the agent's `[loop]` table.
    pub max_provider_retries: u32,
    /// Continue the conversation already stored in the state directory.
    pub resume: bool,
    /// What the session's owner granted its broker beyond the allowlist,
    /// shared with the thread that grants it.
    pub grants: Option<std::sync::Arc<crate::sandbox::broker::grants::GrantStore>>,
}

impl Default for SandboxLaunch {
    fn default() -> Self {
        Self {
            session_id: String::new(),
            project_path: String::new(),
            state_dir: String::new(),
            deployment: String::new(),
            env: BTreeMap::new(),
            system_prompt_path: None,
            provider: String::new(),
            model: None,
            subagent_model: None,
            providers: Map::new(),
            credential_names: BTreeMap::new(),
            plugins: Vec::new(),
            denied: Denials::default(),
            max_provider_retries: defaults::MAX_PROVIDER_RETRIES,
            resume: false,
            grants: None,
        }
    }
}

/// What the agent may not run, in the two shapes the agent refuses it in.
///
/// A command pattern is refused against the whole command line, which is
/// what `rm -rf *` needs. A tool is refused whatever its input carries,
/// which is the blunt end: refusing a capability rather than a call.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Denials {
    /// Glob patterns refused against a command line.
    pub commands: Vec<String>,
    /// Tools refused whatever they are asked to do.
    pub tools: Vec<String>,
}

/// What a backend can and cannot enforce on this host.
#[derive(Debug, Clone)]
pub struct CapabilityReport {
    /// Which backend the report is about.
    pub backend: SandboxBackend,
    /// Guarantees the backend cannot enforce here. Reported at startup, and
    /// fatal when the configuration requires full enforcement.
    pub gaps: Vec<String>,
    /// Facts worth stating that are not gaps.
    pub notes: Vec<String>,
    /// The provider ids the agent knows, as the kage sessions run reported
    /// them.
    pub kage_providers: KageProviders,
}

/// Raised when a backend cannot run at all, so the daemon refuses to start.
#[derive(Debug, thiserror::Error)]
#[error("the {backend} sandbox backend is unavailable:\n{}", reasons.iter().map(|reason| format!("  - {reason}")).collect::<Vec<_>>().join("\n"))]
pub struct SandboxUnavailableError {
    /// The backend that cannot run.
    pub backend: SandboxBackend,
    /// Why it cannot.
    pub reasons: Vec<String>,
}

/// Raised when starting one session's sandbox fails.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct SandboxLaunchError(pub String);

/// The sandbox name for a session, used for discovery and teardown.
pub fn sandbox_name(session_id: &str) -> String {
    format!("{SANDBOX_NAME_PREFIX}{session_id}")
}

/// The host directory bound at `/tmp` when `sandbox.diskTmp` is on.
pub fn disk_tmp_dir(state_dir: &str) -> String {
    format!("{state_dir}/tmp")
}

/// Empties the disk-backed `/tmp` of a session, making it when missing.
///
/// Called on every launch, so a session continued after its scratch filled
/// does not reopen the same full `/tmp`. `remove_dir_all` does not follow
/// symlinks, so one planted by the session removes the link, not its target.
pub async fn fresh_disk_tmp(state_dir: &str) -> Result<(), SandboxLaunchError> {
    let dir = disk_tmp_dir(state_dir);
    let failed = |error: std::io::Error| SandboxLaunchError(format!("emptying {dir}: {error}"));
    match tokio::fs::remove_dir_all(&dir).await {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(failed(error)),
        _ => {}
    }
    tokio::fs::create_dir_all(&dir).await.map_err(failed)
}

/// Where kage keeps everything it writes: sessions, configuration, caches.
///
/// One directory for all four XDG roots, so nothing it records escapes the
/// session state. The daemon writes the provider configuration beneath the
/// same directory on the host; kage adds its own `kage` segment under each
/// root, so the file lands at `{KAGE_HOME}/kage/config.toml` as the agent
/// sees it.
pub const KAGE_HOME: &str = "/state/kage";

/// The host-side directory holding what the agent reads as [`KAGE_HOME`]:
/// joined onto the session state directory.
pub const KAGE_DIR: &str = "kage";

/// The role text kage runs with when nothing overrides it, from kage-loop's
/// `DEFAULT_ROLE` at the pinned kage. Repeated here so memory can ride along:
/// `--system` replaces the role rather than adding to it, so sending memory
/// alone would drop the posture line the agent is built around. If kage
/// rewords it, the worst case is a stale sentence, not a broken launch.
pub const KAGE_ROLE: &str = "You are kage, a coding agent. Use the provided tools when they help and ask only when blocked.";

/// Where a session's memory block is, as the agent sees it.
///
/// The daemon writes the block into the session state directory and every
/// backend places that directory at [`STATE_PATH`], so the file is at the same
/// path from inside. Naming it costs the agent no tool call, and it keeps the
/// block itself out of the target's command line, which `/proc/<pid>/cmdline`
/// publishes to every user on the host.
pub fn agent_memory_path() -> String {
    format!("{STATE_PATH}/{BLOCK_FILENAME}")
}

/// What the agent is started with inside any sandbox.
///
/// The provider is always passed. The agent picks its own default otherwise,
/// which has nothing to do with whichever credential the configuration
/// supplies, so omitting it yields a session that starts and then cannot reach
/// a model. History continues over ACP rather than on the command line, so
/// resuming takes no flag. `--yolo` runs every tool without asking, since a
/// thread cannot answer a permission prompt; what the operator refuses is
/// written into the agent's configuration, and a configured deny still
/// refuses.
pub fn agent_command(launch: &AgentCommand) -> Vec<String> {
    let mut command = vec!["kage".to_owned(), "rpc".to_owned(), "--yolo".to_owned()];
    if let Some(model) = launch.model.as_ref().filter(|model| !model.is_empty()) {
        // Kage addresses `provider/model` and knows no `:level` suffix; the
        // level rides a session option after the switch instead.
        let (bare, _) = crate::session::model::split_level(model);
        command.push("-m".to_owned());
        command.push(format!("{}/{}", launch.provider, bare));
    }
    // Memory rides the system prompt, which costs the agent no tool call to
    // read and no round trip to a daemon it cannot reach. It is named rather
    // than inlined: the block is the session's own state, and a command line
    // is readable by every user on the host.
    if let Some(memory) = launch.system_file.as_ref().filter(|path| !path.is_empty()) {
        command.push("--system".to_owned());
        command.push(KAGE_ROLE.to_owned());
        command.push("--system-file".to_owned());
        command.push(memory.clone());
    }
    command
}

/// What [`agent_command`] is built from.
#[derive(Debug, Clone, Default)]
pub struct AgentCommand {
    /// The provider the agent is started with.
    pub provider: String,
    /// The model asked for, with any `:level` still on it, or none for the
    /// provider's default.
    pub model: Option<String>,
    /// Where the memory block is inside the sandbox, or none when there is
    /// nothing to say and a prompt would cost context for no benefit.
    pub system_file: Option<String>,
}

#[cfg(test)]
mod tests;
