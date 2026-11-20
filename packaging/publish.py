#!/usr/bin/env python3
"""Resume only matching Tau drafts; publish only a remotely verified complete set."""

import argparse
import json
from pathlib import Path
import subprocess
import time
from urllib.parse import urlencode

import native
import release_assets


VISIBILITY_DELAYS = (0, 1, 2, 4)
VISIBILITY_TIMEOUT = 10


def gh(*args, timeout=300):
    return subprocess.check_output(["gh", *args], text=True, timeout=timeout)


def api_pages(endpoint, *, timeout=300):
    pages = json.loads(gh("api", "--hostname", "github.com", "--paginate", "--slurp",
                          endpoint, timeout=timeout))
    return [item for page in pages for item in page]


def verify_tag(repo, tag, source_sha):
    refs = {}
    for line in native.run("git", "ls-remote", f"https://github.com/{repo}.git",
                           f"refs/tags/{tag}", f"refs/tags/{tag}^{{}}").splitlines():
        sha, name = line.split("\t")
        if name in refs:
            raise ValueError("duplicate remote tag ref")
        refs[name] = sha
    direct, peeled = f"refs/tags/{tag}", f"refs/tags/{tag}^{{}}"
    if not refs or not set(refs) <= {direct, peeled} or refs.get(peeled, refs.get(direct)) != source_sha:
        raise ValueError("remote tag no longer identifies the selected source")


def find_release(repo, tag, *, timeout=300):
    matches = [r for r in api_pages(f"repos/{repo}/releases?per_page=100", timeout=timeout)
               if r["tag_name"] == tag]
    if len(matches) > 1:
        raise ValueError("ambiguous release identity")
    return matches[0] if matches else None


def identity(release, tag, marker):
    # target_commitish is only a creation hint when the tag already exists.
    # The exact remote tag plus our source/workflow marker bind the identity.
    if (release["tag_name"] != tag
            or marker not in (release["body"] or "")
            or release["prerelease"] is not native.release_is_prerelease(tag[1:])
            or type(release["draft"]) is not bool):
        raise ValueError("refusing an unrelated release or foreign draft")


def release_id(release):
    result = release["id"]
    if type(result) is not int or result <= 0:
        raise ValueError("invalid release ID")
    return result


def upload_endpoint(repo, selected_id, release):
    url = f"https://uploads.github.com/repos/{repo}/releases/{selected_id}/assets"
    if release.get("upload_url") != url + "{?name,label}":
        raise ValueError("asset upload endpoint does not match the selected release ID")
    return url


def create_draft(repo, tag, source_sha, marker):
    # The REST create call has no --verify-tag equivalent. Repeat the exact
    # remote tag check here, just before sending the one create request.
    verify_tag(repo, tag, source_sha)
    try:
        release = json.loads(gh(
            "api", "--hostname", "github.com", "--method", "POST", f"repos/{repo}/releases",
            "--raw-field", f"tag_name={tag}", "--raw-field", f"target_commitish={source_sha}",
            "--raw-field", f"body={marker}", "--field", "draft=true",
            "--field", f"prerelease={str(native.release_is_prerelease(tag[1:])).lower()}",
            "--field", "generate_release_notes=true",
        ))
    except (subprocess.SubprocessError, json.JSONDecodeError) as exc:
        # GitHub may have accepted the POST before the response was lost.
        # Reconcile with reads only, never send another POST in this run.
        for delay in VISIBILITY_DELAYS:
            if delay:
                time.sleep(delay)
            try:
                release = find_release(repo, tag, timeout=VISIBILITY_TIMEOUT)
            except subprocess.TimeoutExpired:
                continue
            if release is not None:
                return release
        raise ValueError("draft creation was not confirmed; retry without changing assets") from exc
    identity(release, tag, marker)
    if not release["draft"]:
        raise ValueError("release creation did not return a draft")
    return release


