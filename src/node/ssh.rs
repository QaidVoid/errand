//! The `ssh` link from a head to one node.
//!
//! Each node gets one `ssh` process running the node's framed standard-io
//! bridge as its forced command. The process opens no control socket and
//! forwards nothing, so a channel to a configured node can speak only the
//! frame protocol. The node's `authorized_keys` holds the head's public key
//! as `restrict,command="errand node stdio"`, so sshd is the authentication
//! and a process without the key never reaches a frame. The process, the
//! waits and the clock are injected, so a test drives the link without
//! starting `ssh` or sleeping.

use std::fmt;
use std::io::{BufRead, Write};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

use crate::config::schema::{LimitsConfig, NodeConfig};
use crate::fleet::placement::{Channel, ConfiguredNode, Dial, FrameReader, FrameWriter};
use crate::log::{LogValue, Logger, fields};
use crate::node::protocol::Frame;
use crate::node::stdio::StdioLink;

/// How many times a head tries to start `ssh` before giving up.
pub const MAX_ATTEMPTS: u32 = 3;

/// How long a head waits between two start attempts.
pub const RETRY_DELAY: Duration = Duration::from_millis(1_000);

/// The pipes of one child process, owned separately so a frame can be read
/// while another is written without two mutable borrows of the same process.
pub struct Streams {
    /// What the child reads from its standard input.
    pub stdin: Box<dyn Write + Send>,
    /// What the child writes to its standard output.
    pub stdout: Box<dyn BufRead + Send>,
    /// What the child writes to its standard error.
    pub stderr: Box<dyn BufRead + Send>,
}

/// Stops a child, so a thread blocked on its pipes is released.
pub type Stop = std::sync::Arc<dyn Fn() + Send + Sync>;

/// Waits for a child that gave up its pipes, and reports its exit code.
pub type Reap = Box<dyn FnOnce() -> std::io::Result<Option<i32>> + Send>;

/// One child process behind the link.
///
/// Tests implement this with memory buffers; the head implements it with an
/// operating system process and the same three pipes.
pub trait Process: Send {
    /// Takes the three pipes so a reader and a writer can own them separately,
    /// with what reaps the child once it exits.
    ///
    /// A link must read and write at once, so the pipes are owned apart
    /// rather than borrowed through the process.
    fn take_streams(self: Box<Self>) -> (Streams, Reap);

    /// What stops the child. A process with nothing to stop does nothing.
    fn stopper(&self) -> Stop {
        std::sync::Arc::new(|| {})
    }
}

/// Starts a process from its command line. Injected so tests start no binary.
pub type Spawn = Arc<dyn Fn(&[String]) -> std::io::Result<Box<dyn Process>> + Send + Sync>;

/// Waits between attempts. Injected so a test records delays without waiting.
pub type Sleep = Arc<dyn Fn(Duration) + Send + Sync>;

/// The current time, in milliseconds since the epoch. Injected for tests.
pub type Clock = Arc<dyn Fn() -> i64 + Send + Sync>;

struct SystemProcess {
    child: Child,
    streams: Streams,
}

impl Process for SystemProcess {
    fn stopper(&self) -> Stop {
        let pid = nix::unistd::Pid::from_raw(i32::try_from(self.child.id()).unwrap_or(i32::MAX));
        std::sync::Arc::new(move || {
            let _ = nix::sys::signal::kill(pid, nix::sys::signal::Signal::SIGTERM);
        })
    }

    fn take_streams(self: Box<Self>) -> (Streams, Reap) {
        let mut child = self.child;
        (
            self.streams,
            Box::new(move || child.wait().map(|status| status.code())),
        )
    }
}

fn spawn_system(argv: &[String]) -> std::io::Result<Box<dyn Process>> {
    let program = argv
        .first()
        .ok_or_else(|| std::io::Error::other("no ssh program"))?;
    let mut child = Command::new(program)
        .args(&argv[1..])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let streams = Streams {
        stdin: Box::new(child.stdin.take().expect("standard input is piped")),
        stdout: Box::new(std::io::BufReader::new(
            child.stdout.take().expect("standard output is piped"),
        )),
        stderr: Box::new(std::io::BufReader::new(
            child.stderr.take().expect("standard error is piped"),
        )),
    };
    Ok(Box::new(SystemProcess { child, streams }))
}

