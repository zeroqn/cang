---
label: wayfinder:task
title: Live arm proving the workspace image survives `rm -rf`, and the docs it proves
status: open
blocked_by: ["04-image-ops-inside-the-namespace", "05-diagnostics-and-refusals"]
claimed_by: ""
---

## Question

Run the arm the destination is scored against, on a boot from the built tree
(no `--seccomp=off` / `--landlock=off`), and update the docs in the same pass:

1. Launch `cang foo/bar -- bash -lc 'findmnt /workspace'` so the image lives in a
   directory cang created.
2. From a second shell, `rm -rf foo`: record the exact `rm` message and exit
   code, then **check the image from inside the namespace** (a caller-side
   `test -e` proves nothing - probe 4).
3. While the VM is still running, confirm the guest's `/workspace` still works
   (write a file, read it back), and that a second `cang` on the same directory
   refuses by name through the lease (`session/workspace_server.rs`).
4. `cang disk resize --workspace-disk foo/bar <bigger>` grows it, and auto-grow
   fires on a low `.cang/free-bytes` marker.
5. `podman unshare rm -rf foo` deletes it - the documented escape hatch - and the
   next launch recreates cleanly (probe 3's empty-directory case must be
   observable here, not argued).
6. Docs: `README.md`, `docs/usage.md` (the `--workspace-disk` section and the
   `work.raw` examples at `:144-179`, `:228-233`), `docs/images-and-storage.md`,
   and `docs/security.md` (the limit: re-entry, not a boundary). Every example
   that names a `.raw` file must be rewritten to the directory form.

Record the arm's raw output as a note under `notes/`, and score it row by row -
a "passed" with no `rm` exit code and no in-namespace existence check is not a
result.
