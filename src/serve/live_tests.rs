//! Live checks of the same-uid threat model.
//!
//! The daemon clears its dumpable flag before it reads the configuration, so
//! another process with the same uid cannot read its environment or memory.
//! These checks exercise that hardening on a real host. They are ignored,
//! since root can read any process and would defeat the property. Run them by
//! hand as a non-root user with:
//!
//! `cargo test serve::live_tests -- --ignored --nocapture --test-threads=1`
//!
//! The parent stands in for the same-uid observer: it spawns a child that
//! clears dumpable, then reads the child's `/proc` entries and probes a
//! descriptor in the child with pidfd. The parent is an ancestor of the
//! child, so the kernel's ptrace checks depend on dumpable rather than on
//! ancestry. No Discord token or provider is needed.

use std::io::{BufRead as _, Write as _};
use std::net::TcpListener;
use std::os::fd::AsRawFd;

use rustix::fd::AsFd as _;
use rustix::process::{Pid, PidfdFlags, PidfdGetfdFlags, pidfd_getfd, pidfd_open};

/// The argument that tells this binary it is running as a child probe.
const PROBE: &str = "probe";

/// The marker with which the child reports a line the parent reads.
const LIVE: &str = "LIVE ";

/// errno for `EPERM`, which the kernel returns for some same-uid refusals.
const EPERM: i32 = 1;

/// errno for `EACCES`, which the kernel returns for other same-uid refusals.
const EACCES: i32 = 13;

/// Opens a broker stand-in socket, reports the pid and the descriptor, then
/// waits for the parent to finish probing before exiting. When `harden` is
/// set, dumpable is cleared first. Without the probe argument it checks
/// nothing.
fn serve_child(harden: bool) {
    if !std::env::args().any(|arg| arg == PROBE) {
        return;
    }
    let listener = TcpListener::bind("127.0.0.1:0").expect("a local broker socket");
    let fd = listener.as_raw_fd();
    if harden {
        nix::sys::prctl::set_dumpable(false).expect("dumpable is cleared");
        assert!(!nix::sys::prctl::get_dumpable().expect("dumpable can be read"));
    } else {
        assert!(nix::sys::prctl::get_dumpable().expect("dumpable can be read"));
    }
    println!("{LIVE}pid {}", std::process::id());
    println!("{LIVE}fd {fd}");
    let mut input = std::io::stdin().lock();
    let mut line = String::new();
    let _ = input.read_line(&mut line);
}

/// The hardened child's side: clears dumpable and holds a broker socket
/// open. On its own, without the probe argument, it checks nothing.
#[test]
#[ignore = "the hardened child half of the live check; run by the parent, not alone"]
fn live_hardened_child() {
    serve_child(true);
}

/// The dumpable child's side: holds a broker socket open without clearing
/// dumpable. On its own, without the probe argument, it checks nothing.
#[test]
#[ignore = "the dumpable child half of the live check; run by the parent, not alone"]
fn live_dumpable_child() {
    serve_child(false);
}

/// The effective uid of this process, read from the kernel's own account of
/// it. Root is refused because it can read any process and so defeats the
/// property being checked.
fn effective_uid_is_zero() -> bool {
    std::fs::read_to_string("/proc/self/status")
        .expect("the kernel reports this process's status")
        .lines()
        .find_map(|line| line.strip_prefix("Uid:"))
        .and_then(|value| value.split_whitespace().nth(1))
        .expect("the status names the effective uid")
        == "0"
}

/// A child running the named test with a broker socket of its own. The
/// child reports its pid and descriptor on stdout, then blocks reading stdin
/// until the parent releases it.
struct Child {
    process: std::process::Child,
    stdout: std::io::BufReader<std::process::ChildStdout>,
    pid: u32,
    fd: i32,
}