/// Checks that an address can name an ssh destination.
///
/// OpenSSH accepts `ssh://[user@]host[:port]` as a destination, so the URI
/// spelling is passed through rather than rewritten into `host:port`, which
/// ssh would read as a hostname.
fn destination(address: &str) -> Result<String, SshError> {
    let trimmed = address.trim();
    let bare = trimmed.strip_prefix("ssh://").unwrap_or(trimmed);
    if bare.is_empty() {
        return Err(SshError::Address {
            detail: "the node address is empty".to_owned(),
        });
    }
    if trimmed.starts_with('-') {
        return Err(SshError::Address {
            detail: "the node address starts with '-', which ssh would read as an option"
                .to_owned(),
        });
    }
    Ok(trimmed.to_owned())
}

/// The command line that opens one pinned channel to a node.
///
/// The last three words are the node's forced command. The node's authorized
/// key admits only that command, so the channel cannot be turned into a shell
/// even by another caller holding the same key.
///
/// # Errors
///
/// Returns the reason the node address cannot name a destination.
pub fn ssh_argv(node: &NodeConfig, state_dir: &str) -> Result<Vec<String>, SshError> {
    let destination = destination(&node.address)?;
    let known_hosts = PathBuf::from(state_dir).join("known_hosts");
    Ok(vec![
        "ssh".to_owned(),
        "-T".to_owned(),
        "-o".to_owned(),
        "BatchMode=yes".to_owned(),
        "-o".to_owned(),
        "ForwardAgent=no".to_owned(),
        "-o".to_owned(),
        "PermitLocalCommand=no".to_owned(),
        "-o".to_owned(),
        "ClearAllForwardings=yes".to_owned(),
        "-o".to_owned(),
        "ServerAliveInterval=15".to_owned(),
        "-o".to_owned(),
        "ServerAliveCountMax=3".to_owned(),
        "-o".to_owned(),
        "ConnectTimeout=15".to_owned(),
        "-i".to_owned(),
        node.identity_file.clone(),
        "-o".to_owned(),
        "StrictHostKeyChecking=yes".to_owned(),
        "-o".to_owned(),
        format!("UserKnownHostsFile={}", known_hosts.display()),
        "--".to_owned(),
        destination,
        "errand".to_owned(),
        "node".to_owned(),
        "stdio".to_owned(),
    ])
}

/// Why a head could not open or use a channel to a node.
#[derive(Debug)]
pub enum SshError {
    /// The configured address cannot name a destination.
    Address {
        /// What was wrong with the address.
        detail: String,
    },
    /// No process started within the retry bound.
    Exhausted {
        /// The node whose channel could not open.
        node: String,
        /// How many attempts were made.
        attempts: u32,
        /// Why the last attempt failed.
        detail: String,
    },
}

impl fmt::Display for SshError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Address { detail } => write!(f, "invalid node address: {detail}"),
            Self::Exhausted {
                node,
                attempts,
                detail,
            } => write!(
                f,
                "ssh to {node} failed after {attempts} attempts: {detail}"
            ),
        }
    }
}

impl std::error::Error for SshError {}

/// Opens one `ssh` channel to one node, with a bounded start loop.
pub struct SshRunner {
    node: NodeConfig,
    argv: Vec<String>,
    known_hosts: PathBuf,
    log: Logger,
    spawn: Spawn,
    sleep: Sleep,
    clock: Clock,
    max_attempts: u32,
    retry_delay: Duration,
}

impl SshRunner {
    /// Builds a runner that starts `ssh` on the host and waits in real time.
    ///
    /// # Errors
    ///
    /// Returns the reason the node address cannot name a destination.
    pub fn new(node: NodeConfig, state_dir: &str, log: Logger) -> Result<Self, SshError> {
        Self::sealed(
            node,
            state_dir,
            log,
            Arc::new(spawn_system),
            Arc::new(std::thread::sleep),
            Arc::new(crate::log::now_ms),
        )
    }

    /// Builds a runner whose process, waits and clock are injected.
    ///
    /// # Errors
    ///
    /// Returns the reason the node address cannot name a destination.
    #[cfg(test)]
    pub fn with_seams(
        node: NodeConfig,
        state_dir: &str,
        log: Logger,
        spawn: Spawn,
        sleep: Sleep,
        clock: Clock,
    ) -> Result<Self, SshError> {
        Self::sealed(node, state_dir, log, spawn, sleep, clock)
    }

