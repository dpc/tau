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
LINT_CHECKS = (
    ("nix", "develop", "-c", "bash", "-c", "job_lint"),
    ("ast-grep", "scan", "--error", "--config", "sgconfig.yml"),
    ("flakebox-enforce-rust-struct-field-limit", "--max-fields", "30"),
    ("flakebox-enforce-rust-physical-line-limit", "--max-lines", "10000"),
    ("actionlint",),
    ("shellcheck", ".config/ast-grep/test-path-filters.sh", ".config/selfci/ci.sh"),
    ("treefmt", "--ci"),
    ("python3", "packaging/test_native.py"),
    ("python3", "packaging/test_build.py"),
    ("python3", "packaging/test_complete.py"),
    ("python3", "packaging/test_publish.py"),
)
INFRA_CHECKS = (
    ("ast-grep", "test", "--config", "sgconfig.yml"),
    ("test-path-filters.sh",),
    ("python3", ".config/selfci/test-orchestration.py"),
)
PRE_BUILD_TARGETS = (".#ci.workspace", ".#ci.workspaceDocs", ".#ci.clippy")
NIX_TARGETS = {
    "main": (),
    "lint": (
        ".#linked-specs-skills-check",
        ".#quota-extractor-fixtures",
        ".#agent-performance-fixtures",
        ".#context-distribution-fixtures",
    ),
    "cargo": (*PRE_BUILD_TARGETS, ".#ci.tests"),
    "deps": (".#ci.cargoDeny",),
    "site": (".#site",),
}
FULL_CARGO_TARGETS = (".#ci.crapDuplicates", ".#ci.crapReport", ".#ci.crap")
CARGO_CHECKS = (("cargo", "update", "--workspace", "--locked", "-q"),)
DEPS_CHECKS = (
    ("nix", "develop", "-c", "bash", "-c", "job_deps"),
    ("cargo", "machete"),
    ("just", "audit-latest"),
)

STUB = r"""
import json, os, pathlib, subprocess, sys, time
name = pathlib.Path(sys.argv[0]).name
args = sys.argv[1:]
with open(os.environ["TRACE"], "a") as trace:
    trace.write(json.dumps([name, *args]) + "\n")
if name == "selfci" and args == ["step", "fail"]:
    sys.exit(0)
if os.environ.get("FAIL_COMMAND") in (
    "metadata" if args == [".config/selfci/check-build-metadata.py"] else "",
    "packages" if args == [".config/selfci/check-crates-io-packages.py"] else "",
    "pre-build" if ".#ci.workspace" in args else "",
    "tests" if ".#ci.tests" in args else "",
    "duplicates" if ".#ci.crapDuplicates" in args else "",
    "policy" if ".#ci.cargoDeny" in args else "",
    "unused" if args == ["machete"] else "",
    "audit" if args == ["audit-latest"] else "",
    name if name in ("actionlint", "shellcheck") else "",
    "diagnostics" if ".#quota-extractor-fixtures" in args else "",
    "infra" if args[:1] == ["test"] and name == "ast-grep" else "",
    name if name.startswith("flakebox-enforce-") else "",
) and os.environ.get("FAIL_COMMAND"):
    sys.exit(1)
if name == "nix" and ".#ci.workspace" in args:
    time.sleep(float(os.environ.get("PRE_BUILD_DELAY", "0")))
if name == "nix" and args[:1] == ["develop"]:
    if os.environ.get("FAIL_COMMAND") == "slow-shell":
        os.environ["deps_started"] = str(int(time.time()) - 240)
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
    elif name == "cargo" and args == ["generate-lockfile"]:
        pathlib.Path(os.environ["SDK_MIXED_MANIFEST"]).write_text(
            pathlib.Path("Cargo.toml").read_text()
        )
    elif name == "cargo" and args == ["run", "--locked"]:
        pass
    else:
        sys.exit(f"unexpected registry command: {name} {args}")
elif name == "cargo" and args[:1] == ["metadata"] and os.environ.get("STOP_METADATA"):
    sys.exit(71)
"""


