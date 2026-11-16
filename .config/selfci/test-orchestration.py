#!/usr/bin/env python3
"""Check CI routing with inert commands, including exported dev-shell dispatch."""

import json
import os
import pathlib
import re
import subprocess
import sys
import tempfile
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
    "duplicates" if ".#ci.crapDuplicates" in args else "",
) and os.environ.get("FAIL_COMMAND"):
    sys.exit(1)
if name == "python3" and args[:2] == [".config/selfci/nix.py", "develop"]:
    sys.exit(subprocess.call(args[3:]))
"""


def run_job(job, full=False, failure="", source=None):
    with tempfile.TemporaryDirectory(prefix="tau-ci-routing-") as temporary:
        directory = pathlib.Path(temporary)
        script = source or (ROOT / "ci.sh").read_text()
        (directory / "ci.sh").write_text(script)
        stub = directory / "stub"
        stub.write_text(f"#!{sys.executable}\n" + STUB)
        stub.chmod(0o755)
        # Direct repository helpers must be inert too, not just PATH commands.
        commands = set(re.findall(r"if ! (\.[^\s;]+)", script))
        commands.update(("selfci", "python3", "cargo", "treefmt", "ast-grep"))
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
        # warning and order except the two explicitly relocated step blocks.
        # Hard deadlines are additive policy, not changes to the gate routing.
        baseline = {}
        for line in (ROOT / "orchestration-before.jsonl").read_text().splitlines():
            job, command = json.loads(line)
            baseline.setdefault(job, []).append(command)
        for full in (False, True):
            for job in ("main", "lint", "cargo", "package", "site"):
                with self.subTest(full=full, job=job):
                    expected = baseline[job].copy()
                    cargo = baseline["cargo"]
                    metadata = cargo[4:6]
                    duplicates = cargo[8:10]
                    if job == "cargo":
                        expected = cargo[:4] + cargo[6:8] + cargo[10:]
                        if full:
                            expected += [
                                ["selfci", "step", "start", "Nix cargo-crap checks",
                                 "--deadline-warn", "1m"],
                                ["python3", ".config/selfci/nix.py", "build", "-L",
                                 "--no-link", ".#ci.crapReport", ".#ci.crap"],
                            ]
                    elif job == "lint":
                        expected += metadata + duplicates
                    result, trace = run_job(job, full)
                    self.assertEqual(result.returncode, 0, result.stderr)
                    routing = []
                    for command in trace:
                        command = command.copy()
                        while "--deadline-fail" in command:
                            index = command.index("--deadline-fail")
                            del command[index:index + 2]
                        routing.append(command)
                    self.assertEqual(routing, expected)

    def test_moved_failures(self):
        for full in (False, True):
            for failure in ("metadata", "duplicates"):
                with self.subTest(full=full, failure=failure):
                    result, trace = run_job("lint", full, failure)
                    # SelfCI records failure independently of the shell exit:
                    # the existing dev-shell dispatch does not enable errexit.
                    self.assertEqual(trace.count(["selfci", "step", "fail"]), 1)


if __name__ == "__main__":
    unittest.main()