    fn sealed(
        node: NodeConfig,
        state_dir: &str,
        log: Logger,
        spawn: Spawn,
        sleep: Sleep,
        clock: Clock,
    ) -> Result<Self, SshError> {
        let argv = ssh_argv(&node, state_dir)?;
        Ok(Self {
            node,
            argv,
            known_hosts: PathBuf::from(state_dir).join("known_hosts"),
            log,
            spawn,
            sleep,
            clock,
            max_attempts: MAX_ATTEMPTS,
            retry_delay: RETRY_DELAY,
        })
    }

    /// The command line used on every attempt.
    #[cfg(test)]
    #[must_use]
    pub fn argv(&self) -> &[String] {
        &self.argv
    }

    /// Starts one `ssh` process, retrying at most `max_attempts` times.
    ///
    /// # Errors
    ///
    /// Returns the last start failure once the retry bound is reached.
    pub fn open(&self) -> Result<SshSession, SshError> {
        let started = (self.clock)();
        let mut attempts = 0;
        loop {
            attempts += 1;
            match (self.spawn)(&self.argv) {
                Ok(process) => {
                    self.log.debug(
                        "the ssh link started",
                        &fields([
                            ("node", self.node.name.as_str().into()),
                            ("attempt", u64::from(attempts).into()),
                            ("waitedMs", ((self.clock)() - started).into()),
                        ]),
                    );
                    return Ok(SshSession::new(
                        process,
                        self.node.name.clone(),
                        self.known_hosts.clone(),
                        self.log.clone(),
                    ));
                }
                Err(error) => {
                    self.log.warn(
                        "the ssh link could not start",
                        &fields([
                            ("node", self.node.name.as_str().into()),
                            ("attempt", u64::from(attempts).into()),
                            ("detail", error.to_string().into()),
                        ]),
                    );
                    if attempts >= self.max_attempts {
                        return Err(SshError::Exhausted {
                            node: self.node.name.clone(),
                            attempts,
                            detail: error.to_string(),
                        });
                    }
                    (self.sleep)(self.retry_delay);
                }
            }
        }
    }
}

/// One started `ssh` channel, before it is split into its halves.
pub struct SshSession {
    process: Box<dyn Process>,
    node: String,
    known_hosts: PathBuf,
    log: Logger,
}

impl SshSession {
    /// Wraps a started process.
    pub fn new(process: Box<dyn Process>, node: String, known_hosts: PathBuf, log: Logger) -> Self {
        Self {
            process,
            node,
            known_hosts,
            log,
        }
    }

    /// What stops the child behind the channel.
    #[must_use]
    pub fn stopper(&self) -> Stop {
        self.process.stopper()
    }

    /// Splits the channel so a reader can wait while the writer stays free.
    ///
    /// Returns the reader, the writer and the child's diagnostics, which the
    /// caller watches on a thread of their own.
    #[must_use]
    pub fn split(self) -> (SshReader, SshWriter, Diagnostics) {
        let (streams, reap) = self.process.take_streams();
        (
            SshReader {
                stdout: streams.stdout,
                node: self.node.clone(),
            },
            SshWriter {
                stdin: streams.stdin,
                node: self.node.clone(),
            },
            Diagnostics {
                stderr: streams.stderr,
                reap,
                node: self.node,
                known_hosts: self.known_hosts,
                log: self.log,
            },
        )
    }
}

/// Logs one line `ssh` wrote to standard error.
///
/// An unknown host key is the failure an operator meets first, so it gets
/// the guidance the fleet guide gives rather than ssh's own words alone.
fn report_stderr(log: &Logger, node: &str, known_hosts: &std::path::Path, line: &str) {
    if line.contains("Host key verification failed") || line.contains("host key is known") {
        log.error(
            "ssh does not know this node's host key; add it to the errand known_hosts file, \
             for example from ssh-keyscan checked out of band",
            &fields([
                ("node", node.into()),
                ("known_hosts", known_hosts.display().to_string().into()),
                ("detail", line.into()),
            ]),
        );
    } else {
        log.warn(
            "the ssh link wrote to standard error",
            &fields([("node", node.into()), ("line", line.into())]),
        );
    }
}

