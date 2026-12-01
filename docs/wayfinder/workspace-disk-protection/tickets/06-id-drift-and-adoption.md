---
label: wayfinder:grilling
title: What happens when the owning id drifts - other host, edited `/etc/subuid`, changed caller uid?
status: closed
blocked_by: ["01-where-the-namespace-boundary-goes"]
claimed_by: "pi (2026-12-01)"
---

## Question

The owner is a *host-local* subordinate id (`165536` here). It is not stable by
construction: `/etc/subuid` can be reassigned, the caller's uid can change, the
image directory can be carried to another machine (inside `podman unshare`, since
the caller cannot read it), and `cang` may run once as one user and once as
another against the same directory.

Decide, for each case, what cang does and what it says:

1. The directory exists, is owned by an id **outside** the current mapping (a
   different subuid start, or a plain user id from another host).
2. The directory exists, is owned by an id **inside** the current mapping but not
   the current namespace root (e.g. the second subuid).
3. `/etc/subuid` has no entry for the caller at all - `KeepIdLauncher::
   from_current_system` already errors; say whether `--workspace-disk` fails
   earlier and with a better message.
4. A move between machines: is an image host-local by definition (cang refuses,
   with the reason) or does it get an adoption path (`cang disk adopt` /
   `podman unshare chown -R`), and if the latter, what does cang verify after it?

Bob ruled out a real boundary, so the answer here is about a *clear refusal and a
recoverable state*, not about defence. Note that a `cp`/`rsync` by the caller is
impossible - a fact the ADR will need.

## Resolution (2026-12-01)

Bob's three answers, each implemented, and the drift arm:
`notes/05-id-drift-arm-2026-12-01.md` (script: `notes/arm-id-drift.sh`).

1. **A refusal per case, with the remedy that can actually reach it.**
2. **A disk-shaped early failure when there is no subordinate range.**
3. **Host-local by definition, with the move recipe in the docs - no adopt verb.**

### The classifier

`classify_owner(owner, /proc/self/uid_map)` in cang's adapter answers four things,
and it is the *map* that decides - not a hard-coded range:

| verdict | when | refusal |
|---|---|---|
| `Ours` | owner reads as `0` inside the namespace | none |
| `CallerOwned` | the identity range (inner == outer): the user's own uid | none here - the crate's own rule refuses it, because a directory the user made is theirs to keep |
| `Subordinate` | another id in the map's non-identity ranges | `podman unshare chown -R 1:1 <dir>` |
| `Unmapped` | not in any range, or the overflow id `65534` | `sudo chown -R <subuid-start>:<subgid-start> <dir>` |
| `NoNamespace` | the initial map: no inner id to compare | none - the crate rules on `owner == getuid()` |

Two details that took the measurement to get right:

- **`65534` is the overflow id**, so an owner from another machine's range *reads as*
  65534 - and a genuine subordinate id near the top of this range would too. The two
  are indistinguishable from inside, and only one remedy applies to both, so the
  verdict is `Unmapped` and the message prints the privileged chown.
- **`0755`/`0750`-style subtleties do not apply here**, but the initial-map case does:
  outside a namespace (root, or a caller already in one) there is no inner id to
  classify against, which is why `NoNamespace` defers to the crate instead of
  guessing.

The child diagnoses and the crate keeps its mechanical rule (`owner == getuid()`),
so the two never disagree: the diagnosis only *improves the message* for a directory
the crate would refuse anyway.

### The no-subuid case

`op_command` adds a context to the wrapper's error, so the first mutation reports
`cang cannot own a workspace disk directory without a usable keep-id user
namespace: …no usable subordinate ID entry for dev/1000 in /etc/subuid; add an entry
such as dev:100000:65536`. It does not move the check *before* the launch: the disk
is prepared after the rootfs materialization by design, and what changed is that the
failure is now phrased as a disk problem with the fix in it.

### Portability

Recorded, not coded: the image is host-local, a caller-side `cp` is impossible, the
move that works is `podman unshare cp -a` (or `sudo tar`), and the destination
either matches the ids or lands in the subordinate/unmapped case above with its own
remedy. `cang disk export`/`import` stays fog.

### The arm

A disk was created by cang, then its owner was chown-ed inside the namespace to
another subordinate id (`outer 196536` == inner `31001`):

```
cang internal: workspace disk directory '…/one' is owned by uid 31001, a subordinate
id of yours but not the one cang writes as; hand it over with
`podman unshare chown -R 1:1 …/one` and launch again, …
```

and the printed remedy, run as written, restored `165536:165536` and removed the
refusal. The unmapped and no-subuid branches have no live arm (one needs root, the
other needs a machine-wide `/etc/subuid` edit) and are covered by unit tests that
assert the exact remedy each branch prints.

### Gate

`cargo fmt --check` PASS, `cargo clippy --all-targets --all-features -- -D warnings`
PASS, **1411 tests, 0 failed**, `cargo deny check` ok, `nix build .#cang` PASS
(`cang 0.27.0`). `cang` lib 808 (was 804).
