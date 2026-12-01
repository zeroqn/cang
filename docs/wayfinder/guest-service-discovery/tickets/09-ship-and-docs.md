---
label: wayfinder:task
title: Ship the registry: surface, docs and the five acceptance arms
status: open
blocked_by: ["04-registry-placement-and-lifecycle", "05-record-and-lease-semantics", "06-registry-address-in-guest", "07-label-scoping-and-enforcement", "08-agent-guide"]
claimed_by: ""
---

## Question

Land the feature and prove the map's Destination, not a subset of it.

- **Surface**: whatever [04](04-registry-placement-and-lifecycle.md) settled -
  verbs, config table, launch default - wired in one pass: `cli/mod.rs`, the
  launch plan, guest env, `nix/pkgs` + `nix/image` if the binary ships,
  `crates/cang-repository-tests` invariants, `README.md` (user-visible behavior
  changed, so it is mandatory there), and a topic doc - either a new
  `docs/service-discovery.md` or a section in `docs/networking.md`, whichever the
  reachability contract makes coherent.
- **The five arms the Destination names**, each with its raw log path:
  default-mode launch with no `-p` resolving and calling `foo`; a label-scoped
  answer versus a differently-labelled guest; a killed `foo` disappearing from
  the catalogue on observed expiry; the guide fetched, cached, and a cache hit on
  the second fetch; and the docs grep-able in the shape the repository tests
  assert.
- **Gates**: `cargo fmt --check`, `clippy --all-targets --all-features -- -D
  warnings`, `cargo deny check`, `cargo test` (whole workspace, plus the
  `crates/cang-repository-tests` invariants), and `nix build .#cang`.
- **The honest limits section**: what the label does not enforce
  ([07](07-label-scoping-and-enforcement.md)), what happens when the registry is
  down ([05](05-record-and-lease-semantics.md)), and that `--tsi` differs from
  the default mode ([03](03-reachability-contract.md)) - written where a user
  reads it, not only in the map.

Do not open this ticket until every other open ticket is closed; if an arm
fails, the failing ticket reopens rather than the arm being documented away.

