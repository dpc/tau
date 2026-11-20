#!/usr/bin/env python3
"""Check CI routing with inert commands, including exported dev-shell dispatch."""

import json
from itertools import product
import os
import pathlib
import re
import runpy
import subprocess
import sys
import tempfile
import tomllib
import unittest

ROOT = pathlib.Path(__file__).resolve().parent
STUB = r"""
import json, os, pathlib, subprocess, sys
name = pathlib.Path(sys.argv[0]).name
args = sys.argv[1:]
with open(os.environ["TRACE"], "a") as trace:
    trace.write(json.dumps([name, *args]) + "\n")
if name == "selfci" and args == ["step", "fail"]:
    sys.exit(0)
if os.environ.get("FAIL_COMMAND") in (
    "metadata" if args == [".config/selfci/check-build-metadata.py"] else "",
    "packages" if args == [".config/selfci/check-crates-io-packages.py"] else "",
    "duplicates" if ".#ci.crapDuplicates" in args else "",
    "diagnostics" if ".#quota-extractor-fixtures" in args else "",
    "infra" if args[:1] == ["test"] and name == "ast-grep" else "",
    name if name.startswith("flakebox-enforce-") else "",
) and os.environ.get("FAIL_COMMAND"):
    sys.exit(1)
if name == "nix" and args[:1] == ["develop"]:
    sys.exit(subprocess.call(args[2:]))
if sdk_metadata := os.environ.get("SDK_METADATA"):
    if name == "cargo" and args[:1] == ["metadata"]:
        print(sdk_metadata)
    elif name == "python3" and args[:1] == ["-c"]:
        os.execv(sys.executable, [sys.executable, *args])
    elif name == "nix" and args[:1] == ["shell"]:
        consumer = pathlib.Path(args[-1])
        pathlib.Path(os.environ["SDK_MANIFEST"]).write_text(
            (consumer / "Cargo.toml").read_text()
        )
    else:
        sys.exit(f"unexpected registry command: {name} {args}")
elif name == "cargo" and args[:1] == ["metadata"] and os.environ.get("STOP_METADATA"):
    sys.exit(71)
"""


def run_job(job, full=False, failure="", source=None, infra=False):
    with tempfile.TemporaryDirectory(prefix="tau-ci-routing-") as temporary:
        directory = pathlib.Path(temporary)
        script = source or (ROOT / "ci.sh").read_text()
        (directory / "ci.sh").write_text(script)
        stub = directory / "stub"
        stub.write_text(f"#!{sys.executable}\n" + STUB)
        stub.chmod(0o755)
        # Direct repository helpers must be inert too, not just PATH commands.
        commands = set(re.findall(r"if ! (\.[^\s;]+)", script))
        commands.update(("selfci", "python3", "cargo", "treefmt", "ast-grep", "nix"))
        commands.update(re.findall(r"if ! (flakebox-enforce-[^\s;]+)", script))
        for command in commands:
            target = directory / command
            target.parent.mkdir(parents=True, exist_ok=True)
            target.symlink_to(stub)
        trace = directory / "trace"
        result = subprocess.run(
            ["bash", "ci.sh"],
            cwd=directory,
            env={
                **os.environ,
                "PATH": f"{directory}:{os.environ['PATH']}",
                "SELFCI_JOB_NAME": job,
                "TAU_CI_FULL": str(full).lower(),
                "TAU_CI_TEST_INFRA": str(int(infra)),
                "TRACE": str(trace),
                "FAIL_COMMAND": failure,
            },
            capture_output=True,
            text=True,
        )
        return result, [json.loads(line) for line in trace.read_text().splitlines()]


