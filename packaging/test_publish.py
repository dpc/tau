#!/usr/bin/env python3
"""Publisher state-machine tests. Never contact GitHub or mutate a real release."""

import copy
import json
from pathlib import Path
import subprocess
import tempfile
import unittest
from unittest.mock import patch

import native
import publish


class PublisherTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.names = ["first.deb", "second.rpm", "SHA256SUMS"]
        for name in self.names:
            (self.root / name).write_text(name)
        self.sha = "a" * 40
        self.release = None
        self.assets = []
        self.calls = []
        self.list_reads = 0
        self.id_reads = 0
        self.stale_id_reads = 0
        self.stale_list_reads = 0
        self.stale_published_reads = 0
        self.lose_create_reply = False
        self.id_readback_override = {}
        self.fail_upload = None
        self.fail_finalize = False

    def api(self, endpoint, *, timeout=300):
        if endpoint == "repos/dpc/tau/releases/12/assets?per_page=100":
            return self.assets
        self.assertEqual(endpoint, "repos/dpc/tau/releases?per_page=100")
        self.list_reads += 1
        if self.release and self.stale_list_reads:
            self.stale_list_reads -= 1
            return []
        return [copy.deepcopy(self.release)] if self.release else []

    def gh(self, *args, timeout=300):
        self.assertEqual(args[:3], ("api", "--hostname", "github.com"))
        if args[3] == "--include":
            self.assertEqual(args[4:], ("repos/dpc/tau/releases/12",))
            self.assertEqual(timeout, publish.VISIBILITY_TIMEOUT)
            self.id_reads += 1
            if self.stale_id_reads:
                self.stale_id_reads -= 1
                raise subprocess.CalledProcessError(1, args, output="HTTP/2.0 404 Not Found\n\n")
            body = {**self.release, **self.id_readback_override}
            if not body["draft"] and self.stale_published_reads:
                self.stale_published_reads -= 1
                body["draft"] = True
            return "HTTP/2.0 200 OK\nContent-Type: application/json\n\n" + json.dumps(body)
        self.assertEqual(args[3], "--method")
        method, endpoint = args[4:6]
        if method == "POST" and endpoint == "repos/dpc/tau/releases":
            self.calls.append(("create", endpoint))
            self.assertIsNone(self.release, "create must not be repeated")
            fields = dict(arg.split("=", 1) for arg in args[7::2])
            self.assertEqual(fields, {
                "tag_name": "v0.1.1", "target_commitish": self.sha,
                "body": f"<!-- tau-native-release-v1 tag=v0.1.1 source={self.sha} workflow={self.sha} -->",
                "draft": "true", "prerelease": "false", "generate_release_notes": "true",
            })
            self.release = {
                "id": 12, "tag_name": "v0.1.1", "target_commitish": self.sha,
                "draft": True, "prerelease": False,
                "upload_url": "https://uploads.github.com/repos/dpc/tau/releases/12/assets{?name,label}",
                "body": fields["body"],
            }
            if self.lose_create_reply:
                raise subprocess.TimeoutExpired(args, timeout)
            return json.dumps(self.release)
        if method == "POST":
            path = Path(args[args.index("--input") + 1])
            self.assertEqual(endpoint, f"https://uploads.github.com/repos/dpc/tau/releases/12/assets?name={path.name}")
            self.assertTrue(self.release["draft"], "published releases are read-only")
            self.assertNotIn(path.name, {asset["name"] for asset in self.assets})
            self.calls.append(("upload", path.name))
            if path.name == self.fail_upload:
                raise OSError("interrupted upload")
            self.assets.append({
                "name": path.name, "state": "uploaded", "size": path.stat().st_size,
                "digest": f"sha256:{native.sha256(path.read_bytes())}",
            })
        elif method == "PATCH":
            self.assertEqual(args[5:], ("repos/dpc/tau/releases/12", "--raw-field",
                                       "tag_name=v0.1.1", "--field", "draft=false", "--silent"))
            self.calls.append(("edit", endpoint))
            if self.fail_finalize:
                raise OSError("failed finalization")
            self.release["draft"] = False
        else:
            self.fail(f"unexpected mutation {args}")
        return ""

    def execute(self, workflow=None):
        with patch.object(publish, "gh", side_effect=self.gh), \
                patch.object(publish, "api_pages", side_effect=self.api), \
                patch.object(publish, "verify_tag"), \
                patch.object(publish.time, "sleep"):
            return publish.publish("dpc/tau", "v0.1.1", self.sha, workflow or self.sha,
                                   self.root, self.names)

    def test_interrupted_upload_resumes_only_missing_and_completed_retry_is_read_only(self):
        self.fail_upload = "second.rpm"
        with self.assertRaisesRegex(OSError, "interrupted"):
            self.execute()
        self.assertTrue(self.release["draft"])
        existing = {a["name"] for a in self.assets}
        self.assertTrue(existing)
        self.calls.clear()
        self.fail_upload = None
        self.assertEqual(self.execute(), "published-verified")
        uploads = [name for operation, name in self.calls if operation == "upload"]
        self.assertEqual(set(uploads), set(self.names) - existing)
        self.calls.clear()
        self.assertEqual(self.execute(), "already-published-verified")
        self.assertEqual(self.calls, [])

    def test_foreign_draft_and_conflicting_assets_never_mutate(self):
        self.fail_upload = "second.rpm"
        with self.assertRaises(OSError):
            self.execute()
        body = self.release["body"]
        self.release["body"] = "foreign draft"
        self.calls.clear()
        with self.assertRaisesRegex(ValueError, "foreign"):
            self.execute()
        self.assertEqual(self.calls, [])
        self.release["body"] = body
        self.assets[0]["digest"] = "sha256:" + "b" * 64
        with self.assertRaisesRegex(ValueError, "conflicting"):
            self.execute()
        self.assertEqual(self.calls, [])

    def test_failed_finalization_resumes_without_reupload(self):
        self.fail_finalize = True
        with self.assertRaisesRegex(OSError, "finalization"):
            self.execute()
        self.assertTrue(self.release["draft"])
        self.assertEqual(len(self.assets), len(self.names))
        self.calls.clear()
        self.fail_finalize = False
        self.assertEqual(self.execute(), "published-verified")
        self.assertEqual([c[0] for c in self.calls], ["edit"])

    def test_create_uses_returned_id_when_first_read_is_stale(self):
        self.stale_id_reads = 1
        self.stale_list_reads = 10
        self.assertEqual(self.execute(), "published-verified")
        self.assertEqual(self.list_reads, 1)
        self.assertEqual(self.stale_id_reads, 0)
        self.assertEqual([c[0] for c in self.calls].count("create"), 1)

    def test_finalization_waits_for_published_readback_without_repeating_mutations(self):
        self.stale_published_reads = 1
        self.assertEqual(self.execute(), "published-verified")
        self.assertEqual(self.stale_published_reads, 0)
        self.assertEqual([c[0] for c in self.calls],
                         ["create", *["upload"] * len(self.names), "edit"])

    def test_ambiguous_create_recovers_existing_draft_without_second_create(self):
        self.lose_create_reply = True
        self.stale_list_reads = 1
        self.assertEqual(self.execute(), "published-verified")
        self.assertEqual(self.list_reads, 3)
        self.assertEqual([c[0] for c in self.calls].count("create"), 1)

    def test_ambiguous_create_without_visible_release_stops_after_bounded_reads(self):
        self.lose_create_reply = True
        self.stale_list_reads = 100
        with self.assertRaisesRegex(ValueError, "creation was not confirmed"):
            self.execute()
        self.assertEqual(self.list_reads, 1 + len(publish.VISIBILITY_DELAYS))
        self.assertEqual([c[0] for c in self.calls], ["create"])

    def test_create_draft_with_wrong_readback_id_or_upload_url_never_uploads(self):
        for override, error in (
                ({"id": 13}, "different ID"),
                ({"upload_url": "https://uploads.github.com/repos/dpc/tau/releases/13/assets{?name,label}"},
                 "does not match")):
            with self.subTest(override=override):
                self.release = None
                self.calls.clear()
                self.id_readback_override = override
                with self.assertRaisesRegex(ValueError, error):
                    self.execute()
                self.assertEqual([c[0] for c in self.calls], ["create"])

    def test_source_tooling_mismatch_and_published_incomplete_release_fail_closed(self):
        with self.assertRaisesRegex(ValueError, "identical"):
            self.execute("c" * 40)
        self.assertEqual(self.calls, [])
        self.execute()
        self.assets.pop()
        self.calls.clear()
        with self.assertRaisesRegex(ValueError, "published release is incomplete"):
            self.execute()
        self.assertEqual(self.calls, [])

    def test_remote_tag_must_resolve_to_exact_commit(self):
        for refs in ("", f"{'b' * 40}\trefs/tags/v0.1.1\n"):
            with patch.object(native, "run", return_value=refs), self.assertRaises(ValueError):
                publish.verify_tag("dpc/tau", "v0.1.1", self.sha)
        with patch.object(native, "run", return_value=(
            f"{'b' * 40}\trefs/tags/v0.1.1\n{self.sha}\trefs/tags/v0.1.1^{{}}\n"
        )):
            publish.verify_tag("dpc/tau", "v0.1.1", self.sha)


if __name__ == "__main__":
    unittest.main()
