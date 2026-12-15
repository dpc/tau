{
  lib,
  rustPlatform,
  bbe,
  pkg-config,
  aws-lc,
  libgit2,
  zstd,
  testers,
  stdenv,
  darwin,
  buildRevision ? null,
  buildDate ? null,
  buildDirty ? null,
  # SelfCI exercises the same packaging/stamping recipe without release builds.
  buildType ? "release",
  withCodemode ? false,
}:

assert buildRevision == null || builtins.stringLength buildRevision == 40;
assert buildDate == null || builtins.stringLength buildDate == 16;
assert buildDirty == null || builtins.isBool buildDirty;

let
  cargoArgs = {
    inherit buildType;
    version = (builtins.fromTOML (builtins.readFile ../../crates/tau/Cargo.toml)).package.version;

    src = lib.fileset.toSource {
      root = ../..;
      fileset = lib.fileset.unions [
        ../../.agents/skills
        ../../config
        ../../crates
        ../../Cargo.lock
        ../../Cargo.toml
      ];
    };

    cargoLock = {
      lockFile = ../../Cargo.lock;
      # The Monty workspace crates share one Git checkout.
      outputHashes."monty-1.8.0-beta.2" = "sha256-tsXX/ajWHotjth5b2Bni7KHjW+P/6y1eKXx0vCsMug0=";
    };

    doCheck = false;
  };

  # Provenance is patched after compilation. Keep it out of this derivation so
  # metadata variants share one compilation for each requested profile.
  unstamped = rustPlatform.buildRustPackage (
    cargoArgs
    // {
      pname = "tau";
      cargoBuildFlags = [
        "--package"
        "dpc-tau"
      ];

      env = lib.optionalAttrs (buildType == "debug") {
        CARGO_TERM_QUIET = "true";
      };

      nativeBuildInputs = [
        bbe
        pkg-config
      ];

      buildInputs = [
        aws-lc
        libgit2
        zstd
      ];
    }
  );

  codemodeWorker = rustPlatform.buildRustPackage (
    cargoArgs
    // {
      pname = "tau-codemode-worker";
      cargoBuildFlags = [
        "--package"
        "dpc-tau-codemode-worker"
        "--features"
        "monty-worker,scheme-worker"
      ];
    }
  );
in
stdenv.mkDerivation (finalAttrs: {
  pname = if withCodemode then "tau-with-codemode" else unstamped.pname;
  inherit (unstamped) version;
  dontUnpack = true;
  dontStrip = true;
  nativeBuildInputs = [ bbe ];

  installPhase = ''
    runHook preInstall
    cp -a ${unstamped}/. "$out"
    chmod -R u+w "$out"
    mkdir -p "$out/share"
    cp -r ${../../share} "$out/share/tau"
    ${lib.optionalString withCodemode ''
      # Tau finds the worker beside the executable path reported by the OS.
      install -m755 ${codemodeWorker}/bin/tau-codemode-worker "$out/bin/"
      install -m755 ${codemodeWorker}/bin/tau-codemode-worker-scheme "$out/bin/"
    ''}
    runHook postInstall
  '';

  postFixup = ''
    ${lib.optionalString (buildRevision != null) ''
      if ! grep -aqF '__TAU_BUILD_GIT_REVISION_PLACEHOLDER____' "$out/bin/tau"; then
        echo "error: Tau build revision placeholder was not found" >&2
        exit 1
      fi
      bbe \
        -e 's/__TAU_BUILD_GIT_REVISION_PLACEHOLDER____/${buildRevision}/' \
        "$out/bin/tau" -o "$out/bin/tau.tmp"
      cat "$out/bin/tau.tmp" > "$out/bin/tau"
      rm "$out/bin/tau.tmp"
      if grep -aqF '__TAU_BUILD_GIT_REVISION_PLACEHOLDER____' "$out/bin/tau"; then
        echo "error: Tau build revision placeholder remains after patching" >&2
        exit 1
      fi
    ''}

    ${lib.optionalString (buildDate != null) ''
      if ! grep -aqF '__TAU_BUILD_DATE' "$out/bin/tau"; then
        echo "error: Tau build date placeholder was not found" >&2
        exit 1
      fi
      bbe \
        -e 's/__TAU_BUILD_DATE/${buildDate}/' \
        "$out/bin/tau" -o "$out/bin/tau.tmp"
      cat "$out/bin/tau.tmp" > "$out/bin/tau"
      rm "$out/bin/tau.tmp"
      if grep -aqF '__TAU_BUILD_DATE' "$out/bin/tau"; then
        echo "error: Tau build date placeholder remains after patching" >&2
        exit 1
      fi
    ''}

    ${lib.optionalString (buildDirty != null) ''
      if ! grep -aqF '__TAU_BUILD_DIRTY' "$out/bin/tau"; then
        echo "error: Tau dirty-state placeholder was not found" >&2
        exit 1
      fi
      bbe \
        -e 's/__TAU_BUILD_DIRTY/${if buildDirty then "modified_________" else "clean____________"}/' \
        "$out/bin/tau" -o "$out/bin/tau.tmp"
      cat "$out/bin/tau.tmp" > "$out/bin/tau"
      rm "$out/bin/tau.tmp"
      if grep -aqF '__TAU_BUILD_DIRTY' "$out/bin/tau"; then
        echo "error: Tau dirty-state placeholder remains after patching" >&2
        exit 1
      fi
    ''}

    ${lib.optionalString stdenv.hostPlatform.isDarwin ''
      # Stamping invalidates the linker/fixup signature. Sign the final bytes
      # through a fresh inode, including the bundled extension entry points.
      source ${darwin.signingUtils}
      sign "$out/bin/tau"
      "$out/bin/tau" --version
    ''}
  '';

  passthru.unstamped = unstamped;
  passthru.tests.version = testers.testVersion { package = finalAttrs.finalPackage; };

  meta = {
    description = "Minimal Unix-first coding agent";
    homepage = "https://github.com/dpc/tau-agent";
    license = lib.licenses.mpl20;
    mainProgram = "tau";
    platforms = lib.platforms.unix;
  };
})
