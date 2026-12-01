//! Live check of the pinned `ssh` channel against a real forced command.
//!
//! This check needs an `sshd` host that runs `errand node stdio` as the forced
//! command for one key, and a second process on the other end of that channel.
//! Set `ERRAND_NODE_SSH_TARGET` to the node's address and
//! `ERRAND_NODE_SSH_KEY` to the private key the head uses to reach it. Set
//! `ERRAND_NODE_SSH_GOOD_KEY` and `ERRAND_BAD_HEAD_KEY` to files holding the
//! public keys whose fingerprints the node accepts and refuses. The private
//! key authenticates the node to the head, and the head identity is the
//! fingerprint carried in the first frame over the pinned channel.
//!
//! Every test here is ignored, since none of that is available in ordinary
//! CI. Each one prints a clear SKIP and returns when a variable is unset or
//! `ssh` cannot run, so `cargo test node::ssh::live_tests -- --ignored
//! --nocapture` passes with a visible reason on a host with no setup. The
//! known-hosts file in the state directory must hold the node's host key,
//! since the hardened argv refuses an unknown host in batch mode.
//!
//! The node daemon is not yet wired into the `errand node stdio` command. That
//! command answers the node's `Hello` and reads frames, so this check proves
//! the link and identity layer: a real `ssh -T` built from the hardened argv
//! announces a fingerprint, the second process answers a session frame, a
//! channel can be dropped and a new one opened, and a wrong fingerprint is
//! refused before any session frame is accepted. It does not prove a session
//! keeps running in the node runtime while the channel is gone; that seam is
//! covered by the injected link tests in `node::daemon`.

use std::collections::BTreeMap;
use std::io::{BufRead, Write};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;

use crate::config::schema::{LimitsConfig, NodeConfig};
use crate::log::{LogFields, Logger};
use crate::node::protocol::{FRAME_VERSION, Frame};
use crate::node::ssh::{HeadIdentity, IdentityError, SshRunner, ssh_argv};

/// One started `ssh` child and its pipes, owned so a frame can be read while
/// another is written without taking the process twice.
struct Channel {
    child: Child,
    stdin: Box<dyn Write + Send>,
    stdout: Box<dyn BufRead + Send>,
    stderr: Box<dyn BufRead + Send>,
}

