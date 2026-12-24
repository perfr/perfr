#!/usr/bin/env python3
# Copyright (c) 2026 The perfr Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Attach verified wheel pairs to the release created by release-rust."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import subprocess
import tempfile
import time

from wheel_release import PLATFORMS, PROJECTS, wheel_version


def digest(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def missing(paths, assets):
    result = []
    for path in paths:
        if path.name not in assets:
            result.append(path)
        elif assets[path.name] != "sha256:" + digest(path):
            raise ValueError(f"Refusing to replace {path.name} with different bytes")
    return result


def attach(tag, folder):
    version = wheel_version(tag)
    repo = os.environ["GITHUB_REPOSITORY"]
    endpoint = f"repos/{repo}/releases/tags/{tag}"

    def assets():
        release = json.loads(subprocess.check_output(["gh", "api", endpoint]))
        if release["tag_name"] != tag or release["draft"]:
            raise ValueError("Expected a published release for the wheel tag")
        return {a["name"]: a["digest"] for a in release["assets"]}

    for _ in range(60):
        if subprocess.run(["gh", "release", "view", tag, "--repo", repo],
                          stdout=subprocess.DEVNULL).returncode == 0:
            break
        time.sleep(30)
    else:
        raise RuntimeError(f"Release {tag} unavailable. Retry this job after release-rust succeeds.")

    commit = subprocess.check_output(["gh", "api", f"repos/{repo}/commits/{tag}", "--jq", ".sha"], text=True)
    if commit.strip() != os.environ["GITHUB_SHA"]:
        raise ValueError("The tag no longer points to this workflow's commit")

    paths = [p for project in PROJECTS for p in sorted((folder / project).glob("*.whl"))]
    if not paths or any(f"-{version}-" not in p.name for p in paths):
        raise ValueError(f"No matching wheel set for {tag}")
    with tempfile.TemporaryDirectory() as tmp:
        # Write a single permanent manifest only once the set is complete.
        # A later rerun can fill in missing platforms without replacing files.
        if len(paths) == len(PLATFORMS) * len(PROJECTS):
            sums = Path(tmp) / "WHEEL-SHA256SUMS"
            sums.write_text("".join(f"{digest(p)}  {p.name}\n" for p in paths))
            paths.append(sums)
        upload = missing(paths, assets())
        if upload:
            subprocess.run(["gh", "release", "upload", tag, "--repo", repo, *upload], check=True)
        if missing(paths, assets()):
            raise ValueError("Incomplete GitHub upload")
    print(f"Verified {len(paths)} assets on {tag}")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("tag")
    parser.add_argument("folder", type=Path)
    args = parser.parse_args()
    attach(args.tag, args.folder)
