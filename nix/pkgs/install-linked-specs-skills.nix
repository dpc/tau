{
  git,
  lib,
  rustPlatform,
}:
let
  root = ../../utils/install-linked-specs-skills;
  manifest = root + "/Cargo.toml";
  lockfile = root + "/Cargo.lock";
in
rustPlatform.buildRustPackage {
  inherit ((lib.importTOML manifest).package) version;
  pname = "install-linked-specs-skills";
  src = lib.fileset.toSource {
    inherit root;
    fileset = lib.fileset.unions [
      manifest
      lockfile
      (root + "/src/main.rs")
    ];
  };
  cargoLock.lockFile = lockfile;
  buildType = "release";
  env.TAU_LINKED_SPECS_GIT = lib.getExe git;
  meta.mainProgram = "install-linked-specs-skills";
}
