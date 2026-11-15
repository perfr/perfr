# Troubleshooting

## perf_event_paranoid

The service reads `/proc/sys/kernel/perf_event_paranoid` and prints what this process may do. Root, `CAP_PERFMON` (Linux 5.8+) or `CAP_SYS_ADMIN` bypass the sysctl. Otherwise:

| Level | What an unprivileged process may open |
|---|---|
| −1 | No restrictions |
| 0 | System-wide (per-CPU) events, which the scheduler needs |
| 1 | Per-task events only, no system-wide |
| 2 | Per-task user-space events only. Sampling your own process still works |
| 3 | No `perf_event_open` for unprivileged users (the Debian/Ubuntu patch) |

So sampling the target needs paranoid at 2 or below, and the scheduler (system-wide context switches) needs 0 or below. An unreadable paranoid file is treated as 2: the service tries, and the kernel decides.

The report the service prints offers three ways to enable what was denied. One of them:

```
sudo sysctl -w kernel.perf_event_paranoid=0
```

To keep that across reboots, the same report writes:

```
echo 'kernel.perf_event_paranoid=0' | sudo tee /etc/sysctl.d/99-perfr-perf.conf
```

Or grant the binary capabilities, without changing the sysctl. The report’s command is:

```
sudo setcap cap_perfmon,cap_sys_ptrace+ep /path/to/perfr
```

On kernels older than 5.8 that line uses `cap_sys_admin` instead of `cap_perfmon`. File capabilities are ignored on a filesystem mounted `nosuid`. Sampling another user’s process also needs `CAP_SYS_PTRACE` and permission to ptrace it (`kernel.yama.ptrace_scope`).

The installer’s closing note says sampling needs paranoid at −1. That is stricter than the service. Trust the table above.

## Uprobes need CAP_SYS_ADMIN

Kernel uprobes are checked in `perf_uprobe_event_init` before `perf_event_paranoid` is consulted. Lowering paranoid does not arm them, and neither does `CAP_PERFMON` alone: that call returns EACCES.

When no probe arms, the instrumentation line is:

```
no hooks armed: uprobes need CAP_SYS_ADMIN. Run the service with sudo, or: sudo setcap cap_sys_admin,cap_perfmon,cap_dac_read_search+ep <perfr>
```

Frida does not use that capability. Its note on the HOOKS row is “requires permission to attach to the target”.

`perfr setup` does not grant it, and neither does `perfr setup --yes`: they apply the sysctls and at most `cap_perfmon,cap_sys_ptrace`. `perfr setup --uprobes` is the explicit request. It puts `cap_sys_admin,cap_perfmon,cap_dac_read_search+ep` on the binary, after asking when run at a terminal, and every later run of that binary holds them.

`CAP_SYS_ADMIN` is root in all but name. A passwordless sudo rule on a binary you can overwrite is a root shell for anything running as you. Fine on a personal machine, not on a shared one.

## A kernel without uprobes

If the kernel was built without `CONFIG_UPROBE_EVENTS`, opening a uprobe fails with:

```
this kernel has no uprobe PMU (CONFIG_UPROBE_EVENTS)
```

Switch **HOOKS** to **Frida**, or boot a kernel that has the uprobe PMU. There is no userspace flag that adds the PMU.

## Windows: the kernel logger needs an elevated prompt

On Windows the scheduler, thread states and call-stack samples come from the NT Kernel Logger, an ETW session only administrators may start. From an ordinary prompt the capture runs with manual scopes and Frida hooks only, and the status line reads:

```
Windows: no kernel logger (needs an elevated prompt): no scheduler, thread states or samples
```

Open a terminal with *Run as administrator* and start `perfr` there. A UAC-filtered token (an administrator account in a normal prompt) is not elevated. The service sets the machine's profile interval to 1 kHz for the capture and puts it back to the 1 ms default when the capture stops; it changes nothing else.

Only one kernel logger session exists per machine. A session another tool left running (`xperf`, `wpr`, a profiler that crashed) is stopped when a capture starts; a tool recording at the same time loses its session.

Frida hooks from an elevated service into an unelevated target of the same user work. An unelevated service cannot hook or read an elevated target.

