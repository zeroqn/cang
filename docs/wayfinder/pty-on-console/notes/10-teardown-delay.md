# 10 - teardown: the CLI lingers ~57 s after the guest's logout

Measured 2026-12-03 on `main` (0.29.0 + the `/dev/null` console experiment, since
reverted). Arm: `script` gives the CLI a 40x120 pty, keys reach the guest, the
payload exits.

## The numbers

| read-out | value |
|---|---|
| guest transcript | `40 120`, `INTERACTIVE-OK`, `logout` (run `tty-1`) |
| the CLI's exit code | **0** |
| delay between the guest's `logout` and the CLI exiting | **~57 s** |
| the CLI's state while it waits | `wchan=futex_do_wait` (a thread join, not a socket read) |
| a wrapper that waits for pty EOF (`script`) | never satisfied -> its own timeout fires (`script_exit=124`) even though `cang` returned 0 |

So the symptom is **not** a lingering fd and **not** the console device: while the
CLI is waiting its main thread is parked on a futex, and it does eventually exit on
its own with status 0. The wrapper's complaint is a consequence - `script` waits for
the pty to close, which happens only when the CLI finally returns.

One earlier sample (before any of this) sat in `unix_stream_read_generic` instead;
that run had lost its keystrokes (fed before the prompt existed), so the session was
genuinely still open. Two different states, and only the futex one is a defect.

## What was ruled out

- The default console device's stdio (fds 0/1/2 = the caller's tty) was replaced
  with `/dev/null` for the port arm and **the delay did not change** - reverted,
  because it changes what guest userspace sees on `krun-stdin/out/err` with no
  evidence of benefit.
- An unused `cang` process holding the pty is not the cause: the pty is held by
  `script` and the CLI, and the CLI does exit.

## Next probe (not done)

The futex means a join or a condvar in the CLI's own teardown - the input writer
thread is the likely one (`attach_stream_after_hello` joins `stdin_thread`, then the
`InputSink` writer). Either the stdin thread is parked in a bounded `data` send
whose writer is itself parked, or the join is racing a poll timeout. A
`/proc/<pid>/stack` (root) or an stderr trace around the two joins would name it in
one run.
