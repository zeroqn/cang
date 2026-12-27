//! The terminal screen model, and where it runs.
//!
//! The pump keeps a `vt100::Parser` so a client attaching later is repainted with the
//! screen it never saw. That parser is the largest single term the pump pays per
//! forwarded frame: measured live on a 45 s six-writer storm it was 4.00 s of
//! `Parser::process` against 3.16 s of frame writes and 1.07 s of normalization, with
//! one frame costing up to 33 ms (a 70 KB coalesced repaint). It runs *after* the frame
//! is written and *before* the next round reads host input, so its worst case is the
//! input lane's worst case - and the pump is the thread that serves keystrokes.
//!
//! So the parser can move to its own thread, under rules that keep the state it holds
//! safe:
//!
//! - **the pump never blocks on it.** `record` uses `try_send`: a full queue drops the
//!   batch and counts it, because blocking the pump to keep the screen current would
//!   put back exactly the coupling this removes. A dropped batch means a later repaint
//!   may be stale; a full-screen program is told to redraw on every attach
//!   (`SIGWINCH`), so the model is a convenience for a shell, not the mechanism.
//! - **the model sees every byte before any snapshot of it.** An attach asks for a
//!   snapshot with a round trip, so the repaint reflects everything recorded so far.
//!   Ordering is the channel's: one receiver, one worker.
//! - **resizes are ordered with the bytes**, sent on the same channel, so the worker
//!   applies one where the stream had it rather than at some later instant.
//! - **the profile stays honest.** The parse cost is accumulated on the worker thread
//!   (`ScreenStats`, the shape `PtyReaderStats` already uses) and merged into the
//!   session profile, so a threaded build still reports what the parse cost.
//!
//! The inline mode is the old synchronous behaviour: what the session tests drive, and
//! what [`SCREEN_MODEL_THREAD`] off ships.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, SyncSender, TrySendError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// Build-time selection, the way the scheduler map chose its arms: a boot runs one
/// value and an arm compiles the other. The measurement that decides it is
/// `parser_total_us` against `pump_cpu_ns` on the same storm, with the keystroke lane
/// (`--tui interactive --probe-mode ids`) as the guard.
pub(in crate::guest_init::runtime) const SCREEN_MODEL_THREAD: bool = false;

/// How many batches may wait for the worker before `record` starts dropping them. Each
/// batch is one coalesced frame (up to 256 KiB), so this bounds the model's memory and
/// bounds how far behind a repaint can be.
const SCREEN_QUEUE_DEPTH: usize = 8;

/// How long an attach waits for the screen before repainting nothing. It is a round
/// trip to a thread already processing this session's output, and attaches are rare,
/// so this only fires when the worker is wedged.
const SNAPSHOT_TIMEOUT: Duration = Duration::from_millis(200);

/// The parser's account, for the session profile. `drops` is the one thing a repaint's
/// quality depends on, so it travels with the timings.
#[derive(Default)]
pub(in crate::guest_init::runtime) struct ScreenStats {
    parse_ns: AtomicU64,
    parse_max_ns: AtomicU64,
    batches: AtomicU64,
    drops: AtomicU64,
    degraded: AtomicBool,
}

impl ScreenStats {
    pub(in crate::guest_init::runtime) fn parse(&self) -> Duration {
        Duration::from_nanos(self.parse_ns.load(Ordering::Relaxed))
    }

    pub(in crate::guest_init::runtime) fn parse_max(&self) -> Duration {
        Duration::from_nanos(self.parse_max_ns.load(Ordering::Relaxed))
    }

    pub(in crate::guest_init::runtime) fn batches(&self) -> u64 {
        self.batches.load(Ordering::Relaxed)
    }

    pub(in crate::guest_init::runtime) fn drops(&self) -> u64 {
        self.drops.load(Ordering::Relaxed)
    }

    /// True once a batch was dropped: the model is no longer a faithful record of the
    /// stream until the program redraws. The snapshot reports it through
    /// [`ScreenSnapshot::degraded`] so a repaint can say so.
    fn degraded(&self) -> bool {
        self.degraded.load(Ordering::Relaxed)
    }

    fn record_parse(&self, elapsed: Duration) {
        let ns = elapsed.as_nanos() as u64;
        self.parse_ns.fetch_add(ns, Ordering::Relaxed);
        let mut current = self.parse_max_ns.load(Ordering::Relaxed);
        while ns > current {
            match self.parse_max_ns.compare_exchange_weak(
                current,
                ns,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => break,
                Err(seen) => current = seen,
            }
        }
    }

