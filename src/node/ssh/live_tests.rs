//! Live check of the pinned `ssh` channel against a real forced command.
//!
//! This check needs an `sshd` host whose `authorized_keys` admits the head's
//! key as `restrict,command="errand node stdio"`. Set
//! `ERRAND_NODE_SSH_TARGET` to the node's address, `ERRAND_NODE_SSH_KEY` to
//! the private key the head uses, `ERRAND_NODE_SSH_BAD_KEY` to a private key
//! that is not in the node's `authorized_keys`, and `ERRAND_NODE_SSH_STATE`
//! to a state directory whose `known_hosts` already holds the node's host
//! key.
//!
//! Every test here is ignored, since none of that is available in ordinary
//! CI. Each one prints a clear SKIP and returns when a variable is unset or
//! `ssh` cannot run, so `cargo test node::ssh::live_tests -- --ignored
//! --nocapture` passes with a visible reason on a host with no setup.
//!
//! Authentication is sshd's. There is no in-band identity frame, so a key
//! refused by sshd gets no channel and therefore no frame.

use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;

use crate::config::schema::{LimitsConfig, NodeConfig};
use crate::log::{LogFields, Logger};
use crate::node::protocol::{FRAME_VERSION, Frame};
use crate::node::ssh::{SshRunner, ssh_argv};

/// One started `ssh` child and its pipes, owned so a frame can be read while
/// another is written without taking the process twice.
struct Channel {
    child: Child,
    stdin: Box<dyn Write + Send>,
    stdout: Box<dyn BufRead + Send>,
}

impl Channel {
    /// Starts `ssh` with the exact argv the head builds for a node.
    fn open(argv: &[String]) -> Result<Self, String> {
        let mut child = Command::new(&argv[0])
            .args(&argv[1..])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .map_err(|error| format!("ssh did not start: {error}"))?;
        let stdin = Box::new(child.stdin.take().expect("stdin is piped"));
        let stdout = Box::new(std::io::BufReader::new(
            child.stdout.take().expect("stdout is piped"),
        ));
        Ok(Self {
            child,
            stdin,
            stdout,
        })
    }

    /// Sends one frame as a line on the channel and flushes it.
    fn write(&mut self, frame: &Frame) -> Result<(), String> {
        let line = serde_json::to_string(frame).map_err(|error| error.to_string())?;
        self.stdin
            .write_all(format!("{line}\n").as_bytes())
            .and_then(|()| self.stdin.flush())
            .map_err(|error| format!("the frame could not be written: {error}"))
    }

    /// Reads the next frame, skipping empty lines, or reports the end.
    fn read(&mut self) -> Result<Frame, String> {
        loop {
            let mut line = String::new();
            let count = self
                .stdout
                .read_line(&mut line)
                .map_err(|error| format!("the frame could not be read: {error}"))?;
            if count == 0 {
                return Err("the frame stream ended before a frame arrived".to_owned());
            }
            if line.trim().is_empty() {
                continue;
            }
            return serde_json::from_str(line.trim())
                .map_err(|error| format!("the frame could not be read: {error}"));
        }
    }
}

