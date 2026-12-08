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
  nixConfig = import ./nix-config.nix;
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
  imageChecks = import ./checks.nix {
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
      onnxruntimeShim
      bun
      mimalloc
      cangMuslPackage
      ;
  };
  image = pkgs.dockerTools.buildLayeredImage {
    name = "localhost/cang";
    tag = "latest";
    maxLayers = layers.cangImageMaxLayers;
    contents = layers.imageContents;
    includeNixDB = true;
    layeringPipeline = layers.cangImageLayeringPipeline;
    fakeRootCommands = ''
      mkdir -p \
        ./etc \
        ./etc/containers \
        ./etc/nix \
        ./home/dev/.cache \
        ./home/dev/.terminfo/x \
        ./root \
        ./tmp \
        ./var/empty \
        ./workspace
      chmod 1777 ./tmp
      if [ ! -e ./etc/passwd ]; then
        printf 'root:x:0:0:root:/root:/bin/sh\n' > ./etc/passwd
      else
        sed -i '/^dev:/d' ./etc/passwd
      fi
      if [ ! -e ./etc/group ]; then
        printf 'root:x:0:\n' > ./etc/group
      fi
      printf '%s\n' '${layers.mimallocLib}' > ./etc/ld-nix.so.preload
      chmod 0644 ./etc/ld-nix.so.preload
      cat > ./etc/nix-allocator-libs <<EOF_NIX_ALLOCATOR_LIBS
      mimalloc=${layers.mimallocLib}
      hardened=${layers.hardenedMallocLib}
      EOF_NIX_ALLOCATOR_LIBS
      chmod 0644 ./etc/nix-allocator-libs
      cat > ./etc/containers/containers.conf <<'EOF_CONTAINERS_CONF'
      [containers]
      seccomp_profile = "${containerLibPolicySeccompJson}/share/containers/seccomp.json"
      EOF_CONTAINERS_CONF
      chmod 0644 ./etc/containers/containers.conf
      cat > ./etc/nix/nix.conf <<'EOF_NIX_CONF'
      ${nixConfig.file}
      EOF_NIX_CONF
      chmod 0644 ./etc/nix/nix.conf
      cat > ./etc/rmux.conf <<'EOF_RMUX_CONF'
      set -g mouse off
      bind T if-shell -F '#{mouse}' 'set -g mouse off ; display-message "mouse OFF: native terminal selection enabled"' 'set -g mouse on ; display-message "mouse ON: pane mouse mode enabled"'

      # Quality-of-life.
      set -g history-limit 100000
      set -g renumber-windows on
      set -g base-index 1
      setw -g pane-base-index 1
      setw -g mode-keys vi
      set -g status-keys vi

      bind | split-window -h -c "#{pane_current_path}"
      bind - split-window -v -c "#{pane_current_path}"
      bind c new-window -c "#{pane_current_path}"
      bind h select-pane -L
      bind j select-pane -D
      bind k select-pane -U
      bind l select-pane -R
      EOF_RMUX_CONF
      chmod 0644 ./etc/rmux.conf
      cat > ./etc/tmux.conf <<'EOF_TMUX_CONF'
      set -g mouse on
      bind-key | split-window -h
      bind-key - split-window -v
      bind-key h select-pane -L
      bind-key l select-pane -R
      bind-key j select-pane -D
      bind-key k select-pane -U
      EOF_TMUX_CONF
      chmod 0644 ./etc/tmux.conf
      cp ${pkgs.ghostty.terminfo}/share/terminfo/x/xterm-ghostty ./home/dev/.terminfo/x/xterm-ghostty
      chmod 0644 ./home/dev/.terminfo/x/xterm-ghostty
      mkdir -p ./usr/lib
      ln -s ${pkgs.mesa} ./usr/lib/cang-mesa-runtime
      # Native-EGL GL needs glvnd's dispatcher (`libEGL.so.1`); mesa's output
      # only carries the vendor library (`libEGL_mesa.so.0`) that the
      # dispatcher loads through `__EGL_VENDOR_LIBRARY_FILENAMES`. guest-init
      # puts this directory on the DRM clients' loader path, because the
      # guest glibc's only default search directory is its own store lib dir.
      ln -s ${pkgs.libglvnd} ./usr/lib/cang-gpu-runtime
      ln -s ${pkgs.mesa} ./usr/lib/cang-software-renderer
      ln -s ${layers.vaApiRuntime} ./usr/lib/cang-va-runtime
      ln -s ${pkgs.fontconfig.out} ./usr/lib/cang-fontconfig
      if ! grep -q '^nixbld:' ./etc/group; then
        printf 'nixbld:x:${toString layers.nixBuilderGroupId}:${layers.nixBuilderGroupMembers}\n' >> ./etc/group
      fi
      cat >> ./etc/passwd <<'EOF_PASSWD'
      ${layers.nixBuilderPasswdEntries}
      EOF_PASSWD
      chown 0:nixbld ./nix/store
      chmod 1775 ./nix/store
      chown -R 1000:1000 ./home/dev ./workspace
    '';

    config = builtins.fromJSON (builtins.unsafeDiscardStringContext (builtins.toJSON imageConfig));
  };
in
if imageChecks.missingImageConfigNixDbRefs != [ ] then
  builtins.throw imageChecks.missingRefsMessage
else
  image.overrideAttrs (old: {
    buildCommand = ''
      echo "checking cang image config Nix DB metadata coverage"
      test -e ${imageChecks.imageConfigNixDbRefs}/passed
      echo "checking cang image wrapper contracts"
      test -e ${imageChecks.wrapperContracts}/passed
    ''
    + (old.buildCommand or "");
  })
