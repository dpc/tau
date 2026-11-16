#!/usr/bin/env bash
set -eou pipefail

# Every Nix realization passes through the transitive release-profile guard.
function ci_nix() {
  python3 .config/selfci/nix.py "$@"
}
export -f ci_nix

# Keep one diagnostic threshold per scope: CLI thresholds add to YAML limits,
# so job/step defaults live here rather than in ci.yaml. New starts need a
# warning too; these are not hard limits inferred from warm-cache timings.
function job_lint() {
  selfci step start "ast-grep rule tests" --deadline-warn 1m
  if ! ast-grep test --config sgconfig.yml; then
    selfci step fail
  fi

  selfci step start "ast-grep scan" --deadline-warn 1m
  if ! ast-grep scan --error --off=limit-rust-struct-fields --config sgconfig.yml; then
    selfci step fail
  fi
  if ! .config/ast-grep/test-rust-struct-field-limit.sh; then
    selfci step fail
  fi
  if ! .config/ast-grep/check-rust-struct-field-limit.py; then
    selfci step fail
  fi
  if ! .config/ast-grep/test-debug-assert-acknowledgments.sh; then
    selfci step fail
  fi
  if ! .config/ast-grep/test-path-filters.sh; then
    selfci step fail
  fi
  selfci step start "Rust physical line limit" --deadline-warn 1m
  if ! .config/selfci/test-rust-physical-line-limit.sh; then
    selfci step fail
  fi
  if ! .config/selfci/check-rust-physical-line-limit.sh; then
    selfci step fail
  fi

  selfci step start "crates.io package metadata" --deadline-warn 1m
  if ! .config/selfci/check-crates-io-packages.py; then
    selfci step fail
  fi

  selfci step start "treefmt" --deadline-warn 30s
  if ! treefmt --ci ; then
    selfci step fail
  fi

  selfci step start "Linked Specs project skills" --deadline-warn 1m
  if ! ci_nix build -L --no-link .#linked-specs-skills-check; then
    selfci step fail
  fi

  selfci step start "quota extractor fixtures" --deadline-warn 1m
  if ! ci_nix shell .#diagnostics -c tau-diagnostics-cargo test --profile dev --manifest-path .agents/skills/tau-qodq/extract_quota.rs; then
    selfci step fail
  fi

  selfci step start "agent performance chart fixtures" --deadline-warn 1m
  if ! ci_nix shell .#diagnostics -c tau-diagnostics-cargo test --profile dev --manifest-path .agents/skills/tau-agent-performance/chart_performance.rs; then
    selfci step fail
  fi

  selfci step start "context distribution fixtures and rendering" --deadline-warn 1m
  if ! ci_nix shell .#context-diagnostics -c tau-context-diagnostics \
    -m unittest discover -s .agents/skills/tau-context-distributions -p 'test_*.py'; then
    selfci step fail
  fi

  selfci step start "native packaging unit tests" --deadline-warn 1m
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

  selfci step start "package build metadata regression" --deadline-warn 45s
  if ! python3 .config/selfci/check-build-metadata.py; then
    selfci step fail
  fi

  # Source-only duplicate inventory; candidate counts are advisory, but a
  # failed analysis must fail the job rather than silently drop the report.
  selfci step start "Nix cargo-crap duplicate inventory" --deadline-warn 1m
  if ! ci_nix build -L --no-link .#ci.crapDuplicates; then
    selfci step fail
  fi
}

function job_cargo() {
  selfci step start "SelfCI release-build gate regression" --deadline-warn 1m
  if ! python3 .config/selfci/test-no-release.py; then
    selfci step fail
  fi

  selfci step start "Cargo.lock up-to-date" --deadline-warn 1m
  if ! cargo update --workspace --locked -q; then
    selfci step fail
  fi

  # Submit the independent workspace gates together.
  selfci step start "Nix cargo checks" --deadline-warn 2m
  if ! ci_nix build -L --no-link \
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
    if ! ci_nix build -L --no-link \
      .#ci.crapReport \
      .#ci.crap
    then
      selfci step fail
    fi
  fi
}

function job_package() {
  selfci step start "Nix package checks" --deadline-warn 1m
  if ! ci_nix flake check -L --no-update-lock-file; then
    selfci step fail
  fi
}

function job_site() {
  selfci step start "site" --deadline-warn 1m
  ci_nix build -L .#site
}

case "$SELFCI_JOB_NAME" in
  main)
    selfci job start "lint" --deadline-warn 90s
    selfci job start "cargo" --deadline-warn 2m
    selfci job start "package" --deadline-warn 2m
    selfci job start "site" --deadline-warn 2m
    ;;
  cargo)
    job_cargo
    ;;
  package)
    job_package
    ;;
  lint)
    export -f job_lint
    ci_nix develop -c bash -c "job_lint"
    ;;
  site)
    job_site
    ;;
  *)
    echo "Unknown job: $SELFCI_JOB_NAME"
    exit 1
    ;;
esac
