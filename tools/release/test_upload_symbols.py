#!/usr/bin/env python3
# Copyright (c) 2026 The perfr Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Test the optional symbol mirror without cloud access or local AWS settings."""

from pathlib import Path
import subprocess
import tempfile
import unittest


SCRIPT = Path(__file__).resolve().with_name("upload-symbols.sh")


class SymbolMirrorTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.env = {
            "PATH": temp.name,
            "GITHUB_OUTPUT": str(self.root / "output"),
            "GITHUB_STEP_SUMMARY": str(self.root / "summary"),
        }

    def invoke(self, *args):
        return subprocess.run(
            ["/bin/sh", SCRIPT, *args], env=self.env, cwd=self.root,
            capture_output=True, text=True,
        )

    def configure(self):
        self.env.update(
            PERFR_SYMBOL_STORE_BUCKET="symbols",
            PERFR_SYMBOL_STORE_ACCESS_KEY_ID="key",
            PERFR_SYMBOL_STORE_SECRET_ACCESS_KEY="test-secret",
        )

    def test_unconfigured_mirror_is_optional(self):
        result = self.invoke("--check-config")
        self.assertEqual(result.returncode, 0)
        self.assertIn("disabled", (self.root / "summary").read_text())
        self.assertFalse((self.root / "output").exists())

    def test_partial_configuration_fails(self):
        self.env["PERFR_SYMBOL_STORE_PREFIX"] = "artifacts"
        result = self.invoke("--check-config")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("Incomplete", result.stderr)

    def test_configured_mirror_requires_aws(self):
        self.configure()
        result = self.invoke("--check-config")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("AWS CLI", result.stderr)

    def test_check_then_sync(self):
        self.configure()
        self.env.update(
            PERFR_SYMBOL_STORE_ENDPOINT="https://mirror.invalid",
            PERFR_SYMBOL_STORE_PREFIX="/artifacts/",
            PERFR_SYMBOL_STORE_REGION="us-west-2",
        )
        cli = self.root / "aws"
        cli.write_text("""#!/bin/sh
set -eu
[ "$AWS_ACCESS_KEY_ID" = key ]
[ "$AWS_SECRET_ACCESS_KEY" = test-secret ]
[ "$AWS_DEFAULT_REGION" = us-west-2 ]
echo "$*" >>log
""")
        cli.chmod(0o755)
        self.assertEqual(self.invoke("--check-config").returncode, 0)
        self.assertEqual((self.root / "output").read_text(), "enabled=true\n")
        self.assertFalse((self.root / "log").exists())
        self.assertNotEqual(self.invoke("missing").returncode, 0)
        for name in ("linux", "windows"):
            (self.root / name).mkdir()
        result = self.invoke("linux", "windows")
        self.assertEqual(result.returncode, 0)
        self.assertNotIn("test-secret", result.stdout + result.stderr)
        self.assertEqual((self.root / "log").read_text().splitlines(), [
            f"s3 sync {name} s3://symbols/artifacts --endpoint-url https://mirror.invalid --only-show-errors"
            for name in ("linux", "windows")
        ])
        cli.write_text("#!/bin/sh\nexit 5\n")
        self.assertEqual(self.invoke("linux").returncode, 5)


if __name__ == "__main__":
    unittest.main()
