# 09 - a real terminal: what it proved, and what it exposed

Run 2026-12-03 on `main` at 0.29.0, arm `arm-tty.sh` (kept in
`.scratch/pty-tty-evidence/`): `script` allocates a pty, sets it to **40x120**,
and runs the launch inside it, so the CLI has a terminal to read a size from and
a tty to forward keystrokes from. Every earlier arm ran the CLI with
`stdin=/dev/null`, which is why the initial size stayed 24x80 there.

## What it proved (guest transcript, escapes stripped)

```
bash-5.3# stty size
40 120
bash-5.3# echo INTERACTIVE-OK
INTERACTIVE-OK
bash-5.3# exit
logout
```

- **The client's initial size reaches the guest** (ticket 04 end to end): the
  pty was 40x120, and the guest's first `stty size` - before any explicit
  `Resize` - reported `40 120`.
- **Interactive input works through the CLI** on the console-port transport:
  keystrokes crossed pty -> CLI -> relay socket -> port -> guest pump -> pty.
- The launch exited **0** (`COMMAND_EXIT_CODE="0"`).

## What it exposed

1. **`script` lingered after `cang` exited 0.** Its own transcript records
   `COMMAND_EXIT_CODE="0"` and still runs to the outer 240 s timeout: something
   other than the CLI keeps the pty's master open (the helper/worker side), so a
   wrapper that waits for pty EOF does not see the session end even though `cang`
   returned. Worth a look at teardown: who still holds the pty after the CLI is
   gone.
2. **A payload that fails early surfaces as a pump timeout.** `cang list` (an
   unknown word, so a payload launch) died with `timed out waiting for the
   console-port pump status … the guest never announced its pump` - 120 s of
   waiting for a guest that had already failed. The readiness gate has the
   worker's exit to poll but not the guest's, so the honest cause (guest-init
   could not start the payload) is replaced by a transport message.

Neither is a transport defect: the PTY path itself carried the session in both
directions. They are the two teardown/diagnostic gaps the tty arm exists to
find.