class Orchestration(unittest.TestCase):
    def test_routing(self):
        # Inventory recorded before relocation: preserve every command, argument,
        # warning and order except the relocated duplicate inventory, opt-in
        # checker fixtures, Flakebox checker migration, pre-release checks,
        # bundled diagnostic fixtures, and the removed Nix preflight.
        # Hard deadlines are additive policy, not changes to the gate routing.
        baseline = {}
        for line in (ROOT / "orchestration-before.jsonl").read_text().splitlines():
            job, command = json.loads(line)
            if command[:2] == ["python3", ".config/selfci/nix.py"]:
                command = ["nix", *command[2:]]
            baseline.setdefault(job, []).append(command)
        for full, infra in product((False, True), repeat=2):
            for job in ("main", "lint", "cargo", "site"):
                with self.subTest(full=full, infra=infra, job=job):
                    expected = baseline[job].copy()
                    cargo = baseline["cargo"]
                    duplicates = cargo[8:10]
                    if job == "main":
                        expected = [cmd for cmd in expected if cmd[:4] != ["selfci", "job", "start", "package"]]
                    elif job == "cargo":
                        expected = cargo[2:4] + cargo[6:8] + cargo[10:]
                        if full:
                            expected += duplicates + [
                                ["selfci", "step", "start", "Nix cargo-crap checks",
                                 "--deadline-warn", "1m"],
                                ["nix", "build", "-L",
                                 "--no-link", ".#ci.crapReport", ".#ci.crap"],
                            ]
                    elif job == "lint":
                        lint = baseline["lint"]
                        expected = (
                            lint[:1] + lint[3:5]
                            + [["selfci", "step", "start", "Rust struct field limit", "--deadline-warn", "1m"]]
                            + [["flakebox-enforce-rust-struct-field-limit", "--max-fields", "30"]]
                            + lint[9:10]
                            + [["flakebox-enforce-rust-physical-line-limit", "--max-lines", "10000"]]
                            + lint[14:]
                        )
                        expected[2] = ["ast-grep", "scan", "--error", "--config", "sgconfig.yml"]
                        start = expected.index(
                            ["selfci", "step", "start", "quota extractor fixtures",
                             "--deadline-warn", "1m"]
                        )
                        end = expected.index(
                            ["selfci", "step", "start", "native packaging unit tests",
                             "--deadline-warn", "1m"]
                        )
                        expected[start:end] = [
                            ["selfci", "step", "start", "Nix diagnostic fixtures",
                             "--deadline-warn", "1m"],
                            ["nix", "build", "-L", "--no-link", ".#quota-extractor-fixtures",
                             ".#agent-performance-fixtures", ".#context-distribution-fixtures"],
                        ]
                        if infra:
                            fixtures = (
                                [["selfci", "step", "start", "test infrastructure regressions",
                                  "--deadline-warn", "1m"]]
                                + lint[2:3] + lint[8:9]
                                + [["python3", ".config/selfci/test-orchestration.py"]]
                            )
                            expected[1:1] = fixtures
                    result, trace = run_job(job, full, infra=infra)
                    self.assertEqual(result.returncode, 0, result.stderr)
                    routing = []
                    for command in trace:
                        command = command.copy()
                        while "--deadline-fail" in command:
                            index = command.index("--deadline-fail")
                            del command[index:index + 2]
                        routing.append(command)
                    self.assertEqual(routing, expected)

    def test_duplicate_inventory_failure(self):
        result, trace = run_job("cargo", True, "duplicates")
        self.assertEqual(trace.count(["selfci", "step", "fail"]), 1)

    def test_lint_build_failures(self):
        for full in (False, True):
            with self.subTest(full=full):
                result, trace = run_job("lint", full, "diagnostics")
                # The dev-shell dispatch records failure independently of exit.
                self.assertEqual(trace.count(["selfci", "step", "fail"]), 1)


    def test_flakebox_checker_failures(self):
        for checker in (
            "flakebox-enforce-rust-struct-field-limit",
            "flakebox-enforce-rust-physical-line-limit",
        ):
            with self.subTest(checker=checker):
                result, trace = run_job("lint", failure=checker)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(trace.count(["selfci", "step", "fail"]), 1)

    def test_infrastructure_failures_are_opt_in(self):
        for full, infra in product((False, True), repeat=2):
            with self.subTest(full=full, infra=infra):
                result, trace = run_job("lint", full, "infra", infra=infra)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(trace.count(["selfci", "step", "fail"]), int(infra))

    def test_literal_include_regressions(self):
        check_literal_includes = runpy.run_path(
            str(ROOT / "check-crates-io-packages.py")
        )["check_literal_includes"]
        with tempfile.TemporaryDirectory() as temporary:
            root = pathlib.Path(temporary)
            source = root / "src/lib.rs"
            source.parent.mkdir()
            (root / "resource.txt").write_text("packaged\n", encoding="utf-8")
            source.write_text(
                'const A: &str = include_str ! ("..\\x2fresource.txt");\n'
                'const B: &[u8] = include_bytes!(r#\"../resource.txt\"#);\n',
                encoding="utf-8",
            )
            check_literal_includes(
                "parser-regression", root, {"src/lib.rs", "resource.txt"},
            )
            source.write_text(
                'const MISSING: &str = include_str ! (r\"../../outside.txt\", );\n',
                encoding="utf-8",
            )
            with self.assertRaises(SystemExit):
                check_literal_includes("parser-regression", root, {"src/lib.rs"})

    def test_package_checks_are_pre_release_only(self):
        for registry, failure in (
            (False, ""), (False, "packages"), (False, "metadata"), (True, ""),
        ):
            with self.subTest(registry=registry, failure=failure):
                with tempfile.TemporaryDirectory(prefix="tau-sdk-routing-") as temporary:
                    directory = pathlib.Path(temporary)
                    script = directory / ".config/selfci/check-sdk-packages.sh"
                    script.parent.mkdir(parents=True)
                    script.write_text((ROOT / "check-sdk-packages.sh").read_text())
                    (script.parent / "sdk-consumer.rs").write_bytes(
                        (ROOT / "sdk-consumer.rs").read_bytes()
                    )
                    stub = directory / "stub"
                    stub.write_text(f"#!{sys.executable}\n" + STUB)
                    stub.chmod(0o755)
                    for command in ("python3", "cargo", "tar", "nix"):
                        (directory / command).symlink_to(stub)
                    trace = directory / "trace"
                    manifest_file = directory / "consumer.toml"
                    pins = {
                        "actions": "1.0.0",
                        "blocking-notify-channel": "2.0.0",
                        "proto": "3.0.0",
                        "client": "4.0.0",
                        "template": "5.0.0",
                    }
                    sdk_metadata = {"packages": [
                        {"name": f"dpc-tau-{name}", "version": version}
                        for name, version in pins.items()
                    ]}
                    result = subprocess.run(
                        ["bash", str(script), *(["--registry"] if registry else [])],
                        env={
                            **os.environ,
                            "PATH": f"{directory}:{os.environ['PATH']}",
                            "TRACE": str(trace),
                            "FAIL_COMMAND": failure,
                            "STOP_METADATA": "1",
                            "SDK_METADATA": json.dumps(sdk_metadata) if registry else "",
                            "SDK_MANIFEST": str(manifest_file),
                        },
                        capture_output=True,
                        text=True,
                    )
                    commands = [json.loads(line) for line in trace.read_text().splitlines()]
                    packages = ["python3", ".config/selfci/check-crates-io-packages.py"]
                    matrix = ["python3", ".config/selfci/check-build-metadata.py"]
                    metadata = ["cargo", "metadata", "--format-version", "1", "--no-deps"]
                    if registry:
                        self.assertEqual(result.returncode, 0, result.stderr)
                        self.assertEqual(commands[0], metadata)
                        self.assertEqual(commands[-1][:2], ["nix", "shell"])
                        consumer = tomllib.loads(manifest_file.read_text())
                        self.assertNotIn("patch", consumer)
                        for name, version in pins.items():
                            self.assertEqual(
                                consumer["dependencies"][f"tau-{name}"],
                                {"package": f"dpc-tau-{name}", "version": f"={version}"},
                            )
                        self.assertEqual(consumer["build-dependencies"]["tau-client"], {
                            **consumer["dependencies"]["tau-client"], "features": ["build"],
                        })
                        continue
                    expected = [packages, matrix, metadata]
                    if failure == "packages":
                        expected = [packages]
                    elif failure == "metadata":
                        expected = [packages, matrix]
                    self.assertEqual(commands, expected)
                    self.assertEqual(result.returncode, 1 if failure else 71, result.stderr)


if __name__ == "__main__":
    unittest.main()
