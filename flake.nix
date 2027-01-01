{
  description = "tau";

  inputs = {
    advisory-db = {
      url = "github:rustsec/advisory-db";
      flake = false;
    };
    nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";

    flake-utils.url = "github:numtide/flake-utils";
    flakebox = {
      url = "github:rustshop/flakebox/d004155aea04c8d08689355bef4b7cbe1c4b049e";
      inputs.nixpkgs.follows = "nixpkgs";
    };
    # The GitHub toolchain pin lacks the Rust policy checkers from Radicle.
    flakebox-checkers = {
      url = "git+https://radicle.dpc.pw/z3fAWfQ8mDt5eVELtCN9iMFKr8cYb.git?rev=cea512f1db3531e8078cddc9e39f28253f4bbd6d";
      flake = false;
    };
    linked-specs-skills = {
      url = "git+https://radicle.dpc.pw/z2HR882B4c4mTdAgdt4SozpdeTuMf.git";
      flake = false;
    };
    tau-ext-acp.url = "git+https://radicle.dpc.pw/zLDqgMNJNvBEGoQmABDxBSqjQ6h5.git?ref=master&rev=86a07f5edf4eca4e026553c59d987a19eb866177";
    tau-ext-avatar.url = "git+https://radicle.dpc.pw/z4Mnx3hDDiEui2NQSqPAMMeuGoYqU.git?ref=master&rev=21f3611ce2241ea7f5699e8653f566403a71ad87";
    tau-ext-discord.url = "git+https://radicle.dpc.pw/z3xEMWxFEWv7fKYLRhYVCpytsrcSd.git?rev=a660c3077a1c45a79243b1e49f7a065ac81d6543";
    tau-ext-gccp.url = "git+https://radicle.dpc.pw/zwf4UgifFChk7DEJ1s8m6ZVKcZKK.git?ref=master&rev=57993e043b6507a87c666bfdbef8a01590a12db3";
    tau-ext-github-standalone.url = "git+https://radicle.dpc.pw/zeY514sMfgDNMC8czs3C1V1MFsaH.git?rev=44915304cfc84a84685a004810e33c29dd43c32b";
    tau-ext-github-watch.url = "git+https://radicle.dpc.pw/z3PEvMYoZ9swP7NuzfrErK9eQUdsR.git?ref=master&rev=33091dd8058254d4d915a9b7afa5bed9451df96d";
    tau-ext-notion.url = "git+https://radicle.dpc.pw/z4WRqfLq3TPUGZYC67SG3Rh1CQHoL.git?ref=master&rev=2741aad22fb47c587f1aa95e62a3ca344f674577";
    tau-ext-vm.url = "git+https://radicle.dpc.pw/z21pH5E9Bbop8mL6DURfd22YNLJ75.git?ref=master&rev=48d744292c4b5ff85b29c4e379c23551b739cef3";
    tau-ext-rostra.url = "git+https://radicle.dpc.pw/z4LrrRivcgNjJii5wzbjTvA8ttt6o.git?ref=main";
    tau-ext-slack.url = "git+https://radicle.dpc.pw/z3NJhEtKWCbHPa28wDQSYJ8eEfBjg.git?ref=master";
    tau-ext-telegram.url = "git+https://radicle.dpc.pw/z3sPdSePnxtBvP9pTLwUwVgpMU68r.git?ref=main";
    tau-ext-zulip.url = "git+https://radicle.dpc.pw/z2LFTBWK7VpAwC3Bpxohkh91aqXd.git?ref=main&rev=b5499511d1adc93f33cbaff7eff038b423e77778";
    tau-ext-pim.url = "git+https://radicle.dpc.pw/z4FCuiVzFns5iTquhsYCntZyVWCqi.git?ref=main";
    tau-ext-rhai.url = "git+https://radicle.dpc.pw/z5RLeoLpNH8Wuba64rZ63u61RkQp.git?ref=master&rev=40ce2ad3845347c26c2a92041ecf4a4486361916";
    tau-ext-swarm.url = "git+https://radicle.dpc.pw/z38my9x3Rmn6VYtDMiLKgjK3tRv8o.git?ref=master&rev=58ad0500aab2eccfc99bbb6aa47ee2307209eec1";
    tau-ext-xmpp.url = "git+https://radicle.dpc.pw/zpN6uwkd6ok9qRAX5yZaF7w8xzDd.git?ref=master&rev=98bda1d437013978d8a779645c78f2e9f2a5e6d3";
  };

  outputs =
    {
      self,
      nixpkgs,
      flake-utils,
      flakebox,
      linked-specs-skills,
      tau-ext-acp,
      tau-ext-avatar,
      tau-ext-discord,
      tau-ext-gccp,
      tau-ext-github-standalone,
      tau-ext-github-watch,
      tau-ext-notion,
      tau-ext-pim,
      tau-ext-rhai,
      tau-ext-rostra,
      tau-ext-slack,
      tau-ext-swarm,
      tau-ext-telegram,
      tau-ext-vm,
      tau-ext-xmpp,
      tau-ext-zulip,
      ...
    }@inputs:
    flake-utils.lib.eachDefaultSystem (
      system:
      let
        nixpkgsPkgs = nixpkgs.legacyPackages.${system};
        # TODO: get rid of custom stuff
        # pkgs = nixpkgs.legacyPackages.${system};
        pkgs = import nixpkgs {
          inherit system;
          overlays = [
            flakebox.overlays.default
            (final: prev: {
              # convco's git2 bindings need the experimental SHA-256 ABI.
              convco = prev.convco.overrideAttrs (old: {
                buildInputs = (old.buildInputs or [ ]) ++ [
                  (final.libgit2.override { withExperimentalSha256 = true; })
                ];
              });
            })
          ];
        };

        projectName = "tau";
        cargoCrap = flakebox.packages.${system}.cargo-crap;
        flakeboxCheckers = pkgs.rustPlatform.buildRustPackage {
          pname = "flakebox-checkers";
          nativeCheckInputs = [
            pkgs.git
            pkgs.ast-grep
          ];
          version = "0.1.0";
          src = inputs.flakebox-checkers;
          cargoLock.lockFile = inputs.flakebox-checkers + "/Cargo.lock";
          cargoBuildFlags = [
            "--bin=flakebox-enforce-rust-physical-line-limit"
            "--bin=flakebox-enforce-rust-struct-field-limit"
          ];
        };
        installLinkedSpecsSkills = pkgs.callPackage ./nix/pkgs/install-linked-specs-skills.nix { };
        invalidToolCalls = pkgs.callPackage ./nix/pkgs/invalid-tool-calls.nix { };
        projectSkills = pkgs.callPackage ./nix/pkgs/linked-specs-skills.nix {
          installer = installLinkedSpecsSkills;
          source = linked-specs-skills;
        };
        # Reuse the locked Fenix nightly without changing the workspace toolchain.
        diagnostics = pkgs.writeShellApplication {
          name = "tau-diagnostics-cargo";
          runtimeInputs = [
            (flakebox.inputs.fenix.packages.${system}.combine (
              with flakebox.inputs.fenix.packages.${system};
              [
                minimal.cargo
                minimal.rustc
                minimal.rust-std
                complete.clippy
                complete.rustfmt
              ]
            ))
            pkgs.gnuplot
            pkgs.stdenv.cc
          ];
          text = ''
            export CARGO_TARGET_DIR="''${XDG_CACHE_HOME:-$HOME/.cache}/tau-diagnostics/target"
            # cargo-clippy invokes Cargo again and must retain the script feature.
            export CARGO_UNSTABLE_SCRIPT=true
            unset CARGO RUSTC RUSTDOC
            exec cargo -Zscript "$@"
          '';
        };
        contextDiagnostics = pkgs.writeShellApplication {
          name = "tau-context-diagnostics";
          runtimeInputs = [
            pkgs.python3
            pkgs.gnuplot
          ];
          text = ''
            exec python3 -B "$@"
          '';
        };
        diagnosticFixtures = pkgs.callPackage ./nix/pkgs/diagnostic-fixtures.nix {
          inherit diagnostics contextDiagnostics;
        };

        flakeboxLib = flakebox.lib.mkLib pkgs {
          config = {
            # Use Flakebox's package, but keep Tau's own cargo-crap CI gates.
            cargo-crap.enable = false;
            # Tau uses ast-grep and has no Semgrep configuration.
            semgrep.enable = false;
            # Use the same cached Markdown scope in the Git hook, Just, and CI.
            vale.just.enable = false;
            vale.pre-commit.enable = false;
            git.pre-commit.hooks.vale = ''
              nix build -L --no-link --no-update-lock-file .#vale
            '';
            github.ci.buildOutputs = [
              ".#ci.workspace"
              ".#ci.workspaceDocs"
            ];
            just.importPaths = [ "justfile.custom.just" ];
            just.rules.watch.enable = false;
            rootDir.".envrc".text = pkgs.lib.mkForce ''
              use flake

              source_env_if_exists .envrc.local
            '';
            toolchain.components = [
              "rustc"
              "cargo"
              "clippy"
              "rust-analyzer"
              "rust-src"
              "llvm-tools"
            ];
          };
        };

        buildPaths = [
          ".cargo-crap.toml"
          "Cargo.toml"
          "Cargo.lock"
          ".config/nextest.toml"
          ".agents/skills"
          "config"
          "crates"
        ];

        cargoManifest = builtins.fromTOML (builtins.readFile ./Cargo.toml);
        releaseProfile = cargoManifest.profile.release;
        # Selfci captures and replays Nix build logs verbatim. Keep every nextest
        # lane plain and non-interactive so terminal detection cannot add progress
        # frames or ANSI escapes to those persistent logs.
        nextestReporterArgs = "--color never --show-progress none --status-level none --no-input-handler";
        # Nextest otherwise detects host CPUs independently of the Nix build
        # budget. Zero/unset budgets retain its normal CPU-count selection.
        nextestBuildBudget = ''
          export NEXTEST_TEST_THREADS="''${NIX_BUILD_CORES:-num-cpus}"
          if [ "$NEXTEST_TEST_THREADS" = 0 ]; then
            export NEXTEST_TEST_THREADS=num-cpus
          fi
          echo "Nextest test concurrency: $NEXTEST_TEST_THREADS"
        '';
        buildSrc =
          # The universal release binary needs parallel LLVM optimization. This
          # evaluation guard prevents normal release builds from silently
          # returning to the multi-minute fat-LTO/one-CGU configuration.
          assert releaseProfile.lto == "thin";
          assert releaseProfile.codegen-units == 16;
          flakeboxLib.source.fromPaths {
            root = ./.;
            paths = buildPaths;
            filter = flakeboxLib.source.filters.excludeDirectoriesNamed [ "specs" ];
          };

        # Placeholders are 40 / 16 raw bytes that the binary embeds via
        # statics in `tau-client::build_info` and `tau-harness::version`.
        # The strings below MUST byte-for-byte match those statics, and
        # the substituted values MUST be the same length so `bbe` can
        # patch them in place without shifting any file offsets.
        #
        # Why the unique `__TAU_BUILD…` prefix: short, "ASCII-table-ish"
        # placeholders (e.g. `0123456`) collide with natural byte runs
        # in the binary (base64 alphabets, hex digit tables) and bbe
        # would silently corrupt them.
        tauBuildRevisionPlaceholder = "__TAU_BUILD_GIT_REVISION_PLACEHOLDER____";
        tauBuildDatePlaceholder = "__TAU_BUILD_DATE";
        tauBuildRevision =
          if (self ? rev) && (builtins.stringLength self.rev == 40) then
            self.rev
          else if (self ? dirtyRev) && (builtins.stringLength self.dirtyRev == 46) then
            builtins.substring 0 40 self.dirtyRev
          else if (self ? dirtyRev) && (builtins.stringLength self.dirtyRev == 40) then
            self.dirtyRev
          else
            tauBuildRevisionPlaceholder;
        tauBuildDirty = self ? dirtyRev;
        tauBuildRevisionDisplay =
          if tauBuildRevision == tauBuildRevisionPlaceholder then
            "unknown"
          else
            "${builtins.substring 0 7 tauBuildRevision}${pkgs.lib.optionalString tauBuildDirty "-modified"}";
        tauBuildDate =
          if self ? lastModifiedDate then
            "${builtins.substring 0 4 self.lastModifiedDate}-${builtins.substring 4 2 self.lastModifiedDate}-${
              builtins.substring 6 2 self.lastModifiedDate
            } ${builtins.substring 8 2 self.lastModifiedDate}:${builtins.substring 10 2 self.lastModifiedDate}"
          else
            tauBuildDatePlaceholder;

        tauRustPlatform =
          let
            toolchain = flakebox.inputs.fenix.packages.${system}.combine (
              with flakebox.inputs.fenix.packages.${system}.stable;
              [
                cargo
                rustc
                rust-std
              ]
            );
          in
          nixpkgsPkgs.makeRustPlatform {
            cargo = toolchain;
            rustc = toolchain;
          };
        tauPackage = nixpkgsPkgs.callPackage ./nix/pkgs/tau.nix {
          rustPlatform = tauRustPlatform;
          buildRevision = tauBuildRevision;
          buildDate = tauBuildDate;
          buildDirty = tauBuildDirty;
        };
        # Explicit release checks use a debug package; they are not part of flake checks.
        tauCheckPackage = tauPackage.override { buildType = "debug"; };
        tauDirtyPackage = nixpkgsPkgs.callPackage ./nix/pkgs/tau.nix {
          rustPlatform = tauRustPlatform;
          buildType = "debug";
          buildRevision = "0123456789abcdef0123456789abcdef01234567";
          buildDate = "1970-01-01 00:00";
          buildDirty = true;
        };
        tauProvenanceCheck =
          pkgs.runCommand "tau-package-provenance" { nativeBuildInputs = [ tauCheckPackage ]; }
            ''
              tau --version | grep -qF '(${tauBuildRevisionDisplay},'
              touch "$out"
            '';
        tauDirtyProvenanceCheck =
          assert tauCheckPackage.unstamped.drvPath == tauDirtyPackage.unstamped.drvPath;
          pkgs.runCommand "tau-package-dirty-provenance" { nativeBuildInputs = [ tauDirtyPackage ]; } ''
            tau --version | grep -qF 'tau ${tauDirtyPackage.version} (0123456-modified, 1970-01-01 00:00)'
            touch "$out"
          '';

        replaceTauBuildInfo =
          package:
          pkgs.stdenv.mkDerivation {
            pname = projectName;
            version = package.version;

            dontUnpack = true;
            dontStrip = true;

            nativeBuildInputs = [ pkgs.bbe ];

            # `bbe` itself silently no-ops when its pattern isn't found,
            # which is exactly how the previous LTO-eats-the-placeholder
            # bug shipped. Track per-placeholder hit counts and require
            # at least one substitution across all executables; also
            # assert no placeholder bytes remain after patching.
            installPhase = ''
              cp -a ${package} $out
              chmod -R u+w $out
              revision_hits=0
              date_hits=0
              for path in $(${pkgs.findutils}/bin/find $out -type f -executable); do
                had_revision=0
                had_date=0
                if grep -aqF '${tauBuildRevisionPlaceholder}' "$path"; then
                  had_revision=1
                fi
                if grep -aqF '${tauBuildDatePlaceholder}' "$path"; then
                  had_date=1
                fi
                ${pkgs.bbe}/bin/bbe \
                  -e 's/${tauBuildRevisionPlaceholder}/${tauBuildRevision}/' \
                  -e 's/${tauBuildDatePlaceholder}/${tauBuildDate}/' \
                  "$path" -o ./tmp
                cat ./tmp > "$path"
                if [ "$had_revision" = 1 ]; then
                  if grep -aqF '${tauBuildRevisionPlaceholder}' "$path"; then
                    echo "error: revision placeholder still present in $path after bbe" >&2
                    exit 1
                  fi
                  revision_hits=$((revision_hits + 1))
                fi
                if [ "$had_date" = 1 ]; then
                  if grep -aqF '${tauBuildDatePlaceholder}' "$path"; then
                    echo "error: date placeholder still present in $path after bbe" >&2
                    exit 1
                  fi
                  date_hits=$((date_hits + 1))
                fi
              done
              if [ "$revision_hits" = 0 ]; then
                echo "error: revision placeholder '${tauBuildRevisionPlaceholder}' not found in any executable under $out" >&2
                echo "       (likely the compiler optimized it out — check crates/tau-harness/src/version.rs)" >&2
                exit 1
              fi
              if [ "$date_hits" = 0 ]; then
                echo "error: date placeholder '${tauBuildDatePlaceholder}' not found in any executable under $out" >&2
                echo "       (likely the compiler optimized it out — check crates/tau-harness/src/version.rs)" >&2
                exit 1
              fi
              ${pkgs.lib.optionalString pkgs.stdenv.hostPlatform.isLinux ''
                # Wild keeps x86_64 Linux links for this large binary fast. Fail
                # rather than allowing a shared build override to disable it again.
                if ${pkgs.binutils}/bin/readelf --file-header "$out/bin/tau" |
                  grep -qF 'Advanced Micro Devices X86-64'
                then
                  if ! ${pkgs.binutils}/bin/readelf --string-dump .comment "$out/bin/tau" |
                    grep -qF 'Linker: Wild '
                  then
                    echo "error: x86_64 Linux $out/bin/tau was not linked with Wild" >&2
                    exit 1
                  fi
                fi
              ''}
              mkdir -p "$out/share"
              cp -r ${./share} "$out/share/tau"
            '';

            postFixup = pkgs.lib.optionalString pkgs.stdenv.hostPlatform.isDarwin ''
              # Both metadata replacement and standard fixups must precede
              # signing. signingUtils replaces the inode to avoid cached seals.
              source ${pkgs.darwin.signingUtils}
              sign "$out/bin/tau"
              "$out/bin/tau" --version
            '';
          };

        multiBuild = (flakeboxLib.craneMultiBuild { }) (
          craneLib':
          let
            ciProfile = craneLib'.cargoProfile == "ci";
            craneLib = craneLib'.overrideArgs {
              pname = projectName;
              src = buildSrc;
              nativeBuildInputs = [ ];
              env = {
                RUSTDOCFLAGS = "-D warnings";
                SSL_CERT_FILE = "${pkgs.cacert}/etc/ssl/certs/ca-bundle.crt";
              }
              // pkgs.lib.optionalAttrs ciProfile {
                CARGO_TERM_QUIET = "true";
              };
            };
            # Keep the feature graph identical across the workspace build and
            # every nextest invocation so filtered lanes reuse the same binaries.
            testWorkspaceArgs = "--workspace --features dpc-tau-harness/codemode-integration-tests,dpc-tau-e2e-tests/codemode-integration-tests";
            workspaceBuildCommand = "cargo build --profile $CARGO_PROFILE --locked ${testWorkspaceArgs} --all-targets";
            workspaceCheckCommand = "cargo check --profile $CARGO_PROFILE --locked --workspace";
            workspaceDocsCommand = "cargo doc --profile $CARGO_PROFILE --workspace --locked --no-deps";
          in
          rec {
            # Independent lockfiles aren't covered by a workspace audit. Keep
            # both the DB and the tool out of the workspace artifact chain.
            cargoAudit =
              let
                locks = [
                  "Cargo.lock"
                  "nix/diagnostics/agent-performance/Cargo.lock"
                  "nix/diagnostics/quota-extractor/Cargo.lock"
                  "utils/install-linked-specs-skills/Cargo.lock"
                  "utils/invalid-tool-calls/Cargo.lock"
                ];
              in
              pkgs.runCommand "tau-cargo-audit" { } ''
                failed=0
                ${pkgs.lib.concatMapStringsSep "\n" (lock: ''
                  echo "Auditing ${lock}"
                  # Keep warnings visible even when Nix caches successful checks.
                  ${pkgs.cargo-audit}/bin/cargo-audit audit --deny warnings --no-yanked -n \
                    -d ${inputs.advisory-db} -f ${./. + "/${lock}"} || failed=1
                '') locks}
                test "$failed" = 0
                touch "$out"
              '';

            cargoDeny = craneLib.cargoDeny {
              # Reuse buildSrc and its vendor tree; only policy needs this file.
              preBuild = "cp ${./deny.toml} deny.toml";
              cargoDenyExtraArgs = "--frozen";
              cargoDenyChecks = "bans sources";
            };

            # Docs compute ordinary dependencies in check mode, so retain both
            # normal-build and check-mode dependency artifacts.
            workspaceDeps = craneLib.buildDepsOnly {
              pname = "${projectName}-workspace";
              # Crane replaces workspace sources with stubs here. Lint the
              # actual workspace below rather than reporting unused stub dependencies.
              env = pkgs.lib.optionalAttrs ciProfile { CARGO_BUILD_WARNINGS = "allow"; };
              buildPhaseCargoCommand = ''
                ${workspaceBuildCommand}
                ${workspaceCheckCommand}
              '';
              cargoBuildCommand = "dontuse";
              cargoCheckCommand = "dontuse";
              doCheck = false;
            };

            # This artifact-producing build is the only workspace gate that
            # tests consume. Docs and Clippy remain required terminal gates.
            workspace = craneLib.mkCargoDerivation {
              pname = "${projectName}-workspace";
              cargoArtifacts = workspaceDeps;
              buildPhaseCargoCommand =
                (pkgs.lib.optionalString ciProfile ''
                  # Test targets can mask dependencies that belong in dev-dependencies.
                  CARGO_BUILD_WARNINGS=deny ${workspaceCheckCommand}
                '')
                + workspaceBuildCommand;
              doCheck = false;
            };

            workspaceDocs = craneLib.mkCargoDerivation {
              pname = "${projectName}-workspace-docs";
              cargoArtifacts = workspaceDeps;
              buildPhaseCargoCommand = workspaceDocsCommand;
              doCheck = false;
              doInstallCargoArtifacts = false;
            };

            tests = craneLib.cargoNextest {
              cargoArtifacts = workspace;
              cargoNextestExtraArgs = "${testWorkspaceArgs} ${nextestReporterArgs}";
              # PTY E2E fixtures execute the candidate universal binary for
              # their UI and component subprocesses. Nextest does not require
              # that executable, so fail if the workspace artifact omitted it
              # rather than accidentally running a PATH binary.
              preCheck = ''
                ${nextestBuildBudget}
                test -x "$PWD/target/$CARGO_PROFILE/tau"
              '';
              # This terminal gate has no downstream Cargo consumer. Exporting
              # its target directory would recompress about 3 GiB after every run.
              doInstallCargoArtifacts = false;
              nativeBuildInputs = [
                pkgs.git
                pkgs.ripgrep
                pkgs.util-linux
              ];
              postCheck = ''
                # Poison every ambient startup transport. The fixture must ignore
                # them (including runtime settings reloads and secret discovery)
                # and still prove its exact extension allowlist.
                export TAU_ENABLE_EXTENSIONS=core-shell
                export TAU_EXTENSION_CLI_OVERRIDES='["EnableAll"]'
                export TAU_ROLE_CLI_OVERRIDES='["DisableAll"]'
                  export TAU_HARNESS_CONFIG_OVERRIDES='[{"key":"agents.default_role","raw_value":"missing"}]'
                  export TAU_STARTUP_ROLE=missing
                   env 'TAU_SECRET_BAD@=poison' cargo nextest run --locked \
                     ${testWorkspaceArgs} \
                     --cargo-profile $CARGO_PROFILE \
                     --no-tests=fail \
                     ${nextestReporterArgs} \
                     -E 'package(dpc-tau-e2e-tests) & (binary(deterministic_provider) | binary(cancellation_liveness))'
                 if test "$(uname -s)" = Linux; then
                    # Run the exact workspace-built candidate against a
                    # fixture-owned loopback HTTP/SSE server. Check before
                    # exporting: without the path, the E2E tests skip.
                    test -x "$PWD/target/$CARGO_PROFILE/tau-ext-provider-builtin"
                    export TAU_E2E_PROVIDER_BUILTIN_BIN="$PWD/target/$CARGO_PROFILE/tau-ext-provider-builtin"
                   # The provider's documented additive-CA input accepts only
                   # certificate PEM blocks. Nix's source bundle also carries
                   # NSS trust labels, so derive the narrow fixture input here.
                   export TAU_E2E_PROVIDER_CA_BUNDLE="$TMPDIR/provider-builtin-e2e-ca.pem"
                   sed -n '/^-----BEGIN CERTIFICATE-----$/,/^-----END CERTIFICATE-----$/p' \
                     "${pkgs.cacert}/etc/ssl/certs/ca-bundle.crt" \
                     > "$TAU_E2E_PROVIDER_CA_BUNDLE"
                   test -s "$TAU_E2E_PROVIDER_CA_BUNDLE"
                   env 'TAU_SECRET_BAD@=poison' cargo nextest run --locked \
                      ${testWorkspaceArgs} \
                      --cargo-profile $CARGO_PROFILE \
                      --no-tests=fail \
                      ${nextestReporterArgs} \
                      -E 'package(dpc-tau-e2e-tests) & binary(provider_builtin_retry)'
                   unset TAU_E2E_PROVIDER_BUILTIN_BIN TAU_E2E_PROVIDER_CA_BUNDLE
                 fi
                  # The PTY gate must spawn the exact workspace-built universal
                  # binary from this Cargo profile, not a user PATH entry.
                 export TAU_E2E_TAU_BIN="$PWD/target/$CARGO_PROFILE/tau"
                  test -x "$TAU_E2E_TAU_BIN"
                  env 'TAU_SECRET_BAD@=poison' cargo nextest run --locked \
                    ${testWorkspaceArgs} \
                    --cargo-profile $CARGO_PROFILE \
                    --no-tests=fail \
                    ${nextestReporterArgs} \
                    -E 'package(dpc-tau-e2e-tests) & (binary(core_resume) | binary(core_shell_resume))'
              '';
            };

            clippy = craneLib.cargoClippy {
              cargoArtifacts = workspaceDeps;
              cargoClippyExtraArgs = "--all-targets -- -D warnings -D clippy::debug_assert_with_mut_call";
              # Clippy consumes prebuilt dependencies but is a terminal gate;
              # do not export its post-check target directory.
              doInstallCargoArtifacts = false;
            };

            workspaceDepsCcov = craneLib.buildDepsOnly {
              pname = "${projectName}-workspace-ccov";
              buildPhaseCargoCommand = ''
                source <(cargo llvm-cov show-env --export-prefix)
                cargo build --locked --workspace --all-targets --profile $CARGO_PROFILE
              '';
              cargoBuildCommand = "dontuse";
              cargoCheckCommand = "dontuse";
              nativeBuildInputs = [ pkgs.cargo-llvm-cov ];
              doCheck = false;
            };

            workspaceCcov = craneLib.buildWorkspace {
              pname = "${projectName}-workspace-ccov";
              cargoArtifacts = workspaceDepsCcov;
              buildPhaseCargoCommand = ''
                source <(cargo llvm-cov show-env --export-prefix)
                cargo build --locked --workspace --all-targets --profile $CARGO_PROFILE
              '';
              nativeBuildInputs = [ pkgs.cargo-llvm-cov ];
              doCheck = false;
            };

            testsCcov = craneLib.mkCargoDerivation {
              pname = "${projectName}-tests-ccov";
              cargoArtifacts = workspaceCcov;
              buildPhaseCargoCommand = ''
                ${nextestBuildBudget}
                source <(cargo llvm-cov show-env --export-prefix)
                cargo nextest run --locked --workspace --all-targets --profile coverage --cargo-profile $CARGO_PROFILE ${nextestReporterArgs}
                mkdir -p $out
                cargo llvm-cov report --profile $CARGO_PROFILE --lcov --output-path $out/lcov.info
                test -s $out/lcov.info
              '';
              doInstallCargoArtifacts = false;
              nativeBuildInputs = [
                pkgs.cargo-llvm-cov
                pkgs.cargo-nextest
                pkgs.ripgrep
                pkgs.util-linux
              ];
              doCheck = false;
            };

            # cargo-crap reads source and explicit LCOV only. Keep cargoArtifacts
            # explicitly null below: enhanced Crane may otherwise infer and unpack
            # compiled artifacts which none of these derivations consume.
            crapReport = craneLib.mkCargoDerivation {
              pname = "${projectName}-cargo-crap-ccov-report";
              cargoArtifacts = null;
              buildPhaseCargoCommand = ''
                test -s ${testsCcov}/lcov.info
                mkdir -p $out
                ${cargoCrap}/bin/cargo-crap \
                  --workspace \
                  --lcov ${testsCcov}/lcov.info \
                  --threshold 30 \
                  --top 100 \
                  --min 50 \
                  --format markdown \
                  --output $out/cargo-crap.md
                cp ${testsCcov}/lcov.info $out/lcov.info
              '';
              doInstallCargoArtifacts = false;
              nativeBuildInputs = [ cargoCrap ];
              doCheck = false;
            };

            # Duplicate detection is a separate, coverage-free inventory. All
            # lanes share production-only exclusions from .cargo-crap.toml.
            crapDuplicates = craneLib.mkCargoDerivation {
              pname = "${projectName}-cargo-crap-duplicates";
              cargoArtifacts = null;
              buildPhaseCargoCommand = ''
                bash ${./.config/selfci/test-cargo-crap-exclusions.sh} \
                  ${cargoCrap}/bin/cargo-crap "$PWD/.cargo-crap.toml"
                mkdir -p $out
                args=(
                  --workspace
                  --duplicates
                  --top 0
                )
                ${cargoCrap}/bin/cargo-crap "''${args[@]}" \
                  --format human --output $out/duplicates.txt
                ${cargoCrap}/bin/cargo-crap "''${args[@]}" \
                  --format json --output $out/duplicates.json
              '';
              doInstallCargoArtifacts = false;
              nativeBuildInputs = [ cargoCrap ];
              doCheck = false;
            };

            crapAbsolute = craneLib.mkCargoDerivation {
              pname = "${projectName}-cargo-crap-ccov-absolute";
              cargoArtifacts = null;
              buildPhaseCargoCommand = ''
                test -s ${testsCcov}/lcov.info
                ${cargoCrap}/bin/cargo-crap \
                  --workspace \
                  --lcov ${testsCcov}/lcov.info \
                  --min 100 \
                  --format github \
                  --fail-above
                mkdir -p $out
                cp ${testsCcov}/lcov.info $out/lcov.info
              '';
              doInstallCargoArtifacts = false;
              nativeBuildInputs = [ cargoCrap ];
              doCheck = false;
            };

            crap = pkgs.runCommand "${projectName}-cargo-crap-ccov" { } ''
              mkdir -p $out
              ln -s ${crapAbsolute} $out/absolute
              cp ${crapAbsolute}/lcov.info $out/lcov.info
            '';

            tauDeps = craneLib.buildDepsOnly {
              cargoExtraArgs = "-p dpc-tau";
            };

            tau = replaceTauBuildInfo (
              craneLib.buildPackage (
                {
                  cargoArtifacts = tauDeps;
                  cargoExtraArgs = "-p dpc-tau";
                }
                // pkgs.lib.optionalAttrs (craneLib.cargoProfile == "release") {
                  # Keep the final command, wall time, and peak RSS visible in
                  # release logs without changing dev/CI profile semantics.
                  cargoBuildCommand = "${pkgs.time}/bin/time -v cargo build --release --locked";
                  nativeBuildInputs = [ pkgs.time ];
                }
              )
            );
          }
        );

        site = pkgs.runCommand "tau-agent-site" { } ''
          mkdir -p $out/share/tau-agent-site
          cp -r ${./site}/* $out/share/tau-agent-site/
        '';

        release-archives =
          pkgs.runCommand "${projectName}-release-archives"
            {
              nativeBuildInputs = [
                pkgs.gnutar
                pkgs.gzip
              ];
            }
            ''
              mkdir -p $out

              archive_dir=${projectName}-${multiBuild.x86_64-linux.release.tau.version}-x86_64-unknown-linux-gnu
              mkdir -p "$archive_dir"
              cp ${multiBuild.x86_64-linux.release.tau}/bin/tau "$archive_dir/tau"
              chmod 755 "$archive_dir/tau"
              tar --sort=name \
                --mtime='@1' \
                --owner=0 \
                --group=0 \
                --numeric-owner \
                -czf $out/$archive_dir.tar.gz \
                "$archive_dir"

              archive_dir=${projectName}-${multiBuild.aarch64-linux.release.tau.version}-aarch64-unknown-linux-gnu
              mkdir -p "$archive_dir"
              cp ${multiBuild.aarch64-linux.release.tau}/bin/tau "$archive_dir/tau"
              chmod 755 "$archive_dir/tau"
              tar --sort=name \
                --mtime='@1' \
                --owner=0 \
                --group=0 \
                --numeric-owner \
                -czf $out/$archive_dir.tar.gz \
                "$archive_dir"
            '';
        vale = pkgs.callPackage ./nix/pkgs/vale-check.nix { };
      in
      {
        packages = {
          inherit vale;
          install-linked-specs-skills = installLinkedSpecsSkills;
          invalid-tool-calls = invalidToolCalls;
          linked-specs-skills-check = projectSkills.check;
          release-check-tau-version = tauCheckPackage.passthru.tests.version;
          release-check-tau-provenance = tauProvenanceCheck;
          release-check-tau-dirty-provenance = tauDirtyProvenanceCheck;
          default = tauPackage;
          tau = tauPackage;
          site = site;
          "cargo-crap" = cargoCrap;
          inherit diagnostics;
          context-diagnostics = contextDiagnostics;
          inherit (tau-ext-discord.packages.${system}) tau-ext-discord;
          tau-ext-gccp = tau-ext-gccp.packages.${system}.default;
          tau-ext-github-standalone = tau-ext-github-standalone.packages.${system}.default;
          inherit (tau-ext-github-watch.packages.${system}) tau-ext-github-watch;
          inherit (tau-ext-notion.packages.${system}) tau-ext-notion;
          inherit (tau-ext-pim.packages.${system}) tau-ext-pim;
          inherit (tau-ext-rhai.packages.${system}) tau-ext-rhai;
          inherit (tau-ext-rostra.packages.${system}) tau-ext-rostra;
          inherit (tau-ext-slack.packages.${system}) tau-ext-slack;
          inherit (tau-ext-swarm.packages.${system}) tau-ext-swarm;
          inherit (tau-ext-telegram.packages.${system})
            tau-ext-telegram
            tau-telegram-gateway
            ;
          inherit (tau-ext-xmpp.packages.${system}) tau-ext-xmpp;
          inherit (tau-ext-zulip.packages.${system}) tau-ext-zulip;
        }
        // diagnosticFixtures
        // pkgs.lib.optionalAttrs pkgs.stdenv.hostPlatform.isLinux {
          inherit release-archives;
          tau-ext-acp = tau-ext-acp.packages.${system}.default;
          tau-ext-avatar = tau-ext-avatar.packages.${system}.default;
          tau-ext-vm = tau-ext-vm.packages.${system}.default;
          tau-ext-vm-crosvm = tau-ext-vm.packages.${system}.crosvm;
        };

        ci = {
          inherit (multiBuild.ci)
            cargoAudit
            cargoDeny
            workspace
            workspaceDocs
            clippy
            tests
            workspaceCcov
            testsCcov
            crapReport
            crapDuplicates
            crapAbsolute
            crap
            ;
        };

        # CI selects checks explicitly; adding a flake check does not add a CI gate.
        checks = {
          inherit vale;
          linked-specs-skills = projectSkills.check;
          wake = pkgs.runCommand "tau-wake" { nativeBuildInputs = [ pkgs.tlaplus18 ]; } ''
            cp ${./crates/tau-harness/models/Wake.tla} Wake.tla
            cp ${./crates/tau-harness/models/Wake.cfg} Wake.cfg
            tlc -workers 1 -seed 1 -fp 0 -config Wake.cfg Wake.tla
            touch "$out"
          '';
        };

        legacyPackages = multiBuild;

        devShells = flakeboxLib.mkShells {
          channel = "stable";
          # Use CARGO_TERM_QUIET=false cargo ... to restore progress output.
          CARGO_TERM_QUIET = "true";
          NEXTEST_SHOW_PROGRESS = "none";
          NEXTEST_STATUS_LEVEL = "none";
          packages = [
            cargoCrap
            flakeboxCheckers
            installLinkedSpecsSkills
            invalidToolCalls
            pkgs.actionlint
            pkgs.shellcheck
            pkgs.jq
            pkgs.coreutils
            pkgs.cargo-machete
            pkgs.cargo-nextest
            pkgs.taplo
            pkgs.python3
          ];
          shellHook = ''
            install-linked-specs-skills "${projectSkills.skills}/share/agents/skills"
          '';
        };
      }
    );
}