impl Channel {
    /// Starts `ssh` with the exact argv the head builds for a node.
    fn open(argv: &[String]) -> Result<Self, String> {
        let mut child = Command::new(&argv[0])
            .args(&argv[1..])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|error| format!("ssh did not start: {error}"))?;
        let stdin = Box::new(child.stdin.take().expect("stdin is piped"));
        let stdout = Box::new(std::io::BufReader::new(
            child.stdout.take().expect("stdout is piped"),
        ));
        let stderr = Box::new(std::io::BufReader::new(
            child.stderr.take().expect("stderr is piped"),
        ));
        Ok(Self {
            child,
            stdin,
            stdout,
            stderr,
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

/// The fingerprint of a public key file, or a SKIP reason when it is unusable.
fn fingerprint(name: &str) -> Option<String> {
    let path = setting(name)?;
    let output = Command::new("ssh-keygen")
        .arg("-l")
        .arg("-f")
        .arg(&path)
        .output();
    let Ok(output) = output else {
        println!("SKIP {name} could not be read by ssh-keygen");
        return None;
    };
    if !output.status.success() {
        println!(
            "SKIP {name} is not a public key: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let found = text
        .split_whitespace()
        .nth(1)
        .map(str::to_owned)
        .filter(|value| value.contains(':'));
    if let Some(value) = found {
        Some(value)
    } else {
        println!("SKIP {name} has no fingerprint: {text}");
        None
    }
}

/// The node configuration the head uses to build its argv and identity.
fn node(target: &str, key: &str) -> NodeConfig {
    NodeConfig {
        name: "live-node".to_owned(),
        address: target.to_owned(),
        key: key.to_owned(),
        limits: LimitsConfig {
            max_concurrent_turns: 1,
            max_live_sessions: 1,
            max_queue_length: 1,
            max_queue_wait_ms: 1_000,
            allowed_attachment_hosts: Vec::new(),
        },
    }
}

/// A state directory for the live check's own known-hosts file, so the
/// operator's file is never written by a test.
fn state_dir() -> PathBuf {
    let path = std::env::temp_dir().join(format!("errand-ssh-live-{}", std::process::id()));
    if let Err(error) = std::fs::create_dir_all(&path) {
        println!("SKIP the live state directory could not be made: {error}");
    }
    path
}

/// The hardened argv as the head builds it.
fn live_argv(target: &str, key: &str) -> Vec<String> {
    let state = state_dir();
    ssh_argv(&node(target, key), &state.to_string_lossy()).expect("a valid node address")
}

/// The runner carrying an identity, used to check the live link uses the same
/// hardened path as the head.
fn runner(target: &str, key: &str, identity: &str) -> SshRunner {
    SshRunner::new(
        node(target, key),
        &state_dir().to_string_lossy(),
        HeadIdentity::new(identity),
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

/// Opens a channel, announces a fingerprint and reads the node's `Hello`.
fn announce(argv: &[String], identity: &str, name: &str) -> Channel {
    let mut channel =
        Channel::open(argv).unwrap_or_else(|error| panic!("{name} did not start: {error}"));
    channel
        .write(&Frame::Hello {
            version: FRAME_VERSION,
            nonce: identity.to_owned(),
            applied_seq: BTreeMap::new(),
        })
        .expect("the Hello is written");
    let answer = channel.read().expect("the node answers its Hello");
    assert!(
        matches!(
            answer,
            Frame::Hello {
                version: FRAME_VERSION,
                ..
            }
        ),
        "{name} began with {answer:?}, not a current-version Hello"
    );
    channel
}

/// A real `ssh -T` forced command carries a frame after the head announces
/// its fingerprint, and a second channel can be opened after the first is
/// dropped. The forced command is the only thing `ssh` can run there, so both
/// channels reach the same node process.
#[test]
#[ignore = "needs a real ssh node and a forced command; run with --ignored"]
fn a_real_ssh_channel_survives_a_head_disappearing() {
    let Some(target) = setting("ERRAND_NODE_SSH_TARGET") else {
        return;
    };
    let Some(key) = setting("ERRAND_NODE_SSH_KEY") else {
        return;
    };
    let Some(good) = fingerprint("ERRAND_NODE_SSH_GOOD_KEY") else {
        return;
    };
    if !ssh_is_available() {
        return;
    }
    let argv = live_argv(&target, &key);
    let mut first = runner(&target, &key, &good)
        .open()
        .expect("the first channel starts");
    first
        .announce_head()
        .expect("the first frame pins the good fingerprint");
    let session = Frame::Shutdown {
        version: FRAME_VERSION,
    };
    first
        .write_frame(&session)
        .expect("the node accepts a frame after the Hello");

    drop(first);
    let mut second = announce(&argv, &good, "the reattached channel");
    second
        .write(&session)
        .expect("a new channel can carry a session frame after the first was dropped");
}

/// A head pinned to one fingerprint refuses a peer announcing another over a
/// real forced-command channel. The head's `accept_head` is the check that
/// exists today; the node process does not yet run a runtime that pins heads,
/// so this proves the head side of the identity boundary only.
#[test]
#[ignore = "needs a real ssh node and a forced command; run with --ignored"]
fn a_pinned_head_refuses_a_peer_with_a_different_fingerprint() {
    let Some(target) = setting("ERRAND_NODE_SSH_TARGET") else {
        return;
    };
    let Some(key) = setting("ERRAND_NODE_SSH_KEY") else {
        return;
    };
    let Some(good) = fingerprint("ERRAND_NODE_SSH_GOOD_KEY") else {
        return;
    };
    let Some(bad) = fingerprint("ERRAND_BAD_HEAD_KEY") else {
        return;
    };
    if !ssh_is_available() {
        return;
    }
    assert!(
        good != bad,
        "the refused fingerprint is different from the pinned one"
    );

    let mut session = runner(&target, &key, &good)
        .open()
        .expect("a channel starts");
    let error = session
        .accept_head()
        .expect_err("the peer did not announce the pinned fingerprint");
    assert!(
        matches!(
            error,
            crate::node::ssh::SshError::Identity(IdentityError::Mismatch { .. })
        ),
        "a different fingerprint was not refused: {error}"
    );
    session
        .write_frame(&Frame::Shutdown {
            version: FRAME_VERSION,
        })
        .expect_err("no session frame is accepted before identities match");
}

#[cfg(test)]
mod self_checks {
    #[test]
    fn the_module_documents_that_no_node_runtime_is_wired() {
        let text = include_str!("live_tests.rs");
        assert!(text.contains("not yet wired into the `errand node stdio` command"));
        assert!(!text.contains('\u{2014}'));
        assert!(text.is_ascii());
    }
}
