# virtio-console TX backpressure A/B (VM-free)

Compares the current synchronous `put_chars()` wait against the nonblocking
backpressure policy in
`deps/libkrunfw/patches/0023-virtio-console-bounded-tx-backpressure.patch`.

## Policy under test

The policy is opt-in in the guest kernel. The default (`console_backpressure`
module parameter false) keeps the original synchronous wait. Passing
`virtio_console.console_backpressure=on` on the guest kernel command line
enables it; `--console-backpressure=on` makes cang append that fragment on a
new launch.

- `__send_to_port()` no longer waits for host completion while holding
  `outvq_lock` with local interrupts disabled.
- `put_chars()` (TTY path) returns `-EAGAIN` when the 32-slot output ring is
  full. `hvc_push()` keeps the bytes in its bounded 4 KiB `outbuf` and
  `khvcd` retries later.
- `put_chars_console()` (kernel-console path) drops and accounts for bytes
  when the ring is full. `bytes_tx_dropped` and `tx_backpressure` are shown
  in the port debugfs file.

The patch dry-run applies cleanly to the extracted `linux-7.3.1` tarball in
this checkout. The submodule Makefile names `linux-7.3.6`, so rebasing the
patch and compiling against the pinned kernel remain open before a live arm.

## Run

```sh
nix develop --command sh scripts/console-backpressure-ab/run.sh
```

The program is a deterministic state-machine model, not a live guest test.
It exits nonzero when any expected outcome fails.

## A/B result (offline model)

| scenario | arm | blocked calls | blocked ticks | delivered | dropped | max ring | max outbuf |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| normal TTY (256 KiB) | baseline | 0 | 0 | 262144 | 0 | 1 | 4096 |
| normal TTY (256 KiB) | policy | 0 | 0 | 262144 | 0 | 1 | 4096 |
| normal console (4 KiB) | baseline | 0 | 0 | 4096 | 0 | 1 | 0 |
| normal console (4 KiB) | policy | 0 | 0 | 4096 | 0 | 1 | 0 |
| stalled host, TTY (256 KiB) | baseline | 1 | never returns | 0 | 0 | 1 | 4096 |
| stalled host, TTY (256 KiB) | policy | 0 | 0 | 0 | 0 | 32 | 4096 |
| stalled host, console (4 KiB) | baseline | 1 | never returns | 0 | 0 | 1 | 0 |
| stalled host, console (4 KiB) | policy | 0 | 0 | 0 | 3584 | 32 | 0 |
| stall 40 ticks then recover, TTY | baseline | 1 | 39 | 262144 | 0 | 1 | 4096 |
| stall 40 ticks then recover, TTY | policy | 0 | 0 | 262144 | 0 | 32 | 4096 |
| stall 40 ticks then recover, console | baseline | 1 | 39 | 4096 | 0 | 1 | 0 |
| stall 40 ticks then recover, console | policy | 0 | 0 | 3984 | 112 | 32 | 0 |

Policy bounds under a permanent host stall: 32 ring slots times 4 KiB plus
one 4 KiB TTY outbuf (132 KiB total) and no unbounded writer spin. Console
bytes beyond the ring are lost but counted. TTY bytes stay in the bounded
HVC outbuf and are delivered after recovery. In the 4 KiB console recovery
case, 112 bytes (7 chunks) are dropped during the stall and the remaining
3984 bytes are delivered.

## Limits

- No guest boot, no firmware build, and no live performance number.
- The model encodes the policy state machine and constants; kernel object
  compilation was not completed offline because the host devshell lacks
  `flex`/`bison` and the pinned `linux-7.3.6` tarball is absent. That compile
  gate is still open.
- The model assumes host service either completes all queued buffers or
  stalls; partial completion and reordering are not modeled.
