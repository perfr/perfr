# Release tooling

## Cutting a release

[`release.sh`](release.sh) bumps the release versions, commits
`Release perfr X.Y.Z`, and pushes an annotated `perfr-v*` tag. Pushing the
tag is what publishes. `--dry-run` stops before the commit, the tag, and
the push. Use `--wait` to follow both workflows after pushing the tag.
[docs/releasing.md](../../docs/releasing.md) is the full
description, including what happens when `main` rejects the push.

`test_release.sh` runs shellcheck and the script against a temporary
origin (a dry-run, a real tag, and the refusals).

[`check_tag.sh`](check_tag.sh) is the first step of both release workflows:
it refuses a tag that does not name the version stamped in
`crates/perfr/Cargo.toml`, which is the version the binaries report.

## Python wheels

`build_wheels.sh` builds the two pip packages for one or more platforms:

| Package | Wheel carries | Command it adds |
|---|---|---|
| `perfr-api` | prebuilt `libperfr`, the manual API alone (glibc 2.17 on Linux) | — (`import perfr_api`) |
| `perfr` | `perfr` binary + the full `libperfr` (API and hook agent) + `perfr-hook` + `perfr.h`, depends on `perfr-api` | `perfr` |

Both wheels for a platform are cut from **one** build, so the ring protocol
version matches between the library that writes scopes and the service that
reads them.

```bash
python3 -m venv .venv && . .venv/bin/activate
pip install 'setuptools>=77' cargo-zigbuild ziglang build wheel
tools/release/build_wheels.sh linux-x86_64 linux-aarch64 macos-arm64 macos-x86_64
# wheels land in dist/wheels/
```

Platform keys: `linux-x86_64`, `linux-aarch64`, `macos-x86_64`, `macos-arm64`.
zig cross-links every target from a Linux host; on a macOS host the mac targets
use Apple's toolchain. Wheels are stripped and tagged `py3-none-<platform>` —
one wheel serves every Python 3.

The script refuses to run if the release version drifts between
`crates/perfr-api/Cargo.toml`, the two `pyproject.toml`s, the
`perfr-api==` pin in perfr, and the two `__version__`s: bump all of
them together.

The perfr wheel's `libperfr` is the full one (`--features native`: the
manual API plus the Gum hook agent) and comes with `perfr-hook` and
`licenses/`; the service loads them from the directory that contains
`perfr`. The script builds them for the wheel target.
`PERFR_COMPANIONS_DIR=<dir>` skips that build and copies a directory already
produced by `tools/frida/build.sh`. The perfr-api wheel's `libperfr` is the
API alone, cross-built against the glibc floor.

Debug symbols for the GitHub release binaries are split out by
`tools/release/split_debug.py` and published beside the release; see
[docs/releasing.md](../../docs/releasing.md).

Local check:

```bash
python3 -m venv /tmp/v
/tmp/v/bin/pip install --no-index --find-links dist/wheels perfr
/tmp/v/bin/python -c "import perfr_api as o; print(o.init(), o.library_path())"
/tmp/v/bin/perfr --help
```

CI (`.github/workflows/python-wheels.yml`) checks matching wheel pairs with
`wheel_release.py`. A `perfr-v*` push publishes them to PyPI via Trusted
Publishing and attaches the same files to the GitHub release. Manual runs
stop after validating the build. See [docs/releasing.md](../../docs/releasing.md)
for the two publisher settings, retries and the `pipx` fallback.
