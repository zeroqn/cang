---
label: wayfinder:task
title: Write the spec and ADR 0011 for the protected workspace image
status: closed
blocked_by: ["02-directory-and-file-modes", "04-image-ops-inside-the-namespace", "05-diagnostics-and-refusals", "06-id-drift-and-adoption", "07-live-arm-and-docs"]
claimed_by: "pi (2026-12-01)"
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

## Resolution (2026-12-01)

The destination's paperwork, written after the code and the arm:

- **`docs/adr/0011-workspace-disk-in-a-directory-cang-owns.md`** - the decision, the
  three rejected alternatives each with the reason the probe gave (a chowned file
  buys nothing because `rm` consults the parent; `chattr +i` needs root and blocks
  cang's own writes; a real `cang:cang` owner is a service model that `newuidmap`
  cannot grant unprivileged), the limits (re-entry with `podman unshare`,
  host-local ids, the empty-directory window), the consequences for anyone who
  scripted `cang work.raw`, and an *Evidence* section pointing at the five notes.
- **`docs/design/2026-12-01-cang-workspace-disk-directory-design.md`** - the spec:
  the path contract table, which errno each refusal keys on, which operations run
  inside the namespace and which stay in the CLI, the modes, the owner-drift
  verdicts, and what is deliberately absent.
- **Links**: `docs/usage.md`'s "A workspace on its own disk" points at both,
  `docs/security.md` carries the user-facing limit, and the ADR links
  `notes/01` (ownership vs directory), `notes/02` (the migration recipe),
  `notes/03`/`notes/06` (the two arms), `notes/04` (modes) and `notes/05` (drift).

`cang-repository-tests` 67/67 after the docs and the ADR, so no literal-substring
pin broke (the crate `include_str!`s two ADRs, so a new one beside them is
harmless).
