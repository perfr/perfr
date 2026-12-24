<!--
Copyright (c) 2026 The perfr Authors. All rights reserved.
Use of this source code is governed by a BSD-style license that can be
found in the LICENSE file.
-->

# Team symbol server

Publish the debug files from a build once. Developers can then search for
private functions and profile the stripped build on Linux or Windows.
On Linux the disassembly view also gets DWARF source locations. The source
files themselves still need to be available on the profiling machine.

## Try it on one machine

With a Linux executable built with `-g -Wl,--build-id=sha1`, make a detached
debug file and a separate stripped copy. Keep the original build.

```sh
objcopy --only-keep-debug ./app ./app.debug
objcopy --strip-all ./app ./app-stripped
perfr symbols add --store ./symbols ./app.debug
```

Generate a token for this session and start the symbol server in the
background. The token grants read access to the whole store.

```sh
export PERFR_SYMBOL_TOKEN="$(openssl rand -hex 32)"
perfr symbols serve --store ./symbols &
export PERFR_SYMBOL_SERVER=http://127.0.0.1:44768
perfr symbols fetch ./app-stripped
perfr
```

Run `app-stripped` in another terminal. Select it in the viewer, wait for
symbols to load, then search for a private function or record a capture.
The explicit fetch is optional. Selecting a process starts a background
lookup for its modules when `PERFR_SYMBOL_SERVER` is set.

## Publish from CI

Run `perfr symbols add --store DIR FILE...` with write access to the store.
Pass the detached ELF files or the PDBs produced by the linker. The command
copies each file in full, prints its destination and exits with status 2
on failure. Publishing identical files again is safe. Different contents
under an existing key cause an error. Only publish files intended for
everyone with access to this store.

| Build | Store path and HTTP GET path |
| --- | --- |
| Linux | `buildid/<lowercase GNU build ID>/debuginfo` |
| Windows | `<name>.pdb/<GUID><age>/<name>.pdb` |

Keep the PDB basename from the executable's CodeView record. The GUID is
uppercase without separators and the age is unpadded lowercase hex.
Supported PDB filenames use ASCII letters, digits, dots, underscores,
hyphens, spaces and plus signs.

The directory layouts match perfr's release symstore archives. You can
serve an unpacked store directly. Set `--store` to the directory containing
`buildid` or the PDB directories. Give the server account read access and
restrict writes to trusted build jobs. The server skips symlinks below the
store root. It has no upload or capture API.

## Connect a team

Start `perfr symbols serve --store DIR` with `PERFR_SYMBOL_TOKEN` set from
your secret manager. The listener is `127.0.0.1:44768` by default. Use
`--port` to change the port. For remote access, put an HTTPS reverse proxy
on the same host. Forward GET and HEAD with the Authorization header and
strip any URL prefix before forwarding. The server requires
`Authorization: Bearer <token>` on both methods.

On each profiling machine, set the same token and point the **perfr service**
at the proxy. For example, in PowerShell with the token already set, fetch
a PDB using the executable that refers to it.

```powershell
$env:PERFR_SYMBOL_SERVER = "https://symbols.example.org/team"
perfr symbols fetch .\engine.exe
perfr
```

An existing HTTPS server serving those paths also works. Leave
`PERFR_SYMBOL_TOKEN` unset for a store that needs no authentication.
Downloads use `curl` from PATH, require HTTPS outside loopback and do
not follow redirects. Only use a trusted server. A matching build ID
or PDB GUID and age identifies the build but does not authenticate the
publisher. Requests reveal the build ID or PDB basename, GUID and age of
each module looked up, including system libraries.

## Local lookup and offline use

- Linux checks the distribution's build ID directory, debug links,
  `PERFR_SYMBOL_PATH` and the debuginfod client cache first.
- Windows checks the recorded and adjacent PDBs, `PERFR_PDB_DIR` and
  `PERFR_SYMBOL_PATH` first. Separate local store roots with `;` on Windows
  and `:` on Linux.
- perfr then checks its download cache. Set `PERFR_SYMBOL_CACHE` to choose
  a private writable directory. The default is
  `$XDG_CACHE_HOME/perfr/symbols` or `~/.cache/perfr/symbols` on Linux and
  `%LOCALAPPDATA%\perfr\symbols` on Windows. Downloads are checked against
  the requested identity before publication and checked again on reuse.
  Cache files remain until you remove them.

To prepare a machine for offline use, run `perfr symbols fetch FILE...` on
the executables and libraries before starting perfr. Unset
`PERFR_SYMBOL_SERVER` to disable network lookups. The cache still works.
For a shared filesystem, point `PERFR_SYMBOL_PATH` at the store directly.

## Diagnose missing symbols

`GET /api/symbols/status?pid=<pid>` on the **capture service** reports
`symbol_server` counts for the current index when downloads are enabled.
`cache_hits` counts files reused from perfr's cache, `downloaded` counts
new files and `not_found` counts HTTP 404s. Check the service log for
`errors`. A failed transfer or invalid file stops further downloads for
that index. `skipped` counts lookups skipped after an error or after the
20-second background download budget. Local symbol loading continues.

For large builds use `symbols fetch` to allow 120 seconds per file.
The transfer limit is 4 GiB per file. An error leaves the previous cache
entry in place. The sampler and disassembler read local files only. Wait
for the index before recording to use newly downloaded symbols. Already
recorded frames keep their names. Saved captures and macOS dSYMs do not
participate in remote lookup.
