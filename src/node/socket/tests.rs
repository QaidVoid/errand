//! Tests for the node socket and its byte relay.

use std::io::{Cursor, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::thread;

use super::{RelayError, listen, relay_to, require_same_uid, socket_path};
use crate::log::{LogFields, Logger};

fn silent() -> Logger {
    Logger::new(LogFields::new(), Arc::new(|_level, _line| {}))
}

#[test]
fn the_socket_lives_under_the_state_directory() {
    assert_eq!(
        socket_path("/var/lib/errand"),
        std::path::PathBuf::from("/var/lib/errand/node.sock")
    );
}

#[test]
fn the_socket_is_owner_only_and_a_live_one_is_not_replaced() {
    let dir = tempfile::tempdir().expect("a temporary directory");
    let state = dir.path().display().to_string();
    let listener = listen(&state, &silent()).expect("the socket binds");
    let path = socket_path(&state);
    let mode = std::fs::metadata(&path)
        .expect("the socket exists")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o600);

    let second = listen(&state, &silent());
    assert!(
        second.is_err(),
        "a live node socket was replaced by a second daemon"
    );

    drop(listener);
    let again = listen(&state, &silent()).expect("a stale socket is removed");
    let path_for_client = path.clone();
    let client =
        std::thread::spawn(move || UnixStream::connect(&path_for_client).expect("a peer connects"));
    let (stream, _) = again.accept().expect("the new socket accepts");
    require_same_uid(&stream).expect("the test peer is this process");
    drop(client.join().expect("the client finishes"));
}

#[test]
fn the_relay_copies_bytes_both_ways() {
    let dir = tempfile::tempdir().expect("a temporary directory");
    let state = dir.path().display().to_string();
    let listener = listen(&state, &silent()).expect("the socket binds");
    let path = socket_path(&state);
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("a relay connects");
        let mut bytes = [0_u8; 4];
        stream.read_exact(&mut bytes).expect("the request arrives");
        stream.write_all(&bytes).expect("the answer is written");
    });

    let mut output = Vec::new();
    relay_to(&path, Cursor::new(b"ping"), &mut output).expect("the relay runs");
    server.join().expect("the server finishes");

    assert_eq!(output, b"ping");
}

#[test]
fn a_missing_socket_names_the_path_and_says_the_node_is_not_running() {
    let dir = tempfile::tempdir().expect("a temporary directory");
    let path = dir.path().join("node.sock");
    let mut output = Vec::new();
    let error = relay_to(&path, Cursor::new(Vec::new()), &mut output)
        .expect_err("there is no node to reach");

    match &error {
        RelayError::NotRunning { path: shown, .. } => assert_eq!(shown, &path),
        other @ RelayError::Io(_) => panic!("the relay did not report a missing socket: {other}"),
    }
    assert!(error.to_string().contains("is not running"));
    assert!(error.to_string().contains(&path.display().to_string()));
}

/// The directory holding the socket is made owner-only, whether it is new or
/// was left open by an earlier install.
#[test]
fn the_state_directory_is_made_owner_only() {
    use std::os::unix::fs::PermissionsExt;

    let root = tempfile::tempdir().expect("a temporary directory");
    let fresh = root.path().join("fresh");
    let _fresh = listen(&fresh.display().to_string(), &silent()).expect("the socket binds");
    let mode = |path: &std::path::Path| {
        std::fs::metadata(path)
            .expect("the directory exists")
            .permissions()
            .mode()
            & 0o777
    };
    assert_eq!(mode(&fresh), 0o700);

    let open = root.path().join("open");
    std::fs::create_dir(&open).expect("the directory is made");
    std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o755))
        .expect("the mode is set");
    let _open = listen(&open.display().to_string(), &silent()).expect("the socket binds");
    assert_eq!(mode(&open), 0o700);
}
