# cang's virglrenderer: the source build with the pinned upstream revision and
# cang's host-side patches.
#
# The revision is a post-1.3.0 upstream main commit, chosen for the vrend
# robustness fixes it brings and for the amdgpu `inttypes` fix that nixpkgs
# otherwise carries as its own patch. It is not chosen for the panfrost
# `res_id_count` fix in it: that is unreachable from cang, which does not support
# ARM/Mali hosts and does not compile the panfrost renderer in (`mesonFlags` in
# nixpkgs builds `-Ddrm-renderers=amdgpu-experimental,asahi,msm`).
#
# Over the previous pin (`c8e3fc3b`, 2026-10-08) it adds the venus changes cang's
# guests actually run: the memory-type spoof (upstream MR 1692), which stops
# advertising a single DEVICE_LOCAL|HOST_VISIBLE type so a client that allocates
# for optimal-tiling images no longer gets forced onto the external-memory path
# (`VKR_DEBUG=no_mem_type_spoof` disables it); `VKR_HEAP_MEMORY_PERCENT`
# (MR 1646), which shrinks the memoryHeaps a guest is shown; the shm-fd leak on
# the import path (MR 1698); the device-level `object_mutex` teardown (MR 1702);
# the proxy `old_busy_mask` locking fix; the render-socket `memcpy` fix; and a
# Mesa uprev for the venus headers. `tools/zg-vulkan-cang-smoke/` is the live
# check that those reach a guest: it indexes a corpus with `zg` on venus and
# fails if anything falls back to the CPU.
#
# Two consequences of moving off the 1.3.0 tarball:
#  * that revision builds venus-protocol as a meson subproject instead of
#    vendoring it, and a Nix build has no network, so the wrap's checkout is
#    vendored from `pins.virglrendererSource` in `postPatch`;
#  * nixpkgs' own 1.3.0 patch (the amdgpu inttypes fix) is already upstream
#    there, so `patches` is replaced instead of extended.
#
# `virglrenderer` is passed in rather than read from `pkgs`, so the source build
# stays reachable once `pkgs.virglrenderer` is the prebuilt-or-source selector
# (nix/lib/virglrenderer-cang.nix) - and so `.#virglrenderer-release-build` can
# build the source even when a prebuilt asset is pinned.
#
# Consumers:
#  * `nix/lib/virglrenderer-cang.nix` picks this source build when cang's
#    prebuilt virglrenderer has no release asset for the system (otherwise it
#    uses the prebuilt - see `nix/pkgs/virglrenderer-prebuilt.nix` and
#    `.github/workflows/build-virglrenderer.yml`);
#  * `pkgs.virglrenderer` in nix/lib/systems.nix's overlay, which is what the
#    cang packages link and what the render server is symlinked from;
#  * `overlays.default` / `packages.virglrenderer` in flake.nix, for a downstream
#    host that builds its own vrend/libkrun stack.
{
  pkgs,
  pins,
  virglrenderer,
}:
let
  source = pins.virglrendererSource;
  # The wrap's checkout directory (`venus-protocol.wrap`'s `directory`), i.e.
  # `venus-protocol-<tag without v>`.
  venusProtocolDirectory = "venus-protocol-${pkgs.lib.removePrefix "v" source.venusProtocolTag}";
in
virglrenderer.overrideAttrs (old: {
  src = pkgs.fetchFromGitLab {
    domain = "gitlab.freedesktop.org";
    owner = "virgl";
    repo = "virglrenderer";
    inherit (source) rev hash;
  };

  patches = [
    ../pkgs/patches/virglrenderer-enum-26.patch
    ../pkgs/patches/virglrenderer-chroma-enum-263.patch
    ../pkgs/patches/virglrenderer-gbm-layout-linear-modifier.patch
    ../pkgs/patches/virglrenderer-encode-raw-headers.patch
    ../pkgs/patches/virglrenderer-encode-upload-fence.patch
    ../pkgs/patches/virglrenderer-linear-surface.patch
    # Encoder-attribute forwarding (the guest half is
    # mesa-virgl-encode-caps.patch) and the reference/DPB fill
    # that makes the forwarded B-frames honour their references.
    # Both are needed together: the caps alone advertise future
    # references the host DPB cannot keep. See tickets/04-*.md.
    ../pkgs/patches/virglrenderer-encode-caps.patch
    ../pkgs/patches/virglrenderer-encode-reference-frames.patch
    # Guest rate control. The wire already carries the client's
    # RC mode with the picture description, but the host driver
    # used to ignore it: virgl_video_create_codec() asked for
    # only VAConfigAttribRTFormat, so the context stayed in
    # PIPE_H2645_ENC_RATE_CONTROL_METHOD_DISABLE. The -config
    # patch creates the VA config/context lazily from the first
    # picture's rate_ctrl_method (recreating on a mid-stream
    # change), and the target_percentage patch recovers the
    # client's target percentage correctly - VBR needs both. See
    # tickets/04-*.md.
    ../pkgs/patches/virglrenderer-encode-rate-control.patch
    ../pkgs/patches/virglrenderer-encode-rate-control-config.patch
    # The guest's video buffer and the host's decoded surface describe the same
    # picture with planes of their own choosing, and neither description can be
    # bent to match the other. Read the surface itself (the memory its DMA-BUF
    # exports is the driver's to reuse) and pack each guest plane from it, failing
    # loudly on a pair it cannot reconcile. See the patch header.
    ../pkgs/patches/virglrenderer-decode-surface-readback.patch
    # Order the decode against the export: a decoded surface is read as soon as
    # it is exported, and the export does not synchronise (the encode direction
    # already waits here). Without it the reader gets the previous frame.
    ../pkgs/patches/virglrenderer-decode-surface-sync.patch
    # Order the decode's submission against the uploads it reads: the coded
    # bitstream and the parameter buffers are written by GL commands and read by
    # vaEndPicture(), and nothing orders the two - the same gap the encode upload
    # fence above closes on its side.
    ../pkgs/patches/virglrenderer-decode-upload-fence.patch
    # Fill the decode's VA parameter buffers deterministically. h264_fill_*()
    # leaves most of VAPictureParameterBufferH264/VASliceParameterBufferH264 to
    # whatever the stack held, and the host's VA driver reads fields from there -
    # radeonsi takes slice_data_size and picture_width_in_mbs - so the decode's
    # result depended on stack garbage and flipped with unrelated timing changes.
    ../pkgs/patches/virglrenderer-decode-slice-params.patch
  ];

  # venus-protocol generates its headers with mako, which nixpkgs' pyyaml-only
  # build python does not carry. Put a python with both first on PATH, so the
  # top-level codegen and the vendored subproject (below) resolve the same one.
  nativeBuildInputs = [
    (pkgs.buildPackages.python3.withPackages (ps: [
      ps.pyyaml
      ps.mako
    ]))
  ]
  ++ old.nativeBuildInputs;

  # The venus-protocol subproject the revision builds as a meson wrap. Meson
  # looks for the wrap's `directory` first and uses it as-is, so an unpacked
  # checkout there satisfies the fallback without a download.
  postPatch = (old.postPatch or "") + ''
    cp -r ${
      pkgs.fetchFromGitLab {
        domain = "gitlab.freedesktop.org";
        owner = "virgl";
        repo = "venus-protocol";
        tag = source.venusProtocolTag;
        hash = source.venusProtocolHash;
      }
    } subprojects/${venusProtocolDirectory}
    chmod -R u+w subprojects/${venusProtocolDirectory}
  '';
})
