#!/usr/bin/env bash
set -eou pipefail
export CARGO_TERM_QUIET=true

# Standard CI must not build Tau product Rust code in release profiles, directly or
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
    if ! .config/ast-grep/test-path-filters.sh; then
      selfci step fail
    fi
    if ! python3 .config/selfci/test-orchestration.py; then
      selfci step fail
    fi
  fi

  selfci step start "ast-grep scan" --deadline-warn 1m --deadline-fail 90s
  if ! ast-grep scan --error --config sgconfig.yml; then
    selfci step fail
  fi
  selfci step start "Rust struct field limit" --deadline-warn 1m --deadline-fail 90s
  if ! flakebox-enforce-rust-struct-field-limit --max-fields 30; then
    selfci step fail
  fi
  selfci step start "Rust physical line limit" --deadline-warn 1m --deadline-fail 90s
  if ! flakebox-enforce-rust-physical-line-limit --max-lines 10000; then
    selfci step fail
  fi

  selfci step start "GitHub Actions workflows"
  if ! actionlint; then
    selfci step fail
  fi

  # Project-owned maintenance scripts, not generated hooks or test data.
  selfci step start "ShellCheck"
  if ! shellcheck .config/ast-grep/*.sh .config/selfci/*.sh; then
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

  selfci step start "Nix diagnostic fixtures" --deadline-warn 1m --deadline-fail 90s
  if ! nix build -L --no-link \
    .#quota-extractor-fixtures \
    .#agent-performance-fixtures \
    .#context-distribution-fixtures; then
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
}

function job_deps() {
  selfci step start "unused dependencies"
  if ! cargo machete; then
    selfci step fail
  fi

  selfci step start "workspace dependency policy"
  if ! nix build -L --no-link .#ci.cargoDeny; then
    selfci step fail
  fi

  # Leave room for the timeout, kill grace and reporting under the 5m30s
  # job deadline, even after slow dev-shell setup or a cold policy check.
  selfci step start "fresh RustSec audit"
  if (( EPOCHSECONDS - deps_started >= 240 )); then
    echo "Fresh RustSec audit unavailable: insufficient job time remaining" >&2
    selfci step fail --ignore
  elif ! timeout -k 5s 60s just audit-latest; then
    echo "RustSec audit reported findings or could not complete; see log above" >&2
    selfci step fail --ignore
  fi
}

function job_cargo() {
  selfci step start "Cargo.lock up-to-date" --deadline-warn 1m --deadline-fail 90s
  if ! cargo update --workspace --locked -q; then
    selfci step fail
  fi

  # Keep the existing combined warning and failure budgets across both steps.
  local warn_after=120 fail_after=300 started=${BASH_MONOSECONDS:-$SECONDS}
  selfci step start "Nix cargo pre-build" --deadline-warn "${warn_after}s" --deadline-fail "${fail_after}s"
  if ! nix build -L --no-link \
    .#ci.workspace \
    .#ci.workspaceDocs \
    .#ci.clippy
  then
    selfci step fail
    return
  fi

  # ci.tests consumes the workspace artifact, but Nix and Nextest still do
  # their own setup. Do not call this step if the pre-build failed.
  # Charge a full second for the clock's whole-second resolution.
  local elapsed=$((${BASH_MONOSECONDS:-$SECONDS} - started + 1))
  if (( elapsed >= fail_after )); then
    echo "Nix cargo checks exhausted the shared 5m budget before tests" >&2
    selfci step fail
    return
  fi
  # The step transition can race the old warning near its deadline.
  local warn_remaining=$((warn_after - elapsed))
  if (( warn_remaining < 1 )); then
    warn_remaining=1
  fi
  selfci step start "Nix cargo tests" \
    --deadline-warn "${warn_remaining}s" --deadline-fail "$((fail_after - elapsed))s"
  if ! nix build -L --no-link .#ci.tests; then
    selfci step fail
  fi

  if [[ "${TAU_CI_FULL:-false}" == "true" ]]; then
    # Source-only duplicate inventory; candidate counts are advisory, but a
    # failed analysis must fail the job rather than silently drop the report.
    selfci step start "Nix cargo-crap duplicate inventory" --deadline-warn 1m --deadline-fail 90s
    if ! nix build -L --no-link .#ci.crapDuplicates; then
      selfci step fail
    fi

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

function job_site() {
  selfci step start "site" --deadline-warn 1m --deadline-fail 2m
  nix build -L .#site
}

case "$SELFCI_JOB_NAME" in
  main)
    selfci job start "lint" --deadline-warn 90s --deadline-fail 3m
    selfci job start "cargo" --deadline-warn 2m
    selfci job start "deps"
    selfci job start "site" --deadline-warn 2m --deadline-fail 2m30s
    ;;
  deps)
    export deps_started=$EPOCHSECONDS
    export -f job_deps
    nix develop -c bash -c "job_deps"
    ;;
  cargo)
    job_cargo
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
