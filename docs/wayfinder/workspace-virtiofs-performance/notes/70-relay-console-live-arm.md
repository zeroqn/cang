# The relay on a vhost-user console port: measured

**Status: working end to end, both directions, with sustained bulk.** The stall is
closed; the numbers below come from `scripts/cang-relay-direction-benchmark.sh`
(exit 0, every scored check PASS).

## Numbers (64 MiB per direction, two measured iterations, one boot each)

| iteration | guest -> host (READ replies) | host -> guest (WRITE requests) |
|---|---|---|
| 1 | 326 ms (196 MiB/s) | 2099 ms (30 MiB/s) |
| 2 | 396 ms (161 MiB/s) | 1964 ms (32 MiB/s) |

Directional evidence from the pump's own per-op TSV, not from `dd`'s byte count:
`read_reply_bytes=67,109,888 over 64 READs` and `write_req_bytes=67,113,984 over
64 WRITEs`, `ops=146`. Per-op, a 1 MiB READ costs 2-9 ms.

Host -> guest is ~5x slower than guest -> host. That asymmetry is the write path,
not the transport: each 1 MiB WRITE arrives as a 4 KiB-request-sized FUSE message
plus the guest's btrfs commit work, while a READ is one 1 MiB reply.

## What the stall actually was

A wake-up flag that outlived the chunk it announced. `read()` armed an eventfd per
queued chunk but disarmed it on the *next* call, while the pump's reply reader
returns as soon as a frame is complete. A count therefore survived its chunk, the
pump's next `poll` reported a readable transport with an empty queue, and the pump
took its idle path - a *blocking* read - leaving the kernel's next request unread
in `/dev/fuse`. Signature in the pump's stats: five 1 MiB replies, then no further
request ever logged (`transport armed=1 queued=0`, from the diagnostic that named
it).

Two fixes were needed, because the arm is a race:

1. disarm when the queue empties, not on the next call;
2. arm from the device **inside the queue lock**, in the same critical section as
   the push. Arming after the unlock is a window in which the pump pops the chunk,
   reads the count as zero and sleeps - and the arm then lands on an empty queue.

## The armed question that was answered, and one that was not

`VhostUserDevice` does not hang up by itself: a hand-rolled vhost-user frontend in
a test shows the serve loop survives an idle moment and ends only when the socket
closes. That rules the backend out as the cause of a mid-session EOF, and
`relay-pump` now says which of the two it saw ("the frontend hung up").
