{
  lib,
  runCommand,
  vale,
}:
let
  root = ../..;
  # Start with entry points for new users, not specs, release notes, or crate docs.
  markdown = [
    "README.md"
    "FEATURES.md"
    "docs/getting-started.md"
    "docs/trust-and-data.md"
  ];
in
runCommand "tau-vale"
  {
    nativeBuildInputs = [ vale ];
    src = lib.fileset.toSource {
      inherit root;
      fileset = lib.fileset.unions (
        [
          ../../.vale.ini
          ../../.vale
        ]
        ++ map (path: root + "/${path}") markdown
      );
    };
  }
  ''
    cd "$src"
    vale --no-global --config .vale.ini -- ${lib.escapeShellArgs markdown}
    touch "$out"
  ''
