//! Live pacing check against a local stand-in for the chat service.
//!
//! Every test here is ignored. A full stand-in Discord is not feasible here:
//! the session start path has no public seam for a gateway connection, and
//! the library opens a websocket to a remote host. What is reachable is the
//! start gate and the request bucket, so this module drives them directly and
//! counts requests at a loopback server. The stand-in is the external
//! resource; it is a thread in this process bound to a loopback listener, so
//! the check stays deterministic without a real chat connection. Run by hand
//! with `cargo test chat::budget::live_tests -- --ignored --nocapture`.
//!
//! The clock is injected and the pacer's timer advances it by the claimed
//! delay, so a burst of starts is spread without sleeping through real time.
//! The server reads the same clock value from a request header and refuses a
//! second request in one tick, which is the cap pacing has to respect.

use std::collections::HashMap;
use std::io::{Read as _, Write as _};
use std::net::TcpListener;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

use super::{BudgetSleep, Governor, Now, Pending, StartPacer};
use crate::config::schema::RequestBudgetConfig;

/// Starts allowed in one clock tick before the stand-in answers 429.
const CAP_PER_TICK: usize = 1;

/// Answers requests on loopback and counts how many arrive in each clock
/// tick. A second request in a tick is refused with 429, so an unpaced burst
/// shows up as a refusal and a paced one does not.
struct StandIn {
    address: String,
    served: Arc<AtomicUsize>,
    refused: Arc<AtomicUsize>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl StandIn {
    /// Starts a stand-in that accepts exactly `expected` requests.
    fn start(expected: usize) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("a loopback listener");
        let port = listener.local_addr().expect("the listener address").port();
        let served = Arc::new(AtomicUsize::new(0));
        let refused = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&served);
        let denied = Arc::clone(&refused);
        let thread = std::thread::spawn(move || {
            let mut by_tick: HashMap<u64, usize> = HashMap::new();
            for stream in listener.incoming().take(expected) {
                let Ok(mut stream) = stream else { break };
                let mut head = [0_u8; 2048];
                let read = stream.read(&mut head).expect("the request is read");
                let text = String::from_utf8_lossy(&head[..read]);
                let tick = text
                    .lines()
                    .find_map(|line| {
                        let lowered = line.to_ascii_lowercase();
                        lowered
                            .strip_prefix("x-tick:")
                            .and_then(|value| value.trim().parse().ok())
                    })
                    .unwrap_or_default();
                let seen = by_tick.entry(tick).or_default();
                *seen += 1;
                counted.fetch_add(1, Ordering::SeqCst);
                let response = if *seen <= CAP_PER_TICK {
                    b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok".as_slice()
                } else {
                    denied.fetch_add(1, Ordering::SeqCst);
                    b"HTTP/1.1 429 Too Many Requests\r\nContent-Length: 0\r\n\r\n".as_slice()
                };
                stream.write_all(response).expect("the answer is written");
            }
        });
        Self {
            address: format!("127.0.0.1:{port}"),
            served,
            refused,
            thread: Some(thread),
        }
    }

    /// Sends one request stamped with the gate's current clock tick.
    async fn request(&self, tick: u64) -> u16 {
        let stream = tokio::net::TcpStream::connect(&self.address)
            .await
            .expect("the stand-in accepts the request");
        let mut stream = stream;
        let request = format!(
            "GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nX-Tick: {tick}\r\n\r\n"
        );
        stream
            .write_all(request.as_bytes())
            .await
            .expect("the request is written");
        let mut reply = Vec::new();
        stream
            .read_to_end(&mut reply)
            .await
            .expect("the stand-in answers");
        let head = String::from_utf8_lossy(&reply);
        head.split_whitespace()
            .nth(1)
            .expect("the stand-in sends a status")
            .parse()
            .expect("a numeric status")
    }

    /// How many requests the stand-in refused.
    fn refused(&self) -> usize {
        self.refused.load(Ordering::SeqCst)
    }

    /// How many requests the stand-in served.
    fn served(&self) -> usize {
        self.served.load(Ordering::SeqCst)
    }
}

impl Drop for StandIn {
    fn drop(&mut self) {
        if let Some(thread) = self.thread.take() {
            thread.join().expect("the stand-in finishes its requests");
        }
    }
}

/// A burst of starts paced by the gate stays under the stand-in's request
/// cap. The gate claims each start under one lock, so the injected timer
/// advances the clock one interval at a time and the requests land in
/// distinct ticks. An unpaced burst would put them all in one tick and draw
/// 429 answers.
#[tokio::test]
#[ignore = "uses a loopback stand-in chat service; run with --ignored"]
async fn a_burst_of_starts_stays_under_the_stand_in_request_cap() {
    const STARTS: usize = 6;
    const START_RATE: f64 = 5.0;

    let stand_in = StandIn::start(STARTS);
    let micros = Arc::new(AtomicU64::new(0));
    let timer_clock = Arc::clone(&micros);
    let sleep: Arc<BudgetSleep> = Arc::new(move |delay| {
        let clock = Arc::clone(&timer_clock);
        let by = u64::try_from(delay.as_micros()).expect("a pacing delay");
        Box::pin(async move {
            clock.fetch_add(by, Ordering::SeqCst);
        })
    });
    let read_clock = Arc::clone(&micros);
    let base = Instant::now();
    let now: Box<Now> = Box::new(move || {
        let elapsed = read_clock.load(Ordering::SeqCst);
        base + Duration::from_micros(elapsed)
    });
    let governor = Governor::with_clock(
        &RequestBudgetConfig {
            rate: 40.0,
            burst: 80.0,
            start_rate: START_RATE,
            invalid_request_threshold: 200,
        },
        now,
        sleep,
    );
    let gate: Arc<dyn StartPacer> = governor.start_pacer();

    let mut ticks = Vec::new();
    let mut statuses = Vec::new();
    for thread in 0..STARTS {
        let (_, decision) = governor.submit(Pending {
            thread: format!("thread-{thread}"),
            class: super::BudgetClass::Post,
        });
        assert_eq!(decision, super::Decision::Ready);
        gate.pace().await;
        let tick = micros.load(Ordering::SeqCst);
        ticks.push(tick);
        statuses.push(stand_in.request(tick).await);
    }

    assert_eq!(stand_in.served(), STARTS);
    assert_eq!(stand_in.refused(), 0, "pacing kept the burst under the cap");
    assert!(
        statuses.iter().all(|status| *status == 200),
        "every paced request was served: {statuses:?}"
    );
    let interval = u64::try_from(Duration::from_secs_f64(1.0 / START_RATE).as_micros())
        .expect("a pacing interval");
    let steps: Vec<u64> = ticks.windows(2).map(|pair| pair[1] - pair[0]).collect();
    assert!(
        steps.iter().all(|step| *step == interval),
        "starts were spread by one interval: {steps:?}"
    );
}