impl Child {
    /// Spawns the named test in this test binary and reads its first report.
    fn start(test: &str) -> Self {
        let exe = std::env::current_exe().expect("this test binary");
        let mut process = std::process::Command::new(exe)
            .arg(format!("serve::live_tests::{test}"))
            .arg("--exact")
            .arg(PROBE)
            .arg("--ignored")
            .arg("--nocapture")
            .arg("--test-threads=1")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::inherit())
            .spawn()
            .expect("the child runs");
        let stdout = std::io::BufReader::new(process.stdout.take().expect("the child's stdout"));
        let mut child = Self {
            process,
            stdout,
            pid: 0,
            fd: 0,
        };
        child.pid = child.read_report("pid").parse().expect("the child's pid");
        child.fd = child
            .read_report("fd")
            .parse()
            .expect("the child's descriptor");
        child
    }

    /// Reads the next `LIVE` line from the child's stdout and returns the
    /// value named in it.
    fn read_report(&mut self, name: &str) -> String {
        loop {
            let mut line = String::new();
            self.stdout
                .read_line(&mut line)
                .expect("a line from the child");
            assert!(!line.is_empty(), "the child did not report {name}");
            if let Some((_, value)) = line.split_once(LIVE)
                && let Some(value) = value.strip_prefix(name)
            {
                return value.trim().to_owned();
            }
        }
    }

    /// Releases the child and waits for it to exit.
    fn finish(mut self) {
        writeln!(
            self.process.stdin.take().expect("the child's stdin"),
            "done"
        )
        .expect("the child is released");
        assert!(
            self.process.wait().expect("the child exits").success(),
            "the child failed"
        );
    }
}

impl Drop for Child {
    fn drop(&mut self) {
        if self
            .process
            .try_wait()
            .expect("the child's state")
            .is_none()
        {
            let _ = self.process.kill();
            let _ = self.process.wait();
        }
    }
}

/// The errno from a `/proc` read of a child process.
fn proc_errno(pid: u32, name: &str) -> i32 {
    let path = format!("/proc/{pid}/{name}");
    std::fs::read(&path)
        .expect_err("the hardened child refuses this read")
        .raw_os_error()
        .unwrap_or(-1)
}

/// The errno from `pidfd_getfd` on a descriptor of a child process.
fn getfd_errno(pid: u32, fd: i32) -> rustix::io::Errno {
    let target = Pid::from_raw(i32::try_from(pid).expect("a child pid")).expect("a live child");
    let pidfd = pidfd_open(target, PidfdFlags::empty()).expect("a pidfd for the child");
    pidfd_getfd(pidfd.as_fd(), fd, PidfdGetfdFlags::empty()).expect_err("the descriptor is refused")
}

/// Whether `pidfd_getfd` can duplicate a descriptor of a dumpable child.
fn getfd_succeeds(pid: u32, fd: i32) -> bool {
    let target = Pid::from_raw(i32::try_from(pid).expect("a child pid")).expect("a live child");
    let pidfd = pidfd_open(target, PidfdFlags::empty()).expect("a pidfd for the child");
    pidfd_getfd(pidfd.as_fd(), fd, PidfdGetfdFlags::empty()).is_ok()
}

/// A daemon that has cleared dumpable keeps its environment and its memory
/// from another process with the same uid, and its descriptors cannot be
/// duplicated through a pidfd. A dumpable child is the control: its
/// descriptor can be duplicated, so the refusals below come from hardening
/// and not from pidfd being unavailable.
///
/// Yama `ptrace_scope=1` restricts these operations to ancestors of the
/// target. The parent spawns the children so it is an ancestor of each and
/// the dumpable flag is the difference that matters.
#[test]
#[ignore = "needs a non-root host where prctl can clear dumpable; run with --ignored"]
fn a_same_uid_process_cannot_read_the_hardened_daemon() {
    if effective_uid_is_zero() {
        println!("SKIP running as root, which defeats the same-uid property");
        return;
    }

    let hardened = Child::start("live_hardened_child");
    let control = Child::start("live_dumpable_child");

    assert!(matches!(
        proc_errno(hardened.pid, "environ"),
        EPERM | EACCES
    ));
    assert!(matches!(proc_errno(hardened.pid, "mem"), EPERM | EACCES));
    assert!(matches!(
        getfd_errno(hardened.pid, hardened.fd),
        rustix::io::Errno::PERM | rustix::io::Errno::ACCESS
    ));
    assert!(
        getfd_succeeds(control.pid, control.fd),
        "a dumpable child's descriptor can be duplicated"
    );

    hardened.finish();
    control.finish();
}