def read_release(endpoint, selected_id, tag, marker, *, published=False):
    for delay in VISIBILITY_DELAYS:
        if delay:
            time.sleep(delay)
        try:
            response = gh("api", "--hostname", "github.com", "--include", endpoint,
                          timeout=VISIBILITY_TIMEOUT)
        except subprocess.TimeoutExpired:
            continue
        except subprocess.CalledProcessError as exc:
            # --include writes the HTTP status to stdout even when gh fails.
            status = (exc.stdout or "").split(maxsplit=2)
            if len(status) < 2 or not status[0].startswith("HTTP/") or status[1] != "404":
                raise
            continue
        _, _, body = response.partition("\n\n")
        release = json.loads(body)
        if release_id(release) != selected_id:
            raise ValueError("release readback returned a different ID")
        identity(release, tag, marker)
        if not published or not release["draft"]:
            return release
    raise ValueError(f"release {selected_id} not visible in the expected state; "
                     "retry without changing assets")


def existing_assets(repo, release, expected):
    actual = {}
    for asset in api_pages(f"repos/{repo}/releases/{release['id']}/assets?per_page=100"):
        name = asset["name"]
        if name in actual or name not in expected:
            raise ValueError("unexpected or duplicate remote asset")
        digest, size = expected[name]
        if (asset["state"] != "uploaded" or asset.get("digest") != f"sha256:{digest}"
                or asset["size"] != size):
            raise ValueError(f"conflicting remote asset: {name}; no overwrite or deletion")
        actual[name] = asset
    return actual


def publish(repo, tag, source_sha, workflow_sha, source, filenames):
    """Network mutation boundary; callers must first verify the local asset set."""
    native.require_sha(source_sha)
    if workflow_sha != source_sha:
        raise ValueError("publication requires identical source and workflow SHAs")
    if repo != "dpc/tau":
        raise ValueError("publisher is restricted to dpc/tau")
    marker = f"<!-- tau-native-release-v1 tag={tag} source={source_sha} workflow={workflow_sha} -->"
    expected = {name: (native.sha256((source / name).read_bytes()),
                       (source / name).stat().st_size) for name in filenames}
    verify_tag(repo, tag, source_sha)
    release = find_release(repo, tag)
    if release is None:
        release = create_draft(repo, tag, source_sha, marker)
    identity(release, tag, marker)
    selected_id = release_id(release)
    endpoint = f"repos/{repo}/releases/{selected_id}"
    upload_url = upload_endpoint(repo, selected_id, release) if release["draft"] else None
    release = read_release(endpoint, selected_id, tag, marker)
    actual = existing_assets(repo, release, expected)
    if not release["draft"]:
        if set(actual) != set(expected):
            raise ValueError("published release is incomplete; refusing any mutation")
        return "already-published-verified"
    if upload_endpoint(repo, selected_id, release) != upload_url:
        raise ValueError("release draft status changed during identity verification")
    for name in sorted(set(expected) - set(actual)):
        # POST never overwrites: GitHub rejects duplicate filenames. Do not
        # delete or retry uploads after a race or partial starter asset.
        gh("api", "--hostname", "github.com", "--method", "POST",
           f"{upload_url}?{urlencode({'name': name})}", "--input", str(source / name),
           "--header", "Content-Type: application/octet-stream", "--silent")
    release = read_release(endpoint, selected_id, tag, marker)
    if set(existing_assets(repo, release, expected)) != set(expected):
        raise ValueError("remote asset inventory is incomplete")
    verify_tag(repo, tag, source_sha)
    if release["draft"]:
        gh("api", "--hostname", "github.com", "--method", "PATCH", endpoint,
           "--raw-field", f"tag_name={tag}", "--field", "draft=false", "--silent")
    final = read_release(endpoint, selected_id, tag, marker, published=True)
    if set(existing_assets(repo, final, expected)) != set(expected):
        raise ValueError("release finalization did not complete; safe to retry")
    return "published-verified"


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--repo", required=True)
    parser.add_argument("--source-repo", type=Path, required=True)
    parser.add_argument("--source", type=Path, required=True)
    parser.add_argument("--source-sha", type=native.require_sha, required=True)
    parser.add_argument("--workflow-sha", type=native.require_sha, required=True)
    parser.add_argument("--tag", required=True)
    args = vars(parser.parse_args())
    source_repo = args.pop("source_repo")
    source = args["source"]
    filenames = release_assets.verify(source, source_repo, args["source_sha"], args["tag"])
    (source / "SHA256SUMS").write_text("".join(
        f"{native.sha256((source / name).read_bytes())}  {name}\n" for name in filenames
    ))
    print(publish(**args, filenames=[*filenames, "SHA256SUMS"]))
