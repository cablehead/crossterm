//! Reproduces `event::poll` busy-looping instead of honoring its timeout (or
//! surfacing an error) when the tty reaches EOF.
//!
//! Scenario: the process's terminal is a pty whose master side goes away --
//! the supervisor that spawned us was killed, the terminal emulator closed,
//! an ssh connection dropped. From then on, reads from the tty return `Ok(0)`
//! (or `EIO` on some platforms). `UnixInternalEventSource::try_read`'s inner
//! read loop handles neither: `Ok(0)` parses nothing and re-reads, and any
//! error other than `WouldBlock`/`Interrupted` is silently swallowed and
//! re-read. The loop never breaks, the outer `timeout.elapsed()` check is
//! never reached, and `event::poll` never returns -- the process spins at
//! millions of read(2) calls per second until SIGKILL.
//!
//! Observed in the wild: a crossterm TUI supervised over a pty survived
//! SIGTERM/SIGHUP (its signal flag was only checked between `poll` calls,
//! and `poll` never returned) and pinned a core for hours.

#![cfg(unix)]

use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

/// read(2) syscall count for this process, to show the busy loop (Linux
/// /proc; best effort elsewhere).
fn syscall_reads() -> u64 {
    std::fs::read_to_string("/proc/self/io")
        .ok()
        .and_then(|io| {
            io.lines()
                .find_map(|l| l.strip_prefix("syscr: ").and_then(|v| v.parse().ok()))
        })
        .unwrap_or(0)
}

#[test]
fn poll_honors_timeout_after_tty_eof() {
    // Make our stdin a pty slave, so the event source reads from it.
    let master = unsafe {
        let (mut master, mut slave) = (0, 0);
        assert_eq!(
            libc::openpty(
                &mut master,
                &mut slave,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            ),
            0,
            "openpty failed"
        );
        assert!(libc::dup2(slave, 0) >= 0, "dup2 failed");
        master
    };

    // Poll on a dedicated thread, reporting every completion. Each call has a
    // 100ms timeout, so completions must arrive on roughly that cadence.
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || loop {
        let t0 = Instant::now();
        let result = crossterm::event::poll(Duration::from_millis(100));
        let errored = result.is_err();
        if tx.send((t0.elapsed(), result)).is_err() || errored {
            return;
        }
    });

    // Let a few timeouts elapse normally, then hang up the pty.
    thread::sleep(Duration::from_millis(300));
    while rx.try_recv().is_ok() {}
    let reads_before = syscall_reads();
    unsafe { libc::close(master) };

    // After EOF, poll must either keep honoring its 100ms timeout or return
    // an error. Two seconds is twenty timeouts of slack.
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut completions = 0u32;
    while Instant::now() < deadline {
        match rx.recv_timeout(Duration::from_millis(250)) {
            Ok((took, result)) => {
                completions += 1;
                assert!(
                    took < Duration::from_millis(1500),
                    "poll(100ms) took {took:?} after tty EOF (result: {result:?})"
                );
                if result.is_err() {
                    // EOF surfaced as an error: the ideal behavior.
                    return;
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }

    let reads_burned = syscall_reads().saturating_sub(reads_before);
    assert!(
        completions > 0,
        "event::poll(100ms) never returned in the 2s after tty EOF; \
         it busy-looped instead ({reads_burned} read syscalls in ~2s)"
    );
    // The milder failure mode: poll keeps honoring its timeout but spins on
    // the EOF'd fd inside each window instead of surfacing the hangup. A
    // process waiting on a dead tty should cost ~10 wakeups/second, not
    // millions of reads. (Only measurable where /proc/self/io exists.)
    if reads_before > 0 {
        assert!(
            reads_burned < 100_000,
            "poll honors its timeout after tty EOF but busy-waits inside it: \
             {reads_burned} read syscalls in ~2s, and the hangup is never surfaced"
        );
    }
}
