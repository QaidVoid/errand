//! The unix socket a node daemon listens on and the command that relays to it.
//!
//! The socket lives at `<stateDir>/node.sock`, is created owner-only, and
//! refuses a peer whose uid is not the daemon's own. `errand node stdio` is a
//! byte relay: it parses nothing, holds no state, and copies both directions
//! until either side closes. Keeping the relay dumb lets a session outlive
//! the ssh channel, because the daemon owns the session and sshd owns only
//! the relay process.

use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};

use crate::log::{LogValue, Logger, fields};

/// Filename of the node's control socket inside the state directory.
pub const SOCKET_FILENAME: &str = "node.sock";

/// The socket a node listens on inside its state directory.
#[must_use]
pub fn socket_path(state_dir: &str) -> PathBuf {
    Path::new(state_dir).join(SOCKET_FILENAME)
}

/// Binds the node's control socket, removing a stale one first.
///
/// The state directory is made owner-only first, so no other user can reach
/// the socket even in the moment between binding it and narrowing its own
/// mode. That is why no umask is set around the bind: a umask is process-wide
/// and would change the mode of files other threads create at that moment.
/// A socket file that no process answers is left from a crash and is removed.
/// A socket with a live listener is another node daemon: binding over it would
/// take its place silently, so it is refused by name.
///
/// # Errors
///
/// Returns the reason the socket could not be bound.
pub fn listen(state_dir: &str, log: &Logger) -> Result<UnixListener, String> {
    owner_only_dir(state_dir, log)?;
    let path = socket_path(state_dir);
    if path.exists() {
        match UnixStream::connect(&path) {
            Ok(_) => {
                return Err(format!(
                    "another node daemon is already listening on {}",
                    path.display()
                ));
            }
            // Only a refused connection proves nobody listens. A live
            // listener with a full backlog fails with another error, and
            // removing its socket would cut it off from every new link.
            Err(error) if error.kind() == std::io::ErrorKind::ConnectionRefused => {}
            Err(error) => {
                return Err(format!(
                    "cannot tell whether a node daemon is listening on {}: {error}",
                    path.display()
                ));
            }
        }
        std::fs::remove_file(&path).map_err(|error| {
            format!("cannot remove the stale socket {}: {error}", path.display())
        })?;
        log.warn(
            "removed a node socket left by a previous run",
            &fields([("path", LogValue::from(path.display().to_string()))]),
        );
    }
    let listener = UnixListener::bind(&path)
        .map_err(|error| format!("cannot bind {}: {error}", path.display()))?;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
        .map_err(|error| format!("cannot restrict {}: {error}", path.display()))?;
    Ok(listener)
}

/// Creates the state directory owner-only, or narrows an existing one.
///
/// A directory another user owns is refused: narrowing it would not make it
/// ours, and its owner could still reach the socket.
fn owner_only_dir(state_dir: &str, log: &Logger) -> Result<(), String> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};

    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(state_dir)
        .map_err(|error| format!("cannot create the state directory {state_dir}: {error}"))?;
    let metadata = std::fs::metadata(state_dir)
        .map_err(|error| format!("cannot read the state directory {state_dir}: {error}"))?;
    let ours = nix::unistd::getuid().as_raw();
    if metadata.uid() != ours {
        return Err(format!(
            "the state directory {state_dir} belongs to uid {}, not this daemon's uid {ours}; \
             give it to the daemon user",
            metadata.uid()
        ));
    }
    if metadata.mode() & 0o077 != 0 {
        std::fs::set_permissions(state_dir, std::fs::Permissions::from_mode(0o700))
            .map_err(|error| format!("cannot restrict the state directory {state_dir}: {error}"))?;
        log.warn(
            "restricted the state directory to its owner, since it holds the node socket",
            &fields([
                ("path", LogValue::from(state_dir)),
                (
                    "was",
                    LogValue::from(format!("{:o}", metadata.mode() & 0o777)),
                ),
            ]),
        );
    }
    Ok(())
}

/// The uid behind a connected unix socket, as the kernel reports it.
///
/// # Errors
///
/// Returns the reason the peer credentials could not be read.
pub fn peer_uid(stream: &UnixStream) -> Result<u32, String> {
    nix::sys::socket::getsockopt(stream, nix::sys::socket::sockopt::PeerCredentials)
        .map(|credentials| credentials.uid())
        .map_err(|error| format!("cannot read the peer uid: {error}"))
}

/// Refuses a peer whose uid is not this process's own.
///
/// # Errors
///
/// Returns the reason the peer is refused.
pub fn require_same_uid(stream: &UnixStream) -> Result<(), String> {
    let peer = peer_uid(stream)?;
    let ours = nix::unistd::getuid().as_raw();
    if peer != ours {
        return Err(format!(
            "refused a node link from uid {peer}, which is not this daemon's uid {ours}"
        ));
    }
    Ok(())
}

/// Why a relay did not run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RelayError {
    /// The socket does not exist, so no node daemon is running.
    NotRunning {
        /// The path that was tried.
        path: PathBuf,
        /// What the connect reported.
        detail: String,
    },
    /// The socket exists but the connection failed or ended badly.
    Io(String),
}

impl std::fmt::Display for RelayError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotRunning { path, detail } => write!(
                formatter,
                "the node daemon is not running: no socket at {} ({detail})",
                path.display()
            ),
            Self::Io(detail) => write!(formatter, "the node relay failed: {detail}"),
        }
    }
}

impl std::error::Error for RelayError {}

/// Relays standard input and output to a node's control socket.
///
/// # Errors
///
/// Returns why the node is not reachable or the relay ended.
pub fn relay(state_dir: &str) -> Result<(), RelayError> {
    relay_to(&socket_path(state_dir), std::io::stdin(), std::io::stdout())
}

/// Copies bytes both ways between a reader/writer pair and a node socket.
///
/// The reading side runs on a thread so both directions move at once. The
/// first side to close shuts the socket down, which ends the other side.
///
/// # Errors
///
/// Returns why the node is not reachable or the relay ended.
pub fn relay_to<F, T>(path: &Path, mut from: F, mut to: T) -> Result<(), RelayError>
where
    F: Read + Send + 'static,
    T: Write,
{
    let stream = UnixStream::connect(path).map_err(|error| RelayError::NotRunning {
        path: path.to_path_buf(),
        detail: error.to_string(),
    })?;
    let mut reading = stream
        .try_clone()
        .map_err(|error| RelayError::Io(error.to_string()))?;
    let mut writing = stream;
    let sender = std::thread::spawn(move || {
        let copied = std::io::copy(&mut from, &mut writing);
        let _ = writing.shutdown(std::net::Shutdown::Write);
        copied
    });
    let copied = std::io::copy(&mut reading, &mut to);
    let _ = reading.shutdown(std::net::Shutdown::Both);
    let _ = sender.join();
    copied
        .map(|_| ())
        .map_err(|error| RelayError::Io(error.to_string()))
}

#[cfg(test)]
mod tests;