## Opening or clearing while a capture is running

Clear, and opening a `.perfr.zip`, are refused until you stop:

- `busy: stop the capture before clearing`
- `busy: stop the capture before opening one`

Opening a Chrome or Perfetto trace is different. The viewer stops the capture itself, then replaces the timeline. If a live capture ends the moment you open a `.json` trace, that is this path, not a crash.

## A Python program shows only the interpreter

The report of a Python target should name its Python functions (`crunch (app.py:10)`). When every stack is `_PyEval_EvalFrameDefault` instead:

- The service log has a line that starts `the Python stacks of pid ... are not being read:` with the reason. The usual one is that the service may not read the target's memory. On Linux that needs the same permission as attaching to it. `kernel.yama.ptrace_scope` of 1 allows it only for a process the service started; `perfr doctor` reports the value and `perfr setup` can lower it or grant `cap_sys_ptrace`. On Windows the open asks for `PROCESS_VM_READ` (and `PROCESS_QUERY_INFORMATION` and `PROCESS_SUSPEND_RESUME`; the reader does not suspend the target). The process's owner can open it. Another user's process, an elevated target, or a protected one comes back "Access is denied" until the service is started from a prompt opened with *Run as administrator*. A capture that has samples is already elevated, because the kernel logger needs it.
- No line at all about Python: the service did not take the target for a Python program. On Linux it looks for `python3.x` or `libpython3.x.so` among the target's mapped files. On Windows it looks for `python.exe`, `pythonw.exe`, `python3x.dll`, `python3.dll` or `libpython3.x.dll` among the loaded modules. A program with the interpreter linked in under its own name needs `"python_stacks": true` in the capture request.
- **Python** is off in Settings, COLLECT.
- The service is a macOS one. The macOS service does not read Python stacks. Linux and Windows do.
- The interpreter is not CPython, or is a version py-spy 0.4.3 does not know (it knows 2.3 to 2.7 and 3.3 to 3.15). The log line gives py-spy's own reason. On Windows, samples that stay on `_PyEval_EvalFrameDefault` after the log says Python was found usually mean that name was not in the DLL's PDB or its export table, so the frames could not be placed. The versioned `python3x.dll` is where those frames are; `python3.dll` does not export the function.

Some samples keeping the interpreter's frames is expected: the last line of the capture's log counts them and says why. See [Python programs](capture.html#python-programs).

## A perf.data shows `module+0x…` instead of function names

A `perf.data` has addresses and no names; whoever opens it reads the names from the binaries. [Linux perf recordings](everywhere.html#linux-perf-recordings) has the whole rule. In short:

- The page has no service behind it, or the service is not on Linux: the page read the file itself, and cannot see the binaries. Open the recording in the page perfr serves on the machine that recorded it.
- The service did read it, and some frames are still `module+0x…`: the binary is not at the recorded path any more, has been rebuilt since (the build ids differ), or has no symbols. The service log says which: `N files read, N not found, N of another build`. Kernel frames need this machine to be running the kernel that was recorded, and `/proc/kallsyms` to show addresses (`kernel.kptr_restrict = 0`, or run the service with `CAP_SYSLOG`). A kernel module's frames also need the module to be loaded where it was when `perf` recorded, which a reboot changes.
- Frames that are a bare address (`0x7f…`) were in no mapped file: code a JIT wrote, or what a frame-pointer walk makes of a program built without frame pointers. Record with `--call-graph dwarf` for the second.

## The timeline stays empty

- No process selected, and **CSW** / **States** off, and nothing in the target calling `perfr.h`: there is nothing to draw. Turn on Sample or CSW, or [instrument the code](index.html#instrument-your-code).
- The process row or the service log says CSW needs a lower paranoid value. See the table above.
- On Windows, the status line says the kernel logger needs an elevated prompt. See above.
- Uprobes selected, Functions hooked, and the amber line says no hooks armed. The setcap command is in the line.
- **API** is off, so manual scopes are dropped even though the program calls them.
- The capture clock starts when Record does. Scopes written before that, or still open across the start, are refused. `/api/status` counts them as `dropped_before_start`.
