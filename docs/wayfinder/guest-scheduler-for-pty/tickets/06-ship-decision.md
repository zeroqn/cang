---
label: wayfinder:grilling
title: The ship decision - tuned bpfland as the default, or the fair class?
status: open
blocked_by: ["04-curated-set-vs-fair-class", "05-freeze-and-sched-ext-correlation"]
claimed_by: ""
---

## Question

The decision the map is finding its way to. With [04](04-curated-set-vs-fair-class.md)'s
per-arm table and [05](05-freeze-and-sched-ext-correlation.md)'s freeze rate in
hand, settle with bob:

- **If [04](04-curated-set-vs-fair-class.md) could not separate the arms even
  before tuning**: the finding *is* the answer - record that bpfland and the fair
  class are indistinguishable on this workload (with the mechanism evidence:
  no starvation, cheaper-per-byte forwarding under bpfland), leave the default
  alone rather than change it for noise, and close the map with that number
  instead of a code change.
- **If a curated set beat the fair class on all four gates**: it ships as
  `components/scx.rs`'s default flags (a build-time const, no user knob), the
  arm's numbers go into `docs/` where the `--scx` help text already promises
  "bpfland's earlier-deadline policy", and the flags are named in the status
  body so a live guest records which set it ran.
- **If no set reached the bar**: the default becomes the fair class, `--scx on`
  stays the opt-in, `docs/` and the `--scx` help text are corrected to say what
  the measurements found, and the map records the refused candidates with the
  number that refused each - the same discipline [guest-responsiveness'
  ticket 10](../guest-responsiveness/tickets/10-ship-and-docs.md) applied to
  sched_ext as a whole.
- **Either way**: whether `scx.log`/`/run/cang/scx.status` should record the
  flags and the scheduler's own version, so a freeze report from a user names
  what ran (that is what [note 17](../pty-on-console/notes/17-freeze-diagnosis-and-throughput.md)
  needed and did not have).

This ticket carries execution (bob's Round-1 destination decision), so its
resolution includes the code change, the docs change and the gates (fmt, clippy,
`cargo deny`, `cargo test`, `nix build .#cang .#cang-musl`), then a commit on
`main`.

## Resolution

_(resolved with the shipped default, the docs, and the gates)_