    fn record_batch(&self) {
        self.batches.fetch_add(1, Ordering::Relaxed);
    }

    fn record_drop(&self) {
        self.drops.fetch_add(1, Ordering::Relaxed);
        self.degraded.store(true, Ordering::Relaxed);
    }
}

/// A formatted screen, as the repaint needs it: the panel itself is assembled where the
/// escape-sequence constants live, so this carries the parts.
pub(in crate::guest_init::runtime) struct ScreenSnapshot {
    /// False when the model dropped a batch: the panel is the best it has, not a
    /// faithful record, and the attach trace says so.
    pub(in crate::guest_init::runtime) degraded: bool,
    pub(in crate::guest_init::runtime) alternate_screen: bool,
    pub(in crate::guest_init::runtime) contents: Vec<u8>,
    pub(in crate::guest_init::runtime) cursor: Vec<u8>,
    pub(in crate::guest_init::runtime) attributes: Vec<u8>,
    pub(in crate::guest_init::runtime) input_mode: Vec<u8>,
}

enum ScreenWork {
    Bytes(Vec<u8>),
    Resize { rows: u16, cols: u16 },
    Snapshot(SyncSender<ScreenSnapshot>),
    Stop,
}

/// The screen model: inline (synchronous) or on its own worker thread.
pub(in crate::guest_init::runtime) struct ScreenModel {
    /// Present in inline mode: the parser this thread owns outright.
    inline: Option<vt100::Parser>,
    /// Present in threaded mode: the worker's queue.
    work: Option<SyncSender<ScreenWork>>,
    handle: Option<JoinHandle<()>>,
    size: (u16, u16),
    stats: Arc<ScreenStats>,
}

impl ScreenModel {
    /// A model that processes on the calling thread, as the session always did. Tests
    /// drive it, and so does a build with the const off.
    pub(in crate::guest_init::runtime) fn inline(rows: u16, cols: u16, scrollback: usize) -> Self {
        Self {
            inline: Some(new_parser(rows, cols, scrollback)),
            work: None,
            handle: None,
            size: (rows, cols),
            stats: Arc::new(ScreenStats::default()),
        }
    }

    /// A model on its own worker thread, created at the size the session booted at.
    pub(in crate::guest_init::runtime) fn spawned(rows: u16, cols: u16, scrollback: usize) -> Self {
        let (work, receiver) = mpsc::sync_channel::<ScreenWork>(SCREEN_QUEUE_DEPTH);
        let stats = Arc::new(ScreenStats::default());
        let worker_stats = stats.clone();
        let handle = std::thread::Builder::new()
            .name("cang-screen-model".to_owned())
            .spawn(move || {
                // The same priority the pump, its input thread and the reader take. A
                // nice-0 worker behind nice--20 producers is descheduled mid-parse: the
                // first live A/B measured a 270 ms single-batch parse time, a 1.5x
                // higher parse cost per byte and 246 dropped batches against the inline
                // model's 0, all of which is this thread waiting its turn, not vt100
                // getting slower.
                crate::guest_init::runtime::priority::prioritise_current_thread(
                    "cang-screen-model",
                    crate::guest_init::runtime::priority::INTERACTIVE_NICE,
                );
                screen_model_worker(new_parser(rows, cols, scrollback), &receiver, &worker_stats)
            })
            .ok();
        let work = handle.as_ref().map(|_| work);
        if work.is_none() {
            // A worker that would not start must not take the session with it: fall
            // back to inline, which is always correct, and let the profile show the
            // parse back on the pump thread.
            return Self::inline(rows, cols, scrollback);
        }
        Self {
            inline: None,
            work,
            handle,
            size: (rows, cols),
            stats,
        }
    }

    /// Record the bytes a client was sent. Inline, this parses the borrowed slice
    /// directly: the pump's normalized buffer is reused across frames, so copying it
    /// here would put back one allocation per frame on the hot path.
    pub(in crate::guest_init::runtime) fn record(&mut self, bytes: &[u8]) {
        if self.inline.is_some() {
            let started = Instant::now();
            if let Some(parser) = self.inline.as_mut() {
                parser.process(bytes);
            }
            self.stats.record_parse(started.elapsed());
            self.stats.record_batch();
            return;
        }
        self.hand_over(ScreenWork::Bytes(bytes.to_vec()));
    }

