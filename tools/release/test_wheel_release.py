#!/usr/bin/env python3
# Copyright (c) 2026 The perfr Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Exercise the wheel upload boundary using only disposable wheels and a fake index."""

import hashlib
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch
from zipfile import ZipFile

import attach_wheels
import wheel_release as release


class WheelReleaseTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.dest = self.root / "dist"

    def pair(self, key="linux-x86_64", version="1.2.3", pin=None):
        folder = self.root / f"wheels-{key}"
        folder.mkdir()
        for project in release.PROJECTS:
            name = project.replace("-", "_")
            prefix = f"{name}-{version}"
            wheel = folder / f"{prefix}-py3-none-{release.PLATFORMS[key]}.whl"
            with ZipFile(wheel, "w") as out:
                meta = f"Name: {project}\nVersion: {version}\n"
                if project == "perfr":
                    meta += f"Requires-Dist: perfr-api=={pin or version}\n"
                out.writestr(f"{prefix}.dist-info/METADATA", meta)
        return folder

    def test_only_complete_pairs_are_staged(self):
        self.pair()
        self.pair("windows-x86_64")
        missing = release.stage(self.root, self.dest, "1.2.3")
        self.assertIn("macos-arm64", missing)
        self.assertEqual(len(missing), 3)
        for name in release.PROJECTS:
            self.assertEqual(len(list((self.dest / name).glob("*.whl"))), 2)

    def test_no_artifacts(self):
        with self.assertRaisesRegex(ValueError, "No complete"):
            release.stage(self.root, self.dest, "1.2.3")

    def test_half_pair_does_not_stage_other_files(self):
        self.pair()
        folder = self.pair("windows-x86_64")
        next(folder.glob("perfr_api-*.whl")).unlink()
        with self.assertRaisesRegex(ValueError, "missing"):
            release.stage(self.root, self.dest, "1.2.3")
        self.assertFalse(self.dest.exists())

    def test_wrong_version_and_pin(self):
        self.pair(pin="1.2.0")
        for version in ("1.2.3", "1.2.2"):
            with self.assertRaises(ValueError):
                release.stage(self.root, self.dest, version)

    def test_wrong_metadata(self):
        path = next(self.pair().glob("perfr-*.whl"))
        with ZipFile(path, "w") as out:
            out.writestr("perfr-1.2.3.dist-info/METADATA", "Name: another\nVersion: 1.2.3\n")
        with self.assertRaisesRegex(ValueError, "metadata"):
            release.stage(self.root, self.dest, "1.2.3")

    def test_foreign_file(self):
        (self.pair() / "something-else.whl").touch()
        with self.assertRaisesRegex(ValueError, "unexpected"):
            release.stage(self.root, self.dest, "1.2.3")

    def test_release_candidate_pin(self):
        self.assertEqual(release.wheel_version("perfr-v1.2.3-rc.4"), "1.2.3rc4")
        with self.assertRaises(ValueError):
            release.wheel_version("other-v1.2.3")
        self.pair(version="1.2.3rc4", pin="1.2.3-rc.4")
        release.stage(self.root, self.dest, "1.2.3rc4")

    def test_identical_retry_and_conflicting_files(self):
        path = next(self.pair().glob("perfr-*.whl"))
        hashes = {path.name: "sha256:" + hashlib.sha256(path.read_bytes()).hexdigest()}
        self.assertEqual(attach_wheels.missing([path], {}), [path])
        self.assertEqual(attach_wheels.missing([path], hashes), [])
        path.write_bytes(b"changed")
        with self.assertRaisesRegex(ValueError, "Refusing to replace"):
            attach_wheels.missing([path], hashes)

    @patch("wheel_release.time.sleep")
    @patch("wheel_release.index_files")
    def test_index_retries_missing_files_and_rejects_wrong_digest(self, index, sleep):
        self.pair()
        release.stage(self.root, self.dest, "1.2.3")
        good = {w.name: attach_wheels.digest(w) for w in self.dest.glob("*/*.whl")}
        index.side_effect = [{}, good, good]
        release.verify(self.dest, "1.2.3")
        index.side_effect = [{name: "wrong" for name in good}]
        with self.assertRaisesRegex(ValueError, "SHA-256"):
            release.verify(self.dest, "1.2.3")
        index.side_effect = None
        index.return_value = {}
        with self.assertRaisesRegex(ValueError, "missing"):
            release.verify(self.dest, "1.2.3")


if __name__ == "__main__":
    unittest.main()
