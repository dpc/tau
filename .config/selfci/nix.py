#!/usr/bin/env python3
"""Preflight SelfCI's actual Nix build closures before realizing any output.

Implements GATE-selfci-no-rust-release-builds. External tools/dependencies may
use release profiles; repository sources (including generated dummy sources)
may not. This is a regression guard, not a sandbox for hostile build scripts.
"""

import functools
import json
import os
import pathlib
import re
import subprocess
import sys
import tomllib


def nix_json(*args):
    return json.loads(subprocess.check_output(["nix", *args], text=True))


@functools.cache
def repository_source(source):
    if not source:
        return False
    path = pathlib.Path(source)
    manifest = path / "Cargo.toml"
    if not manifest.is_file():
        return False
    data = tomllib.loads(manifest.read_text())
    name = data.get("package", {}).get("name", "")
    return name.startswith("dpc-tau") or (path / "crates/tau/Cargo.toml").is_file()


def check_derivations(document):
    # Nix supports both the old flat JSON and the versioned derivations schema.
    derivations = document.get("derivations", document)
    by_name = {pathlib.Path(path).name: drv for path, drv in derivations.items()}
    producers = {
        pathlib.Path(output["path"]).name: drv
        for drv in derivations.values()
        for output in drv["outputs"].values()
        if "path" in output
    }

    def generated_source(drv, seen):
        """Follow source generators even when their output is not realized."""
        identity = id(drv)
        if identity in seen:
            return False
        seen.add(identity)
        inputs = drv.get("inputs", {})
        sources = inputs.get("srcs", drv.get("inputSrcs", []))
        dependencies = inputs.get("drvs", drv.get("inputDrvs", {}))
        return any(repository_source(
            str(pathlib.Path("/nix/store") / source)
        ) for source in sources) or any(
            generated_source(by_name[pathlib.Path(path).name], seen)
            for path in dependencies
        )

    checked = []
    for path, derivation in derivations.items():
        env = derivation["env"]
        source_path = env.get("src", "")
        producer = producers.get(pathlib.Path(source_path).name)
        if not repository_source(source_path) and not (
            producer is not None and generated_source(producer, set())
        ):
            continue
        checked.append(path)
        for key in ("CARGO_PROFILE", "cargoBuildType", "cargoCheckType"):
            if key in env and env[key] not in ("ci", "dev", "test", "debug"):
                raise ValueError(f"{path}: forbidden {key}={env[key]}")
        # Catch explicit commands overriding an otherwise safe profile,
        # including build/check/install hooks and multiline shell commands.
        for key, value in env.items():
            if re.search(r"--release\b", value):
                raise ValueError(f"{path}: --release in {key}")
            for command in re.split(r"[;\n]|&&|\|\||(?<!\|)\|(?!\|)", value.replace("\\\n", " ")):
                if re.search(r"\bcargo\b.*(?:\s|[\"'])-r(?:\s|[\"']|$)", command):
                    raise ValueError(f"{path}: cargo -r in {key}")
                for option, profile in re.findall(
                    r"(--(?:cargo-)?profile)[= \t]+[\"']?([-\w]+)", command
                ):
                    # Nextest's own execution profile is not a Cargo build
                    # profile. In particular, coverage still compiles with ci.
                    if option == "--profile" and "cargo nextest " in command:
                        continue
                    if profile not in ("ci", "dev", "test", "debug"):
                        raise ValueError(f"{path}: forbidden profile {profile} in {key}")
        source = pathlib.Path(env["src"])
        manifest = source / "Cargo.toml"
        profiles = tomllib.loads(manifest.read_text()).get("profile", {}) if manifest.is_file() else {}
        for profile in ("ci", "dev", "test"):
            inheritance = profiles.get(profile, {}).get("inherits")
            if inheritance is not None and inheritance != "dev":
                raise ValueError(f"{path}: {profile} inherits {inheritance}, not dev")
    return checked


def installables(arguments):
    command, *args = arguments
    if command == "flake" and args == ["check", "-L", "--no-update-lock-file"]:
        system = subprocess.check_output(
            ["nix", "eval", "--impure", "--raw", "--expr", "builtins.currentSystem"], text=True
        )
        checks = nix_json(
            "eval", "--json", f".#checks.{system}",
            "--apply", "checks: builtins.mapAttrs (_: check: check.drvPath) checks",
        )
        return list(checks.values())
    if command not in ("build", "shell", "develop"):
        raise ValueError(f"unreviewed SelfCI Nix command: {arguments}")
    roots = []
    for arg in args:
        if arg in ("-c", "--command"):
            break
        if arg in ("-L", "--no-link"):
            continue
        if arg.startswith("-"):
            raise ValueError(f"unreviewed SelfCI Nix option: {arg}")
        roots.append(arg)
    if not roots:
        if command == "develop":
            roots = [".#devShells." + subprocess.check_output(
                ["nix", "eval", "--impure", "--raw", "--expr", "builtins.currentSystem"],
                text=True,
            ) + ".default"]
        else:
            raise ValueError("SelfCI Nix builds must name their inputs")
    return roots


def main(arguments):
    roots = installables(arguments)
    checked = check_derivations(nix_json("derivation", "show", "--recursive", *roots))
    print(f"SelfCI non-release preflight: {len(checked)} repository derivations checked", flush=True)
    os.execvp("nix", ["nix", *arguments])


if __name__ == "__main__":
    try:
        main(sys.argv[1:])
    except ValueError as error:
        sys.exit(f"SelfCI release-build gate: {error}")