/// What is left of a split channel once the reader and writer are taken:
/// the child's diagnostics and its exit.
pub struct Diagnostics {
    stderr: Box<dyn BufRead + Send>,
    reap: Reap,
    node: String,
    known_hosts: PathBuf,
    log: Logger,
}

impl Diagnostics {
    /// Logs every line the child writes to standard error, then reaps it.
    ///
    /// Standard error closes when `ssh` exits, so the wait that follows does
    /// not block a live link, and no exited child is left as a zombie.
    pub fn watch(mut self) {
        let mut line = String::new();
        loop {
            line.clear();
            match self.stderr.read_line(&mut line) {
                Ok(0) | Err(_) => break,
                Ok(_) => report_stderr(&self.log, &self.node, &self.known_hosts, line.trim_end()),
            }
        }
        match (self.reap)() {
            Ok(code) => self.log.info(
                "the ssh link exited",
                &fields([
                    ("node", LogValue::from(self.node.as_str())),
                    (
                        "code",
                        code.map_or_else(
                            || "signal".into(),
                            |code| LogValue::from(i64::from(code)),
                        ),
                    ),
                ]),
            ),
            Err(error) => self.log.warn(
                "the ssh link could not be reaped",
                &fields([
                    ("node", LogValue::from(self.node.as_str())),
                    ("detail", LogValue::from(error.to_string())),
                ]),
            ),
        }
    }
}

/// Opens real ssh channels for a head.
pub struct SshDial {
    state_dir: String,
    log: Logger,
}

impl SshDial {
    /// Builds a dial that reads known hosts from the state directory.
    #[must_use]
    pub fn new(state_dir: &str, log: Logger) -> Self {
        Self {
            state_dir: state_dir.to_owned(),
            log,
        }
    }
}

impl Dial for SshDial {
    fn dial(&self, node: &ConfiguredNode) -> Result<Channel, String> {
        let config = NodeConfig {
            name: node.name.clone(),
            address: node.address.clone(),
            identity_file: node.identity_file.clone(),
            limits: LimitsConfig {
                max_concurrent_turns: node.limits.max_concurrent_turns,
                max_live_sessions: node.limits.max_live_sessions,
                max_queue_length: node.limits.max_queue_length,
                max_queue_wait_ms: 0,
                allowed_attachment_hosts: Vec::new(),
            },
        };
        let runner = SshRunner::new(config, &self.state_dir, self.log.clone())
            .map_err(|error| error.to_string())?;
        let session = runner.open().map_err(|error| error.to_string())?;
        let stop = session.stopper();
        let (reader, writer, diagnostics) = session.split();
        std::thread::spawn(move || diagnostics.watch());
        Ok(Channel {
            writer: Box::new(writer),
            reader: Box::new(reader),
            stop,
        })
    }
}

/// The read half of a split ssh channel.
pub struct SshReader {
    stdout: Box<dyn BufRead + Send>,
    node: String,
}

impl SshReader {
    /// Reads one frame from the node.
    ///
    /// # Errors
    ///
    /// Returns the reason the frame could not be read.
    pub fn read_frame(&mut self) -> Result<Frame, String> {
        let mut link = StdioLink::new(&mut self.stdout, Vec::new());
        link.read_frame()
            .map_err(|error| format!("the channel to {} failed: {error}", self.node))
    }
}

impl FrameReader for SshReader {
    fn read(&mut self) -> Result<Frame, String> {
        self.read_frame()
    }
}

/// The write half of a split ssh channel.
pub struct SshWriter {
    stdin: Box<dyn Write + Send>,
    node: String,
}

impl SshWriter {
    /// Writes one frame to the node.
    ///
    /// # Errors
    ///
    /// Returns the reason the frame could not be written.
    pub fn write_frame(&mut self, frame: &Frame) -> Result<(), String> {
        let mut link = StdioLink::new(std::io::empty(), &mut self.stdin);
        link.write_frame(frame)
            .map_err(|error| format!("the channel to {} failed: {error}", self.node))
    }
}

impl FrameWriter for SshWriter {
    fn write(&mut self, frame: &Frame) -> Result<(), String> {
        self.write_frame(frame)
    }
}

#[cfg(test)]
mod live_tests;
#[cfg(test)]
mod tests;
