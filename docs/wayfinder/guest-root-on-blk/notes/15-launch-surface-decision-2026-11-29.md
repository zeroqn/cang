# The launch surface: default-on with an explicit opt-out, 2026-11-29

Recorded decision, taken by bob after the arms went green (notes/13, notes/14).

## The decision

The read-only-image + tmpfs-upper root is the **default** for every launch. A
launch that wants today's virtio-fs root asks for it: `--no-block-root` (and the
matching config key). There is **no silent fallback** - if the root image cannot
be built or validated, the launch fails with a refusal that names the failure and
names the flag.

## Why this shape and not the alternatives

- **Default-on, not opt-in.** Opt-in leaves the feature unexercised: every launch
  would keep paying the share's per-entry round trip (2-8x on the farm's walk,
  notes/11-13) and the composition would be tested only by its own arms.
- **No silent fallback.** A launch that quietly boots the other shape makes an
  observation about boot cost unattributable, and this effort's whole output is
  boot-cost evidence. The escape hatch exists, so it is used deliberately.
- **Explicit opt-out, not a config-only switch.** The opt-out is needed for the
  arms' control launch and for bisecting a report, both of which are one-off, so
  it belongs on the command line; the config key exists for a workspace that wants
  the old shape permanently.

## Consequences that are now defaults (each already measured)

- Root writes are RAM: the upper is `--mem / 4` MiB, and `df /` reports that cap.
  A runaway write is a clean `ENOSPC(28)`; a faulted mmap past the cap is `SIGBUS`
  in the child, guest alive (notes/09).
- Copy-up costs the file's bytes: rewriting a 100 MiB lower file spends 100 MiB of
  RAM, so build output belongs on `/workspace`.
- Never key on `st_ino`: `index=off` gives a copied-up file a new inode.
- The image is farm-only, keyed by image identity, ~0.5 s to build and ~2.6 MiB
  exclusive (notes/03); `/nix` stays a mount, so store writes still reach the host.
- At most three block devices per launch: the root image, `/nix`'s lower when it is
  a block lower, and the containers store.

## Known gap this decision forces (step B, not yet built)

`/run/cang/*.status` (nix-prep, podman-prep, scx, fd-pressure, responsive) are
written by guest-init onto what is today the host-visible task root. With `/run` a
tmpfs they die with the VM, so their post-mortem story changes. Ticket 04 decided
the channel: guest-init writes them into a host-visible per-task subdirectory of
the rendezvous share. That work is not in this step, so until it lands a block-root
launch leaves no status file behind after exit - and `--preserve-debug` keeps the
state dir, the console log and nothing else.

## What was not decided here

The upper's floor and ceiling for small guests (`--mem 1` gives a 256 MiB upper),
aarch64 and `-kvm` variant verification, and the maintenance-VM question all stay
in the map's fog.
