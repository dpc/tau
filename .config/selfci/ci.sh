#!/usr/bin/env bash
set -eou pipefail

# Standard CI must not build repository Rust in release profiles, directly or
# transitively, including TAU_CI_FULL. See specs/GATE-selfci-no-rust-release-builds.md.
# Keep release/publication verification outside this development loop; see
# docs/sdk-releases.md and docs/ci-timing-budgets.md before adding expensive gates
# or changing budgets.

# Keep the existing diagnostic thresholds and tighten the YAML safety nets
# per instance. See docs/ci-timing-budgets.md for measurements and warmup.
# Child relative limits only warn: cache/load variation is not yet controlled
# well enough to justify percentage-based failures, even for multi-second work.
function job_lint() {
  # Tests of test infrastructure must be opt-in behind an environment variable,
  # not run during standard CI. Use TAU_CI_TEST_INFRA=1 only when that
  # infrastructure changes. Real source checks below stay unconditional.
  if [[ "${TAU_CI_TEST_INFRA:-0}" == "1" ]]; then
    selfci step start "test infrastructure regressions" --deadline-warn 1m --deadline-fail 90s
    if ! ast-grep test --config sgconfig.yml; then
      selfci step fail
    fi
    if ! .config/ast-grep/test-rust-struct-field-limit.sh; then
      selfci step fail
    fi
    if ! .config/ast-grep/test-debug-assert-acknowledgments.sh; then
      selfci step fail
    fi
    if ! .config/ast-grep/test-path-filters.sh; then
      selfci step fail
    fi
    if ! .config/selfci/test-rust-physical-line-limit.sh; then
      selfci step fail
    fi
    if ! python3 .config/selfci/test-orchestration.py; then
      selfci step fail
    fi
  fi

  selfci step start "ast-grep scan" --deadline-warn 1m --deadline-fail 90s
  if ! ast-grep scan --error --off=limit-rust-struct-fields --config sgconfig.yml; then
    selfci step fail
  fi
  if ! .config/ast-grep/check-debug-assert-acknowledgments.sh; then
    selfci step fail
  fi
  if ! .config/ast-grep/check-rust-struct-field-limit.py; then
    selfci step fail
  fi
  selfci step start "Rust physical line limit" --deadline-warn 1m --deadline-fail 90s
  if ! .config/selfci/check-rust-physical-line-limit.sh; then
    selfci step fail
  fi

  selfci step start "treefmt" --deadline-warn 30s --deadline-fail 1m
  if ! treefmt --ci ; then
    selfci step fail
  fi

  selfci step start "Linked Specs project skills" --deadline-warn 1m --deadline-fail 90s
  if ! nix build -L --no-link .#linked-specs-skills-check; then
    selfci step fail
  fi

  selfci step start "quota extractor fixtures" --deadline-warn 1m --deadline-fail 90s
  if ! nix shell .#diagnostics -c tau-diagnostics-cargo test --profile dev --manifest-path .agents/skills/tau-qodq/extract_quota.rs; then
    selfci step fail
  fi

  selfci step start "agent performance chart fixtures" --deadline-warn 1m --deadline-fail 90s
  if ! nix shell .#diagnostics -c tau-diagnostics-cargo test --profile dev --manifest-path .agents/skills/tau-agent-performance/chart_performance.rs; then
    selfci step fail
  fi

  selfci step start "context distribution fixtures and rendering" --deadline-warn 1m --deadline-fail 90s
  if ! nix shell .#context-diagnostics -c tau-context-diagnostics \
    -m unittest discover -s .agents/skills/tau-context-distributions -p 'test_*.py'; then
    selfci step fail
  fi

  selfci step start "native packaging unit tests" --deadline-warn 1m --deadline-fail 90s
  if ! python3 packaging/test_native.py; then
    selfci step fail
  fi
  if ! python3 packaging/test_build.py; then
    selfci step fail
  fi
  if ! python3 packaging/test_complete.py; then
    selfci step fail
  fi
  if ! python3 packaging/test_publish.py; then
    selfci step fail
  fi

  # Source-only duplicate inventory; candidate counts are advisory, but a
  # failed analysis must fail the job rather than silently drop the report.
  selfci step start "Nix cargo-crap duplicate inventory" --deadline-warn 1m --deadline-fail 90s
  if ! nix build -L --no-link .#ci.crapDuplicates; then
    selfci step fail
  fi
}

function job_cargo() {
  selfci step start "Cargo.lock up-to-date" --deadline-warn 1m --deadline-fail 90s
  if ! cargo update --workspace --locked -q; then
    selfci step fail
  fi

  # Submit the independent workspace gates together.
  selfci step start "Nix cargo checks" --deadline-warn 2m --deadline-fail 5m
  if ! nix build -L --no-link \
    .#ci.workspace \
    .#ci.workspaceDocs \
    .#ci.clippy \
    .#ci.tests
  then
    selfci step fail
  fi

  if [[ "${TAU_CI_FULL:-false}" == "true" ]]; then
    # The report inventories current debt while the aggregate applies the
    # blocking absolute CRAP gate.
    selfci step start "Nix cargo-crap checks" --deadline-warn 1m
    if ! nix build -L --no-link \
      .#ci.crapReport \
      .#ci.crap
    then
      selfci step fail
    fi
  fi
}

function job_package() {
  selfci step start "Nix package checks" --deadline-warn 1m --deadline-fail 4m
  if ! nix flake check -L --no-update-lock-file; then
    selfci step fail
  fi
}

function job_site() {
  selfci step start "site" --deadline-warn 1m --deadline-fail 2m
  nix build -L .#site
}

case "$SELFCI_JOB_NAME" in
  main)
    selfci job start "lint" --deadline-warn 90s --deadline-fail 3m
    selfci job start "cargo" --deadline-warn 2m
    selfci job start "package" --deadline-warn 2m --deadline-fail 4m
    selfci job start "site" --deadline-warn 2m --deadline-fail 2m30s
    ;;
  cargo)
    job_cargo
    ;;
  package)
    job_package
    ;;
  lint)
    export -f job_lint
    nix develop -c bash -c "job_lint"
    ;;
  site)
    job_site
    ;;
  *)
    echo "Unknown job: $SELFCI_JOB_NAME"
    exit 1
    ;;
esac
