#!/usr/bin/env bash
set -euo pipefail

workspace=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

registry_consumer=false
if [[ "${1:-}" == "--registry" ]]; then
  registry_consumer=true
  shift
fi
if (($# != 0)); then
  echo "usage: $0 [--registry]" >&2
  exit 2
fi

packages=(
  dpc-tau-actions
  dpc-tau-blocking-notify-channel
  dpc-tau-proto
  dpc-tau-client
  dpc-tau-skills
  dpc-tau-template
)
core_msrv_nixpkgs=github:NixOS/nixpkgs/b6018f87da91d19d0ab4cf979885689b469cdd41
mixed_msrv_nixpkgs=github:NixOS/nixpkgs/2bf0e25ac62426473c58ab049e7bde5ce20e17d2

export CARGO_TARGET_DIR="$tmp/target"
export CARGO_TERM_COLOR=never
export CARGO_TERM_PROGRESS_WHEN=never

cd "$workspace"
if [[ "$registry_consumer" == false ]]; then
  # Check the publication closure and local build-script freshness before a
  # release, not every SelfCI run or the post-publication registry-only check.
  python3 .config/selfci/check-crates-io-packages.py
  python3 .config/selfci/check-build-metadata.py
fi
metadata=$(cargo metadata --format-version 1 --no-deps)
declare -A versions
for package in "${packages[@]}"; do
  versions["$package"]=$(
    python3 -c '
import json
import sys

package = sys.argv[1]
metadata = json.load(sys.stdin)
matches = [item["version"] for item in metadata["packages"] if item["name"] == package]
if len(matches) != 1:
    raise SystemExit(f"expected one metadata entry for {package}, found {len(matches)}")
print(matches[0])
' "$package" <<<"$metadata"
  )
done

if [[ "$registry_consumer" == false ]]; then
  cargo package \
    --locked \
    --allow-dirty \
    --no-verify \
    "${packages[@]/#/-p}"

  mkdir "$tmp/packages"
  for package in "${packages[@]}"; do
    version=${versions["$package"]}
    archive="$CARGO_TARGET_DIR/package/${package}-${version}.crate"
    test -f "$archive"
    tar -xzf "$archive" -C "$tmp/packages"

    manifest="$tmp/packages/${package}-${version}/Cargo.toml"
    python3 - "$package" "$manifest" "${versions[dpc-tau-actions]}" "${versions[dpc-tau-blocking-notify-channel]}" "${versions[dpc-tau-proto]}" <<'PY'
import pathlib
import sys
import tomllib

package = sys.argv[1]
manifest = tomllib.loads(pathlib.Path(sys.argv[2]).read_text())

# Match the exact package versions selected for this run, independently of
# the dependency requirements Cargo wrote into each archive.
actions, channel, proto = sys.argv[3:]
expected_internal_dependencies = {
    "dpc-tau-actions": {},
    "dpc-tau-template": {},
    "dpc-tau-blocking-notify-channel": {},
    "dpc-tau-proto": {
        "dpc-tau-actions": f"={actions}",
    },
    "dpc-tau-client": {
        "dpc-tau-blocking-notify-channel": f"={channel}",
        "dpc-tau-proto": f"={proto}",
    },
    "dpc-tau-skills": {
        "dpc-tau-proto": f"={proto}",
    },
}

def check_dependencies(table):
    for dependency, value in table.items():
        if isinstance(value, dict) and "path" in value:
            raise SystemExit(
                f"{package} package retains path dependency {dependency}"
            )

expected = expected_internal_dependencies[package]
actual_internal_dependency_names = set()

def check_internal_dependencies(table):
    for dependency, value in table.items():
        package_name = value.get("package", dependency) if isinstance(value, dict) else dependency
        if package_name.startswith("dpc-tau-"):
            version = value.get("version") if isinstance(value, dict) else value
            actual_internal_dependency_names.add(package_name)
            expected_version = expected.get(package_name)
            if version != expected_version:
                raise SystemExit(
                    f"{package} dependency {package_name} is {version!r}, "
                    f"expected exact {expected_version!r}"
                )

if manifest.get("workspace") is not None:
    raise SystemExit(f"{package} package retains workspace inheritance")

for key in ("dependencies", "dev-dependencies", "build-dependencies"):
    table = manifest.get(key, {})
    check_dependencies(table)
    check_internal_dependencies(table)
for target in manifest.get("target", {}).values():
    for key in ("dependencies", "dev-dependencies", "build-dependencies"):
        table = target.get(key, {})
        check_dependencies(table)
        check_internal_dependencies(table)

if actual_internal_dependency_names != set(expected):
    raise SystemExit(
        f"{package} internal dependency names are "
        f"{sorted(actual_internal_dependency_names)!r}, "
        f"expected exact closure {sorted(expected)!r}"
    )
PY
    test -f "$tmp/packages/${package}-${version}/README.md"
  done
fi

mkdir -p "$tmp/consumer/src"
cat >"$tmp/consumer/Cargo.toml" <<EOF
[package]
name = "tau-sdk-package-consumer"
version = "0.0.0"
edition = "2024"
rust-version = "1.91"
publish = false

[dependencies]
tau-actions = { package = "dpc-tau-actions", version = "=${versions[dpc-tau-actions]}" }
tau-blocking-notify-channel = { package = "dpc-tau-blocking-notify-channel", version = "=${versions[dpc-tau-blocking-notify-channel]}" }
tau-client = { package = "dpc-tau-client", version = "=${versions[dpc-tau-client]}" }
tau-proto = { package = "dpc-tau-proto", version = "=${versions[dpc-tau-proto]}" }
tau-template = { package = "dpc-tau-template", version = "=${versions[dpc-tau-template]}" }
serde_json = "1"

[build-dependencies]
tau-client = { package = "dpc-tau-client", version = "=${versions[dpc-tau-client]}", features = ["build"] }
EOF

if [[ "$registry_consumer" == false ]]; then
  cat >>"$tmp/consumer/Cargo.toml" <<EOF

[patch.crates-io]
dpc-tau-actions = { path = "$tmp/packages/dpc-tau-actions-${versions[dpc-tau-actions]}" }
dpc-tau-blocking-notify-channel = { path = "$tmp/packages/dpc-tau-blocking-notify-channel-${versions[dpc-tau-blocking-notify-channel]}" }
dpc-tau-client = { path = "$tmp/packages/dpc-tau-client-${versions[dpc-tau-client]}" }
dpc-tau-proto = { path = "$tmp/packages/dpc-tau-proto-${versions[dpc-tau-proto]}" }
dpc-tau-template = { path = "$tmp/packages/dpc-tau-template-${versions[dpc-tau-template]}" }
EOF
fi

cat >"$tmp/consumer/build.rs" <<'EOF'
fn main() {
    tau_client::build::emit().expect("capture consumer metadata");
}
EOF
cp "$workspace/.config/selfci/sdk-consumer.rs" "$tmp/consumer/src/lib.rs"

run_sdk_consumer() {
  local nixpkgs=$1 expected=$2 directory=$3 subcommand=$4
  shift 4
  # Expand the script in the pinned shell, not in the caller's environment.
  # shellcheck disable=SC2016
  nix shell \
    "$nixpkgs#cargo" \
    "$nixpkgs#rustc" \
    --command bash -euo pipefail -c '
      expected=$1 directory=$2 subcommand=$3
      shift 3
      RUSTC=$(command -v rustc)
      export RUSTC
      cargo_version=$(cargo --version)
      rustc_version=$("$RUSTC" --version)
      printf "%s: %s; %s\n" "$(basename "$directory")" "$cargo_version" "$rustc_version"
      if [[ "$cargo_version" != "cargo $expected."* || "$rustc_version" != "rustc $expected."* ]]; then
        printf "Expected Cargo and rustc %s.x\n" "$expected" >&2
        exit 1
      fi
      cd "$directory"
      cargo generate-lockfile --manifest-path Cargo.toml
      cargo "$subcommand" --locked --manifest-path Cargo.toml "$@"
    ' bash "$expected" "$directory" "$subcommand" "$@"
}

run_sdk_consumer "$core_msrv_nixpkgs" 1.91 "$tmp/consumer" test -- --color never

# Skills uses the workspace MSRV, so exercise the mixed SDK on the workspace
# toolchain without raising the Rust 1.91 gate for the core SDK above.
mkdir -p "$tmp/mixed/src"
cat >"$tmp/mixed/Cargo.toml" <<EOF
[package]
name = "tau-sdk-mixed-consumer"
version = "0.0.0"
edition = "2024"
rust-version = "1.97"
publish = false

[dependencies]
tau-client = { package = "dpc-tau-client", version = "=${versions[dpc-tau-client]}" }
tau-proto = { package = "dpc-tau-proto", version = "=${versions[dpc-tau-proto]}" }
tau-skills = { package = "dpc-tau-skills", version = "=${versions[dpc-tau-skills]}" }
EOF
if [[ "$registry_consumer" == false ]]; then
  printf '\n[patch.crates-io]\n' >>"$tmp/mixed/Cargo.toml"
  for package in "${packages[@]}"; do
    printf '%s = { path = "%s" }\n' "$package" \
      "$tmp/packages/${package}-${versions[$package]}" >>"$tmp/mixed/Cargo.toml"
  done
fi
cat >"$tmp/mixed/src/main.rs" <<'EOF'
fn main() {
    let _extension =
        tau_client::ExtensionBuilder::<()>::new("consumer", tau_proto::ClientKind::Tool)
            .expect("mixed SDK extension");
    let skills = tau_skills::built_in_skills();
    let _: &tau_proto::SkillName = &skills.first().expect("packaged skill").name;
}
EOF
run_sdk_consumer "$mixed_msrv_nixpkgs" 1.97 "$tmp/mixed" run
