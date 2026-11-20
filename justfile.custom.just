# Project-local just extensions for flakebox.

# Lint the user-facing Markdown selected by the Vale flake check.
vale:
    nix build -L --no-link --no-update-lock-file .#vale
