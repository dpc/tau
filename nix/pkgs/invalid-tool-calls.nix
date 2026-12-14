{
  lib,
  rustPlatform,
}:
let
  root = ../../utils/invalid-tool-calls;
  manifest = root + "/Cargo.toml";
  lockfile = root + "/Cargo.lock";
in
rustPlatform.buildRustPackage {
  inherit ((lib.importTOML manifest).package) version;
  pname = "invalid-tool-calls";
  src = lib.fileset.toSource {
    inherit root;
    fileset = lib.fileset.unions [
      manifest
      lockfile
      (root + "/src")
      (root + "/tests")
    ];
  };
  cargoLock.lockFile = lockfile;
  buildType = "release";
  meta.mainProgram = "invalid-tool-calls";
}
