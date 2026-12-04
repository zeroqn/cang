# The relay on a vhost-user console port: the first live arm

**Status: metadata path works end to end; the bulk (1 MiB READ) stream still stalls after a few frames.** This note is the evidence record so a later session starts from the facts, not the guesses.

Proven live (task dirs under `/home/dev/disp/cang/<cwd>/tasks/`, `--workspace-relay --preserve-debug`, worktree `relay-vhost-user-console`):

- the vhost-user console device attaches (`krun_vhost_user_device_new` → device handle), the frontend connects, features negotiate (`0x170000002`: `VERSION_1` + `MULTIPORT`), and `GET_CONFIG` at offset 4 returns `max_nr_ports=1`;
- the control handshake completes: guest `DEVICE_READY` (id `0xFFFFFFFF`, event 0) → device `PORT_ADD` → guest `PORT_READY` (event 3) → device `PORT_OPEN` + `PORT_NAME` (28 bytes = 8-byte header + 20-byte name);
- the guest finds the port by name (`/sys/class/virtio-ports/*/name` lists `cang-workspace-relay` alongside `krun-stdin`, `cang-pty`), the guest relay opens it, the pump mounts, the payload runs, and the launch exits 0;
- FUSE frames cross both ways: `INIT`, `LOOKUP`, `OPEN`, `FLUSH` complete, and **1 MiB READ replies complete at ~1.4–2.6 ms each** (≈ 400–700 MiB/s per op, per the pump's own `relay-pump.stats.tsv`).

Six defects the arm found, each fixed in the branch:

1. cang passed `--port-name` to a pump whose clap surface had no such flag (launch died with `unexpected argument`). Now the pump takes it (default = its own `PORT_NAME`), and a parser test pins cang's exact argv; `crates/cang-repository-tests` pins the port-name literal in both halves.
2. Control replies were only flushed on a control-rx kick, so `DEVICE_READY` queued `PORT_ADD` and nothing pumped it: the port existed in the guest, unnamed. `step()` now flushes the control rx queue after handling a control message.
3. **Descriptor leak**: the first implementation collected every available control descriptor, wrote one message, and abandoned the rest. A descriptor popped from the avail ring must come back through `add_used`, and the guest only re-offers a control buffer after reclaiming a used one, so 127 buffers were stranded forever. Every handler now pops one descriptor per item of work (`pop_descriptor_chain`), never a batch. (Upstream `vhost-device-console`'s `process_ctrl_rx_requests` has the same leak — it `return`s on an empty fifo with `requests` still holding descriptors.)
4. **Lock across the loop body**: `while let Some(chain) = vring.get_mut()…pop_descriptor_chain(…)` keeps the `RwLock` guard alive for the whole body, so the `add_used` inside it deadlocks the device thread. Each pop is now bound in its own statement. The symptom was one control message handled and then silence.
5. **Eventfd spin**: the pump's kick is a level-triggered eventfd registered with the epoll handler; leaving its count unread made the worker re-fire on it forever (30,188,688 debug lines, `vring_worker` at wchan 0, guest starved). The handler now reads it back.
6. A host-side tx gate ("stop consuming while the pump has not drained") deadlocks with no `VIRTIO_RING_F_EVENT_IDX`: the device is only woken by a guest kick, and a guest parked in `wait_port_writable` never kicks again. The device now drains whatever the guest offers; the guest's own ring is the bound (one reply in flight, since the pump is serial).

Open, with the current evidence:

- **Bulk stall.** After 5–8 completed 1 MiB READ replies the stream stops. Debug trace per cycle: `step event=0` (guest rx buffers), `step event=1` (guest tx, `tx chunk=16`), `step event=5` (pump queued a request). **16 bytes** is exactly a `fuse_out_header`: either a notification (`unique == 0`, which `read_reply_message` forwards and keeps reading for) or an error reply. The pump then waits for a reply that never arrives, the guest stops kicking, and `dd` hangs.
- Two hypotheses worth testing next, in this order: (a) the 16-byte frame is a reply to a *truncated request* — instrument `flush_rx` with the number of bytes delivered per request and compare with the pump's `req_len`; (b) the guest's reply write is parked in `wait_port_writable` on a ring our handler does not re-drain (the `event=1`→`event=5` alternation suggests one drain per request).
- Also unmeasured: `VIRTIO_RING_F_EVENT_IDX` was removed from the advertised features while chasing a lost wake-up. Re-adding it (with the `enable_notification()` return value honoured) is a throughput question, not a correctness one, once the stall is gone.

Harness: `scripts/cang-relay-direction-benchmark.sh` (see `docs/diagnostics.md`). Its `--arm-timeout` (default 300 s) bounds each `dd` arm: a device that stops answering fails that iteration with a named timeout instead of holding the run, which is how the first attempt burned 40 minutes.
