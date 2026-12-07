#!/usr/bin/env python3
"""Export small read-only evidence linked to an uploaded native candidate."""

import argparse
import json
from pathlib import Path
import re

import native


FILES = ("build-manifest.json", "source-manifest.json", "toolchain.json", "SHA256SUMS")


def stage(bundle, output, arch, source_sha, workflow_sha, run_id, run_attempt,
          artifact_id, artifact_digest):
    for sha in (source_sha, workflow_sha):
        native.require_sha(sha)
    if arch not in native.ARCHES or not all(
        re.fullmatch(r"[1-9][0-9]*", value) for value in (run_id, run_attempt, artifact_id)
    ) or not re.fullmatch(r"[0-9a-f]{64}", artifact_digest):
        raise ValueError("invalid candidate artifact link")

    paths = [bundle / name for name in FILES]
    if any(not p.is_file() or p.is_symlink() for p in paths):
        raise ValueError("candidate evidence requires regular metadata files")
    data = {p.name: p.read_bytes() for p in paths}
    build = json.loads(data["build-manifest.json"])
    identity = dict(source_sha=source_sha, workflow_sha=workflow_sha, arch=arch,
                    run_id=run_id, run_attempt=run_attempt)
    if (any(build[key] != value for key, value in identity.items())
            or build["purpose"] != "manual-non-release-complete-candidate"
            or build["release_tag"] is not None):
        raise ValueError("candidate evidence build identity mismatch")

    if build["metadata_sha256"] != {
        name: native.sha256(data[name]) for name in ("source-manifest.json", "toolchain.json")
    }:
        raise ValueError("candidate evidence metadata digest mismatch")
    checksums = {}
    for line in data["SHA256SUMS"].splitlines():
        entry = re.fullmatch(rb"([0-9a-f]{64})  ([a-zA-Z0-9][a-zA-Z0-9._-]*)", line)
        if entry is None or entry[2] in checksums:
            raise ValueError("invalid or duplicate candidate checksum entry")
        checksums[entry[2]] = entry[1]
    for name in FILES[:-1]:
        if checksums.get(name.encode()) != native.sha256(data[name]).encode():
            raise ValueError(f"candidate evidence checksum mismatch for {name}")

    output.mkdir()
    for name, content in data.items():
        (output / name).write_bytes(content)
    native.write_json(output / "artifact-link.json", {
        "schema": 1, **identity,
        "artifact": {
            "name": f"tau-complete-test-{source_sha}-{arch}-{run_id}-{run_attempt}",
            "id": artifact_id,
            "digest": f"sha256:{artifact_digest}",
        },
    })


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("bundle", "output"):
        parser.add_argument(f"--{name}", type=Path, required=True)
    for name in ("arch", "source-sha", "workflow-sha", "run-id", "run-attempt",
                 "artifact-id", "artifact-digest"):
        parser.add_argument(f"--{name}", required=True)
    stage(**vars(parser.parse_args()))
