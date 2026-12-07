//! The console-port PTY transport: the worker's relay and the guest's port.
//!
//! Both halves of the data plane live here so the invariants they share - the
//! one-byte preamble, exactly one parked greeting, the buffer bounds, and what
//! `flush_queued` means - sit next to one another and can be tested against each
//! other over real sockets (see `tests/joint.rs`). The wire format itself lives
//! in `cang-attach-protocol`; the session policy that uses this transport (raw
//! mode, input filtering, detach, busy/force decisions on the CLI side; identity,
//! permissions and status files on the guest side) deliberately does not.

pub(crate) mod buffer;
pub mod port;
pub mod relay;
