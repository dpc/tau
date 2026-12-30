# Project-local just extensions for flakebox.

# Lint the user-facing Markdown selected by the Vale flake check.
vale:
    nix build -L --no-link --no-update-lock-file .#vale

# Refresh RustSec without changing the pinned replay (nix build .#ci.cargoAudit).
audit-latest:
    #!/usr/bin/env bash
    set -euo pipefail
    tmp=$(mktemp -d)
    trap 'rm -rf "$tmp"' EXIT
    if ! timeout -k 2s 20s nix flake update advisory-db --output-lock-file "$tmp/flake.lock"; then
      echo "RustSec refresh failed; fresh audit unavailable" >&2
      exit 1
    fi
    jq -er '"RustSec snapshot: " + .nodes["advisory-db"].locked.rev' "$tmp/flake.lock"
    nix build -L --no-link --reference-lock-file "$tmp/flake.lock" --no-update-lock-file .#ci.cargoAudit
