{
  lib,
  stdenv,
  rustPlatform,
  fetchurl,
  cmake,
  pkg-config,
  protobuf,
  perl,
  unzip,
  makeWrapper,
  rcodesign,
  buildInputs,
  guiLibs,
  pluginPath,
}:
let
  host = stdenv.hostPlatform;
  os = if host.isDarwin then "macos" else "linux";
  arch = host.parsed.cpu.name;
  # Match the static archives that tdlib-rs 1.4.0 normally downloads in build.rs.
  tdlib = fetchurl {
    url = "https://github.com/FedericoBruzzone/tdlib-rs/releases/download/v1.4.0/tdlib-1.8.61-${os}-${arch}.zip";
    sha256 =
      {
        aarch64-darwin = "6600d1fbc6ebf7a3df669b9ae84d48265a28f3c7456a2b64cfd0327aceb88620";
        aarch64-linux = "1c9ef54dd34ca5a4053e22853aad763eda80b4188e5a2b22beaa1fa715efbc0a";
        x86_64-linux = "997069633f54306ada33776d2c4a530017d2e7325a22e0f12701d52438c37383";
      }
      .${host.system};
  };
in
rustPlatform.buildRustPackage {
  pname = "thinwire";
  version = (lib.importTOML ./Cargo.toml).workspace.package.version;
  src = lib.fileset.toSource {
    root = ./.;
    fileset = lib.fileset.unions [
      ./Cargo.toml
      ./Cargo.lock
      ./crates
      ./.cargo
    ];
  };
  cargoLock = {
    lockFile = ./Cargo.lock;
    # Cargo.lock supplies registry checksums. Nix needs one hash per Git revision.
    outputHashes = {
      "libsignal-account-keys-0.1.0" = "sha256-V0E5W3nNhQGbsU6y9zFbCvnizLnKdmsQ4FSw6txVV4o=";
      "libsignal-service-0.1.0" = "sha256-vRkudD8IUW2DyXUqnBwSRJYegOEqLoyJPP5zcE5vPT0=";
      "presage-0.8.0-dev" = "sha256-roP2uxlxmoxeRhgxw7umofGweljww2sWzOikTYWHKho=";
      "presage-store-sqlite-0.8.0-dev" = "sha256-+Msvg1yfJzmgImVH/pNGXzNFt4cAPwYrTsit+F5xOkw=";
      "spqr-1.7.0" = "sha256-Mpz07GU97srEZMDo/tZJPDIH484oYWuXqdIu+/uNWRU=";
      "tdlib-rs-1.4.0" = "sha256-x+k5RYhNSRKWrVG0AJEhZbOUuYFQewYHK8BhwLQiun0=";
      "wacore-0.8.0" = "sha256-hErD3jUNQR1pf/KyMKV3frwjT7Awdlo/AN3UZMgbLbQ=";
    };
  };
  nativeBuildInputs = [
    cmake
    pkg-config
    protobuf
    perl
    unzip
  ]
  ++ (if host.isDarwin then [ rcodesign ] else [ makeWrapper ]);
  inherit buildInputs;
  passthru.tdlib = tdlib;
  dontUseCmakeConfigure = true;
  env.GST_PLUGIN_SYSTEM_PATH_1_0 = pluginPath;

  postPatch = ''
    substituteInPlace crates/thinwire-protocol/Cargo.toml \
      --replace-fail '"download-tdlib"' '"local-tdlib"'
    unzip -q ${tdlib} -d "$TMPDIR"
    export LOCAL_TDLIB_PATH="$TMPDIR/tdlib"
  '';

  # Separate invocations keep TDLib out of the helpers. Changing the TDLib
  # feature lets Cargo drop the downloader dependencies from its lock file.
  buildPhase = ''
    runHook preBuild
    cargo build --offline --release -p thinwire --features all-protocols --bin thinwire
    cargo build --offline --release -p thinwire-whatsapp --features whatsapp-web --bin thinwire-whatsapp-helper
    cargo build --offline --release -p thinwire-signal --features signal-local --bin thinwire-signal-helper
    runHook postBuild
  '';
  doCheck = false;
  installPhase = ''
    runHook preInstall
    mkdir -p "$out/bin"
    install -m755 target/release/{thinwire,thinwire-whatsapp-helper,thinwire-signal-helper} "$out/bin/"
  ''
  + lib.optionalString host.isDarwin ''
    app="$out/Applications/Thinwire.app"
    mkdir -p "$app/Contents/Resources"
    mv "$out/bin" "$app/Contents/MacOS"
    ln -s Applications/Thinwire.app/Contents/MacOS "$out/bin"
    cp crates/thinwire/assets/AppIcon.icns "$app/Contents/Resources/"
    substituteAll crates/thinwire/assets/Info.plist.in "$app/Contents/Info.plist"
  ''
  + ''
    runHook postInstall
  '';
  postFixup =
    if host.isDarwin then
      ''rcodesign sign "$out/Applications/Thinwire.app"''
    else
      ''
        wrapProgram "$out/bin/thinwire" \
          --prefix LD_LIBRARY_PATH : "${lib.makeLibraryPath guiLibs}" \
          --prefix GST_PLUGIN_SYSTEM_PATH_1_0 : "${pluginPath}"
      '';
  meta.mainProgram = "thinwire";
}
