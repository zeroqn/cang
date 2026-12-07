---
label: wayfinder:note
ticket: 08-input-lane-latency-for-a-raw-mode-reader
---

# The tap owns the pty master now - and the queue's append defect

Written 2026-12-07 on the closed map `guest-scheduler-for-pty`, to leave the next
session the instrument [note 19](19-the-latency-figures-were-my-harness.md) asked for,
and the defect the work on it found. **Nothing here was measured on a guest**: this
note records a host-only control and VM-free tests.

## What replaced `script`

`scripts/pty-master.pl` is now the whole host end of the console-port PTY path. It
allocates the pty itself (`/dev/ptmx` + `TIOCSPTLCK` + `TIOCGPTN`, because this host has
no `IO::Pty`), puts it in raw mode (no echo, no OPOST, no ISIG), sizes it, spawns the
launch with the slave as stdin *and* stdout, reads the master itself, types probes from a
fifo into the master, and stamps the send and the arrival in **one process on one clock**.
It keeps the output clock (`bytes=` in a counter file, rewritten atomically every 250 ms)
and a rotating capture tail, so nothing on the measurement path grows without bound.

`scripts/cang-pty-freeze-arm.sh` lost `script`, the typescript, the perl echo filter and
the two-clock join with the typist: its output clock is the tap's counter, its keystroke
quantiles come from the tap's own two stamps, and `--control` runs the same harness and
the same payload with no cang and no guest anywhere in the chain. The arm also proves the
tap *before a boot is spent*, functionally - real pty, real payload, two probes typed,
two answers required inside a round trip a host pty can produce - because the old tap was
"proved" by feeding it three synthetic bytes, which said nothing about the pty.

## The control, measured offline (2026-12-07)

`--control`, 40x120 TUI payload repainting every 50 ms, one host:

| run | probes answered | p50 | p95 |
|---|---|---|---|
| letter mode, 20 s | 60/60, 0 lost | 1 ms | 58 ms |
| ids mode, 12 s | 26/26, 0 lost | 0 ms | 1 ms |
| ids mode, 15 s | 33/33, 0 lost | 0 ms | 1 ms |

Note 19's host-only control *through `script`* was 845-910 ms p50, with 1.66 s on its
output leg alone. So the withdrawn figures are attributable to `script` and its perl
filter, not to "a payload writing into a busy pty" - which is what makes `--control`
worth running beside any cang run. The 58 ms p95 in letter mode is the payload's own
repaint tick (it sleeps 50 ms between draws), not the instrument.

## What this does not establish

No guest, no cang, no port, no pump. There is still **no trustworthy cang interactive
number**: the first one needs a boot of `--control` *and* a boot of the storm and the
`--tui interactive` arm on the same build, with the difference between them read as the
path's cost.

## The defect this work found

`ByteQueue::push` (then `RelayBuffer::push`, shipped in `e874a318`) had a "reuse the
consumed prefix" branch: with `data.len() <= off` it wrote the new bytes at
`buf.len() - off` and reduced `off`. That writes the new bytes over the **tail of the
still-pending region** and then presents the *consumed* prefix as if it were pending, so
the far side receives earlier bytes again where the new ones belong. It reads as correct
only when the consumed and the pending bytes are the same byte - which is exactly what
the test that pinned it used (`[1u8; 4096]`, then `[2u8; 2048]`; both uniform).

The shape that reaches it: the console device accepts at most 32 KiB per write
(`virtio_console.c:858`), so after one 32 KiB write of a larger frame `off` is 32 KiB,
and the next `push` of a small frame - a keystroke - is inside the branch. A burst with
a keypress behind it is the reported workload.

Fixed by deleting the branch and letting compaction bound the slack (at most
`COMPACT_AT` = 64 KiB of consumed prefix, reset when the queue empties). The new tests -
`an_append_lands_after_the_bytes_still_pending` (`buffer.rs`, `relay.rs`) and
`a_partial_write_hands_over_the_rest_of_the_frame_in_order` (`port.rs`) - fail on the
pre-fix code (verified by restoring it) and pass after.

## What shipped beside it, and what each is worth

- **`ByteQueue`** (`crates/cang-console-pty/src/buffer.rs`): one queue for both halves,
  consumed from a cursor. The guest's `PortTransport` still drained `Vec::drain(..n)` on
  both directions, so every hand-over copied the frame's whole remainder: invisible for
  a keystroke, quadratic for a burst.
- **`write_frame`**: one `write` for payloads ≤ 256 bytes (a keystroke was three - tag,
  length, payload), two for larger ones, and `Data`'s payload borrowed instead of cloned
  (a full-payload copy per forwarded frame, in front of the frame's own copy).
- **The relay's port write** is attempted every round rather than only when the
  *previous* poll set reported `POLLOUT` - a set built before the client is read, so a
  keystroke waited an extra round for a writability report about bytes it had already
  produced.

None of these has a guest number yet. `write_frame`'s saving is a syscall count (a
host-only test counts the writes); the relay's is one loop iteration, which no VM-free
test can time; the queue's is a memmove volume only a burst produces. They are
candidates for the boot above, not results.
