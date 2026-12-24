#!/usr/bin/env python3
# Copyright (c) 2026 The perfr Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Stage matched perfr wheels without importing or running them. Verify PyPI after upload."""

from __future__ import annotations

import argparse
from email.parser import BytesParser
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import time
from urllib.error import URLError
from urllib.request import urlopen
from zipfile import ZipFile

PLATFORMS = {
    "linux-x86_64": "manylinux_2_17_x86_64",
    "linux-aarch64": "manylinux_2_17_aarch64",
    "macos-arm64": "macosx_11_0_arm64",
    "macos-x86_64": "macosx_11_0_x86_64",
    "windows-x86_64": "win_amd64",
}
PROJECTS = ("perfr-api", "perfr")


def wheel_version(tag: str) -> str:
    match = re.fullmatch(r"perfr-v(\d+\.\d+\.\d+)(?:-rc\.(\d+))?", tag)
    if not match:
        raise ValueError(f"invalid release tag {tag!r}")
    version, rc = match.groups()
    return version if rc is None else f"{version}rc{rc}"


def check_wheel(path: Path, project: str, version: str, platform: str) -> None:
    package = project.replace("-", "_")
    prefix = f"{package}-{version}"
    if path.is_symlink() or not path.is_file() or path.name != f"{prefix}-py3-none-{platform}.whl":
        raise ValueError(f"missing or incorrect wheel for {project} {version} on {platform}")
    with ZipFile(path) as wheel:
        meta = BytesParser().parsebytes(wheel.read(f"{prefix}.dist-info/METADATA"))
        if meta["Name"] != project or meta["Version"] != version:
            raise ValueError(f"{path}: inconsistent project metadata")
        if project == "perfr":
            requirements = [r.replace(" ", "") for r in meta.get_all("Requires-Dist", [])]
            pins = [r.split("==", 1)[1] for r in requirements if r.startswith("perfr-api==")]
            if [re.sub(r"-rc\.(\d+)$", r"rc\1", pin) for pin in pins] != [version]:
                raise ValueError(f"{path}: missing exact perfr-api pin")
        damaged = wheel.testzip()
        if damaged:
            raise ValueError(f"{path}: corrupt member {damaged}")


def stage(source: Path, dest: Path, version: str) -> list[str]:
    """Only a missing platform may be skipped. A bad artifact blocks publication."""
    pairs = []
    missing = []
    for key, platform in PLATFORMS.items():
        directory = source / f"wheels-{key}"
        if not directory.exists():
            missing.append(key)
            continue
        paths = []
        for project in PROJECTS:
            filename = f"{project.replace('-', '_')}-{version}-py3-none-{platform}.whl"
            path = directory / filename
            check_wheel(path, project, version, platform)
            paths.append((project, path))
        if directory.is_symlink() or len(list(directory.iterdir())) != len(paths):
            raise ValueError(f"{directory}: unexpected artifact contents")
        pairs.extend(paths)
    if not pairs:
        raise ValueError("No complete platform builds available to publish")
    for project in PROJECTS:
        (dest / project).mkdir(parents=True)
    for project, path in pairs:
        shutil.copyfile(path, dest / project / path.name)
    return missing


def index_files(project: str, version: str) -> dict[str, str]:
    url = f"https://pypi.org/pypi/{project}/{version}/json"
    with urlopen(url, timeout=15) as response:
        data = json.load(response)
    return {item["filename"]: item["digests"]["sha256"] for item in data["urls"] if not item["yanked"]}


def verify(folder: Path, version: str) -> None:
    for project in PROJECTS:
        wheels = list((folder / project).glob("*.whl"))
        if not wheels:
            raise ValueError(f"no wheels for {project}")
        expected = {wheel.name: hashlib.sha256(wheel.read_bytes()).hexdigest() for wheel in wheels}
        # PyPI's JSON index can briefly lag the upload. An existing filename
        # with different bytes is never a successful retry.
        for delay in (0, 5, 10, 20, 30, 60):
            time.sleep(delay)
            try:
                published = index_files(project, version)
            except URLError as error:
                print(f"Waiting for {project} {version} on PyPI ({error})")
                continue
            for name in expected.keys() & published.keys():
                if expected[name] != published[name]:
                    raise ValueError(f"{name}: published SHA-256 differs from the build")
            if expected.keys() <= published.keys():
                print(f"Verified {len(wheels)} wheels for {project} {version} on PyPI")
                break
        else:
            raise ValueError(f"PyPI is missing expected files for {project} {version}")


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("tag")
    parser.add_argument("--stage", type=Path, help="downloaded artifact directories")
    parser.add_argument("--wheels", type=Path, required=True)
    args = parser.parse_args()
    version = wheel_version(args.tag)
    if args.stage is None:
        verify(args.wheels, version)
        return
    missing = stage(args.stage, args.wheels, version)
    if missing:
        print("::warning::No wheel pair for " + ", ".join(missing) + ". Re-run the failed builds.")
    summary = os.environ.get("GITHUB_STEP_SUMMARY")
    if summary:
        with open(summary, "a", encoding="utf-8") as out:
            print(f"### Python packages {version}", file=out)
            for key in PLATFORMS:
                print(f"- {key} — {'missing' if key in missing else 'both wheels validated'}", file=out)


if __name__ == "__main__":
    main()
