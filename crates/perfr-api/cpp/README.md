# perfr from C++ source

`perfr.cpp` is the manual-instrumentation producer as one C++11 file. It
defines the fourteen functions `perfr.h` declares under `PERFR_STATIC`, so a
program compiles it with its own sources and links no perfr library at all.

```sh
c++ -std=c++11 -DPERFR_STATIC -I../include app.cpp perfr.cpp -pthread
```

```cpp
#define PERFR_STATIC   // or -DPERFR_STATIC, for every file of the program
#include "perfr.h"

int main() {
  perfr_init();
  PERFR_SCOPE("main");
  ...
}
```

The calls, the macros and what reaches the timeline are those of `perfr.h`.

## When to use it

`perfr.h` alone loads `libperfr` at run time, and with `PERFR_STATIC` it
expects `libperfr_api.a` on the link line. Use this file where neither is
possible:

- a fully static executable on a C library whose `dlopen` does nothing;
- a toolchain that takes sources and no prebuilt objects, archives or
  shared libraries (it was written to instrument the [ftlc](https://rysana.com/ftlc)
  compiler, which is built by itself and is such a toolchain);
- a build that will not carry a Rust archive.

Everywhere else the header's dynamic mode is the better choice, for the
reason below.

## What it gives up

In dynamic mode the ring protocol is not in the application: the library
beside the service always matches the service. This file compiles the
protocol into the application, as `libperfr_api.a` does. The service refuses
a segment written at another layout version, so a program built with an old
copy of this file shows no manual scopes under a service that has moved on,
and is otherwise unharmed. Take `perfr.cpp` and `perfr.h` from the same
release as the service you run. This copy writes segment layout 2, API 2.

It is also a second implementation. `src/lib.rs` over `perfr-scope-ring` is
the specification; a change to the segment or to the write path there has to
be made here too. `tests/cpp_source.rs` is what notices when it was not.

## Platforms

Linux. On any other system the file compiles every call to a no-op and
`perfr_init()` returns `-ENOSYS`, so a program ported further than this file
needs no `#if` around its build. `-DPERFR_CPP_INERT` asks for that on Linux.

Function hooks work in a program built this way: `perfr_init()` publishes the
address an injected agent calls so that hooked functions and manual scopes
share one segment. `-DPERFR_CPP_NO_DYNAMIC_API` leaves the address out. It is
left out under ftlc, where a function pointer is not a code address; an agent
that finds a segment without one leaves the process alone.

## What was tested

On Linux x86-64, `cargo test -p perfr-api --test cpp_source` builds
`tests/probe.cpp` with this file and plays the service against it with
`perfr_scope_ring`'s reader. Seven tests:

- every call writes the record the Rust producer writes, field by field:
  scopes, async and dynamic scopes, spans at supplied timestamps, instants,
  links, values, log levels, frame marks, and names of 0, 32, 33, 100, 8192
  and 8193 bytes (the last one cut, and marked);
- nothing is written before `perfr_init()` or while nobody captures;
- 32 threads on 16 rings keep each thread's order and lose nothing;
- a ring that laps an unread reader is counted, by the reader and in the
  producer's drop table, and what is left is whole;
- a forked child starts inert, unmaps its parent's segment, and gets a
  segment of its own from `perfr_init()`;
- `perfr_init()` after `perfr_shutdown()` makes a new segment and marks the
  old one superseded;
- a live segment that another copy of the API holds under the process's name
  is not replaced (`-EALREADY`), and a dead one is.

The suite passed with GCC 15.2 and Clang 23.1 at `-std=c++11` with `-Wall
-Wextra -Werror -pedantic`, with each under `-fsanitize=address,undefined`
and `-fsanitize=thread`, and with ftlc 0.5.5 as the compiler:

```sh
CXX=clang++ PERFR_CPP_TEST_FLAGS=-fsanitize=thread cargo test -p perfr-api --test cpp_source
```

Fifteen bugs put into `perfr.cpp` one at a time (a flag bit, two header
fields swapped, the stamp, the ring hash, the lease, the fork handler and
others) each failed it, three of them when the file no longer compiled under `-Werror`.

`PERFR_SOURCE=1 tools/test-programs/PerfrTestCpp/build.sh` builds the C++
test program on this file. A capture of it by perfr 0.1.12 showed its scopes,
async tracks, instants and frames.

A scope, start and stop, on one core of an i9-13900KF (`probe cost`, best of
five runs):

| | before `perfr_init()` | nobody capturing | capturing |
|---|---|---|---|
| `perfr.cpp`, GCC 15.2 `-O2` | 1.5 ns | 1.6 ns | 44 ns |
| `perfr.cpp`, Clang 23.1 `-O2` | 1.0 ns | 1.0 ns | 41 ns |
| `perfr.cpp`, ftlc 0.5.5 `-O2` | 0.9 ns | 1.0 ns | 42 ns |
| `libperfr_api.a` (`PERFR_STATIC`) | 1.4 ns | 3.0 ns | 47 ns |

The reader in that table is the test's own, which only drains the rings. With
the perfr 0.1.12 service recording, the same loop costs 73, 68, 70 and 79 ns
in the four rows (median of five runs).

macOS and Windows were not run: there the file is the no-op build, which was
compiled and tested on Linux only (`-DPERFR_CPP_INERT`). aarch64 was not run.
The file is not installed by the installers; it is in the repository beside
`include/perfr.h`.
