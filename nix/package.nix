{
  autoPatchelfHook,
  fd,
  fetchurl,
  importNpmLock,
  lib,
  libxcb,
  makeWrapper,
  nodejs_22,
  ripgrep,
  rustPlatform,
  source,
  stdenv,
  wl-clipboard,
  xclip,
}:

let
  nodejs = nodejs_22;
  packageJson = lib.importJSON (source + "/packages/coding-agent/package.json");
  envPackageJson = lib.importJSON (source + "/packages/env/package.json");
  # The sandbox has no network, so build the daemon with Nix's vendored cargo
  # dependencies instead of letting prepare-env-daemon.mjs run `cargo build`.
  envDaemon = rustPlatform.buildRustPackage {
    pname = "vanora-env";
    inherit (envPackageJson) version;
    src = source + "/packages/env";
    cargoRoot = "daemon";
    buildAndTestSubdir = "daemon";
    cargoLock.lockFile = source + "/packages/env/daemon/Cargo.lock";
    doCheck = false;
  };
  daemonPlatform = if stdenv.hostPlatform.isDarwin then "darwin" else "linux";
  daemonArch = if stdenv.hostPlatform.isAarch64 then "arm64" else "x64";
  # Lockfile root used by the Vanora package build. It pins the coding agent's
  # runtime dependency tree and is kept in sync with package-lock.json by
  # `npm run check`.
  installLock = source + "/packages/coding-agent/install-lock";
  modelCatalogPin = lib.importJSON ./model-catalog.json;
  modelCatalog = fetchurl {
    name = "vanora-model-catalog.json";
    # The typed catalog is the representation whose bytes the revision hashes.
    url = "https://pi.dev/api/models/revisions/${modelCatalogPin.revision}?types=chat,image,classifier";
    sha256 = lib.removePrefix "sha256-" modelCatalogPin.revision;
  };

  workspacePackages = stdenv.mkDerivation {
    pname = "vanora-workspace-packages";
    inherit (packageJson) version;
    src = source;

    npmDeps = importNpmLock { npmRoot = source; };
    npmRebuildFlags = [ "--ignore-scripts" ];

    nativeBuildInputs = [
      nodejs
      importNpmLock.npmConfigHook
    ];

    buildPhase = ''
      runHook preBuild
      mkdir -p packages/env/bin/vanora-env-${daemonPlatform}-${daemonArch}
      cp ${envDaemon}/bin/vanora-env packages/env/bin/vanora-env-${daemonPlatform}-${daemonArch}/vanora-env
      chmod +x packages/env/bin/vanora-env-${daemonPlatform}-${daemonArch}/vanora-env
      node packages/ai/scripts/hydrate-model-catalog.ts ${modelCatalog}
      # CI makes prepare-env-daemon.mjs reuse the daemon copied above instead of
      # invoking cargo in the network-less sandbox.
      CI=1 npm run build:offline
      runHook postBuild
    '';

    installPhase = ''
      runHook preInstall

      pack_package() {
        local package_dir="$1"
        local output_name="$2"
        local tarball

        tarball="$(cd "$package_dir" && npm pack --ignore-scripts --silent --pack-destination "$TMPDIR")"
        mv "$TMPDIR/$tarball" "$out/$output_name.tgz"
      }

      mkdir -p "$out"
      pack_package packages/coding-agent coding-agent

      runHook postInstall
    '';
  };

  npmDeps = importNpmLock {
    npmRoot = installLock;
    # The install lock points the public package at the registry release.
    # Replace it with the package assembled from this checkout.
    packageSourceOverrides = {
      "node_modules/vanora" = workspacePackages + "/coding-agent.tgz";
    };
  };
in
stdenv.mkDerivation {
  pname = "vanora";
  inherit (packageJson) version;
  src = installLock;
  inherit npmDeps;

  npmRebuildFlags = [ "--ignore-scripts" ];

  nativeBuildInputs = [
    nodejs
    importNpmLock.npmConfigHook
    makeWrapper
  ]
  ++ lib.optionals stdenv.hostPlatform.isLinux [ autoPatchelfHook ];

  buildInputs = [ nodejs ] ++ lib.optionals stdenv.hostPlatform.isLinux [
    stdenv.cc.cc.lib
    libxcb
  ];

  dontBuild = true;
  dontStrip = true;

  installPhase = ''
    runHook preInstall

    mkdir -p "$out/lib/vanora" "$out/bin"
    cp -R . "$out/lib/vanora"

    # The wrapper runs Vanora with an absolute Node path. Node is only on PATH so Vanora can
    # find npm for package installs; append it so that shells started by the
    # bash tool keep the user's node/npm (e.g. from mise or nvm). fd, ripgrep,
    # and the clipboard tools are Vanora's own dependencies and take precedence.
    makeWrapper ${nodejs}/bin/node "$out/bin/vanora" \
      --add-flags "$out/lib/vanora/node_modules/vanora/dist/bundle/cli.js" \
      --suffix PATH : ${lib.makeBinPath [ nodejs ]} \
      --prefix PATH : ${
        lib.makeBinPath (
          [
            fd
            ripgrep
          ]
          ++ lib.optionals stdenv.hostPlatform.isLinux [
            wl-clipboard
            xclip
          ]
        )
      }

    runHook postInstall
  '';

  doInstallCheck = true;
  installCheckPhase = ''
    runHook preInstallCheck
    test "$("$out/bin/vanora" --version)" = "${packageJson.version}"
    # Load host-platform TUI helpers directly so missing native dependencies
    # fail the build rather than silently disabling clipboard support.
    ${nodejs}/bin/node -e \
      "const fs = require('node:fs');
       const path = require('node:path');
       const dir = '$out/lib/vanora/node_modules/vanora/dist/modules/tui/native/' + process.platform + '/prebuilds/' + process.platform + '-' + process.arch;
       if (fs.existsSync(dir)) {
         for (const file of fs.readdirSync(dir)) {
           if (file.endsWith('.node')) require(path.join(dir, file));
         }
       }"
    ${nodejs}/bin/node -e \
      "require('$out/lib/vanora/node_modules/@silvia-odwyer/photon-node')"
    runHook postInstallCheck
  '';

  meta = {
    description = packageJson.description;
    homepage = "https://github.com/earendil-works/pi";
    license = lib.licenses.mit;
    mainProgram = "vanora";
    platforms = [
      "aarch64-darwin"
      "aarch64-linux"
      "x86_64-darwin"
      "x86_64-linux"
    ];
    sourceProvenance = with lib.sourceTypes; [
      fromSource
      binaryNativeCode
    ];
  };
}
