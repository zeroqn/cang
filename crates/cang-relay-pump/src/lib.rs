//! The host half of cang's workspace reverse share: a `/dev/fuse` <-> console
//! port pump.
//!
//! With `--workspace-relay` cang mounts the launch directory on the host and
//! answers every operation from the *guest*, which serves the btrfs tree it
//! mounted at `/workspace`. This crate is the host end of that: it owns the
//! mount, owns `/dev/fuse`, and relays one FUSE message at a time to the guest
//! over a **virtio-console port it also implements the device for**
//! ([`vhu_console`]).
//!
//! The port is cang's own virtio-console device rather than a port on the
//! launch's single virtio-vsock device: the guest kernel refuses a second vsock
//! (`virtio_vsock_probe` -> `-EBUSY`), so a vsock-carried relay shares three
//! virtqueues and one host muxer thread with the PTY, `cang exec`, the Pulse
//! bridge, waypipe and (in TSI mode) the guest's network. A console port has its
//! own rx/tx pair, and the device is a vhost-user one, so its emulation lives in
//! this process and not in the VM worker.
//!
//! # Why this is not run under cang's Landlock/seccomp
//!
//! The mount itself comes from libfuse's setuid helper: `fusermount3` performs
//! the `mount(2)` and hands the `/dev/fuse` descriptor back over a Unix socket
//! pair (`_FUSE_COMMFD` + `SCM_RIGHTS`) - exactly what libfuse's own
//! `fuse_mount()` does. A setuid helper cannot do its job for a process that
//! carries `no_new_privs`, which is how cang's VM worker runs (Landlock +
//! seccomp are installed on it before the VMM is built). The pump is therefore
//! started as a plain child of the cang CLI process, before the supervisor, and
//! confined by neither: it is the mount owner, not guest-facing parsing code.
//! What it touches is `/dev/fuse`, one unix socket, and its own stderr.
//!
//! # Failure modes (with and without recovery)
//!
//! The host launcher runs recovery on by default (unless
//! `CANG_WORKSPACE_RELAY_RECOVER=0`) and passes `CANG_WORKSPACE_RELAY_RECOVER=1`
//! explicitly. With recovery on the pump serves socket epochs, answers
//! `-EIO`/`ENOTCONN` between epochs and remounts a fresh FUSE connection on
//! the next guest relay epoch. With recovery off (`CANG_WORKSPACE_RELAY_RECOVER=0`):
//!
//! Ticket 23 decision 4(a), as amended by note 63: when the guest stops
//! answering, every subsequent request is answered `-EIO` **immediately** and
//! the mount stays. Path syscalls then fail with `EIO` and a fault on an
//! already-mapped page gets `SIGBUS` ~20 ms after its READ is refused. The two
//! alternatives are worse: closing `/dev/fuse` turns `EIO` into
//! `ENOTCONN`/`ECONNABORTED`, and a lazy `fusermount3 -u -z` leaves the (empty)
//! underlying directory in place, so path tools stop failing and start
//! reporting an empty workspace. The mount is unmounted only when cang itself
//! exits: the pump unmounts on `SIGTERM`, which is what cang sends after the
//! task ends.
//!
//! That exit is where a mount a host process holds is *detached* instead: a plain
//! `fusermount3 -u` is refused `EBUSY` by a process whose working directory or
//! open file is inside the mount, and cang repeats it lazily (`-u -z`) so the
//! pathname is the host tree again rather than a dead end somebody has to clear
//! by hand. The mount's job is over at that point, so the detach cannot hide a
//! dead guest - only a holder's shell, which has to `cd` out by an absolute path.

pub mod fusermount;
pub mod mount;
pub mod pump;
pub mod vhu_console;
