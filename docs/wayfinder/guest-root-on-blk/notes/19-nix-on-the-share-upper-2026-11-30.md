# `/nix` on the share upper: the filesystem operations, 2026-11-30

Live arms for the change that made the block lower unconditional and left only the
upper a decision (`bbf4a251`). Two shapes, one guest each, root shell, guest
read-outs only:

- **A** no workspace disk: lower `/run/cang/nix-lower` (btrfs on `/dev/vdc`), upper
  `/cang-share/nix-upper/upper` (fstype **fuse**).
- **B** `--workspace-disk`: same lower on `/dev/vdd`, upper
  `/workspace/.cang/nix/<generation>/upper` (fstype **btrfs**).

Both boots reached `nix-prep.status state=ready` and mounted the overlay at `/nix`
(`lowerdir=/run/cang/nix-lower,upperdir=…,workdir=…,redirect_dir=nofollow,userxattr`).

| operation | A (share upper) | B (btrfs upper) |
|---|---|---|
| create a directory tree, write in it | yes, lands in the upper, absent from the lower | — |
| create a symlink into the store | yes, `lrwxrwxrwx` in the upper, target readable through the overlay | — |
| create a file, append twice | yes (`one\ntwo\n`), in the upper | — |
| delete a file that lives in the **lower** | view gone, lower still present, upper holds **`c--------- 0,0`** (char device, `stat` says `character special file 0:0`) | same whiteout |
| delete a directory that lives in the lower | view gone, upper holds a whiteout `c---------` | — |
| delete a file that lives in the upper | gone, nothing left in the upper | — |
| rename a directory created in the upper | works | — |
| **modify** a store object in place (`chmod u+w`, then append) | copy-up succeeds (upper copy appears, mode 644), then **`Permission denied`** — the copied file is owned by the image's `1:1`, and the guest's root has no `DAC_OVERRIDE`; `chown 0:0` first, and the append then works | **identical failure**, same cause |
| create a **new** store path | yes, owned `0:0 644` | — |

The whiteout on A is the load-bearing one: deleting a lower file from an overlayfs
whose upper is virtio-fs requires the server to leave a char device 0/0, which the
fork does (`create_whiteout` in `passthrough.rs`, reached by every deletion of a
lower entry). On B the same thing is btrfs's own `RENAME_WHITEOUT`.

The in-place write failing on **both** shapes is the finding worth keeping: it is
not a property of the share. A store object is owned by the buildah uid (`1:1`)
inside the lower image, copy-up preserves that owner, and the guest's root cannot
write a file owned by another uid because it has no `DAC_OVERRIDE`. Nix never does
this - a build creates a *new* path, which is why the build below works.

## nix itself, in the guest

- `nix --version` 2.34.9, `nix store info` answers through
  `unix:///run/cang/nix-daemon/socket`.
- `nix build` of a derivation whose builder is the image's own store bash (the
  builder and its loader must be **declared inputs**; an undeclared builder fails
  `executing '…/bin/bash': No such file or directory` inside the sandbox, which is
  nix working as intended, not a cang failure):
  output `/nix/store/zbc40qqr…-cang-probe-hello`, content `hi`, owner `0:0 555`,
  **absent from the lower** (so the build wrote into the overlay's upper), and a
  second `nix build` returns the same path without rebuilding.
- `nix develop --command true` exits 0 - it fetched `bash-interactive` from
  `cache.nixos.org` into the store, started the shell and ran the command. With
  `--command probe-tool` the tool is not on the shell's PATH, because the devShell
  in this test is a hand-rolled `derivation` rather than an `mkShell`, so nix has
  no `buildInputs` to put on PATH; that is a property of the fixture, not of the
  store.

## What is still unmeasured

Copy-up cost on the share upper versus a btrfs one (a 100 MiB lower file costs its
bytes in RAM on the root's tmpfs upper, and its bytes over FUSE here), store-write
throughput for a real build (`cargo build` in the guest), and `nix develop` on a
real nixpkgs `mkShell` devShell - this image exposes no nixpkgs offline, so the
fixture had to be a raw derivation.