def run_job(job, full=False, failure="", infra=False, pre_build_delay=0):
    with tempfile.TemporaryDirectory(prefix="tau-ci-routing-") as temporary:
        directory = pathlib.Path(temporary)
        script = (ROOT / "ci.sh").read_text()
        (directory / "ci.sh").write_text(script)
        (directory / ".config/selfci").mkdir(parents=True)
        (directory / ".config/selfci/ci.sh").touch()
        stub = directory / "stub"
        stub.write_text(f"#!{sys.executable}\n" + STUB)
        stub.chmod(0o755)
        # Direct repository helpers must be inert too, not just PATH commands.
        commands = set(re.findall(r"if ! (\.[^\s;]+)", script))
        commands.update(("selfci", "python3", "cargo", "treefmt", "ast-grep", "nix"))
        commands.update(("actionlint", "shellcheck", "just"))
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
                "PRE_BUILD_DELAY": str(pre_build_delay),
            },
            capture_output=True,
            text=True,
        )
        lines = trace.read_text().splitlines() if trace.exists() else []
        return result, [json.loads(line) for line in lines]


class Orchestration(unittest.TestCase):
    def test_routing(self):
        for full, infra in product((False, True), repeat=2):
            for job, targets in NIX_TARGETS.items():
                with self.subTest(full=full, infra=infra, job=job):
                    result, trace = run_job(job, full, infra=infra)
                    self.assertEqual(result.returncode, 0, result.stderr)
                    self.assertNotIn(["selfci", "step", "fail"], trace)
                    children = [
                        cmd[3] for cmd in trace if cmd[:3] == ["selfci", "job", "start"]
                    ]
                    expected_children = ("lint", "cargo", "deps", "site") if job == "main" else ()
                    self.assertCountEqual(children, expected_children)
                    self.check_timing_warnings(trace, job, full)

                    # Nix builds must name only the development targets
                    # (no default or release build).
                    built = []
                    checks = []
                    for cmd in trace:
                        if cmd[:2] == ["nix", "build"]:
                            installables = [arg for arg in cmd[2:] if not arg.startswith("-")]
                            self.assertTrue(installables, f"No named targets: {cmd}")
                            built.extend(installables)
                        elif cmd[0] != "selfci":
                            checks.append(tuple(cmd))
                    extra_targets = FULL_CARGO_TARGETS if full and job == "cargo" else ()
                    self.assertCountEqual(built, targets + extra_targets)

                    # Required checks stay in their owning job. Release helpers
                    # and direct product Cargo builds are not development checks.
                    expected = {"lint": LINT_CHECKS, "cargo": CARGO_CHECKS, "deps": DEPS_CHECKS}.get(job, ())
                    if job == "lint" and infra:
                        expected += INFRA_CHECKS
                    self.assertCountEqual(checks, expected)

    def test_only_audit_failure_is_ignored(self):
        for failure in ("actionlint", "shellcheck", "unused", "policy", "audit"):
            with self.subTest(failure=failure):
                job = "lint" if failure in ("actionlint", "shellcheck") else "deps"
                result, trace = run_job(job, failure=failure)
                self.assertEqual(result.returncode, 0, result.stderr)
                failures = [cmd[3:] for cmd in trace if cmd[:3] == ["selfci", "step", "fail"]]
                self.assertEqual(failures, [["--ignore"]] if failure == "audit" else [[]])
                if job == "deps":
                    self.assertIn(["just", "audit-latest"], trace)

    def test_slow_setup_leaves_required_checks_but_skips_audit(self):
        result, trace = run_job("deps", failure="slow-shell")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn(["cargo", "machete"], trace)
        self.assertIn(["nix", "build", "-L", "--no-link", ".#ci.cargoDeny"], trace)
        self.assertNotIn(["just", "audit-latest"], trace)
        self.assertIn(["selfci", "step", "fail", "--ignore"], trace)

    def check_timing_warnings(self, trace, job, full):
        # Preserve the specific warnings called out by docs/ci-timing-budgets.md
        # without reconstructing every reporting event or hard deadline.
        expected = {
            "main": ("job", "site", "2m"),
            "lint": ("step", "treefmt", "30s"),
        }.get(job)
        if job == "cargo" and full:
            expected = ("step", "Nix cargo-crap checks", "1m")

        warnings = {}
        for cmd in trace:
            if cmd[0] != "selfci" or cmd[1:3] not in (["job", "start"], ["step", "start"]):
                continue
            if "--deadline-warn" in cmd[4:]:
                warning = cmd.index("--deadline-warn", 4)
                warnings[cmd[1], cmd[3]] = cmd[warning + 1]
        if expected is not None:
            scope, name, warning = expected
            self.assertEqual(warnings.get((scope, name)), warning, (scope, name))

    def test_cargo_pre_build_and_tests_share_a_budget(self):
        result, trace = run_job("cargo", pre_build_delay=1)
        self.assertEqual(result.returncode, 0, result.stderr)
        pre_build, tests = [
            index for index, cmd in enumerate(trace)
            if cmd[:4] in (
                ["selfci", "step", "start", "Nix cargo pre-build"],
                ["selfci", "step", "start", "Nix cargo tests"],
            )
        ]
        self.assertEqual(trace[pre_build][3], "Nix cargo pre-build")
        self.assertEqual(trace[tests][3], "Nix cargo tests")
        self.assertEqual(trace[pre_build + 1:tests], [
            ["nix", "build", "-L", "--no-link", *PRE_BUILD_TARGETS],
        ])
        self.assertEqual(trace[tests + 1:], [
            ["nix", "build", "-L", "--no-link", ".#ci.tests"],
        ])
        build_args = trace[pre_build]
        test_args = trace[tests]
        self.assertEqual(build_args[build_args.index("--deadline-warn") + 1], "120s")
        self.assertEqual(build_args[build_args.index("--deadline-fail") + 1], "300s")
        remaining_warn = int(test_args[test_args.index("--deadline-warn") + 1].removesuffix("s"))
        remaining_fail = int(test_args[test_args.index("--deadline-fail") + 1].removesuffix("s"))
        self.assertLessEqual(remaining_fail, 298)
        self.assertEqual(remaining_fail - remaining_warn, 180)

    def test_nix_cargo_failure_is_attributed_to_the_failing_step(self):
        for failure, step in (
            ("pre-build", "Nix cargo pre-build"),
            ("tests", "Nix cargo tests"),
        ):
            with self.subTest(failure=failure):
                _, trace = run_job("cargo", full=True, failure=failure)
                failed = trace.index(["selfci", "step", "fail"])
                active = [
                    cmd[3] for cmd in trace[:failed]
                    if cmd[:3] == ["selfci", "step", "start"]
                ][-1]
                self.assertEqual(active, step)
                if failure == "pre-build":
                    self.assertFalse(any(".#ci.tests" in cmd for cmd in trace))
                    self.assertFalse(any(
                        cmd[:4] == ["selfci", "step", "start", "Nix cargo tests"]
                        for cmd in trace
                    ))
                else:
                    self.assertTrue(any(".#ci.crapDuplicates" in cmd for cmd in trace[failed:]))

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
                    mixed_manifest_file = directory / "mixed.toml"
                    pins = {
                        "actions": "1.0.0",
                        "blocking-notify-channel": "2.0.0",
                        "proto": "3.0.0",
                        "client": "4.0.0",
                        "template": "5.0.0",
                        "skills": "6.0.0",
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
                            "SDK_MIXED_MANIFEST": str(mixed_manifest_file),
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
                        first, core, lock, mixed = [
                            command for command in commands
                            if command[:2] != ["python3", "-c"]
                        ]
                        self.assertEqual(first, metadata)
                        self.assertEqual(core[:2], ["nix", "shell"])
                        self.assertEqual(lock, ["cargo", "generate-lockfile"])
                        self.assertEqual(mixed, ["cargo", "run", "--locked"])
                        consumer = tomllib.loads(manifest_file.read_text())
                        mixed_consumer = tomllib.loads(mixed_manifest_file.read_text())
                        self.assertNotIn("patch", consumer)
                        self.assertNotIn("patch", mixed_consumer)
                        dependencies = {
                            f"tau-{name}": {
                                "package": f"dpc-tau-{name}", "version": f"={version}",
                            }
                            for name, version in pins.items()
                        }
                        self.assertEqual(
                            consumer["dependencies"],
                            {
                                name: dependency for name, dependency in dependencies.items()
                                if name != "tau-skills"
                            } | {"serde_json": "1"},
                        )
                        self.assertEqual(
                            mixed_consumer["dependencies"],
                            {
                                f"tau-{name}": dependencies[f"tau-{name}"]
                                for name in ("client", "proto", "skills")
                            },
                        )
                        self.assertEqual(consumer["package"]["rust-version"], "1.91")
                        self.assertEqual(mixed_consumer["package"]["rust-version"], "1.97")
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
