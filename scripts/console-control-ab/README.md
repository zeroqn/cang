# virtio-console control TX bounded wait (VM-free)

State-machine check for
`deps/libkrunfw/patches/0024-virtio-console-bound-control-tx-spin.patch`.

The guest's `__send_control_msg()` used to spin in `cpu_relax()` under
`c_ovq_lock` until the host returned the shared `cpkt` buffer. The patch bounds
that wait with a deadline and keeps `c_ovq_in_flight` so a later control event
reclaims the returned buffer before reusing `cpkt`, or drops the new event
without overwriting an in-flight packet.

## Run

```sh
nix develop --command sh scripts/console-control-ab/run.sh
```

The program is a deterministic model of the patch's state machine, not a live
guest test. It exits nonzero when an expected outcome fails.