impl Drop for Channel {
    fn drop(&mut self) {
        if self.child.try_wait().is_ok_and(|status| status.is_none()) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

/// The `Hello` a head opens every link with, having applied nothing.
fn head_hello() -> Frame {
    Frame::Hello {
        version: FRAME_VERSION,
        applied_seq: std::collections::BTreeMap::new(),
        node: String::new(),
    }
}

/// Reads a required setting, printing a SKIP and returning none when it is
/// unset or empty.
fn setting(name: &str) -> Option<String> {
    match std::env::var(name) {
        Ok(value) if !value.trim().is_empty() => Some(value.trim().to_owned()),
        _ => {
            println!("SKIP {name} is not set; no live ssh node is configured");
            None
        }
    }
}

/// The node configuration the head uses to build its argv.
fn node(target: &str, key: &str) -> NodeConfig {
    NodeConfig {
        name: "live-node".to_owned(),
        address: target.to_owned(),
        identity_file: key.to_owned(),
        limits: LimitsConfig {
            max_concurrent_turns: 1,
            max_live_sessions: 1,
            max_queue_length: 1,
            max_queue_wait_ms: 1_000,
            allowed_attachment_hosts: Vec::new(),
        },
    }
}

/// A state directory whose `known_hosts` already holds the node's host key.
fn state_dir() -> Option<PathBuf> {
    let path = setting("ERRAND_NODE_SSH_STATE")?;
    let path = PathBuf::from(path);
    if !path.join("known_hosts").is_file() {
        println!("SKIP {} does not hold a known_hosts file", path.display());
        return None;
    }
    Some(path)
}

/// The hardened argv as the head builds it.
fn live_argv(target: &str, key: &str, state: &Path) -> Vec<String> {
    ssh_argv(&node(target, key), &state.to_string_lossy()).expect("a valid node address")
}

/// A runner with the real process and no in-band identity.
fn runner(target: &str, key: &str, state: &Path) -> SshRunner {
    SshRunner::new(
        node(target, key),
        &state.to_string_lossy(),
        Logger::new(LogFields::new(), Arc::new(|_level, _line| {})),
    )
    .expect("a valid node address")
}

/// Whether `ssh` can be started here. Prints a SKIP and returns false when it
/// cannot, so the test passes without a local ssh installation.
fn ssh_is_available() -> bool {
    match Command::new("ssh").arg("-V").output() {
        Ok(output) if output.status.success() => true,
        Ok(output) => {
            println!(
                "SKIP ssh -V failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            false
        }
        Err(error) => {
            println!("SKIP ssh is not available: {error}");
            false
        }
    }
}

/// A real `ssh -T` forced command answers a frame, and a second channel can
/// be opened after the first is dropped. The forced command is the only thing
/// `ssh` can run there, so both channels reach the same node process.
#[test]
#[ignore = "needs a real ssh node and a forced command; run with --ignored"]
fn a_real_ssh_channel_survives_a_head_disappearing() {
    let Some(target) = setting("ERRAND_NODE_SSH_TARGET") else {
        return;
    };
    let Some(key) = setting("ERRAND_NODE_SSH_KEY") else {
        return;
    };
    let Some(state) = state_dir() else {
        return;
    };
    if !ssh_is_available() {
        return;
    }
    let argv = live_argv(&target, &key, &state);
    let mut first = Channel::open(&argv).expect("the first channel starts");
    first
        .write(&head_hello())
        .expect("the head says Hello first");
    let hello = first.read().expect("the node announces itself");
    assert!(
        matches!(hello, Frame::Hello { version, .. } if version == FRAME_VERSION),
        "the node began with {hello:?}"
    );
    first
        .write(&Frame::Shutdown {
            version: FRAME_VERSION,
        })
        .expect("the node accepts a frame");

    drop(first);
    let mut second = Channel::open(&argv).expect("a second channel starts");
    second
        .write(&head_hello())
        .expect("the head says Hello first");
    let hello = second.read().expect("the reattached node announces itself");
    assert!(
        matches!(hello, Frame::Hello { version, .. } if version == FRAME_VERSION),
        "the reattached node began with {hello:?}"
    );
    second
        .write(&Frame::Shutdown {
            version: FRAME_VERSION,
        })
        .expect("a new channel can carry a frame after the first was dropped");

    let _ = runner(&target, &key, &state);
}

/// A key sshd does not admit gets no channel, so no frame reaches the node.
#[test]
#[ignore = "needs a real ssh node and a forced command; run with --ignored"]
fn a_key_outside_authorized_keys_gets_no_frame() {
    let Some(target) = setting("ERRAND_NODE_SSH_TARGET") else {
        return;
    };
    let Some(bad) = setting("ERRAND_NODE_SSH_BAD_KEY") else {
        return;
    };
    let Some(state) = state_dir() else {
        return;
    };
    if !ssh_is_available() {
        return;
    }
    let (mut reader, _writer, diagnostics) = runner(&target, &bad, &state)
        .open()
        .expect("ssh starts and is refused during authentication")
        .split();
    let answer = reader.read_frame();
    assert!(
        answer.is_err(),
        "a key sshd refused still reached a frame: {answer:?}"
    );
    diagnostics.watch();
}
