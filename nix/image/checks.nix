{
  pkgs,
  rustToolchain,
  cargoDeny,
  wild,
  kache,
  piCodingAgent,
  piTui,
  herdrPrebuilt,
  montyPrebuilt,
  rmuxPrebuilt,
  rtkPrebuilt,
  zvecGrep,
  zgModels,
  waypipe,
  doltPrebuilt,
  beadsPrebuilt,
  freshPrebuilt,
  containerLibPolicySeccompJson,
  libkrunfw,
  wl-cross-domain-proxy,
  onnxruntimeShim,
  bun,
  mimalloc,
  cangMuslPackage,
}:

let
  configPayloads = import ./config-payloads.nix { inherit pkgs; };
  layers = import ./layers.nix {
    inherit
      pkgs
      rustToolchain
      cargoDeny
      wild
      kache
      piCodingAgent
      piTui
      herdrPrebuilt
      montyPrebuilt
      rmuxPrebuilt
      rtkPrebuilt
      zvecGrep
      zgModels
      waypipe
      doltPrebuilt
      beadsPrebuilt
      freshPrebuilt
      containerLibPolicySeccompJson
      libkrunfw
      wl-cross-domain-proxy
      bun
      mimalloc
      cangMuslPackage
      ;
    fishConfig = configPayloads.fishConfig;
    starshipConfig = configPayloads.starshipConfig;
  };
  imageConfig = import ./config.nix {
    inherit
      pkgs
      cangMuslPackage
      configPayloads
      layers
      onnxruntimeShim
      ;
  };

  storePathPattern = "[0-9a-df-np-sv-z]{32}-[^/\":, ]+";
  storeRefDelimiters = [
    "/"
    "\""
    ":"
    ","
    " "
    "\\"
    "\n"
    "\t"
  ];
  takeStoreRefToken =
    segment:
    let
      takeStoreRefChars =
        chars:
        if chars == [ ] then
          [ ]
        else
          let
            head = builtins.head chars;
            tail = builtins.tail chars;
          in
          if builtins.elem head storeRefDelimiters then [ ] else [ head ] ++ takeStoreRefChars tail;
    in
    pkgs.lib.concatStrings (takeStoreRefChars (pkgs.lib.stringToCharacters segment));
  sortStoreRefs = refs: pkgs.lib.unique (pkgs.lib.sort (left: right: left < right) refs);
  storeRefsIn =
    text:
    let
      segments = builtins.tail (pkgs.lib.splitString "/nix/store/" text);
      tokens = map takeStoreRefToken segments;
      refs = map (token: "/nix/store/${token}") (
        builtins.filter (token: builtins.match storePathPattern token != null) tokens
      );
    in
    sortStoreRefs refs;

  imageConfigText = builtins.unsafeDiscardStringContext (builtins.toJSON imageConfig);
  imageConfigRefs = storeRefsIn imageConfigText;
  imageNixDbClosureInfo = pkgs.closureInfo {
    rootPaths = layers.imageContents;
  };
  imageNixDbStorePathsText = builtins.readFile "${imageNixDbClosureInfo}/store-paths";
  imageNixDbStorePaths = storeRefsIn imageNixDbStorePathsText;
  missingImageConfigNixDbRefs = builtins.filter (
    ref: !(builtins.elem ref imageNixDbStorePaths)
  ) imageConfigRefs;

  refsText = refs: builtins.concatStringsSep "\n" refs;
  indentedRefsText = refs: builtins.concatStringsSep "\n" (map (ref: "  ${ref}") refs);
  missingRefsMessage = ''
    cang image config references store paths outside the generated image Nix DB metadata.
    These paths can be pulled in by Docker config/env references without being registered in /nix/var/nix/db.

    Missing from pkgs.closureInfo { rootPaths = layers.imageContents; }:
    ${indentedRefsText missingImageConfigNixDbRefs}

    This check uses the same root path closure that dockerTools.includeNixDB loads into the image DB.
    It does not inspect, repair, or mutate the host Nix DB.
  '';

  imageConfigFile = pkgs.writeText "cang-image-config.json" imageConfigText;
  imageConfigRefsFile = pkgs.writeText "cang-image-config-refs.txt" (refsText imageConfigRefs);
  imageNixDbStorePathsFile = pkgs.writeText "cang-image-nix-db-store-paths.txt" (
    builtins.unsafeDiscardStringContext imageNixDbStorePathsText
  );
  missingRefsFile = pkgs.writeText "cang-image-config-missing-refs.txt" (
    builtins.unsafeDiscardStringContext (refsText missingImageConfigNixDbRefs)
  );
  missingRefsMessageFile = pkgs.writeText "cang-image-config-missing-refs-message.txt" (
    builtins.unsafeDiscardStringContext missingRefsMessage
  );
  containerSourceFile = pkgs.writeText "cang-container-nix-source.txt" (
    builtins.readFile ./container.nix
  );
  configSourceFile = pkgs.writeText "cang-config-nix-source.txt" (builtins.readFile ./config.nix);
  layersSourceFile = pkgs.writeText "cang-layers-nix-source.txt" (builtins.readFile ./layers.nix);
  # The allocator recipe both the image and the launcher's render-server preload
  # evaluate (nix/lib/mimalloc-cang.nix).
  mimallocSourceFile = pkgs.writeText "cang-mimalloc-nix-source.txt" (
    builtins.readFile ../lib/mimalloc-cang.nix
  );
  openglSourceFile = pkgs.writeText "cang-guest-init-opengl-source.txt" (
    builtins.readFile ../../crates/cang-guest-init/src/guest_init/components/opengl.rs
  );
  piSourceFile = pkgs.writeText "cang-pi-aot-nix-source.txt" (builtins.readFile ../pkgs/pi-aot.nix);
  # The image-env allowlist the guest bootstrap filters the OCI image Env
  # through: an image variable that is not in it never reaches the guest.
  guestEnvModelFile = pkgs.writeText "cang-guest-env-model-rs.txt" (
    builtins.readFile ../../crates/cang/src/runtime/launch/config/model.rs
  );

  # The directory the pi wrapper exposes to prebuilt extension addons, and the
  # wrapper's own path into it; see ADR 0009 and the map under
  # docs/wayfinder/pi-native-addons/.
  nativeAddonRuntimeDir = piCodingAgent.passthru.nativeAddonRuntimeDir;
  allocatorContracts = ''
    grep -F 'mimallocLib = ' ${layersSourceFile}
    # One recipe for both consumers: the image's preload and the launcher's
    # render-server preload take the same package.
    grep -F 'pkgs.mimalloc' ${mimallocSourceFile}
    grep -F 'mimallocPrebuiltRelease' ${mimallocSourceFile}
    grep -F './etc/ld-nix.so.preload' ${containerSourceFile}
    grep -F 'cat > ./etc/nix-allocator-libs <<EOF_NIX_ALLOCATOR_LIBS' ${containerSourceFile}
    grep -F 'mimalloc=' ${containerSourceFile}
    grep -F 'hardened=' ${containerSourceFile}
    grep -F 'CANG_MIMALLOC_LIB=' ${configSourceFile}
    ! grep -F 'LD_PRELOAD=' ${containerSourceFile}
    # The preloaded allocator has to survive being called before its own
    # initialisation, which is where ld.so puts a preload's constructor: a
    # mimalloc 3.3.2 preload killed the image's zg with a SIGSEGV before `main`,
    # inside libstdc++'s static initialiser. Run the image's own zg the way the
    # guest runs it.
    if ! LD_PRELOAD=${layers.mimallocLib} ${layers.agentImageLayer}/bin/zg --version | grep -F '${zvecGrep.version}'; then
      echo "the preloaded allocator did not let zg start; see docs/diagnostics.md" >&2
      exit 1
    fi
  '';
  terminalMultiplexerContracts = ''
    grep -F 'rmuxPrebuilt' ${layersSourceFile}
    grep -F 'pkgs.tmux' ${layersSourceFile}
    grep -F 'rmuxPrebuilt' ${containerSourceFile}
    grep -F './etc/rmux.conf' ${containerSourceFile}
    grep -F 'set -g mouse off' ${containerSourceFile}
    grep -F "bind T if-shell -F '#{mouse}' 'set -g mouse off ; display-message \"mouse OFF: native terminal selection enabled\"' 'set -g mouse on ; display-message \"mouse ON: pane mouse mode enabled\"'" ${containerSourceFile}
    grep -F 'set -g history-limit 100000' ${containerSourceFile}
    grep -F 'set -g renumber-windows on' ${containerSourceFile}
    grep -F 'set -g base-index 1' ${containerSourceFile}
    grep -F 'setw -g pane-base-index 1' ${containerSourceFile}
    grep -F 'setw -g mode-keys vi' ${containerSourceFile}
    grep -F 'set -g status-keys vi' ${containerSourceFile}
    grep -F 'bind | split-window -h -c "#{pane_current_path}"' ${containerSourceFile}
    grep -F 'bind - split-window -v -c "#{pane_current_path}"' ${containerSourceFile}
    grep -F 'bind c new-window -c "#{pane_current_path}"' ${containerSourceFile}
    test "$(grep -Fc 'bind h select-pane -L' ${containerSourceFile})" -eq 1
    test "$(grep -Fc 'bind j select-pane -D' ${containerSourceFile})" -eq 1
    test "$(grep -Fc 'bind k select-pane -U' ${containerSourceFile})" -eq 1
    test "$(grep -Fc 'bind l select-pane -R' ${containerSourceFile})" -eq 1
    ! grep -F 'rmuxTmuxCommandCompat' ${layersSourceFile}
    ! grep -F 'rmux-tmux-command-compat' ${layersSourceFile}
    ! grep -F './etc/tmux.conf' ${containerSourceFile}
    test -x ${rmuxPrebuilt}/bin/rmux
    test -x ${pkgs.tmux}/bin/tmux
    ${rmuxPrebuilt}/bin/rmux -V
    ${pkgs.tmux}/bin/tmux -V
  '';
  ghosttyTerminfoContracts = ''
    ! grep -F 'pkgs.ghostty' ${layersSourceFile}
    grep -F './home/dev/.terminfo/x' ${containerSourceFile}
    grep -F 'pkgs.ghostty.terminfo' ${containerSourceFile}
    grep -F 'xterm-ghostty' ${containerSourceFile}
    test -f ${pkgs.ghostty.terminfo}/share/terminfo/x/xterm-ghostty
  '';

  browserContracts = ''
    grep -F 'browserImageLayer' ${layersSourceFile}
    grep -F 'pkgs.ungoogled-chromium' ${layersSourceFile}
    test -x ${pkgs.ungoogled-chromium}/bin/chromium
    test -f ${layers.chromiumAllocCompat}/lib/libcang-chromium-alloc-compat.so
    grep -F 'cang-chromium-alloc-compat.so' ${layers.chromium}/bin/chromium
    # The guest-side launcher (tools/cang-chromium) ships in the browser layer
    # and has to be runnable: it is the only place the guest GPU environment and
    # the ANGLE/VA-API flags are assembled for a user.
    grep -F 'cangChromium' ${layersSourceFile}
    grep -F 'tools/cang-chromium/cang-chromium.sh' ${layersSourceFile}
    test -x ${layers.browserImageLayer}/bin/cang-chromium
    ${layers.browserImageLayer}/bin/cang-chromium --help | grep -F 'cang-chromium headless'
  '';

  zvecGrepContracts = ''
    grep -F 'zvecGrep' ${layersSourceFile}
    test -x ${layers.agentImageLayer}/bin/zg
    # The agent layer ships the Rust zg, not the retired Node wrapper: run it so a
    # missing rpath entry (the zvec C API, ONNX Runtime, libstdc++) fails here
    # rather than in a guest, and assert the stamped version the extension keys
    # its argv style on.
    HOME="$TMPDIR" ${layers.agentImageLayer}/bin/zg --help >/dev/null
    HOME="$TMPDIR" ${layers.agentImageLayer}/bin/zg --version | grep -F '${zvecGrep.version}'
    # And it has to start under the one libstdc++.so.6 the pi wrapper injects
    # into every process it launches: LD_LIBRARY_PATH pre-empts a binary's own
    # run path, so a runtime directory whose libstdc++ is older than what this
    # binary links is fatal for it (its ONNX Runtime needs GLIBCXX_3.4.35/36).
    # Every agent process, in the guest and on the host, inherits that variable.
    HOME="$TMPDIR" LD_LIBRARY_PATH=${nativeAddonRuntimeDir}/lib \
      ${layers.agentImageLayer}/bin/zg --version | grep -F '${zvecGrep.version}'
    case ":${layers.imagePath}:" in
      *":${layers.agentImageLayer}/bin:"*) ;;
      *) exit 1 ;;
    esac
    # zg loads ONNX Runtime at run time (`ort`'s `load-dynamic`) and looks for
    # `lib/libonnxruntime.so.1` beside its own binary first, so the link has to
    # survive the layer merge: a missing one is a guest whose first embedding
    # search fails, not a build failure.
    test -e ${layers.agentImageLayer}/lib/libonnxruntime.so.1
  '';

  herdrContracts = ''
    grep -F 'herdrPrebuilt' ${layersSourceFile}
    ${pkgs.lib.optionalString (herdrPrebuilt != null) ''
      test -x ${layers.agentImageLayer}/bin/herdr
      ${herdrPrebuilt}/bin/herdr --version >/dev/null
    ''}
  '';

  doltContracts = ''
    grep -F 'doltPrebuilt' ${layersSourceFile}
    test -x ${layers.agentImageLayer}/bin/dolt
    HOME="$TMPDIR" ${layers.agentImageLayer}/bin/dolt version | grep -F 'dolt version ${doltPrebuilt.version}'
    case ":${layers.imagePath}:" in
      *":${layers.agentImageLayer}/bin:"*) ;;
      *) exit 1 ;;
    esac
  '';

  beadsContracts = ''
    grep -F 'beadsPrebuilt' ${layersSourceFile}
    test -x ${layers.agentImageLayer}/bin/bd
    HOME="$TMPDIR" ${layers.agentImageLayer}/bin/bd version | grep -F 'bd version ${beadsPrebuilt.version}'
    case ":${layers.imagePath}:" in
      *":${layers.agentImageLayer}/bin:"*) ;;
      *) exit 1 ;;
    esac
  '';
  freshContracts = ''
    grep -F 'freshPrebuilt' ${layersSourceFile}
    test -x ${layers.agentImageLayer}/bin/fresh
    HOME="$TMPDIR" ${layers.agentImageLayer}/bin/fresh --version | grep -F 'fresh ${freshPrebuilt.version}'
    case ":${layers.imagePath}:" in
      *":${layers.agentImageLayer}/bin:"*) ;;
      *) exit 1 ;;
    esac
  '';
  vaapiClientContracts = ''
    grep -F 'pkgs.ffmpeg-headless' ${layersSourceFile}
    grep -F 'pkgs.libva-utils' ${layersSourceFile}
    test -x ${layers.agentImageLayer}/bin/ffmpeg
    test -x ${layers.agentImageLayer}/bin/vainfo
    # mpv is the decode oracle the agent layer already shipped; ffmpeg is the
    # encode/decode client and vainfo the profile oracle for the same VA-API
    # path. All three have to be on the image path - the guest's /nix/store is
    # the image's own closure, so a client that is not in here cannot run in a
    # guest at all.
    test -x ${layers.agentImageLayer}/bin/mpv
    case ":${layers.imagePath}:" in
      *":${layers.agentImageLayer}/bin:"*) ;;
      *) exit 1 ;;
    esac
  '';

  sqliteContracts = ''
    grep -F 'pkgs.sqlite' ${layersSourceFile}
    test -x ${layers.agentImageLayer}/bin/sqlite3
    HOME="$TMPDIR" ${layers.agentImageLayer}/bin/sqlite3 --version
  '';
  montyContracts = ''
    grep -F 'montyPrebuilt' ${layersSourceFile}
    grep -F 'MONTY_BIN=' ${configSourceFile}
    ${pkgs.lib.optionalString (montyPrebuilt != null) ''
      test -x ${layers.agentImageLayer}/bin/monty
      HOME="$TMPDIR" ${layers.agentImageLayer}/bin/monty --version | grep -F 'monty-runtime ${montyPrebuilt.releaseVersion}'
      case ":${layers.imagePath}:" in
        *":${layers.agentImageLayer}/bin:"*) ;;
        *) exit 1 ;;
      esac
      grep -F 'MONTY_BIN=${layers.montyPackage}/bin/monty' ${imageConfigFile}
    ''}
  '';

  # The image's bun has to be the canary the AOT host was compiled with
  # (nix/pkgs/bun-aot.nix, nix/pins.nix). The archive's canary-date label says
  # nothing about what the binary prints, so assert the executable's own answers:
  # the release line and the commit `--revision` names. It is also newer than
  # every release whose embedded root store trusts the compromised eMudhra/emSign
  # intermediates (CVE-2026-111943).
  bunContracts = ''
    test -x ${layers.toolingImageLayer}/bin/bun
    ${layers.toolingImageLayer}/bin/bun --version | grep -Fx '${bun.version}'
    ${layers.toolingImageLayer}/bin/bun --revision | grep -Fx '${bun.bunRevision}'
  '';

  # `rpi` is the terminal client for the same host and has no host flag: the
  # `PI_TUI_HOST` its wrapper sets is the whole pairing, both halves have to be
  # in the guest, and the variable has to reach the client's process rather
  # than only sit in the wrapper file.
  piTuiContracts = ''
    test -x ${piTui}/bin/rpi
    ${piTui}/bin/rpi --version | grep -F '${piTui.version}'
    test -x ${layers.agentImageLayer}/bin/rpi
    grep -F 'PI_TUI_HOST' ${piTui}/bin/rpi
    sed -e 's|^exec .*|exec env|' ${piTui}/bin/rpi > pi-tui-wrapper-env
    if cmp -s pi-tui-wrapper-env ${piTui}/bin/rpi; then
      echo "pi-tui: could not rewrite the rpi wrapper's exec line" >&2
      exit 1
    fi
    chmod +x pi-tui-wrapper-env
    env -u PI_TUI_HOST ./pi-tui-wrapper-env | grep -F 'PI_TUI_HOST=${piCodingAgent}/bin/pi --mode rpc'
  '';

  # Prebuilt addons that pi extensions install at runtime (magic-context's
  # `sharp` and `onnxruntime-node`) are glibc ELF objects with
  # `DT_NEEDED libstdc++.so.6`, while the pi binary is a bun standalone artifact
  # with no RUNPATH and no libstdc++ in its own DT_NEEDED - and the guest has no
  # default library path that supplies it. The same addon imports
  # `OrtGetApiBase@VERS_1.24.3`, which nixpkgs' ONNX Runtime does not define, so
  # the directory also carries the ABI shim that does. The wrapper is what
  # carries both into the process, so assert both halves of that wiring and that
  # the wrapper really hands its children the variable the shim reads.
  nativeAddonRuntimeContracts = ''
    grep -F 'nativeAddonRuntimeDir' ${piSourceFile}
    grep -F 'onnxruntimeShim' ${piSourceFile}
    grep -F 'makeWrapper $out/libexec/pi/pi $out/bin/pi' ${piSourceFile}
    grep -F -- '--set-default PI_PACKAGE_DIR $out/share/pi' ${piSourceFile}
    test -e ${nativeAddonRuntimeDir}/lib/libstdc++.so.6
    test -e ${nativeAddonRuntimeDir}/lib/libonnxruntime.so.1
    test -e ${nativeAddonRuntimeDir}/lib/libonnxrtabi24.so.1
    test -x ${piCodingAgent}/libexec/pi/pi
    test -f ${piCodingAgent}/share/pi/package.json
    # The wrapper, not a symlink to the raw bun binary, is what the image runs.
    test ! -L ${piCodingAgent}/bin/pi
    grep -F '${nativeAddonRuntimeDir}/lib' ${piCodingAgent}/bin/pi
    test -x ${layers.agentImageLayer}/bin/pi
    grep -F '${nativeAddonRuntimeDir}/lib' ${layers.agentImageLayer}/bin/pi
    ${piCodingAgent}/bin/pi --version | grep -F '${piCodingAgent.version}'
    # Behavioural: mentioning the directory is not enough - a child process
    # started through the wrapper must actually see it in LD_LIBRARY_PATH.
    sed -e 's|^exec .*|exec env|' ${piCodingAgent}/bin/pi > native-addon-wrapper-env
    if cmp -s native-addon-wrapper-env ${piCodingAgent}/bin/pi; then
      echo "native addon runtime: could not rewrite the pi wrapper's exec line" >&2
      exit 1
    fi
    chmod +x native-addon-wrapper-env
    ./native-addon-wrapper-env | grep -F "LD_LIBRARY_PATH=${nativeAddonRuntimeDir}/lib"
    ./native-addon-wrapper-env | grep -F "ONNXRUNTIME_LIB_PATH=${onnxruntimeShim.onnxruntimeLibDir}"
    # Behavioural, and through *this directory* rather than the shim's own: each
    # of the three consumer shapes (the vendored binding's soname and node,
    # `zg`'s node, and a binding patched to ask the shim for itself) has to load
    # the shim from the path the wrapper hands pi's children and reach the real
    # ONNX Runtime through it.
    export LD_LIBRARY_PATH=${nativeAddonRuntimeDir}/lib''${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}
    ${onnxruntimeShim.probes}/bin/onnxruntime-abi-probe | grep -F 'answered GetApi(24)'
    ${onnxruntimeShim.probes}/bin/onnxruntime-abi-probe-zg | grep -F 'answered GetApi(27)'
    ${onnxruntimeShim.probes}/bin/onnxruntime-abi-probe-patched-name | grep -F 'answered GetApi(24)'
    # ... and the exported override reaches it: a directory with no ONNX
    # Runtime in it must fail rather than fall back to the compiled-in one.
    if ONNXRUNTIME_LIB_PATH="$TMPDIR" ${onnxruntimeShim.probes}/bin/onnxruntime-abi-probe 2>/dev/null; then
      echo "native addon runtime: ONNXRUNTIME_LIB_PATH did not reach the ONNX Runtime shim" >&2
      exit 1
    fi
    # The image exports the same directory, and cang's image-env allowlist
    # carries it into the guest (see IMAGE_CANG_ENV_ALLOWLIST) - without that
    # entry the guest bootstrap drops the variable and only the shim's
    # compiled-in fallback would remain.
    grep -F 'ONNXRUNTIME_LIB_PATH=' ${configSourceFile}
    grep -F 'ONNXRUNTIME_NODE_INSTALL=skip' ${imageConfigFile}
    grep -F 'ONNXRUNTIME_LIB_PATH=${onnxruntimeShim.onnxruntimeLibDir}' ${imageConfigFile}
    grep -F '"ONNXRUNTIME_LIB_PATH",' ${guestEnvModelFile}
    # The install-time hint beside it: filtered out of the guest env, a guest
    # `npm install onnxruntime-node` would fetch the CUDA/TensorRT files this
    # image never uses.
    grep -F '"ONNXRUNTIME_NODE_INSTALL",' ${guestEnvModelFile}
  '';

  rootCargoAbsent = pkgs.runCommand "cang-image-root-cargo-absent-check" { } ''
    set -euo pipefail

    test ! -e ${layers.rustSourceImage}/.cargo

    touch "$out"
  '';

  omxAbsent =
    pkgs.runCommand "cang-image-omx-absent-check"
      {
        nativeBuildInputs = [ pkgs.gnugrep ];
      }
      ''
        set -euo pipefail

        test ! -e ${layers.agentImageLayer}/bin/omx
        test ! -e ${layers.agentImageLayer}/bin/omx-api
        test ! -e ${layers.agentImageLayer}/bin/omx-runtime
        test ! -e ${layers.agentImageLayer}/bin/omx-sparkshell

        ! grep -F 'OMX_API_BIN=' ${imageConfigFile}
        ! grep -F 'OMX_RUNTIME_BINARY=' ${imageConfigFile}
        ! grep -F 'OMX_SPARKSHELL_BIN=' ${imageConfigFile}
        ! grep -F 'oh-my-codex' ${imageConfigFile}
        ! grep -F 'oh-my-codex' ${imageNixDbStorePathsFile}

        mkdir -p "$out"
        touch "$out/passed"
      '';

  codexAbsent = pkgs.runCommand "cang-image-codex-absent-check" { } ''
    set -euo pipefail

    test ! -e ${layers.agentImageLayer}/bin/codex
    test ! -e ${layers.agentImageLayer}/bin/codex-code-mode-host

    mkdir -p "$out"
    touch "$out/passed"
  '';

  ompAbsent = pkgs.runCommand "cang-image-omp-absent-check" { } ''
    set -euo pipefail

    test ! -e ${layers.agentImageLayer}/bin/omp

    mkdir -p "$out"
    touch "$out/passed"
  '';

  dirgeAbsent = pkgs.runCommand "cang-image-dirge-absent-check" { } ''
    set -euo pipefail

    test ! -e ${layers.agentImageLayer}/bin/dirge
    test ! -e ${layers.agentImageLayer}/bin/dirge-microvm-runner

    mkdir -p "$out"
    touch "$out/passed"
  '';

  # `gh` ships in the shared tooling layer, so its absence is asserted against
  # the realized image PATH rather than one layer's bin directory.
  ghAbsent = pkgs.runCommand "cang-image-gh-absent-check" { } ''
    set -euo pipefail

    for binDir in $(printf '%s' "${layers.imagePath}" | tr ':' '\n'); do
      test ! -e "$binDir/gh"
    done

    mkdir -p "$out"
    touch "$out/passed"
  '';

  wrapperContracts =
    pkgs.runCommand "cang-image-wrapper-contracts-check"
      {
        nativeBuildInputs = [ pkgs.gnugrep ];
      }
      ''
        set -euo pipefail

        ${allocatorContracts}
        ${terminalMultiplexerContracts}
        ${ghosttyTerminfoContracts}
        ${zvecGrepContracts}
        ${herdrContracts}
        ${doltContracts}
        ${beadsContracts}
        ${freshContracts}
        ${vaapiClientContracts}
        ${sqliteContracts}
        ${montyContracts}
        ${nativeAddonRuntimeContracts}
        ${piTuiContracts}
        ${bunContracts}

        grep -F 'CANG_NIX_OVERLAY' ${layers.nixCommandCompat}/bin/nix
        grep -F 'cang-guest-init internal nix wait' ${layers.nixCommandCompat}/bin/nix
        grep -F 'CANG_CONTAINERS_STORAGE' ${layers.podmanCommandCompat}/bin/podman
        grep -F 'cang-guest-init internal podman wait' ${layers.podmanCommandCompat}/bin/podman
        grep -F 'cang-guest-init internal podman service-wait' ${layers.dockerCommandCompat}/bin/docker
        grep -F 'cang-guest-init internal podman service-wait' ${layers.dockerComposeCommandCompat}/bin/docker-compose
        grep -F 'cang-nix-store-db-check' ${layers.nixStoreDbCheck}/bin/cang-nix-store-db-check
        grep -F '/run/cang/nix-disk/upper' ${layers.nixStoreDbCheck}/bin/cang-nix-store-db-check
        # The store reconciler guest-init runs from nix prep: restores registered-but-absent
        # objects from the substituters and only deregisters what no cache can satisfy.
        test -x ${layers.nixStoreRepair}/bin/cang-nix-store-repair
        grep -F 'registered-but-absent' ${layers.nixStoreRepair}/bin/cang-nix-store-repair
        grep -F -- '--verify-path' ${layers.nixStoreRepair}/bin/cang-nix-store-repair
        grep -F 'delete from ValidPaths' ${layers.nixStoreRepair}/bin/cang-nix-store-repair
        grep -F 'delete from Refs' ${layers.nixStoreRepair}/bin/cang-nix-store-repair
        if grep -F -- '--ignore-liveness' ${layers.nixStoreRepair}/bin/cang-nix-store-repair; then
          echo "cang-nix-store-repair must deregister rows, not delete store objects" >&2
          exit 1
        fi
        test -x ${pkgs.perf}/bin/perf
        test -x ${pkgs.strace}/bin/strace
        test -f ${pkgs.mesa}/lib/dri/swrast_dri.so
        test -f ${pkgs.mesa}/lib/dri/virtio_gpu_dri.so
        test -f ${pkgs.mesa}/lib/libvulkan_lvp.so
        test -f ${pkgs.mesa}/share/glvnd/egl_vendor.d/50_mesa.json
        test -f ${pkgs.mesa}/share/vulkan/icd.d/lvp_icd.x86_64.json
        test -f ${pkgs.mesa}/share/vulkan/icd.d/virtio_icd.x86_64.json
        grep -F 'pkgs.mesa' ${layersSourceFile}
        grep -F './usr/lib/cang-mesa-runtime' ${containerSourceFile}
        grep -F 'ln -s ${"$"}{pkgs.mesa} ./usr/lib/cang-mesa-runtime' ${containerSourceFile}
        # Native EGL needs glvnd's dispatcher (`libEGL.so.1`) on a loader path:
        # mesa's output only has the vendor library the dispatcher loads, so the
        # image exposes libglvnd at a stable path and guest-init exports
        # LD_LIBRARY_PATH for it.
        test -f ${pkgs.libglvnd}/lib/libEGL.so.1
        grep -F './usr/lib/cang-gpu-runtime' ${containerSourceFile}
        grep -F 'ln -s ${"$"}{pkgs.libglvnd} ./usr/lib/cang-gpu-runtime' ${containerSourceFile}
        # The guest's VA-API driver has to be the patched libgallium, not the
        # prebuilt mesa's: libva opens the drv_video.so from LIBVA_DRIVERS_PATH.
        test -f ${layers.vaApiRuntime}/dri/virtio_gpu_drv_video.so
        test -f ${layers.vaApiRuntime}/lib/libgallium.so
        grep -F 'pkgs.mesaVaApi' ${layersSourceFile}
        # guest-init builds the NixOS-conventional `/run/opengl-driver` symlink
        # farm out of these published runtime dirs (component `opengl.rs`).
        # `lib/dri/virtio_gpu_drv_video.so` has to be the PATCHED driver: libva
        # searches that directory by default, and the mesa runtime also ships a
        # `virtio_gpu_drv_video.so`, so pointing the farm at mesa would silently
        # reintroduce ticket 08's constant-QP encode stall. Assert the two
        # drivers really differ, that the patched one is the VA runtime's
        # libgallium, and that the builder links the VA runtime while excluding
        # mesa's copy.
        test -f ${pkgs.mesa}/lib/dri/virtio_gpu_drv_video.so
        patched_va="$(readlink -f ${layers.vaApiRuntime}/dri/virtio_gpu_drv_video.so)"
        mesa_va="$(readlink -f ${pkgs.mesa}/lib/dri/virtio_gpu_drv_video.so)"
        test "$patched_va" = "${pkgs.mesaVaApi}/lib/libgallium-${pkgs.mesaVaApi.version}.so"
        test "$patched_va" != "$mesa_va"
        grep -F '"/run/opengl-driver"' ${openglSourceFile}
        grep -F '"/usr/lib/cang-gpu-runtime/lib"' ${openglSourceFile}
        grep -F '"/usr/lib/cang-mesa-runtime/lib"' ${openglSourceFile}
        grep -F '"/usr/lib/cang-mesa-runtime/share"' ${openglSourceFile}
        grep -F '"/usr/lib/cang-va-runtime/dri"' ${openglSourceFile}
        grep -F '"virtio_gpu_drv_video.so"' ${openglSourceFile}
        grep -F 'name != VA_DRIVER_FILE' ${openglSourceFile}
        grep -F './usr/lib/cang-va-runtime' ${containerSourceFile}
        grep -F 'ln -s ${"$"}{layers.vaApiRuntime} ./usr/lib/cang-va-runtime' ${containerSourceFile}
        grep -F './usr/lib/cang-software-renderer' ${containerSourceFile}
        grep -F 'ln -s ${"$"}{pkgs.mesa} ./usr/lib/cang-software-renderer' ${containerSourceFile}
        grep -F 'pkgs.fontconfig' ${layersSourceFile}
        grep -F './usr/lib/cang-fontconfig' ${containerSourceFile}
        grep -F 'ln -s ${"$"}{pkgs.fontconfig.out} ./usr/lib/cang-fontconfig' ${containerSourceFile}
        test -f ${pkgs.fontconfig.out}/etc/fonts/fonts.conf
        # The guest's waypipe is zeroqn/headless's prebuilt asset where one is
        # pinned (see nix/lib/waypipe-cang.nix), so run it: the loader resolving
        # its DT_NEEDED set is what proves autoPatchelfHook rewrote the tarball's
        # rpath, and the store path carries the pinned version.
        test -x ${waypipe}/bin/waypipe
        echo "${waypipe}" | grep -F 'waypipe-${waypipe.version}'
        HOME="$TMPDIR" ${waypipe}/bin/waypipe --version | grep -F 'waypipe'
        ${browserContracts}
        case ":${layers.imagePath}:" in
          *":${layers.browserImageLayer}/bin:"*) ;;
          *) exit 1 ;;
        esac
        case ":${layers.imagePath}:" in
          *":${pkgs.perf}/bin:"*) ;;
          *) exit 1 ;;
        esac
        case ":${layers.imagePath}:" in
          *":${pkgs.strace}/bin:"*) ;;
          *) exit 1 ;;
        esac
        case ":${layers.imagePath}:" in
          *":${waypipe}/bin:"*) ;;
          *) exit 1 ;;
        esac

        # The guest's Rust is the pinned fenix toolchain, not nixpkgs' 1.99.1:
        # the layer the image installs has to carry that toolchain's rustc and
        # the compat wrapper the guest resolves `rustc` through has to exec it,
        # so a `cargo build` inside a cang guest runs the compiler cang itself
        # is built with.
        test -x ${rustToolchain.toolchain}/bin/rustc
        test -x ${layers.rustToolchainImageLayer}/bin/rustc
        test -x ${layers.rustToolchainImageLayer}/bin/cargo
        test -x ${layers.rustToolchainImageLayer}/bin/clippy-driver
        # The guest's compiler cache is kache, wired in exactly two image
        # facts: the rustc wrapper the image names, and its C/C++ shims ahead
        # of the real compilers on `PATH` (kache has no `CMAKE_*_LAUNCHER`
        # mode). The daemon needs no boot step - the first compiler invocation
        # starts it - and the store lives in the cargo home mount rather than a
        # cache mount of its own.
        test -x ${kache}/bin/kache
        # `kache` execs the engine beside itself, so a package that ships only
        # the client cannot compile anything through the cache.
        test -x ${kache}/bin/kache-engine
        test -x ${kache}/bin/kache-cl
        # `configSourceFile` is the nix source, so the wrapper is the
        # unexpanded reference there and the store path in the image config.
        grep -F 'RUSTC_WRAPPER=${"$"}{layers.kache}/bin/kache' ${configSourceFile}
        grep -F 'RUSTC_WRAPPER=${layers.kache}/bin/kache' ${imageConfigFile}
        grep -F 'KACHE_CACHE_DIR=/home/dev/.cargo/kache' ${imageConfigFile}
        grep -F 'KACHE_RUNTIME_DIR=/tmp/kache' ${imageConfigFile}
        grep -F 'KACHE_MAX_SIZE=60GiB' ${imageConfigFile}
        test -x ${layers.kacheShims}/kache-shims/bin/cc
        test -x ${layers.kacheShims}/kache-shims/bin/clang
        test -x ${layers.kacheShims}/kache-shims/bin/cargo
        test -f ${layers.kacheShims}/kache-shims/bin/.kache-shims
        grep -F ':${layers.kacheShims}/kache-shims/bin:${layers.libcGetconf}/bin:' ${imageConfigFile}
        # `getconf` is what kache fingerprints the libc with; without it every
        # rustc unit is uncacheable and a store never fills.
        test -x ${layers.libcGetconf}/bin/getconf
        grep -F ':${layers.libcGetconf}/bin:${layers.imagePath}:' ${imageConfigFile}
        grep -F ':${layers.libcGetconf}/bin:${layers.imagePath}:' ${imageConfigFile}
        # The Rust wrappers mask the allocator preload only when it is not mimalloc;
        # that allowlist is what lets the image compile inside a plain container,
        # where the mask's bubblewrap namespace cannot be created.
        grep -F 'libmimalloc.so' ${layers.rustcCommandCompat}/bin/rustc
        grep -F 'libmimalloc.so' ${layers.rustAnalyzerCommandCompat}/bin/rust-analyzer
        grep -F 'bubblewrap' ${layers.rustcCommandCompat}/bin/rustc
        grep -F 'rustToolchain.toolchain' ${layersSourceFile}
        # RUST_SRC_PATH points at /share/rust-src, which has to be the pinned
        # toolchain's rust-src component (a `std` tree, not the rustc source).
        test -f ${layers.rustSourceImage}/share/rust-src/std/src/lib.rs
        # The lint gate and the guest use the same, newer cargo-deny and the
        # same Rust linker (wild, through the shared clang wrapper). Two things
        # about that linker are load-bearing and are asserted here rather than
        # trusted: the wrapper puts `-fuse-ld=<wild>` *after* the caller's
        # arguments, which is the only reason a Rust link does not end up on the
        # toolchain's `rust-lld` (rustc appends `-fuse-ld=lld` itself and clang
        # honours the last one), and the package is `wild-unwrapped`, not the
        # bintools-wrapped `wild` that costs about a second per link.
        test -x ${cargoDeny}/bin/cargo-deny
        test -x ${wild}/bin/wild
        case ${wild} in
          *wild-unwrapped-wrapper*)
            echo "the Rust linker must be wild-unwrapped, not the wrapped wild" >&2
            exit 1
            ;;
        esac
        test -x ${layers.clangWildWrapper}/bin/clang_wild_wrapper
        grep -F 'clang "$@" -fuse-ld=${wild}/bin/wild' ${layers.clangWildWrapper}/bin/clang_wild_wrapper
        grep -F 'clang_wild_wrapper' ${configSourceFile}
        grep -F 'clang-wild-wrapper.nix' ${layersSourceFile}

        mkdir -p "$out"
        touch "$out/passed"
      '';
in
{
  inherit
    imageConfigRefs
    imageNixDbClosureInfo
    imageNixDbStorePaths
    missingImageConfigNixDbRefs
    missingRefsMessage
    codexAbsent
    omxAbsent
    ompAbsent
    dirgeAbsent
    ghAbsent
    rootCargoAbsent
    wrapperContracts
    ;

  imageConfigNixDbRefs =
    pkgs.runCommand "cang-image-config-nix-db-refs-check"
      {
        nativeBuildInputs = [
          pkgs.coreutils
        ];
      }
      ''
        set -euo pipefail

        ${allocatorContracts}
        ${terminalMultiplexerContracts}
        ${ghosttyTerminfoContracts}

        cp ${imageConfigRefsFile} image-config-refs
        cp ${imageNixDbStorePathsFile} image-nix-db-valid-paths
        cp ${missingRefsFile} missing-refs

        if [ -s missing-refs ]; then
          cat ${missingRefsMessageFile} >&2
          exit 1
        fi

        mkdir -p "$out"
        cp image-config-refs "$out/image-config-refs"
        cp image-nix-db-valid-paths "$out/image-nix-db-valid-paths"
        touch "$out/passed"
      '';
}
