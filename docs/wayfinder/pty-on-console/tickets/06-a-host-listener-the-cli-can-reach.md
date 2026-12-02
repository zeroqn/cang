
**Guest-side handshake landed, 2026-12-02:** the pump now greets with `Hello`
and waits for the client's `Attach` before streaming, so the port speaks the same
post-start protocol as the vsock session (frames: `001 00000002 0001` first,
then the prompt, `24 80`, `40 120`, `logout`, `006 00000004 0`). Measured on the
arm, `cang` exiting 0 (`notes/05` §fifth half).

**What remains is the listener itself, and it is one decision away:** the VM
worker owns the console port's fds, so the CLI has no handle on the port's host
side. Ticket 06's shape is a **worker-side byte-transparent relay**: the worker
binds `<task>/pty-port.sock`, accepts one client, and pumps
`client <-> port` with no protocol of its own - which is why the CLI's attach
code needs no change. The alternative (SCM_RIGHTS hand-off of the port fds to the
CLI) needs the same listener first, so the relay is the smaller step.

Not done here because it is a new process-boundary component: its failure mode
takes down the arm that works today, so it gets its own build-and-boot cycle.
