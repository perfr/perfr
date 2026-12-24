#!/usr/bin/env python3
# Copyright (c) 2026 The perfr Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Check that the Windows binaries and the shipped PDBs agree on every store key."""

import argparse
import subprocess
import tempfile
from pathlib import Path

from split_debug import pe_codeview, symsrv_rel


def check(perfr: Path, directory: Path) -> None:
    # The splitter chooses keys from PE records. The publisher reads each
    # PDB independently, so this catches a PDB overwritten by a later link.
    with tempfile.TemporaryDirectory() as temp:
        for name in ("perfr.exe", "libperfr.dll", "perfr-hook.exe", "PerfrTestRust.exe"):
            image = directory / name
            record = pe_codeview(image.read_bytes())
            if record is None:
                raise SystemExit(f"{image} has no RSDS record")
            pdb_name, signature = record
            expected = Path(temp) / symsrv_rel(pdb_name, signature)
            subprocess.run(
                [perfr.resolve(), "symbols", "add", "--store", temp, directory / pdb_name],
                check=True,
            )
            if not expected.is_file():
                raise SystemExit(f"{image} needs {pdb_name} with GUID and age {signature}")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("perfr", type=Path)
    parser.add_argument("directory", type=Path)
    args = parser.parse_args()
    check(args.perfr, args.directory)
