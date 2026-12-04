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

## The host -> guest asymmetry, measured per op

Both arms move exactly the same 64 MiB, and the pump's per-op records name the
difference precisely:

| arm | ops | request | reply | mean per op |
|---|---|---|---|---|
| guest -> host | 64 READs | 80 B | 1,048,592 B | **4.1 - 4.9 ms** |
| host -> guest | 64 WRITEs | 1,048,656 B | 16 B | **28.6 - 31.6 ms** |

So a 1 MiB WRITE costs ~6x a 1 MiB READ. That is not the transport's framing: the
pump hands the backend one channel message per FUSE message and kicks once per
message (`RelayTransport::write`), so this is not a per-4-KiB-chunk wake-up storm.

The shape points at the direction itself. A READ reply is one contiguous
`port_write` from the guest: the driver fills its tx ring buffer by buffer inside a
single `write(2)` and kicks once. A WRITE is the guest *receiving* 1 MiB, which
must be spread over its posted rx buffers - one `add_used` per 4 KiB buffer, and
with a 128-buffer ring that is two full ring loads per megabyte - so the guest's
driver is woken, drains 512 KiB, reposts, and is woken again, while its relay half
does a `read(2)` per buffer and appends to the file.

Next measurement, cheapest first: run the write arm at `bs=4K count=16384` against
`bs=1M count=64`. If the totals match, the cost is per buffer (guest-side drain and
repost, or our per-descriptor loop); if the 4 KiB arm is far slower, it is per
message. Then extend the hermetic rig to time `flush_rx` for 1 MiB into a mocked
128-buffer ring, which separates our per-descriptor cost from the guest's without a
boot.

## `VIRTIO_RING_F_EVENT_IDX`: tried, and not viable through this crate

Re-advertising the feature after the wake-up fix looked like free throughput (it
saves kicks). It wedges the device instead: with the flag negotiated, the
disable/accept/work/enable loop never exits, because
`VringRwLock::enable_notification()` keeps answering "more work arrived while
notifications were off" for these queues. One launch produced **6,617,104**
`relay-pump` lines before the guest starved and cang's attach readiness failed
("managed attach readiness pipe closed before READY"). The window re-check that
EVENT_IDX exists for cannot be trusted through this crate, and the gain is small
either way - the pump already kicks once per FUSE message, not once per chunk - so
the feature stays unadvertised and the code says so.

If it is ever worth revisiting: the loop needs a different exit condition (progress
made, or the ring's own avail index changing) rather than the crate's reply.

## Cross-transport: the console port against the vsock it replaced

Same harness, same 64 MiB payloads, same workspace disk, one boot per iteration.
The vsock arm runs `main`'s cang 0.29.2 and its image; the console arm runs this
branch. Numbers are `elapsed_ms` for a 64 MiB `dd`, and per-op means from each
transport's own stats.

| arm | guest -> host | host -> guest |
|---|---|---|
| console port (this branch) | **326 / 396 ms** | **2099 / 1964 ms** |
| vsock (`main` 0.29.2) | 1593 / 1324 ms | 3031 / 4242 ms |

Per op, at 1 MiB per operation:

| op | console port | vsock | ratio |
|---|---|---|---|
| READ reply (guest -> host) | 4.9 ms | 18.3 ms | **3.7x faster** |
| WRITE request (host -> guest) | 28.6 ms | 64.2 ms | **2.2x faster** |

So the transport move is a win on both directions, and by more on the direction
the relay actually runs in (guest -> host: the guest serves the host's requests).
Both arms' scored checks PASS - each direction moved 67,109,888 / 67,113,984 bytes
across 64 READs / 64 WRITEs - so the comparison is between two working relays, not
between a working one and a stalling one.

Caveat worth stating: this prices the *transport*, with a warm guest page cache
(the file was just written) and one serial FUSE request in flight, which is the
relay's own shape. It is not a claim about a workload that pipelines many requests.
