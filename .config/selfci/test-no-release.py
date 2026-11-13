#!/usr/bin/env python3
"""Evaluate real normal/full build graphs; negative controls never build Rust."""

import copy
import importlib.util
import pathlib
import sys
import unittest

sys.dont_write_bytecode = True
SPEC = importlib.util.spec_from_file_location("selfci_nix", pathlib.Path(__file__).with_name("nix.py"))
guard = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(guard)
ROOT = pathlib.Path(__file__).resolve().parents[2]


class ReleaseGate(unittest.TestCase):
    def test_selfci_routes_all_nix_realizations_through_guard(self):
        script = (ROOT / ".config/selfci/ci.sh").read_text()
        self.assertNotRegex(script, r"\bnix\s+(build|shell|develop|flake)\b")
        self.assertIn('python3 .config/selfci/nix.py "$@"', script)
        self.assertNotIn("--release", script)

    def test_normal_and_full_transitive_graphs_and_release_negative_control(self):
        roots = [
            ".#ci.workspace", ".#ci.workspaceDocs", ".#ci.clippy", ".#ci.tests",
            ".#ci.crapDuplicates", ".#ci.crapReport", ".#ci.crap",
            ".#diagnostics", ".#context-diagnostics", ".#site",
            ".#linked-specs-skills-check",
            *guard.installables(["develop"]),
            *guard.installables(["flake", "check", "-L", "--no-update-lock-file"]),
        ]
        graph = guard.nix_json("derivation", "show", "--recursive", *roots)
        checked = guard.check_derivations(graph)
        self.assertTrue(checked, "non-vacuous repository compilation audit")
        print(f"Normal + FULL graph: {len(checked)} repository derivations")
        # This is evaluation only: never realize the exported release package.
        release_graph = guard.nix_json("derivation", "show", "--recursive", ".#tau")
        with self.assertRaisesRegex(ValueError, "forbidden.*release"):
            guard.check_derivations(release_graph)

        derivations = graph.get("derivations", graph)
        candidate = next(
            d for d in derivations.values()
            if d["env"].get("CARGO_PROFILE") == "ci"
            and guard.repository_source(d["env"].get("src", ""))
        )
        # Detect both a profile alias and an explicit hook override, not just
        # the Nixpkgs default release profile covered above.
        for overrides in (
            {"CARGO_PROFILE": "optimized"},
            {"preBuild": "cargo build \\\n --release"},
            {"postCheck": "cargo test --profile=release"},
            {"postCheck": "cargo build --profile coverage"},
            {"buildPhase": "cargo build -r"},
            {"buildPhase": "cargo build --profile release && cargo nextest run"},
            {"buildPhase": "cargo build --profile 'release' || cargo nextest run"},
        ):
            changed = copy.deepcopy(candidate)
            changed["env"].update(overrides)
            with self.assertRaises(ValueError):
                guard.check_derivations({"regression.drv": changed})

    def test_external_release_tools_are_not_banned(self):
        self.assertEqual(guard.check_derivations({
            "tool.drv": {"env": {"cargoBuildType": "release"}, "outputs": {}},
        }), [])

    def test_unrealized_generated_repository_sources_are_checked(self):
        graph = {
            "source.drv": {
                "env": {},
                "outputs": {"out": {"path": "/nix/store/unrealized-tau-source"}},
                "inputSrcs": [str(ROOT)],
            },
            "compile.drv": {
                "env": {"src": "/nix/store/unrealized-tau-source", "cargoBuildType": "release"},
                "outputs": {},
                "inputDrvs": {"source.drv": ["out"]},
            },
        }
        with self.assertRaisesRegex(ValueError, "forbidden.*release"):
            guard.check_derivations(graph)

    def test_direct_helpers_do_not_request_release(self):
        # These helpers run outside the Nix sandbox. The packaging tests mock
        # build/publication commands; metadata fixtures use explicit dev builds.
        paths = list((ROOT / ".config/selfci").glob("*.sh"))
        paths += [
            ROOT / ".config/selfci/check-build-metadata.py",
            ROOT / ".agents/skills/tau-qodq/extract_quota.rs",
            ROOT / ".agents/skills/tau-agent-performance/chart_performance.rs",
        ]
        for path in paths:
            with self.subTest(path=path):
                self.assertNotRegex(path.read_text(), r"--release\b|--profile[= \t]+release\b")
                self.assertNotRegex(path.read_text(), r"\bcargo\b[^\n]*(?:\s|[\"'])-r(?:\s|[\"']|$)")
        self.assertIn(
            '"cargo", "run", "--profile", "dev"',
            (ROOT / ".config/selfci/check-build-metadata.py").read_text(),
        )


if __name__ == "__main__":
    unittest.main()
