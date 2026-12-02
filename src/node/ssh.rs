//! The `ssh` link from a head to one node.
//!
//! Each node gets one `ssh` process running the node's framed standard-io
//! bridge as its forced command. The process opens no control socket and
//! forwards nothing, so a channel to a configured node can speak only the
//! frame protocol. The head sends its public key fingerprint in the first
//! frame and the node checks that fingerprint before accepting a session.
//! The process, the waits and the clock are injected, so a test drives the
//! link without starting `ssh` or sleeping.

#![expect(
    dead_code,
    reason = "the head that drives the link arrives in later work"
)]

use std::collections::BTreeMap;
use std::fmt;
use std::io::{BufRead, Write};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

use crate::config::schema::NodeConfig;
use crate::log::{Logger, fields};
use crate::node::protocol::{FRAME_VERSION, Frame};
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

/// One child process behind the link.
///
/// Tests implement this with memory buffers; the head implements it with an
/// operating system process and the same three pipes.
pub trait Process: Send {
    /// The child's write pipe.
    fn stdin(&mut self) -> &mut dyn Write;
    /// The child's frame stream.
    fn stdout(&mut self) -> &mut dyn BufRead;
    /// The child's diagnostics stream.
    fn stderr(&mut self) -> &mut dyn BufRead;
    /// Waits for the child and reports its exit code, when it had one.
    fn wait(&mut self) -> std::io::Result<Option<i32>>;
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
    fn stdin(&mut self) -> &mut dyn Write {
        &mut *self.streams.stdin
    }

    fn stdout(&mut self) -> &mut dyn BufRead {
        &mut *self.streams.stdout
    }

    fn stderr(&mut self) -> &mut dyn BufRead {
        &mut *self.streams.stderr
    }

    fn wait(&mut self) -> std::io::Result<Option<i32>> {
        self.child.wait().map(|status| status.code())
    }
}

impl Process for Box<dyn Process> {
    fn stdin(&mut self) -> &mut dyn Write {
        (**self).stdin()
    }

    fn stdout(&mut self) -> &mut dyn BufRead {
        (**self).stdout()
    }

    fn stderr(&mut self) -> &mut dyn BufRead {
        (**self).stderr()
    }

    fn wait(&mut self) -> std::io::Result<Option<i32>> {
        (**self).wait()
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
        "-i".to_owned(),
        node.key.clone(),
        "-o".to_owned(),
        format!("UserKnownHostsFile={}", known_hosts.display()),
        destination,
        "errand".to_owned(),
        "node".to_owned(),
        "stdio".to_owned(),
    ])
}

/// The public key fingerprint a head must present on its first frame.
///
/// The fingerprint travels as the nonce of the first `Hello` frame on the
/// pinned channel. A node pins the expected value before it accepts any frame
/// that starts a session, so a process that can open the channel but cannot
/// present that key gets no session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeadIdentity {
    fingerprint: String,
}

impl HeadIdentity {
    /// Pins the fingerprint the first frame has to carry.
    #[must_use]
    pub fn new(fingerprint: impl Into<String>) -> Self {
        Self {
            fingerprint: fingerprint.into(),
        }
    }

    /// The fingerprint pinned by this identity.
    #[must_use]
    pub fn fingerprint(&self) -> &str {
        &self.fingerprint
    }

    /// Checks the first frame from a head before any session is accepted.
    ///
    /// # Errors
    ///
    /// Returns the reason the frame is not a current-version `Hello` carrying
    /// the pinned fingerprint.
    pub fn verify_identity(&self, frame: &Frame) -> Result<(), IdentityError> {
        match frame {
            Frame::Hello { version, .. } if *version != FRAME_VERSION => {
                Err(IdentityError::Version(*version))
            }
            Frame::Hello { nonce, .. } if nonce != &self.fingerprint => {
                Err(IdentityError::Mismatch {
                    expected: self.fingerprint.clone(),
                    found: nonce.clone(),
                })
            }
            Frame::Hello { .. } => Ok(()),
            _ => Err(IdentityError::NotHello),
        }
    }
}

/// Why a channel's first frame did not pin the head's identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IdentityError {
    /// Nothing may be accepted until the first frame is checked.
    Unverified,
    /// The first frame was not a `Hello`.
    NotHello,
    /// The `Hello` frame used a version this node does not speak.
    Version(u8),
    /// The head presented a different public key fingerprint.
    Mismatch {
        /// The fingerprint the node pins.
        expected: String,
        /// The fingerprint the head presented.
        found: String,
    },
}

impl fmt::Display for IdentityError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unverified => write!(f, "the head's identity is not pinned yet"),
            Self::NotHello => write!(f, "the first frame was not a Hello"),
            Self::Version(version) => write!(f, "the first frame used version {version}"),
            Self::Mismatch { expected, found } => {
                write!(
                    f,
                    "the head fingerprint {found} is not the pinned {expected}"
                )
            }
        }
    }
}

impl std::error::Error for IdentityError {}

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
    /// A frame could not be read or written, or the child failed to wait.
    Io {
        /// The node whose channel failed.
        node: String,
        /// What the stream reported.
        detail: String,
    },
    /// The head's first frame did not pin its identity.
    Identity(IdentityError),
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
            Self::Io { node, detail } => write!(f, "the channel to {node} failed: {detail}"),
            Self::Identity(error) => write!(f, "the head was refused: {error}"),
        }
    }
}

impl std::error::Error for SshError {}

