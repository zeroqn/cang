---
label: wayfinder:grilling
title: What happens when the owning id drifts - other host, edited `/etc/subuid`, changed caller uid?
status: open
blocked_by: ["01-where-the-namespace-boundary-goes"]
claimed_by: ""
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
