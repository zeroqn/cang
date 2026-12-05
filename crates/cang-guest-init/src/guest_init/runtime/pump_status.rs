//! The pump's live state, published where the host can read it.
//!
//! A frozen session is silent by construction: the guest pump is the only thing
//! that forwards PTY output and host input, so when it stops serving, both
//! directions go quiet at once and the host sees the same nothing whether the
//! pump died, parked, or is spinning. That is the one question a freeze report
//! cannot answer from the outside, and it is why this file exists.
//!
//! `/run/cang` is the rendezvous share's `status` directory, so the host reads
//! this as `<task>/{rootfs-btrfs-snapshot,prepared-root}/status/pty-port.status`
//! (`crates/cang/src/runtime/session/supervisor/managed_ready.rs`). The launch
//! already gates on the `state=ready` line in it, so the pump state is published
//! beside that line rather than replacing it.
//!
//! Two properties keep it cheap enough to leave on:
//!
//! - **The last body wins.** No appending, so a long session's file is the same
//!   size as a short one's and a freeze cannot be mistaken for a full disk.
//! - **One write per [`HEARTBEAT`], always with current counters.** A snapshot
//!   costs one small tmpfs write every two seconds, which is nothing next to the
//!   bytes the pump forwards, and it is what makes the counters readable *while*
//!   a session is healthy: `frames` climbing and `age_ms` small is a live pump.
//!   A stalled pump keeps writing with `frames` frozen and `age_ms` growing, and
//!   a dead one stops writing altogether - which is the difference between
//!   "parked" and "gone".
//!
//! Every write is a temp file plus a rename in the same directory, so a reader
//! never sees a half-written body.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// How often the pump re-publishes its counters (and, at most, how stale the
/// file can be while the pump is alive).
pub(in crate::guest_init::runtime) const HEARTBEAT: Duration = Duration::from_secs(2);

pub(in crate::guest_init::runtime) const STATUS_FILE: &str = "pty-port.status";

/// Why the pump published a body, for the tests that pin the write policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::guest_init::runtime) enum Publish {
    /// The state changed, or the call was a transition: always written.
    Written,
    /// Nothing changed and the heartbeat interval has not elapsed.
    Skipped,
}

/// The pump's state file: a fixed header (the readiness contract) plus the
/// counters and state a freeze report needs.
pub(in crate::guest_init::runtime) struct PumpStatus {
    path: PathBuf,
    /// The lines that must not be lost: `state=ready`, `port=`, `device=`.
    header: String,
    state: &'static str,
    frames: u64,
    bytes: u64,
    stalls: u64,
    /// When the counters last moved, i.e. when the pump last forwarded anything.
    last_progress: Instant,
    last_publish: Option<Instant>,
    /// Consecutive write failures, so a broken share is named once instead of
    /// once per heartbeat.
    write_failures: u64,
}

impl PumpStatus {
    pub(in crate::guest_init::runtime) fn new(
        run_dir: &Path,
        header: String,
        state: &'static str,
        now: Instant,
    ) -> Self {
        Self {
            path: run_dir.join(STATUS_FILE),
            header,
            state,
            frames: 0,
            bytes: 0,
            stalls: 0,
            last_progress: now,
            last_publish: None,
            write_failures: 0,
        }
    }

    /// The path the host reads.
    #[cfg(test)]
    pub(in crate::guest_init::runtime) fn path(&self) -> &Path {
        &self.path
    }

    /// Publish a state transition. Always writes: a transition is the fact a
    /// frozen session is diagnosed by, so it must not be rate-limited away.
    pub(in crate::guest_init::runtime) fn transition(
        &mut self,
        state: &'static str,
        now: Instant,
    ) -> Publish {
        self.state = state;
        self.publish(now, Publish::Written)
    }

    /// Publish a heartbeat: written at most once per [`HEARTBEAT`], or straight
    /// away when there is a state change to record.
    pub(in crate::guest_init::runtime) fn heartbeat(
        &mut self,
        state: &'static str,
        now: Instant,
    ) -> Publish {
        let changed = self.state != state;
        self.state = state;
        self.publish(
            now,
            if changed {
                Publish::Written
            } else {
                Publish::Skipped
            },
        )
    }

    /// Record forwarded output. Reaches the file with the next heartbeat, so a
    /// reading is never older than [`HEARTBEAT`].
    pub(in crate::guest_init::runtime) fn record_forwarded(
        &mut self,
        frames: u64,
        bytes: u64,
        stalls: u64,
    ) {
        if frames > 0 || bytes > 0 {
            self.frames += frames;
            self.bytes += bytes;
            self.last_progress = Instant::now();
        }
        self.stalls = stalls;
    }

    fn body(&self, now: Instant) -> String {
        let age_ms = now
            .saturating_duration_since(self.last_progress)
            .as_millis();
        format!(
            "{header}pump={state}\nframes={frames}\nbytes={bytes}\nstalls={stalls}\nage_ms={age_ms}\n",
            header = self.header,
            state = self.state,
            frames = self.frames,
            bytes = self.bytes,
            stalls = self.stalls,
        )
    }

    fn publish(&mut self, now: Instant, intent: Publish) -> Publish {
        let due = match self.last_publish {
            None => true,
            Some(at) => now.saturating_duration_since(at) >= HEARTBEAT,
        };
        if intent == Publish::Skipped && !due {
            return Publish::Skipped;
        }
        let body = self.body(now);
        if let Err(err) = write_atomically(&self.path, &body) {
            self.write_failures += 1;
            if self.write_failures == 1 {
                eprintln!(
                    "cang-guest-init: could not publish the pump status to '{}': {err}",
                    self.path.display()
                );
            }
            return Publish::Skipped;
        }
        self.write_failures = 0;
        self.last_publish = Some(now);
        Publish::Written
    }
}