    /// Record bytes the caller already owns: threaded mode moves them, so forwarding a
    /// frame to the model costs no copy.
    pub(in crate::guest_init::runtime) fn record_owned(&mut self, bytes: Vec<u8>) {
        if let Some(parser) = self.inline.as_mut() {
            let started = Instant::now();
            parser.process(&bytes);
            self.stats.record_parse(started.elapsed());
            self.stats.record_batch();
            return;
        }
        self.hand_over(ScreenWork::Bytes(bytes));
    }

    fn hand_over(&mut self, work_item: ScreenWork) {
        let Some(work) = self.work.as_ref() else {
            self.stats.record_drop();
            return;
        };
        match work.try_send(work_item) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) | Err(TrySendError::Disconnected(_)) => {
                self.stats.record_drop();
            }
        }
    }

    /// Apply a resize in the stream's order. Blocking is right here: a resize is rare,
    /// and one applied late would land on the wrong part of the stream.
    pub(in crate::guest_init::runtime) fn resize(&mut self, rows: u16, cols: u16) {
        self.size = (rows, cols);
        if let Some(parser) = self.inline.as_mut() {
            parser.screen_mut().set_size(rows.max(1), cols);
            return;
        }
        if let Some(work) = self.work.as_ref() {
            let _ = work.send(ScreenWork::Resize {
                rows: rows.max(1),
                cols,
            });
        }
    }

    /// The screen as it stands, with every batch recorded so far applied. `None` means
    /// the worker did not answer in time, and the caller repaints nothing rather than
    /// something arbitrary.
    pub(in crate::guest_init::runtime) fn snapshot(&mut self) -> Option<ScreenSnapshot> {
        if let Some(parser) = self.inline.as_ref() {
            let mut snapshot = render(parser);
            snapshot.degraded = self.stats.degraded();
            return Some(snapshot);
        }
        let work = self.work.as_ref()?;
        let (tx, rx) = mpsc::sync_channel(1);
        work.send(ScreenWork::Snapshot(tx)).ok()?;
        let mut snapshot = rx.recv_timeout(SNAPSHOT_TIMEOUT).ok()?;
        snapshot.degraded = self.stats.degraded();
        Some(snapshot)
    }

    pub(in crate::guest_init::runtime) fn stats(&self) -> Arc<ScreenStats> {
        self.stats.clone()
    }

    /// Which arm this instance runs: the session reads it to prove an arm choice
    /// reached the model rather than only the environment.
    #[cfg(test)]
    pub(in crate::guest_init::runtime) fn is_threaded(&self) -> bool {
        self.inline.is_none()
    }

    #[cfg(test)]
    pub(in crate::guest_init::runtime) fn size(&self) -> (u16, u16) {
        self.size
    }

    /// Stop the worker once the stream has ended. The queue goes before the join, and a
    /// `Stop` goes first so the last batches are applied before the thread returns.
    pub(in crate::guest_init::runtime) fn shutdown(&mut self) {
        if let Some(work) = self.work.take() {
            let _ = work.send(ScreenWork::Stop);
            drop(work);
        }
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for ScreenModel {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn new_parser(rows: u16, cols: u16, scrollback: usize) -> vt100::Parser {
    vt100::Parser::new(rows.max(1), cols, scrollback)
}

fn render(parser: &vt100::Parser) -> ScreenSnapshot {
    let screen = parser.screen();
    ScreenSnapshot {
        degraded: false,
        alternate_screen: screen.alternate_screen(),
        contents: screen.contents_formatted(),
        cursor: screen.cursor_state_formatted(),
        attributes: screen.attributes_formatted(),
        input_mode: screen.input_mode_formatted(),
    }
}

fn screen_model_worker(
    mut parser: vt100::Parser,
    receiver: &mpsc::Receiver<ScreenWork>,
    stats: &ScreenStats,
) {
    while let Ok(work) = receiver.recv() {
        match work {
            ScreenWork::Bytes(bytes) => {
                let started = Instant::now();
                parser.process(&bytes);
                stats.record_parse(started.elapsed());
                stats.record_batch();
            }
            ScreenWork::Resize { rows, cols } => parser.screen_mut().set_size(rows, cols),
            ScreenWork::Snapshot(reply) => {
                let _ = reply.send(render(&parser));
            }
            ScreenWork::Stop => return,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The formatted contents carry a pane-reset preamble (`ESC[?25h ESC[m ESC[H
    /// ESC[J`), so assertions read the text after it rather than a bare string.
    fn snapshot_bytes(model: &mut ScreenModel) -> String {
        let snapshot = model.snapshot().expect("the model answers");
        String::from_utf8(snapshot.contents).expect("formatted contents are utf-8")
    }

    #[test]
    fn the_inline_model_applies_and_renders_in_order() {
        let mut model = ScreenModel::inline(4, 20, 10);
        model.record(b"hello");
        model.record(b" world");
        let contents = snapshot_bytes(&mut model);
        assert!(contents.ends_with("hello world"), "{contents:?}");
        model.resize(6, 30);
        assert_eq!(model.size(), (6, 30));
    }

    /// A wide character whose continuation cell is cut off by a shrinking
    /// resize must not panic when the next byte overwrites its last column.
    #[test]
    fn a_shrinking_resize_does_not_panic_on_a_wide_char_at_the_last_column() {
        let mut model = ScreenModel::inline(4, 6, 0);
        model.record("abcd中".as_bytes());
        model.resize(4, 5);
        model.record(b"x");
        assert_eq!(model.size(), (4, 5));
    }

    #[test]
    fn the_worker_applies_every_batch_before_answering_a_snapshot() {
        let mut model = ScreenModel::spawned(4, 20, 10);
        for chunk in [b"a".to_vec(), b"b".to_vec(), b"c".to_vec()] {
            model.record_owned(chunk);
        }
        // The snapshot is a round trip on the same queue, so whatever the worker had
        // not yet applied is still ahead of it - never behind.
        let contents = snapshot_bytes(&mut model);
        assert!(contents.ends_with("abc"), "{contents:?}");
        assert_eq!(model.stats().batches(), 3);
        model.shutdown();
    }

    /// A resize is a message on the same queue, so the worker applies it where the
    /// stream had it. The witness is wrapping: the same eight bytes fit one row on a
    /// 20-column screen and take two on a 4-column one, so a resize applied *after*
    /// the batch would leave them unwrapped.
    #[test]
    fn a_resize_reaches_the_worker_before_the_batch_queued_behind_it() {
        let mut model = ScreenModel::spawned(4, 20, 10);
        model.record(b"first\r\n");
        model.resize(4, 4);
        model.record(b"abcdefgh");
        let snapshot = model.snapshot().expect("the model answers");
        let contents = String::from_utf8(snapshot.contents).expect("utf-8");
        assert!(
            contents.contains("abcd"),
            "wrapped at four columns: {contents:?}"
        );
        assert!(
            contents.contains("efgh"),
            "wrapped at four columns: {contents:?}"
        );
        model.shutdown();
    }

    /// The pump must never wait for the model: a full queue drops the batch and says
    /// so, instead of turning a busy screen into a stalled pump. The queue is drained
    /// by a worker that is kept busy with one huge batch, so the next eight fills it.
    #[test]
    fn a_full_queue_drops_the_batch_and_counts_it() {
        let mut model = ScreenModel::spawned(4, 20, 10);
        let big = vec![b'x'; 256 * 1024];
        // One batch to occupy the worker, then one per queue slot, then the overflow.
        for _ in 0..(SCREEN_QUEUE_DEPTH + 4) {
            model.record_owned(big.clone());
        }
        // The pump never waited: `record_owned` returns whatever the queue said. Stopping
        // queues behind every batch, so after it the account must balance - every batch
        // either applied or dropped, never lost silently.
        model.shutdown();
        let recorded = model.stats().batches();
        let dropped = model.stats().drops();
        assert_eq!(
            recorded + dropped,
            (SCREEN_QUEUE_DEPTH + 4) as u64,
            "every batch is accounted for: {recorded} recorded, {dropped} dropped"
        );
        assert_eq!(model.stats().degraded(), dropped > 0, "a drop is visible");
        model.shutdown();
    }

    /// The model's history never reaches a repaint, which is why the session keeps none:
    /// the panel is the visible screen, so 2 000 rows of it were memory and a row copy
    /// per scroll, and nothing more.
    #[test]
    fn history_does_not_reach_the_repaint_panel() {
        let mut without = ScreenModel::inline(3, 8, 0);
        let mut with = ScreenModel::inline(3, 8, 100);
        for model in [&mut without, &mut with] {
            model.record(b"one\r\ntwo\r\nthree\r\nfour");
        }
        assert_eq!(snapshot_bytes(&mut without), snapshot_bytes(&mut with));
        let contents = snapshot_bytes(&mut without);
        assert!(!contents.contains("one"), "scrolled off: {contents:?}");
        assert!(contents.ends_with("four"), "{contents:?}");
    }

    #[test]
    fn a_snapshot_after_shutdown_is_not_invented() {
        let mut model = ScreenModel::spawned(4, 20, 10);
        model.shutdown();
        assert!(
            model.snapshot().is_none(),
            "a stopped model answers nothing"
        );
    }
}
