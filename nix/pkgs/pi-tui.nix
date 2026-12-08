# `rpi`, the Rust terminal client for pi: zeroqn/pi builds it from its `tui/`
# tree and publishes it as the per-system asset of a `tui-v<version>` release
# (`tui/nix/manifest-tui.nix` there), which is a stream of its own - a client
# release does not wait for a pi one, and a pi release does not carry a client.
# This derivation installs the released client and adds the one thing it cannot
# know on its own:
#
# - `PI_TUI_HOST`, the command line the client runs as its host. The client has
#   no host flag (`--pi` was removed with the v1 client) and falls back to `pi`
#   on `PATH`, which in a cang guest is the AOT host from a *separately pinned*
#   release - so the wrapper names that package's `bin/pi` and its mode here,
#   and the guest runs the pair the pin describes rather than whatever `pi` the
#   task's `PATH` happens to resolve first.
#
# `--mode rpc` is part of that line: the client speaks its protocol to whatever
# answers and adds no mode of its own, and a `PI_TUI_HOST` without one is a host
# started in its interactive mode with a protocol stream on its stdin.
#
# The release tarball also carries a `pi` wrapper that dispatches between the
# client and a `pi-host` beside it; cang's `bin/pi` is the AOT host itself (see
# nix/pkgs/pi-aot.nix), so that wrapper is not installed - `rpi` is the client's
# entry point here and `pi` stays the host's.
{
  pkgs,
  pins,
  piCodingAgent,
}:

let
  release = pins.piTuiRelease;
  system = pkgs.stdenv.hostPlatform.system;
  asset =
    release.systems.${system}.piTui or (throw "no ${release.tag} pi TUI asset is pinned for ${system}");
  releaseUrl = "https://github.com/${release.owner}/${release.repo}/releases/download/${release.tag}/${asset.asset}";
in
pkgs.stdenvNoCC.mkDerivation {
  pname = "pi-tui";
  version = release.version;

  src = pkgs.fetchurl {
    inherit (asset) hash;
    url = releaseUrl;
  };

  # The tarball holds the client beside the `pi` wrapper, so it is unpacked by
  # hand rather than by `unpackPhase`, which wants one directory.
  dontUnpack = true;

  nativeBuildInputs = [
    pkgs.autoPatchelfHook
    pkgs.makeWrapper
  ];

  # The client is a Rust ELF: it needs glibc, and `libgcc_s.so.1` is what its
  # own unwind path links against.
  buildInputs = [
    pkgs.glibc
    pkgs.stdenv.cc.cc.lib
  ];

  # The released bytes stay as published (the client prints its revision out of
  # them); `autoPatchelfHook` moves the interpreter and run path into this store.
  dontStrip = true;
  dontPatchShebangs = true;

  installPhase = ''
    runHook preInstall

    mkdir -p unpacked $out/libexec/pi-tui $out/bin
    tar -xf "$src" -C unpacked
    install -Dm755 unpacked/rpi $out/libexec/pi-tui/rpi

    # A default, not a fixed value: a caller may point `rpi` at another host
    # (a development one, or a replay) the same way pi's own wrapper lets a
    # caller override `PI_PACKAGE_DIR`.
    makeWrapper $out/libexec/pi-tui/rpi $out/bin/rpi \
      --set-default PI_TUI_HOST "${piCodingAgent}/bin/pi --mode rpc"

    runHook postInstall
  '';

  nativeInstallCheckInputs = [ pkgs.versionCheckHook ];
  doInstallCheck = true;
  versionCheckProgram = "${placeholder "out"}/bin/rpi";
  versionCheckProgramArg = "--version";

  passthru = {
    inherit releaseUrl piCodingAgent;
    releaseTag = release.tag;
    sourceUrl = "https://github.com/${release.owner}/${release.repo}/tree/${release.tag}";
  };

  meta = {
    description = "rpi ${release.version}, the Rust terminal client for pi";
    homepage = "https://github.com/${release.owner}/${release.repo}";
    license = pkgs.lib.licenses.mit;
    mainProgram = "rpi";
    platforms = builtins.attrNames release.systems;
    sourceProvenance = [ pkgs.lib.sourceTypes.binaryNativeCode ];
  };
}
