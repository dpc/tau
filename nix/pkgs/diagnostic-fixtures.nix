{
  lib,
  runCommand,
  rustPlatform,
  makeFontsConf,
  dejavu_fonts,
  diagnostics,
  contextDiagnostics,
}:
let
  skills = ../../.agents/skills;
  contextSkill = skills + "/tau-context-distributions";
  fontsConf = makeFontsConf { fontDirectories = [ dejavu_fonts ]; };

  # Keep diagnostic locks out of the product build's .agents/skills source set.
  # Regenerate with the pinned diagnostics runner:
  # CARGO_RESOLVER_LOCKFILE_PATH="$PWD/nix/diagnostics/<suite>/Cargo.lock" \
  #   nix shell .#diagnostics -c tau-diagnostics-cargo generate-lockfile \
  #   --manifest-path <skill-dir>/<script>.rs
  fixtureSource =
    root: paths:
    lib.fileset.toSource {
      inherit root;
      fileset = lib.fileset.unions paths;
    };
  rustFixtures =
    {
      name,
      src,
      script,
      lockFile,
    }:
    let
      vendor = rustPlatform.importCargoLock { inherit lockFile; };
    in
    runCommand name
      {
        inherit src;
        nativeBuildInputs = [ diagnostics ];
        FONTCONFIG_FILE = fontsConf;
      }
      ''
        cp -R "$src" fixture
        chmod -R u+w fixture
        cd fixture
        if [[ -d fixtures ]]; then
          patchShebangs fixtures
        fi

        export HOME="$TMPDIR"
        export CARGO_HOME="$TMPDIR/cargo"
        # Cargo requires the configured path to end in exactly "Cargo.lock".
        cp ${lockFile} "$PWD/Cargo.lock"
        export CARGO_RESOLVER_LOCKFILE_PATH="$PWD/Cargo.lock"
        mkdir "$CARGO_HOME"
        cat > "$CARGO_HOME/config.toml" <<'EOF'
        [source.crates-io]
        replace-with = "vendored-sources"
        [source.vendored-sources]
        directory = "${vendor}"
        EOF

        # Run the actual embedded Cargo manifest and its included tests.
        tau-diagnostics-cargo test --frozen --profile dev --manifest-path ${script}
        touch "$out"
      '';
in
{
  quota-extractor-fixtures = rustFixtures {
    name = "tau-quota-extractor-fixtures";
    src = fixtureSource (skills + "/tau-qodq") [
      (skills + "/tau-qodq/extract_quota.rs")
      (skills + "/tau-qodq/extract_quota_tests.rs")
    ];
    script = "extract_quota.rs";
    lockFile = ../diagnostics/quota-extractor/Cargo.lock;
  };

  agent-performance-fixtures = rustFixtures {
    name = "tau-agent-performance-fixtures";
    src = fixtureSource (skills + "/tau-agent-performance") [
      (skills + "/tau-agent-performance/chart_performance.rs")
      (skills + "/tau-agent-performance/chart_performance_tests.rs")
      (skills + "/tau-agent-performance/fixtures")
    ];
    script = "chart_performance.rs";
    lockFile = ../diagnostics/agent-performance/Cargo.lock;
  };

  context-distribution-fixtures =
    runCommand "tau-context-distribution-fixtures"
      {
        # Keep discovery open to new test modules and local imports, but don't
        # invalidate results for skill prose changes or Python bytecode.
        src = fixtureSource contextSkill [
          (lib.fileset.fileFilter (file: file.hasExt "py") contextSkill)
        ];
        nativeBuildInputs = [ contextDiagnostics ];
        FONTCONFIG_FILE = fontsConf;
      }
      ''
        export HOME="$TMPDIR"
        tau-context-diagnostics -m unittest discover -s "$src" -p 'test_*.py'
        touch "$out"
      '';
}
