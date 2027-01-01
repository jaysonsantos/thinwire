{
  pkgs,
  lib,
  package,
  stdenv,
  runCommand,
  crate2nix,
  cargo,
  rustc,
  cmake,
  protobuf,
  openssl,
  pkg-config,
  unzip,
  zlib,
  glib,
  gst_all_1,
  llvmPackages,
  rcodesign,
  makeWrapper,
  pluginPath,
}:
let
  # Resolve the same vendored dependencies as the Cargo build, without network access.
  graph =
    runCommand "thinwire-cargo-nix"
      {
        nativeBuildInputs = [
          crate2nix
          cargo
          rustc
        ];
      }
      ''
        cp -R ${package.src} project
        chmod -R u+w project
        cd project
        export CARGO_HOME=$TMPDIR/cargo
        mkdir "$CARGO_HOME"
        substitute ${package.cargoDeps}/.cargo/config.toml "$CARGO_HOME/config.toml" \
          --replace-fail '"cargo-vendor-dir"' '"${package.cargoDeps}"'
        cat ${./crate-hashes.json} > crate-hashes.json
        crate2nix generate
        mkdir "$out"
        mv Cargo.nix crates "$out/"
      '';
  # The consumer's build script runs after the source crate's sandbox is gone.
  sqlcipherSource = _: {
    postConfigure = ''export CARGO_MANIFEST_DIR="$lib"'';
    postInstall = ''cp -R sqlcipher "$lib/"'';
  };
  overrides =
    pkgs.defaultCrateOverrides
    // {
      tdlib-rs = _: {
        features = [
          "local-tdlib"
          "static"
        ];
        nativeBuildInputs = [ unzip ];
        propagatedBuildInputs = lib.optionals stdenv.hostPlatform.isLinux [ llvmPackages.libcxx ];
        preConfigure = ''
          unzip -q ${package.tdlib} -d "$TMPDIR"
          export LOCAL_TDLIB_PATH="$TMPDIR/tdlib"
        '';
      };
      ntgcalls-sys = _: {
        env = package.ntgcallsEnv;
        propagatedBuildInputs = [ zlib ];
      };
      thinwire-telegram-calls = _: { env = package.ntgcallsEnv; };
      opusic-sys = _: {
        nativeBuildInputs = [ cmake ];
        dontUseCmakeConfigure = true;
      };
      thinwire = _: { env.GST_PLUGIN_SYSTEM_PATH_1_0 = pluginPath; };
      sqlcipher-src = sqlcipherSource;
      # Use the same OpenSSL headers and library for Rust and bundled SQLCipher.
      openssl-sys = _: {
        nativeBuildInputs = [ pkg-config ];
        buildInputs = [ openssl ];
        preConfigure = "export OPENSSL_NO_VENDOR=1";
      };
      libsqlite3-sys = _: { buildInputs = [ openssl ]; };
    }
    //
      lib.genAttrs
        [
          "gstreamer-sys"
          "gstreamer-base-sys"
          "gstreamer-video-sys"
          "gstreamer-app-sys"
          "glib-sys"
          "gio-sys"
          "gobject-sys"
        ]
        (
          _: _: {
            nativeBuildInputs = [ pkg-config ];
            buildInputs = [
              glib
              gst_all_1.gstreamer
              gst_all_1.gst-plugins-base
            ];
          }
        )
    // lib.genAttrs [
      "libsignal-protocol"
      "libsignal-account-keys"
      "libsignal-service"
      "libsignal-net-grpc"
      "usernames"
      "spqr"
      "wacore"
      "waproto"
    ] (_: _: { nativeBuildInputs = [ protobuf ]; });
  build =
    name: feature:
    (import "${graph}/Cargo.nix" {
      inherit pkgs;
      defaultCrateOverrides = overrides;
      rootFeatures = [
        "default"
        feature
      ];
    }).workspaceMembers.${name}.build;
  app = build "thinwire" "all-protocols";
  whatsapp = build "thinwire-whatsapp" "whatsapp-web";
  signal = build "thinwire-signal" "signal-local";
  telegramCalls = build "thinwire-telegram-calls" "telegram-calls";
in
stdenv.mkDerivation {
  passthru.cargoDeps = package.cargoDeps;
  inherit (package)
    pname
    version
    installPhase
    postFixup
    meta
    ;
  nativeBuildInputs = if stdenv.hostPlatform.isDarwin then [ rcodesign ] else [ makeWrapper ];
  dontUnpack = true;
  buildPhase = ''
    mkdir -p target/release crates/thinwire
    ln -s ${./crates/thinwire/assets} crates/thinwire/assets
    ln -s ${app}/bin/thinwire target/release/
    ln -s ${whatsapp}/bin/thinwire-whatsapp-helper target/release/
    ln -s ${signal}/bin/thinwire-signal-helper target/release/
    ln -s ${telegramCalls}/bin/thinwire-telegram-calls-helper target/release/
  '';
}
