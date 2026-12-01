---
label: wayfinder:task
title: Write the spec and ADR 0011 for the protected workspace image
status: open
blocked_by: ["02-directory-and-file-modes", "04-image-ops-inside-the-namespace", "05-diagnostics-and-refusals", "06-id-drift-and-adoption", "07-live-arm-and-docs"]
claimed_by: ""
---

## Question

The destination's paperwork, written after the code and the arm, so it records
what shipped rather than what was intended:

- `docs/adr/0011-<slug>.md` in the shape of the existing ADRs (`0006`-`0010`):
  the decision (image inside a namespace-owned directory), the alternative that
  was rejected and why (a real `cang:cang` service user; `chattr +i`; chowning
  the file alone, which probe 1 shows buys nothing), the limits (re-entry with
  `podman unshare`, host-local ids, the empty-directory case), and the
  consequences for anyone who scripted `cang work.raw` (the refusal and its
  migration line);
- a short spec section (or a `docs/design/` document if the ADR is too small a
  home) stating the path contract, which operations run inside the namespace,
  and the modes;
- links: `docs/usage.md`'s `--workspace-disk` section points at the ADR, and the
  ADR points at `notes/01-ownership-vs-directory-probe-2026-12-01.md` and `07`'s
  arm note as its evidence.
