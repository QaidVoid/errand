//! Live checks of the attachment fetch against a local HTTP server.
//!
//! Every test here is ignored. The server is a loopback `TcpListener` and a
//! thread in this process, so no external resource is needed, but the fetch
//! is the one a session builds with no injection: a real HTTP client with no
//! automatic redirects, an allowlist naming the loopback host, a judged
//! address and a pinned connection to the local listener. Run by hand with
//! `cargo test session::session::live_tests -- --ignored --nocapture`.

use std::io::{Read as _, Write as _};
use std::net::{SocketAddr, TcpListener};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use super::{FetchAttachment, PinObserver, allowed_fetch, http_fetch_with};
use crate::log::{LogFields, Logger};
use crate::net::public_address::{Resolve, ResolveFuture};

/// The address the judgement pins for the loopback host before the client
/// connects. Only [`ToLocal`] changes it, so the connection is still made to
/// the address the judgement approved.
const JUDGED_ADDRESS: &str = "9.9.9.9";

/// Rewrites the judged address to the local listener so a real HTTP client
/// can reach a local server without changing the fetch path under test.
struct ToLocal {
    inner: Arc<dyn reqwest::dns::Resolve>,
    address: SocketAddr,
}

impl reqwest::dns::Resolve for ToLocal {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let inner = Arc::clone(&self.inner);
        let address = self.address;
        Box::pin(async move {
            let _judged: Vec<_> = inner.resolve(name).await?.collect();
            Ok(Box::new(std::iter::once(address)) as reqwest::dns::Addrs)
        })
    }
}

/// Answers one request on loopback with `response` and counts what arrived.
/// The count shows that a refusal is not followed by a second request.
fn serve_once(response: &'static [u8]) -> (u16, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("a loopback listener");
    let port = listener.local_addr().expect("the listener address").port();
    let seen = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&seen);
    std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("a request from the fetch");
        counted.fetch_add(1, Ordering::SeqCst);
        let mut head = [0_u8; 2048];
        let _ = stream.read(&mut head);
        let _ = stream.write_all(response);
    });
    (port, seen)
}

/// The fetch a session uses with no injection, with the host judgement given
/// a public answer that is pinned to the local listener.
fn local_fetch(port: u16) -> FetchAttachment {
    let resolve: Resolve =
        Arc::new(|_host| Box::pin(async { Ok(vec![JUDGED_ADDRESS.to_owned()]) }) as ResolveFuture);
    let address = SocketAddr::from(([127, 0, 0, 1], port));
    let observer: Arc<PinObserver> = Arc::new(move |pinned| {
        Arc::new(ToLocal {
            inner: pinned,
            address,
        })
    });
    let http = http_fetch_with(Some(resolve), Some(observer));
    let log = Logger::new(LogFields::new(), Arc::new(|_level, _line| {}));
    allowed_fetch(Arc::new(vec!["localhost".to_owned()]), log, http)
}

/// The URL of the local resource the server answers.
fn url(port: u16) -> String {
    format!("http://localhost:{port}/screenshot.png")
}

/// A local server is reachable through the real fetch path, so later
/// refusals come from the rules and not from a connection that never worked.
#[tokio::test]
#[ignore = "uses a loopback HTTP server; run with --ignored"]
async fn a_local_server_is_reached_by_the_default_fetch() {
    let (port, seen) = serve_once(b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\nbody");
    let bytes = local_fetch(port)(url(port), 4)
        .await
        .expect("the local body is fetched");
    assert_eq!(bytes, b"body");
    assert_eq!(seen.load(Ordering::SeqCst), 1);
}

/// A 302 from the server names its target and is refused without a second
/// request, even when the target is on the allowlist.
#[tokio::test]
#[ignore = "uses a loopback HTTP server; run with --ignored"]
async fn a_local_redirect_is_refused_without_being_followed() {
    let (port, seen) = serve_once(
        b"HTTP/1.1 302 Found\r\nLocation: https://localhost/other.png\r\nContent-Length: 0\r\n\r\n",
    );
    let error = local_fetch(port)(url(port), 1024)
        .await
        .expect_err("a redirect is refused");
    let reason = error.to_string();
    assert!(reason.contains("localhost"), "{reason}");
    assert!(reason.contains("was not fetched"), "{reason}");
    assert_eq!(seen.load(Ordering::SeqCst), 1);
}

/// A 302 naming a private address is refused, and that address is never
/// fetched.
#[tokio::test]
#[ignore = "uses a loopback HTTP server; run with --ignored"]
async fn a_local_redirect_to_a_private_address_is_refused() {
    let (port, seen) = serve_once(
        b"HTTP/1.1 302 Found\r\nLocation: http://169.254.169.1/latest/meta-data\r\nContent-Length: 0\r\n\r\n",
    );
    let error = local_fetch(port)(url(port), 1024)
        .await
        .expect_err("a redirect to a private address is refused");
    let reason = error.to_string();
    assert!(reason.contains("169.254.169.1"), "{reason}");
    assert!(reason.contains("was not fetched"), "{reason}");
    assert_eq!(seen.load(Ordering::SeqCst), 1);
}

/// A body past the cap is refused by the streaming read, with the cap in the
/// refusal and no second request.
#[tokio::test]
#[ignore = "uses a loopback HTTP server; run with --ignored"]
async fn a_local_body_past_the_cap_is_refused() {
    let (port, seen) = serve_once(b"HTTP/1.1 200 OK\r\nContent-Length: 16\r\n\r\n0123456789abcdef");
    let error = local_fetch(port)(url(port), 8)
        .await
        .expect_err("a body past the cap is refused");
    let reason = error.to_string();
    assert!(reason.contains("8 byte limit"), "{reason}");
    assert_eq!(seen.load(Ordering::SeqCst), 1);
}
