# 10 - Teardown delay: the CLI waited for the terminal to close

Status: **root cause found and fixed** (2026-12-03). What follows is the trail, kept
because the symptom was misleading and the instruments that found it are reusable.

## The symptom

After the guest's `logout`, `cang` printed everything, exited 0 - and only minutes
later. Measured delays on the same arm: **57 s, 235 s, ~6 min**. The CLI's main
thread sat in `futex_do_wait` while its child (`unshare`, the helper) was already a
zombie. A wrapper waiting for pty EOF (`script`) therefore ran to *its* timeout.

## What it was not

- **Not a lingering fd.** Pointing the console device's stdio at `/dev/null` on the
  port arm changed the delay not at all (that hunk was reverted: it altered what
  guest userspace sees on `krun-stdin/out/err` with no evidence of benefit).
- **Not the relay or the console port.** A/B on the transport: `CANG_PTY_TRANSPORT=vsock`
  and the console default were both slow - so the defect was in the shared attach
  teardown, not in the transport this map added.
- **Not a socket read.** `read()` parks as `unix_stream_read_generic`; the thread was
  in `futex_do_wait`, i.e. a thread join or a lock.

## What found it

1. **Thread names.** `ptrace` is refused on this host (`ptrace_scope=1`) and
   `/proc/<tid>/syscall` and `/proc/<tid>/stack` are both unreadable here, so the
   threads were given names at spawn (`cang-stdin`, `cang-out`, `cang-attach-out`).
   The snapshot at exit+12 s then read:
   ```
   <pid>      cang        futex_do_wait          <- main, joining
   <tid>      cang-out    futex_do_wait          <- input writer, parked on its channel
   <tid>      cang-stdin  poll_schedule_timeout  <- the stdin proxy, still looping
   unshare    Zs          -                      <- helper already exited, unreaped
   ```
   The stdin proxy looping is the tell: it only leaves its loop when the shared
   `active` flag says stop, so main had not set it.
2. **Breadcrumbs.** `tracing::debug!` at each teardown step showed the log stopping
   immediately after `terminal restored` and never reaching `stdin thread joined`.

## The defect

`attach_stream_after_hello` (the plain attach path, used by every `cang work` /
`--root` launch):

```rust
let active = Arc::new(AtomicBool::new(true));
let stdin_active = active.clone();
// ... spawn proxy_stdin ...
let outcome = proxy_remote(stream, &input_policy, exit_observer);
if let Some(raw) = raw.as_mut() { raw.restore_now(); }
let _ = stdin_thread.join();      // <-- `active` was never set false
```

`proxy_stdin` loops `while active.load(Acquire)`, polling stdin for one tick
(`ATTACH_IO_POLL_MS` = 100 ms) at a time. With the flag still true the join waits
for the proxy's loop to end, which happens only on real stdin EOF - and stdin EOF
only arrives when the terminal closes, which is exactly what an attached terminal
does *after* the CLI exits. Whatever broke the cycle eventually (the wrapper, a
`^D`, `script` giving up) was never a number the code chose, which is why the delay
looked random.

`attach_stream_after_hello_daemon` had the line; the plain path did not.

## The fix

Both paths now call one function, so the flag cannot be forgotten on one of them:

```rust
fn stop_attach_inputs(active, stdin_thread, writer, writer_thread) {
    active.store(false, Ordering::Release);
    let _ = stdin_thread.join();
    writer.report();
    drop(writer);
    let _ = writer_thread.join();
}
```

Pinned by `stopping_the_attach_inputs_does_not_wait_for_the_terminal_to_close`,
which drives a proxy stand-in that loops on the flag and asserts the teardown
finishes inside 2 s (with the store removed, it hangs to the timeout).

## Measured after the fix

| arm | before | after |
|---|---|---|
| console (default), tty 40x120, `exit` at 25 s | 235 s | **0 s** |
| `CANG_PTY_TRANSPORT=vsock`, same arm | (not reached) | **0 s** |

Gates: `cang` 862 tests, clippy `-D warnings`, fmt clean, live smoke 5/5.

## What is still open

See below: the arm is in the repo as `scripts/measure-attach-teardown.sh`.

## The arm behind this, now in the repo

`scripts/measure-attach-teardown.sh <console|vsock>` boots a launch inside a pty,
sends `exit` at 25 s, and reports the gap from that keystroke to the CLI being
gone, plus a `/proc/<tid>/{comm,wchan}` snapshot 12 s after the guest exited.

```
$ bash scripts/measure-attach-teardown.sh console
RESULT transport=console exit_to_cli_gone=0s
$ bash scripts/measure-attach-teardown.sh vsock
RESULT transport=vsock exit_to_cli_gone=0s
```

Both transports now report 0 s. On this host `ptrace_scope=1` refuses a `gdb`
attach and `/proc/<tid>/syscall` and `/proc/<tid>/stack` are unreadable, so the
snapshot (thread names + `wchan`) is the part that carries the diagnosis; the
threads are named at spawn for exactly that reason (`cang-stdin`, `cang-out`,
`cang-attach-out`).
