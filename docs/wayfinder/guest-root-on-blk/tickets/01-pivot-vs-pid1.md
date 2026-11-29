---
label: wayfinder:research
title: Can libkrun's init mount the root overlay, and what survives that pivot?
status: open
blocked_by: []
claimed_by: ""
---

## Question

The effort's shape (`05-write-regression-levers`, bob's Q6): libkrun's init
mounts the **read-only root image at `/lower`**, a **tmpfs at `/upper` and
`/work`**, composes overlayfs, `MS_MOVE`s it to `/` and chroots - the same
function that already pivots into a block device
(`deps/libkrun/init/init-binary/src/fs.rs:152` `mount_block_root_device`, with
`/.krun_config.json` loaded first at `init-binary/src/main.rs:75`). Settle from
primary sources in this tree what that costs, with `file:line`:

1. **The fork's init today.** Walk `mount_filesystems()`, `config::load()`,
   `mount_block_root_device()` and `mount_shared_root()` in order
   (`init-binary/src/main.rs:60-95`) and list exactly what a pivot re-creates and
   what it loses: `/proc`, `/sys`, `/dev`, `/dev/pts`, `/dev/shm`,
   `/sys/fs/cgroup`, the console fds and `TIOCSCTTY` (`main.rs:87-90`), TSI's
   dummy interface, the DHCP client, and the vsock ports that carry console,
   `cang exec` and `cang attach`.
2. **The overlay step itself.** Where does it go in that sequence, what must
   exist before it (the image mounted ro, a tmpfs large enough for
   `/upper`+`/work`), and what does `MS_MOVE` do to an overlay mount?
   (`08-tmpfs-overlay-upper` answers the overlayfs-specific half; this ticket
   owns the init sequence.)
3. **The seams in cang.** `crates/cang-libkrun` (`api.rs`, `linked.rs`) does not
   expose `set_root_disk_remount` (`init-blob/src/config.rs:354`) at all. Say
   what a new `LibkrunApi` method needs to pass through, whether one method can
   carry both "root device" and "overlay it" or whether that is two, and where
   the call belongs in `runtime/vm/libkrun/launcher.rs:727`
   `configure_init_config`.
4. **The cost of the route not taken.** Composing the overlay in
   `cang-guest-init` instead would need a second `/` transition (`pivot_root`
   from a ro root). Say what that would cost and why the fork route was chosen -
   one paragraph, so the rejected alternative is on record.
5. **Refusals.** What the fork must do when the image is missing, is not btrfs,
   or the overlay cannot be composed: fail the boot loudly with a message on the
   console, never boot the empty bootstrap root as the guest's root.

Answer as the init sequence (numbered, with the cang call that drives it), the
`LibkrunApi` delta, and the refusal list.