/// Opens one `ssh` channel to one node, with a bounded start loop.
pub struct SshRunner {
    node: NodeConfig,
    argv: Vec<String>,
    identity: HeadIdentity,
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
    pub fn new(
        node: NodeConfig,
        state_dir: &str,
        identity: HeadIdentity,
        log: Logger,
    ) -> Result<Self, SshError> {
        Self::sealed(
            node,
            state_dir,
            identity,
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
    pub fn with_seams(
        node: NodeConfig,
        state_dir: &str,
        identity: HeadIdentity,
        log: Logger,
        spawn: Spawn,
        sleep: Sleep,
        clock: Clock,
    ) -> Result<Self, SshError> {
        Self::sealed(node, state_dir, identity, log, spawn, sleep, clock)
    }

    fn sealed(
        node: NodeConfig,
        state_dir: &str,
        identity: HeadIdentity,
        log: Logger,
        spawn: Spawn,
        sleep: Sleep,
        clock: Clock,
    ) -> Result<Self, SshError> {
        let argv = ssh_argv(&node, state_dir)?;
        Ok(Self {
            node,
            argv,
            identity,
            log,
            spawn,
            sleep,
            clock,
            max_attempts: MAX_ATTEMPTS,
            retry_delay: RETRY_DELAY,
        })
    }

    /// The command line used on every attempt.
    #[must_use]
    pub fn argv(&self) -> &[String] {
        &self.argv
    }

    /// The number of times this runner will try to start `ssh`.
    #[must_use]
    pub fn max_attempts(&self) -> u32 {
        self.max_attempts
    }

    /// Starts one `ssh` process, retrying at most `max_attempts` times.
    ///
    /// # Errors
    ///
    /// Returns the last start failure once the retry bound is reached.
    pub fn open(&self) -> Result<SshSession<Box<dyn Process>>, SshError> {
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
                        self.identity.clone(),
                        self.node.name.clone(),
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

/// One framed conversation over a pinned `ssh` channel.
pub struct SshSession<P: Process> {
    process: P,
    identity: HeadIdentity,
    node: String,
    log: Logger,
    verified: bool,
}

impl<P: Process> SshSession<P> {
    /// Wraps a started process in a frame session.
    pub fn new(process: P, identity: HeadIdentity, node: String, log: Logger) -> Self {
        Self {
            process,
            identity,
            node,
            log,
            verified: false,
        }
    }

    /// Sends the head's fingerprint as the first frame on a head-side link.
    ///
    /// # Errors
    ///
    /// Returns the reason the first frame could not be written.
    pub fn announce_head(&mut self) -> Result<(), SshError> {
        if self.verified {
            return Ok(());
        }
        let frame = Frame::Hello {
            version: FRAME_VERSION,
            nonce: self.identity.fingerprint().to_owned(),
            applied_seq: BTreeMap::new(),
        };
        let mut link = StdioLink::new(std::io::empty(), self.process.stdin());
        link.write_frame(&frame).map_err(|error| SshError::Io {
            node: self.node.clone(),
            detail: error,
        })?;
        self.verified = true;
        Ok(())
    }

    /// Reads and pins the head's first frame on a node-side link.
    ///
    /// A wrong fingerprint is refused here, before the caller can read or
    /// write a frame that starts a session.
    ///
    /// # Errors
    ///
    /// Returns the stream error or the reason the identity did not match.
    pub fn accept_head(&mut self) -> Result<(), SshError> {
        if self.verified {
            return Ok(());
        }
        let frame = self.read_frame()?;
        self.identity
            .verify_identity(&frame)
            .map_err(SshError::Identity)?;
        self.verified = true;
        Ok(())
    }

    /// Reads one frame from the channel.
    ///
    /// # Errors
    ///
    /// Returns the reason the frame could not be read.
    pub fn read_frame(&mut self) -> Result<Frame, SshError> {
        let mut link = StdioLink::new(self.process.stdout(), Vec::new());
        link.read_frame().map_err(|error| SshError::Io {
            node: self.node.clone(),
            detail: error,
        })
    }

    /// Writes one frame to the channel.
    ///
    /// # Errors
    ///
    /// Returns the reason the identity is not pinned or the write failed.
    pub fn write_frame(&mut self, frame: &Frame) -> Result<(), SshError> {
        if !self.verified {
            return Err(SshError::Identity(IdentityError::Unverified));
        }
        let mut link = StdioLink::new(std::io::empty(), self.process.stdin());
        link.write_frame(frame).map_err(|error| SshError::Io {
            node: self.node.clone(),
            detail: error,
        })
    }

    /// Sends what the child wrote to standard error to the daemon logger.
    ///
    /// Standard error is drained at the end of a conversation, never into a
    /// frame, so a line from `ssh` cannot be read as a frame from the node.
    pub fn drain_stderr(&mut self) {
        let node = self.node.as_str();
        let mut line = String::new();
        loop {
            line.clear();
            match self.process.stderr().read_line(&mut line) {
                Ok(0) | Err(_) => break,
                Ok(_) => self.log.warn(
                    "the ssh link wrote to standard error",
                    &fields([
                        ("node", node.into()),
                        ("line", line.trim_end().to_owned().into()),
                    ]),
                ),
            }
        }
    }

    /// Waits for the child and drains its final diagnostics.
    ///
    /// # Errors
    ///
    /// Returns the reason the child's exit could not be read.
    pub fn wait(&mut self) -> Result<Option<i32>, SshError> {
        let code = self.process.wait().map_err(|error| SshError::Io {
            node: self.node.clone(),
            detail: error.to_string(),
        })?;
        self.drain_stderr();
        Ok(code)
    }
}

#[cfg(test)]
mod live_tests;
#[cfg(test)]
mod tests;