/// Replace `path` with `body` in one step: a reader sees the old body or the new
/// one, never a truncated file. The launch's readiness gate reads this path, so a
/// partial body would read as "the pump never started".
fn write_atomically(path: &Path, body: &str) -> std::io::Result<()> {
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, body)?;
    match std::fs::rename(&tmp, path) {
        Ok(()) => Ok(()),
        Err(err) => {
            let _ = std::fs::remove_file(&tmp);
            Err(err)
        }
    }
}

/// Name a pump panic where the host can read it.
///
/// A panicking pump thread is otherwise indistinguishable from a parked one: the
/// session simply stops forwarding, and the panic text goes to a guest console
/// nobody keeps. The hook writes the thread that died, the message and the
/// location into the same status file, keeps the previous hook (so the backtrace
/// still prints), and never panics itself.
pub(in crate::guest_init::runtime) fn install_panic_hook(run_dir: &Path) {
    let path = run_dir.join(STATUS_FILE);
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let thread = std::thread::current()
            .name()
            .unwrap_or("<unnamed>")
            .to_owned();
        let message = panic_message(info);
        let location = info
            .location()
            .map(|location| format!("{}:{}", location.file(), location.line()))
            .unwrap_or_else(|| "<unknown>".to_owned());
        let body = format!(
            "state=failed\nreason=panic\nthread={thread}\nmessage={message}\nlocation={location}\n"
        );
        if std::fs::write(&path, body).is_err() {
            // The previous hook still prints the panic; a status file that cannot
            // be written is not a reason to lose the message.
        }
        previous(info);
    }));
}

fn panic_message(info: &std::panic::PanicHookInfo<'_>) -> String {
    if let Some(message) = info.payload().downcast_ref::<&str>() {
        (*message).to_owned()
    } else if let Some(message) = info.payload().downcast_ref::<String>() {
        message.clone()
    } else {
        "<non-string panic payload>".to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn status(dir: &Path) -> PumpStatus {
        PumpStatus::new(
            dir,
            "state=ready\nport=cang-pty\ndevice=/dev/vport0p1\n".to_owned(),
            "idle",
            Instant::now(),
        )
    }

    #[test]
    fn a_published_body_keeps_the_readiness_line_and_names_the_state() {
        let temp = tempfile::tempdir().expect("tempdir");
        let mut pump = status(temp.path());
        assert_eq!(
            pump.transition("attached", Instant::now()),
            Publish::Written
        );
        let body = std::fs::read_to_string(pump.path()).expect("status file");
        assert!(body.contains("state=ready"), "readiness contract: {body}");
        assert!(body.contains("port=cang-pty"), "{body}");
        assert!(body.contains("pump=attached"), "{body}");
        assert!(body.contains("frames=0"), "{body}");
        assert!(
            !temp.path().join("pty-port.tmp").exists(),
            "the temp body is renamed, not left behind"
        );
    }

    /// The property the freeze diagnosis rests on: a live pump's file is never
    /// older than one heartbeat and its counters keep up, and the pacing is what
    /// keeps that off the hot path.
    #[test]
    fn a_snapshot_is_paced_and_carries_the_counters() {
        let temp = tempfile::tempdir().expect("tempdir");
        let mut pump = status(temp.path());
        let start = Instant::now();
        assert_eq!(pump.transition("attached", start), Publish::Written);

        // Inside the interval: nothing is written, so a busy pump does not write
        // once per forwarded batch.
        pump.record_forwarded(3, 4096, 0);
        assert_eq!(
            pump.heartbeat("attached", start + Duration::from_millis(50)),
            Publish::Skipped
        );

        // The interval elapsed: the counters reach the file whether or not the
        // pump forwarded anything in between.
        let late = start + Duration::from_secs(3);
        assert_eq!(pump.heartbeat("attached", late), Publish::Written);
        let body = std::fs::read_to_string(pump.path()).expect("status file");
        assert!(body.contains("frames=3"), "{body}");
        assert!(body.contains("bytes=4096"), "{body}");
        assert!(body.contains("pump=attached"), "{body}");
    }

    #[test]
    fn a_state_change_is_published_even_inside_the_heartbeat_interval() {
        let temp = tempfile::tempdir().expect("tempdir");
        let mut pump = status(temp.path());
        let start = Instant::now();
        pump.transition("attached", start);
        assert_eq!(
            pump.heartbeat("host-gone", start + Duration::from_millis(10)),
            Publish::Written,
            "a transition must not wait for the heartbeat"
        );
        assert!(
            std::fs::read_to_string(pump.path())
                .expect("status file")
                .contains("pump=host-gone")
        );
    }

    #[test]
    fn a_panic_names_the_thread_and_the_message_in_the_status_file() {
        let temp = tempfile::tempdir().expect("tempdir");
        let dir = temp.path().to_path_buf();
        let path = dir.join(STATUS_FILE);
        let previous = std::panic::take_hook();
        install_panic_hook(&dir);
        let outcome = std::thread::Builder::new()
            .name("session-pty-port-pump".to_owned())
            .spawn(|| {
                let _ = std::panic::catch_unwind(|| panic!("synthetic pump panic"));
            })
            .expect("thread")
            .join();
        std::panic::set_hook(previous);
        assert!(outcome.is_ok(), "the hook must not eat the panic");
        let body = std::fs::read_to_string(&path).expect("status file");
        assert!(body.contains("state=failed"), "{body}");
        assert!(body.contains("reason=panic"), "{body}");
        assert!(body.contains("thread=session-pty-port-pump"), "{body}");
        assert!(body.contains("message=synthetic pump panic"), "{body}");
        assert!(body.contains("location="), "{body}");
    }
}
