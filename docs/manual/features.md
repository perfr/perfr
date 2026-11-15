# perfr feature catalogue

The published user guide is [`index.md`](index.md) and the pages beside it.
This file stays the agent catalogue: how to reach each feature, and which
e2e screenshot shows it. `docs/e2e/report.md` is the companion, written by
`tools/e2e/perfr_e2e.py` on every run. It is not built into the site.

The [landing page](../index.html) is the site root. It opens a saved
capture in the viewer, then four recordings: attach, the timeline, the
flame graph and the scheduler. The [features page](../features.html) has
the rest of the recordings.

Instructions for the manual writer:

- Describe each feature from this list and its screenshot. Do not invent
  behaviour that is not listed here or visible in the screenshot; where a
  detail is missing, say "see the tooltip" or leave it out.
- Keep the order of this file: getting started, the top bar, the timeline,
  selection, reports, capture files, instrumentation, automation.
- Every code path, pill label and query parameter below is the exact
  spelling the software uses. Keep them verbatim.
- Screenshots are in the perfr-web repository (`screenshots/`, published at
  https://perfr.dev/screenshots/), numbered by scenario. Refer to
  them by file name.

## 1. Getting started

- **One binary.** `perfr --serve 44766` serves the viewer (a WASM
  page embedded in the binary) and the HTTP/WebSocket API on one port,
  on this machine only. `--host` picks the bind address (default
  `127.0.0.1`); with `--host 0.0.0.0` the banner prints every LAN address
  as well and the page opens from another machine on the network, where
  nothing authenticates who connects. `--wire raw|packed|deflate` (env
  `PERFR_LIVE_WIRE`) picks the WebSocket encoding, default `packed`.
  Screenshot: `01-viewer-idle.png`.
- **Windows.** The same binary shape (`perfr.exe`, the viewer embedded)
  on x86-64. Sampling, the scheduler and thread states come from the NT
  Kernel Logger and need the service started from an elevated prompt; the
  status line under the Capture strip says so otherwise. Manual scopes and
  Frida hooks need no privilege. Auto-profiling and kernel uprobes are
  refused with a sentence. See `docs/building_windows.md`.
- **Privileges.** Sampling this process needs `perf_event_paranoid` <= 2.
  System-wide scheduling (the CSW track) needs `perf_event_paranoid` <= 0.
  Root, `CAP_PERFMON` or `CAP_SYS_ADMIN` bypass the sysctl. The process
  row says "CSW needs root" otherwise.
  Uprobe-based dynamic instrumentation always needs `CAP_SYS_ADMIN`:
  the kernel's uprobe PMU checks that capability and no other
  (`perf_uprobe_event_init`), so `CAP_PERFMON`, which every other perf
  path honours, is refused there with EACCES. The `instrumentation`
  scenario reports the refusal by name. To run the
  service privileged without a password prompt, once: `sudo
  tools/sudo/install.sh`. It installs `/usr/local/bin/perfr-sudo`
  and a sudoers rule on that one path; the wrapper runs any executable
  named `perfr` that you own (any build, any checkout) under
  your uid with `CAP_SYS_ADMIN`, `CAP_PERFMON` and `CAP_DAC_READ_SEARCH`
  in the ambient set, and refuses everything else. Know what that is:
  `CAP_SYS_ADMIN` is root in all but name, and any passwordless rule on
  a file you can write extends to any code running as you, so a file
  planted under the right name owns the machine. Fine for a personal
  development box, not for a shared one. Then `sudo -n perfr-sudo
  "$PWD/target/release/perfr" --serve
  44766`, and `tools/e2e/perfr_e2e.py --sudo` uses it by itself.
- **No target needed.** A capture can run with no process selected: the
  scheduler track, the service's own lanes and the agent track still fill.
- **Nothing before the start.** The capture's clock starts when the loop
  does, and the service refuses every event that starts before it: scopes
  an instrumented app wrote into its ring before Record, a scope that was
  open across the start, an agent's back-dated timestamp. The count of
  refused events is in the service log at stop and in `/api/status` as
  `dropped_before_start`; the e2e suite checks the ring's oldest event
  against `capture_start_ns` after every capture.

## 2. The top bar

Left to right, in clusters separated by thin rules. A filled pill is on.

- **Record / Stop** is the one primary button: a red dot to record, a
  pulsing square on red to stop. The X key does the same. It captures the
  selected process, or everything the service sees when none is selected.
  Screenshot: `02-capture-live.png`.
- **Capture timer.** At the right end of the bar, left of More, `m:ss.t`
  (`h:mm:ss` past an hour), in a slot kept whether or not it shows, so
  starting a capture moves nothing:
  how long the capture has been running, on the capture's own clock (the
  live edge past `capture_start_ns`, carried by the viewer's clock between
  frames so it never stalls); after Stop it stays, greyed, at the length
  the capture had, until Clear or the next Record. Nothing is shown before
  the first capture. `capture_elapsed` in `window.__perfr_sel`, label
  `Timer` in `window.__perfr_ui`; the `capture-scheduling` scenario checks
  that it advances while capturing and freezes after Stop.
- **Capture size.** Right of the timer: what the capture would weigh
  saved as a stream (`.perfr.stream`) at this moment, as `12.4 MB`. The
  service counts it as the ring fills (the size of each batch as it is
  written, and the names), so it is the number of bytes
  `/api/capture/export?format=stream` returns, and `/api/status` carries
  it as `stream_bytes`; the page reads it four times a second. Share
  uploads less: it asks for the same stream with its batches deflated
  (`&wire=deflate`), a little over half the size, and its dialog shows
  the size it will post. The dialog also names the capture before it
  goes: the Name field opens on the target process and the time
  (`bevy_city-2026-11-16-143207`), takes another name or a folder path
  (`runs/first`), and shows the link that name gives,
  `perfr.dev/<handle>/<name>`. Left empty, the site names the capture by
  its upload time. It grows
  until it reaches the ring's size and stays there, in the accent colour:
  the ring is full, and the oldest events go as new ones arrive. Shown
  whenever the service holds a capture, running or not; not for a file on
  the page. `stream_bytes` in `window.__perfr_sel`, label `Size` in
  `window.__perfr_ui`.
- **The ring.** A capture has no length limit. What it holds is bounded
  by the ring's size, which is the most a saved stream can weigh: 500 MB
  by default. Past it the service drops the oldest batch of events for
  each new one (`dropped` in `/api/status`), and the page drops the same
  from the timeline (what ended before `evicted_before_ns`), a few lanes
  a frame, so that what is on screen is what a save holds and the page's
  memory stops growing too. A page has limits of its own besides: 48
  million events in its 4 GiB of WebAssembly memory (24 million where
  the browser gives it 2 GiB), and 24 million on one row of a thread. A
  500 MB ring of the densest events holds 45 million, so they bite when
  the ring is set larger or one thread wrote nearly all of it; the page
  then shows the newest it can, the size's hover text says so, and a
  save still holds everything. The size is **Ring size (MB)** in the
  Inspector (More, or `I`): Apply changes it for the running service
  without emptying the capture (a smaller ring drops what no longer
  fits) and saves it as `ring_buffer_bytes` in the settings file for the
  next start. `PUT /api/config` with `ring_buffer_bytes` changes the
  running service only. The service holds the events unpacked, about
  three bytes of memory for each byte of saved stream, and takes sizes
  from 1 MiB to an eighth of the machine's memory (8 GiB at most).
- **Open** opens a saved perfr capture (`.perfr.zip`), a Chrome trace
  (`.json` / `.json.gz`) or a Linux `perf.data`, whose frames the service
  names from the binaries on its machine; dropping the file on the page
  does the same.
  Screenshot: `17-opened-slice.png` (a slice reopened through the API).
- **Save** (the tray icon) is a menu: the whole capture as `.perfr.zip`,
  the selected time slice as its own `.perfr.zip` (when a selection
  exists), or the `.perfr.stream` a web page embeds. See section 7.
- **Clear** (the bin icon) empties the capture everywhere: every event on
  the service and in the page. Refused while a capture is running.
- **Compare** (a tab of the report panel) says what changed between the
  capture on screen and a saved one: every sampled function, scope and
  frame series with its value in both, the interval of the difference and
  a verdict that takes chance into account. `perfr diff a.perfr.zip
  b.perfr.zip` prints the same for two files, and its exit status can
  stand for the verdict in a regression test. See
  [Comparing two captures](diff.md).
  Screenshot: `20-cleared.png`.
- **Settings**, the gear next to the bin, opens the settings window
  (section 3); the target process reads next to it. **Report**
  opens the report panel on the right (section 6). **Self** opens the
  viewer's own profile in a second pane: frame phases as a live timeline of
  the viewer itself, independent of any capture. Screenshots:
  `21-self-pane.png`, `11-self-instrumentation.png`.
- **Follow** keeps the right edge of the window on the newest event during a
  capture (also the space bar).
- **Search box.** Typing filters scopes by name; matching scopes stay lit and
  the rest grey out. Escape clears the search and every selection.
- **Tracks box.** Next to the search: words separated by spaces, and only
  the tracks whose name contains any of them stay on the rail. A thread
  matches by its own name or tid, or by its process's name or pid, so a
  process name shows all of its threads and a thread name shows just that
  thread under its process; the scheduler track matches "scheduler"; a
  process or machine with nothing left under it loses its header. Case-
  insensitive, and *any* word rather than every word, as C++ perfr's track
  filter worked. A `shown/total` count and a × sit beside the box, Escape
  clears it, and a `tracks “…”` chip over the timeline says it is on. It
  is separate from the per-thread hide (right-click) and its "N hidden /
  all" count. `?tracks=physics+render` opens the viewer with it filled.
  Screenshot: `45-track-filter.png`.
- **About.** More → About shows the perfr version, the short commit hash
  (linked to that commit on GitHub), the build date, and the release tag
  when the build is a release. A local build's version is `dev` plus the
  hash. The monospace line in the window is what `perfr --version` prints,
  and the same string is `build` in `window.__perfr_sel`. The service serves
  the viewer with `Cache-Control: no-cache` and an ETag, so a restarted
  service is never a stale tab: a plain reload picks up the new viewer.
- **Stats line.** Live event count, visible count, draw count, the transport
  (`http`, `ws packed`) and, during a capture, the socket's MB/s next to the
  frame rate.
- **More** holds what is used rarely: Demo (synthetic scopes with no
  service attach), UI knobs (the interface part of the settings), Paper (a light canvas), the Inspector, compact tracks. The
  last pill is fullscreen.

## 3. Settings (the gear)

One window behind the gear next to the bin, also from the More menu: the
process and its symbols, what to collect, unwinding, hooks and what is
hooked, then the interface knobs (report spacing, font, track scale). It
opens on first load with a service and closes with its ×. Its rows:

- **Process picker** lists every process the service sees, live; the
  Refresh pill re-reads `/proc`. A row selects a process. The box at its
  left, or a Ctrl+click on it, ticks another one to be captured with
  it, for a program that is several processes none of which launched
  the others: each is sampled and has its own rows, and the capture ends
  when the last of them exits. The ticked processes lead the list, and the
  button counts them (`1234  python3  +1`). The hooks and the Functions
  tab are of the selected one. See
  [Capture](capture.html#several-processes). The **Symbols** pill next to it shows the
  state for the selected process (`symbols loading`, `ready N fn M mod`,
  or an error) and a click loads or reloads them. Symbols load on their
  own as soon as a process is selected, and the service loads them itself
  when a capture starts with hooks and none are loaded yet.
- **COLLECT** toggles: **CSW** context switches (the scheduler track),
  **States** thread state slices, **API** manual `perfr.h` scopes,
  **Sample** callstack sampling with the period in ms next to it,
  **Health** the Node Health track (the machine's CPU, memory,
  pressure, disks, network and GPU every 500 ms, under the target; see
  [Capture](capture.html#node-health)). Every
  thread of the target is sampled, including threads born during the
  capture: each sampled thread also carries a task-event ring, and the
  fork record a clone produces names the new thread, which is sampled
  from that pass on, as C++ perfr reacts to PERF_RECORD_FORK. A slow
  scan of the thread list is the safety net and logs if it ever finds
  a thread no fork record announced. **Children** (on by default, Linux
  services): a fork record that names a new process is a child, which
  is sampled from that pass on too, like the children that were already
  running, each with an unwinder and symbols of its own, read off the
  capture thread; up to 64 processes at once. A walk of `/proc` under
  the targets once a second is the safety net there.
- **Python** (a COLLECT toggle, on by default, Linux and Windows
  services): when the target has a Python interpreter mapped, its Python
  stacks are read from outside with py-spy, about a thousand times a second
  and without pausing or suspending it, and joined to the stack samples. A
  Python function is then a frame like any other, named
  `function (file.py:line)` with its source file as the module, in the Flat
  report, the trees, the flame graph, a sample's callstack and the saved
  capture; the interpreter's frames between one Python function and the
  next are left out and what runs under the innermost one is kept. In the
  Flat report and the trees a small `py` follows its name. The
  threads take the names Python gives them, and once the GIL has changed
  hands a **GIL** row of the process shows who held it. What a merged stack
  can claim, the limits and the measured cost (Linux only) are in
  [Capture](capture.html#python-programs). The e2e scenario is
  `python-stacks` (`tools/test-programs/PerfrPythonStacks`); that suite is
  Linux. The reader has a test of its own: a `python3` child on Linux, and
  `python_stacks.py` on Windows
  (`crates/perfr-pystack/tests/reader.rs`). `windows-rust` ran that test
  on CPython 3.12.10.
- **Output** (a COLLECT toggle, off by default, Linux and macOS
  services): what the target writes to its standard output and standard
  error becomes log lines of the threads that wrote them, with nothing
  changed in the program. The lines are recorded as written, at the info
  level: no level and no value is read out of their words. The
  service loads its agent into the target to read it, as for a hook, and
  probes the entry of `write` only, so samples taken inside it still
  unwind. See [Capture](capture.html#what-the-program-prints). The e2e
  scenario is `program-output`
  (`tools/test-programs/PerfrProgramOutput`).
- **GPU** (a COLLECT toggle, off by default, Linux services, NVIDIA): every
  CUDA kernel and memory copy the target's GPU runs is a span on a lane
  labelled `GPU` under the thread that launched it, from when the GPU
  started it to when it ended. The forward pass's kernels are under the thread that
  ran the forward pass, the backward pass's under the autograd thread,
  and the gap between a launch and its kernel is how far behind the GPU
  is. `GET /api/functions/stats` and `perfr_function_stats` list GPU time
  by kernel, for one thread with `tid`. Read with CUPTI by the agent the
  service loads for hooks; nothing in the program is patched. See
  [Capture](capture.html#what-the-gpu-runs).
- **UNWIND** is a two-way switch, **DWARF** or **FP**. **HOOKS** is another:
  **Frida** (the default) or **Uprobes**. Frida's note reads "requires
  permission to attach to the target". Uprobes reads "requires Linux
  uprobe permissions" and needs `CAP_SYS_ADMIN`; `CAP_PERFMON` alone is
  refused with EACCES. **Dedupe**, shown only while Uprobes is selected
  (on by default), is what keeps a lost or doubled probe hit from becoming
  a ghost scope. Every hit carries its stack pointer, so entries and
  returns are paired by stack frame: an entry at or above an open frame
  means that frame's return was lost (the open entry is discarded), a
  return from a frame nothing is open at means its entry was lost (the
  return is dropped), and an entry repeating the last one's stack and
  instruction pointer from another CPU is the kernel reporting one hit
  twice on a thread migration (dropped, the C++ `UprobesUnwindingVisitor`
  rule). Off, hits are paired by count alone, as a plain stack; the
  status line after the capture counts what each rule did.
- **Auto-unhook** (on by default, 100k calls/s) switches off a hooked
  function that fires past the rate, mid-capture, on both engines: the
  Frida agent mutes it in the target, the uprobe session disables its
  probes. A function that hot is not something to time with a hook -- the
  samples already show it -- and hooked it costs the target about a core
  for spans no timeline can draw. When it fires, the instrumentation line
  turns amber with a ⚠ naming the function and its rate, and an instant
  `auto-unhooked: <function>` marks the moment on the thread where it
  happened. The checkbox and the rate are **user settings the service
  keeps on disk** (`~/.config/perfr/settings.json`, `$XDG_CONFIG_HOME`
  honoured; the invoking user's home under sudo), so they hold across
  browsers and restarts; `GET`/`PUT /api/settings` reads and replaces
  them, and a capture request may carry its own `max_hook_calls_per_s`
  (0 = never) for one capture.
- **Auto** (auto-profiling) lets the service choose what to hook. Every
  two seconds it reads the sampling report of the last five and hooks the
  next functions it points at, widest inclusive share first, three at a
  time, never one the hook-safety analyzer calls unsafe. A function that is
  only risky because a call sits in its first five bytes is hooked: that
  warning is about inline trampolines, and uprobes are unaffected. It
  unhooks what does not pay: a function past half the budget on its own
  (too hot to time with a hook; the samples already show it), one that
  completed no call in the time it was actually armed (tried again later,
  less often each time, and then left alone), one that was entered and never
  returned (a main loop; not tried again), and the hottest of the rest while
  the set is over the budget. A hook that burns a whole step's budget cuts
  the step short.
  It converges on a set that shows where the time goes at about the budget
  or less, and keeps going, so a new code path gets picked up. The budget,
  1000 scopes/s by default, is a user setting (`auto_profile_scopes_per_s`
  in `~/.config/perfr/settings.json`, the field beside the pill). It hooks
  with kernel uprobes, the one engine that can arm mid-capture (a capture
  started with Auto on uses them for every hook; they need CAP_SYS_ADMIN),
  within the 16-hook cap and under Auto-unhook's limit. Each hook and unhook
  is an instant `auto-profile: hooked|unhooked <function>: <why>` on the
  target's main thread; the instrumentation line reads "auto-profiling: N
  function(s) hooked, X of Y scopes/s", and its tooltip lists the set and
  the last actions. The pill works mid-capture too; switching it off leaves
  the hooks as they are. API: `"auto_profile": true` in the capture start
  body, `POST /api/auto_profile {"on": bool}`, and `auto_profile` /
  `auto_profile_status` in `/api/status`. The `auto-profile` e2e scenario
  (box3d, `--sudo`) checks it hooks, unhooks a hot function, stays under
  budget, leaves the target alive and keeps the set when switched off.
- **HOOKED** counts the hooked functions and opens the **Functions**
  view; "Unhook all" clears them. After Record, the line says what was
  armed ("instrumenting N of M functions") or why nothing was.
- **Hook safety.** Instrumenting a function that is not a clean entry point
  can crash the target: a symbol that points at padding or data, a uprobe
  landing mid-instruction, an inline hook relocating a branch wrongly. The
  service decodes each function's entry (`hook_safety`, x86) and the
  Functions list flags the dangerous ones with a ⚠ and a reason on hover:
  an entry that does not decode or is a `ret`/trap (the symbol is not a
  function), a function too small for a probe, or a relative branch in the
  first bytes an inline trampoline would overwrite. `/api/functions/search`
  carries the verdict (`safety`: safe / risky / unsafe / unknown; unknown
  is a non-x86 module, not judged). Screenshot: `46-hook-danger-cue.png`.
- **Crash diagnostics.** When the target dies mid-capture with hooks armed,
  the service writes a crash report (`perfr-hook-crash-<pid>.json`, next to
  a pre-arming `perfr-hooks-<pid>.json` journal) naming the prime suspect
  and listing every armed hook with its entry bytes, disassembled entry and
  safety verdict. The suspect is matched by the kernel's faulting
  instruction pointer when the kernel log is readable (`CAP_SYSLOG`, or
  `kernel.dmesg_restrict=0`), else by the most dangerous armed hook. On a
  confirmed crash the viewer shows a red banner and a ☠ on the culprit row
  (`/api/status`'s `hook_crash`).

## 4. The timeline

- **Rows.** A machine row, the scheduler (one lane per core, with the
  core's top frequency when the capture recorded one, and a chip for kind
  or cache where the cores differ), then one row per process with its tracks under it. A thread is a track (its states,
  samples and scopes packed under its row); a thread's async spans are a
  track of their own (`async  <tid>  <name>`), and so is each value graph
  (`service cpu %`, `service rss MiB`, `events per pass`, any `perfr_value`
  from an instrumented app). New ones start out under the thread that
  emitted them. Screenshot: `19-service-lanes.png`.
- **Collapse.** The chevron on a process, machine or thread row folds it.
  A folded thread keeps what heads its row: its state bar, its sample bar
  and its first row of scopes, each where it is when the thread is open,
  so folding takes the deeper rows away and nothing that stays moves. With
  Ctrl held (Cmd on a Mac), the chevron of a thread folds or unfolds every
  thread of its process with it.
  `?collapse=scheduler` in the URL folds the scheduler on load.
- **Reorder and hide.** Every track has a handle: threads, async tracks and
  graphs each drag on their own, within their process or into another one
  -- a graph next to the thread it feeds in a different process, say. A
  track under a process that is not its own keeps its owner's tint and
  carries a `from <pid> <process>` badge; clicking the badge sends it back
  under its thread. Hiding a thread hides its tracks wherever they are.
  Processes drag within a machine, machines as a whole. The hide button on
  a thread row hides it; "Show hidden threads" brings them back.
  Screenshot: `46-track-moved.png`.
- **Navigation.** Wheel over the ruler zooms, Ctrl+wheel zooms anywhere,
  drag pans, W/S zoom and A/D pan while held, Home or a double-click on the
  ruler fits the capture. The window cannot pan before the first event or
  past the last, and Home never fits narrower than a few microseconds.
- **Frames.** A capture of a program that marks its frames
  (`perfr_frame_mark`, section 8) has a strip under the ruler with one bar
  per frame, as tall as the frame was long. The strip always shows the
  whole capture and does not follow the timeline's zoom, so a slow frame is
  in sight from anywhere. The time the timeline is showing is a window on
  it, lit while the rest steps back: dragging the window pans the timeline,
  and the handle on each edge moves that edge, to grow or shrink what the
  timeline shows. The wheel over the strip, or a pinch, grows and shrinks
  the window too.
  A bar is drawn against the median frame: the accent colour up to 1.5
  medians, amber up to 2.5, red past that, and the strip is three medians
  tall, so one hitch does not flatten the rest. Where several frames share
  a pixel the bar is the longest of them. Hovering a bar gives its time,
  the rate that time comes to, and its ratio to the median; a click shows
  that frame in the timeline, centred and filling nine tenths of the
  width. Behind the tracks of the process that marked the frames, and only
  those, every other frame is a little darker, so where a frame ends can be
  read off any of its threads; the scheduler, other processes and the row
  that names the process keep their plain ground (a folded process shows no
  bands), and a second process that marks frames has bands of its
  own. A right-drag on the strip measures as it does on the ruler, and a
  selection crosses the strip as one column. The bands fade out once frames are
  a few pixels wide. The rail beside the strip names the series and its
  median frame, and with more than one series in the capture a click there
  moves on to the next. Screenshots: `51-frame-strip.png`,
  `52-frame-clicked.png`, `53-frame-window.png`.
- **Scrolling the tracks.** Wheel over the tracks scrolls them with inertia;
  the vertical scrollbar at the timeline's right edge is the viewer's own:
  drag its handle, or click the track above or below it to page. The
  report splitter sits just right of it and only that resizes the panel.
- **Hover.** A scope shows its name and duration in a tooltip. The sample
  bar under each thread shows one tick per sample, a white line on the
  dark bar, and nothing else stands for a sample on the timeline: the
  sampled frames stay in the report, not on the thread track, as in C++
  perfr. Hovering a tick shows that sample's callstack, leaf first, and
  a click puts it on the clipboard, one frame a line.
- **Cursor line.** A vertical line follows the pointer across every track,
  as in C++ perfr, so a scope on one thread can be lined up with the
  others. Where it crosses a graph lane a dot marks the curve and the
  value at that time is written beside it, for every graph in view.
- **Graph lanes.** Every value name a thread reports is a lane of its own,
  labelled by the name with its latest value, scaled to what is in view.
  The curve enters the window at the value it held before it and leaves
  at the value after, so a graph zoomed out reads whole.
- **Rows.** A thread has a row once it has said something: a scope, a
  sample, a value, a hooked call. The scheduler's thread-state slices
  alone do not earn one, so a capture of a busy process is not a wall of
  rows for threads that only ever slept.
- **Colour.** Scopes are coloured by thread. On the scheduler, the slices
  of the capture's target are in colour and every other process's are
  grey; a capture with no target has them all in colour. A saved capture
  names its target, so a file opens the same way. When a thread is focused
  (section 5) the scheduler greys every other thread's slices and keeps
  the focused one in colour; the thread tracks keep their colours, so the
  focused thread can be read against the others.

## 5. Selection and focus

- **Thread focus.** Clicking a thread header, or one of its scopes, focuses
  that thread: the scheduler shows only its slices in colour and a chip
  above the timeline names it. Screenshot: `12-thread-focus.png`.
- **Clearing.** Escape, a click on empty canvas, or the chip's × clears the
  focus, the scope pick and the measure at once. Only a header or a scope
  selects; a click on nothing never selects.
- **Sample bar.** Each thread has a dedicated sample bar, a strip on a
  slightly lifted background under its scopes, with a white tick per
  callstack sample, as in C++ perfr. Hovering a tick shows the callstack;
  clicking one copies it.
- **Time selection.** The button decides the scope. A **left-drag on one
  thread's sample bar** selects that thread's samples only, drawn right on
  its bar (C++ perfr's per-thread callstack selection), with the report
  scoped to the thread. A **right-drag anywhere** -- the ruler, a bar, or
  empty space -- selects every thread's samples in the window, drawn
  full-height. Ctrl+drag (or ⌘+drag) draws a marquee over scopes and
  copies a text report; it does not zoom. The samples inside the
  marquee, on the threads whose tracks it crosses, become the
  selection as well. Several drags accumulate (Shift adds).
- **Hook from the report.** Right-clicking a function in the Flat report
  or in a call tree offers "Hook function for dynamic instrumentation"
  (or "Unhook function"). The function joins the capture row's hook list,
  its row turns accent-coloured, and a line above the report says how
  many are hooked and that Record arms them. Functions the service could
  not place in a file (the vDSO, an imported capture) say "Not hookable".
  Screenshot: `24-hook-from-report.png`.
- **Scope menu.** Right-clicking a scope opens a menu: "Sampling report for
  this scope" builds the report over every instance of that scope on that
  thread (the samples that fell inside any call of it); "Highlight every
  instance" lights them on the timeline. Screenshots: `13-scope-menu.png`,
  `14-scope-report.png`.

## 6. The report panel

Opened by the Report pill or by a selection. The title line says what the
report covers; under it a row of tabs (the current one underlined in the
accent) and the filter box. The panel
is resizable with the splitter; dragged fully to one side it collapses to a
slim edge tab that brings it back. `?report=flat|top_down|bottom_up|modules|live|flame|functions|code`
in the URL opens a tab on load.

- **Filter box.** "filter functions", next to the tabs: rows whose name or
  module does not contain the text are not shown, with a "N of M functions
  match" line above the Flat report; a call tree shows only the paths to
  matching nodes and opens them; Modules and Live filter the same way.
  Escape in the box, or its ×, clears it. C++ perfr's filter over the
  sampling report. Screenshot: `25-report-filter.png`.

- **Select and copy.** Left-drag over the rows of a report table (Flat,
  Top-down, Bottom-up, Modules, Functions) to select a range — they
  highlight, and drag also feeds the batch-hook. **Ctrl/Cmd+C**, or the
  **Copy** button by the title, puts the selected rows on the clipboard —
  the whole table when nothing is selected — as an aligned monospace table
  with a header (percentages right-aligned, call-tree names indented by
  depth), which pastes cleanly into a document or chat. The button reads
  "Copy N" while a selection stands. Screenshot: `48-report-copy.png`.

- **Flat** a hooked checkbox, then self and inclusive percentages per
  function, with module; ticking the box hooks the function for the next
  Record, as in C++ perfr's sampling report. Every column header sorts
  the rows (a second click flips the direction; the arrow says which);
  sorting by hooked lists every hooked function first.
  Names come from the module's detached debug file when the distribution's
  `-dbg` package is installed, else its symbol tables; the `[vdso]` is a
  module too; Rust names are demangled. What has no name shows as
  `module+0xoffset`. Screenshot: `03-report-flat.png`.
- **Top-down / Bottom-up** call trees, expandable, with "expand all" and
  "collapse all" pills and the expansion slider of C++ perfr's call tree
  on the filter row under the tabs, so the title row above the tabs never
  moves. A tree arrives open along every node over the slider's share of
  the samples; at the left end ("open all", the default) the whole tree
  is open, towards the right only the hottest path. A node opens or folds
  on its triangle, or on its name with Ctrl held (Cmd on a Mac); a plain
  click on the name leaves the tree alone. Screenshots: `04-report-topdown.png`,
  `05-report-bottomup.png`.
- **Modules** the loaded modules and their function counts. Screenshot:
  `06-report-modules.png`.
- **Live** one row per scope name with count, total, average, min, max and
  standard deviation, updated as events arrive (Welford, no recomputation).
  Clicking a row shows its duration histogram on a log scale and highlights
  the scope on the timeline. The header counts scopes and samples and shows
  the sample rate; a "samples by thread" line follows. Screenshot:
  `15-live-tab.png`.
- **Flame** the top-down tree as a flame graph; hover names a bar, a click
  highlights that function on the timeline, a double-click zooms the graph
  to that bar's subtree (double-click the root bar or press Zoom out to
  come back). Screenshot: `16-flame-tab.png`.
- **Functions** every function the service indexed for the selected
  process, alphabetical, with a hooked checkbox column, size and module;
  the column headers sort it (hooked first, by size, by module); the
  filter box narrows it; the first 500 matches are listed until "Show
  all", which lists every match and lays out only the rows in view, so
  50,000 rows cost what a screenful does. Ticking a row hooks it for the
  next Record, the same list the report's right-click feeds. C++ perfr's
  Functions view.
- **Code** the code views. Right-click a function in the Flat report, a
  call tree or the Functions list and pick "Show disassembly and source":
  the service disassembles the function out of the process's module
  (Intel syntax, call and branch targets named), walks the module's line
  table for it, and the tab opens with the function's source file when
  the line table names one and the file is on this machine. The service
  reads a source file only if a disassembly named it or it is under a
  root listed in `PERFR_SOURCE_ROOTS` (colon-separated). Both tests are
  made on the file the path resolves to, so `..` and symlinks do not
  reach outside, and only regular files are read. Three ways to read
  it, in the segmented control: **Source** alone, **Disassembly** alone,
  and **Both**, the C++ perfr `AnnotatingLine` layout: the instructions
  are the text, and each source line is inserted, on a raised row, above
  the first instruction it produced; instructions from lines of other
  files (inlined callees) carry `file:line` at their end instead. The
  gutter shows line numbers or addresses; bytes, mnemonic, registers,
  sizes, immediates and call targets are coloured the Darcula way the C++
  app's highlighters are, as are keywords, types, calls, numbers, strings,
  comments, preprocessor lines, lifetimes, attributes and macros in Rust,
  C and C++ source. The rows are laid out only for the screenful in view,
  so a 50,000-line file scrolls like a short one, and the panel scrolls
  sideways to the end of the longest line in view. A module built without
  line info (no `-g`) gives disassembly only, and the line under the
  toolbar says so. **Examples** opens code with nothing captured: two
  files of this repository embedded in the viewer (`uprobes.rs`,
  `UprobesUnwindingVisitor.cpp`), opened at their first function, and the
  running perfr's own `UprobeSession::drain_up_to`, disassembled
  live from its binary with its source interleaved, the way a hooked
  function in a `-g` build reads. The text is selectable: drag across lines
  to select a range and Ctrl+C copies it; **Copy** in the toolbar copies the
  whole listing at once. A copied source line comes back as written (no line
  number, so it pastes as code); a copied instruction comes back as
  `address  instruction  ; target`. Screenshots: `26-code-both.png`,
  `27-code-source.png`.

## 7. Capture files

- **Format.** `.perfr.zip` is a stored zip holding Parquet tables
  (`events`, `samples`, `frames`) and a `manifest.json` with the target pid,
  the slice window if any, and every process and thread name. Encodings do
  the compression (delta on timestamps, dictionaries elsewhere); no codec,
  so any Parquet reader opens it. Blog post 18 has the numbers.
- **Save / Save slice** from the top bar, or `GET /api/capture/export?format=bundle&t0=..&t1=..`.
  A slice of a file on disk is cut without reading the whole file (row-group
  statistics), which is what `perfr --slice <in> <out> <t0> <t1>` does.
- **Open** from the top bar, drop on the page, `POST /api/capture/import`
  with the file as the body, or `POST /api/capture/open {"path": ..., "t0":
  ..., "t1": ...}` to open a file the service can see. Screenshot:
  `17-opened-slice.png`.
- **Stream export.** `GET /api/capture/export?format=stream` writes the
  frames a connecting viewer receives as one `.perfr.stream` file, led by
  a start frame that names the capture's target. Its
  event batches are in the format the service sends its viewers
  (`--wire`, packed unless set), or the one named by `&wire=raw`,
  `&wire=packed` or `&wire=deflate`; a viewer reads all three. The
  viewer opens it with `viewer/index.html?capture=<url>` and no service:
  the pills that need a service are hidden and the file name shows next to
  the link dot. Everything else works, the sampling report included: with
  no service the viewer folds the sampled frames it holds into the Flat
  report, the call trees, the flame graph and the scope-scoped report
  itself (modules and hooking stay the service's). This is how the web
  site embeds a capture. The file is drawn as it downloads: the timeline
  fills in from the first events, and Share and the whole-capture report
  wait for the last byte. A download that breaks off, or a file with a
  frame that cannot be read, leaves what was read on screen with a notice
  and nothing to share. With `&replay=1` it is played in at the speed it
  was recorded at, the view following it as in a live capture, until it is
  all in or the reader clicks, types or scrolls. The window stays where the
  replay left it: at the end it goes the last of the way to the capture's
  end and rests there, two seconds wide, and it does not jump out to the
  whole capture. Home shows the whole capture, as always.
  Screenshot: `23-static-viewer.png`.
- **Python.** `crates/perfr-capture/python/open_capture.py <unzipped dir>`
  reads the tables with pyarrow and prints the columns and counts; its
  README documents every column. The `python-reader` scenario runs it on
  the bundle the suite just exported.

## 8. Manual instrumentation

- **The API** is the `perfr-api` crate at `crates/perfr-api`: Rust
  functions `init`, `shutdown`, `start`, `stop`, `start_async`, `instant`,
  `link`, `value`, `now_ns`, `log`, `frame_mark`, and the RAII helpers `span`, `span_async`,
  `scope`, `scope_async`. The same crate builds the static `libperfr_api.a`,
  and `crates/perfr-lib` builds the shared `libperfr` from it, with a C ABI (`perfr_init`, `perfr_start`, `perfr_stop`,
  `perfr_instant`, `perfr_link`, `perfr_value`, `perfr_now_ns`, ...) and a
  versioned function table (`perfr_api_table_v1`).
- **Shipping shape: one header, one library, no linking.**
  `crates/perfr-api/include/perfr.h` is a single file a C or C++
  project includes; it links nothing. `perfr_init()` loads `libperfr`
  at run time -- from `$PERFR_LIB`, beside the executable, beside the
  `perfr` on `PATH` (then `~/.local/bin`, `~/.perfr/bin`), or the
  system loader -- checks the ABI version, and fills a process-wide table.
  Installers put the header in `~/.local/include` (Windows:
  `<install dir>\include`), not beside the binary; compile with
  `-I~/.local/include`. The library stays beside `perfr`. Without a
  library every call is one predictable branch and `perfr_init()`
  returns `PERFR_E_NOLIB`. The ring protocol therefore lives only in the
  library that ships beside the service (`build-service-musl.sh`,
  `tools/build/build-service-macos.sh` and `install.sh` place it there), never in a
  compiled application. `#define PERFR_STATIC` keeps the link-time shape
  for musl. `PERFR_SCOPE("name")` is RAII in C++ and a cleanup attribute in
  GNU C.
- **Python** is the pure-Python package at `crates/perfr-api/python`
  (`pip install perfr-api`, module `perfr_api`): the same search order,
  ctypes over the same library, `with perfr.scope(...)` and `@perfr.scope`.
- **C#** is `crates/perfr-api/csharp`, package id `Perfr`, namespace
  `Perfr`, class `Profiler`, targets `net6.0`, `net8.0`, and
  `netstandard2.1`. It loads `libperfr` through `NativeLibrary` (or
  `dlopen` / `LoadLibrary` on netstandard2.1, whose contract has no
  `NativeLibrary`) and checks `perfr_api_table_v1`.
  `using (Profiler.Scope("name"))` stops the scope. Tested on Linux x86-64 with the .NET 8 SDK: a missing `PERFR_LIB`
  is a no-op, and with `libperfr.so` a scope is written into the process
  segment only while the capturing word is set. `dotnet pack` builds a
  nupkg and nothing is pushed to NuGet. macOS and Windows were not run.
- **Lua** is `crates/perfr-api/lua`. LuaJIT uses FFI. Lua 5.4 loads
  `perfr_native.so`, which includes `perfr.h`. `with_scope` works on both;
  `local _ <close> = perfr.scope("name")` is Lua 5.4. Tested on Linux with
  Lua 5.4.6 and LuaJIT 2.1 against `libperfr.so`.
- **Zig** is `crates/perfr-api/zig` (Zig 0.17.1). `defer scope.end()` is
  the scope. Tested on Linux with `zig test` against `libperfr.so`.
  `zig build test` caches its run step and does not see a new `PERFR_LIB`.
- **Swift** is `crates/perfr-api/swift` (tools version 5.10). `withScope`
  and a class `deinit` stop the scope. Tested on Linux with Swift 6.1.2
  against `libperfr.so`.
- **Java and Kotlin** are `crates/perfr-api/java`. `libperfr_jni.so`
  includes `perfr.h`. Java uses try-with-resources. Kotlin adds
  `scope(name) { }`. Tested on Linux with OpenJDK 21 and Kotlin 2.1.10
  against `libperfr.so`. No Gradle or Maven project, and no NuGet-style
  publish.
- **Julia** is `crates/perfr-api/julia`. `ccall` through Libdl, and
  `scope("frame") do ... end`. Tested on Linux with Julia 1.13.3 against
  `libperfr.so`. The package is not registered.
- **Mojo** is `crates/perfr-api/mojo`. It calls `OwnedDLHandle` and
  `external_call`. It was not compiled: the Mojo toolchain was not
  available. CI runs `mojo build` only when `mojo` is on `PATH`.
- **GDScript** is not a binding. `crates/perfr-api/gdscript/README.md`
  says why a GDExtension does not fit this tree and what one would look
  like. JavaScript, TypeScript, and WASM are not in this tree.
- **Thread names** in these bindings are the operating-system name
  (`pthread_setname_np` / `SetThreadDescription`). `libperfr` has no
  thread-name entry. On Linux the name is 15 bytes and perfr reads it
  from `/proc/<pid>/task/<tid>/comm`. The Linux tests check
  `/proc/thread-self/comm`.
- **Distribution.** Prebuilt wheels, never source-to-compile, so no toolchain
  is needed to install. `tools/release/build_wheels.sh <platform>` cuts two
  platform wheels from one build (so their ring protocol matches): `perfr-api`
  bundles a `libperfr` cross-built against glibc 2.17 (manylinux2014); and
  `perfr` (`crates/perfr/python`) carries the static
  `perfr` binary, the library and `perfr.h`, installs an
  `perfr` command, and depends on `perfr-api`. The
  `.github/workflows/python-wheels.yml` matrix builds a wheel per platform
  and publishes to PyPI on a version tag. The `curl … | sh` installer and the
  release archives stay for users who do not want Python in the loop. Because
  the service is the authority on the ring version, the Python loader and
  `perfr.h` prefer a library found beside `perfr` over any bundled
  copy, and the service now logs a one-line warning naming the version when it
  finds a segment written by a mismatched library.
- **Examples** for each language: `crates/perfr-test-rust`
  (`PerfrTestRust`) and, under `tools/test-programs/`, `PerfrTestC`,
  `PerfrTestCpp` (RAII, built header-only by their `build.sh`;
  `PERFR_STATIC=1` links) and `PerfrTestPython` (the package). Each runs
  every call; the `api-*` scenarios capture them with `PERFR_LIB` naming
  the tree's library.
  Screenshots: `07-api-rust.png`, `08-api-c.png`, `09-api-cpp.png`,
  `10-api-python.png`.
- **Unreal Engine.** `integrations/unreal/` has the `PerfrProfiler` plugin
  (one Core-only module: registers perfr as an Unreal external profiler, so
  `-perfr -statnamedevents` sends every `SCOPED_NAMED_EVENT`,
  `SCOPE_CYCLE_COUNTER` and engine named event to a capturing service, plus
  a frame mark per frame, and gives game modules `perfr.h`), an
  optional one-header engine patch for `TRACE_CPUPROFILER_EVENT_SCOPE*`,
  and the guide. Screenshot: `unreal-named-events.png`.
- **Bevy.** `crates/perfr-tracing` is a `tracing-subscriber` layer for
  Bevy's `LogPlugin::custom_layer`: with Bevy's `trace` feature every
  system, schedule and render pass is a scope named by its path, `info!`
  and friends are log lines, and each frame is a frame mark.
  `integrations/bevy/` is the guide.
- **What reaches the timeline.** Scopes nest per thread, async spans get
  their own track, `instant` is a zero-length mark, `link` joins a start to
  a later thread, `value` draws a lane.
- **Frame marks.** `frame_mark()` (`perfr_frame_mark`, `PERFR_FRAME_MARK()`,
  `perfr_api.frame_mark()`), called once per turn of the program's loop,
  says where one frame ends and the next begins. Two consecutive marks are
  one frame: a bar in the frame strip and a band behind the process's tracks
  (section 4). A name (`frame_mark_named("physics")`,
  `PERFR_FRAME_MARK_NAMED`) marks a series of its own, for a render thread
  or a fixed-step simulation beside the main loop. The time before the
  first mark and after the last is no frame, and a frame during which the
  ring lost records is not drawn. `GET /api/functions/stats` and
  `perfr_function_stats` have one row per series, of kind `frame`: its
  count, average, minimum and maximum are the frame times.
- **Log lines.** `log(level, text)` (`perfr_log`, `PERFR_LOG`,
  `perfr_api.log`) writes a line on the same ring as scopes, with its
  level, thread and timestamp. Each line is a tick on its thread's sample
  bar, in its level's colour and over the samples (a thread that is not
  sampled has them in a row of their own), and the **Logs** window lists the lines in the visible range. A line names
  no scope: clicking a scope lists the lines logged while it was open on
  that thread, and a scope that recurs folds identical lines with a count.
  `GET /api/logs` and the `perfr_logs` MCP tool read the same thing.
- **The service instruments itself** with the same API: read context
  switches, read samples, unwind, symbolize, drain scope rings, push to
  viewer, and its `events per pass`, `service cpu %` and `service rss MiB`
  lanes. Every frame sent to a viewer is a scope on the WebSocket task's
  thread, named for what it carries (`ws send events`, `ws send string`,
  `ws send name`, `ws send status`, `ws send hello`, `ws send capture
  mark`), with the frame's size on a `ws frame bytes` lane, and the
  encoding of a batch is `encode events`: capture the service to see the
  cost of streaming. Screenshots: `11-self-instrumentation.png`, `19-service-lanes.png`.

## 9. Agents and automation

- **`perfr-scope`** (`target/release/perfr-scope`) puts anything that
  can run a command on the timeline: `perfr-scope start <name>` / `stop`,
  `instant <name>`, `value <name> <number>`, and `run [--name N] -- <cmd>`
  which wraps a command in a scope. `--track` names the track (default
  `agent`), `--url` the service (default `http://127.0.0.1:44766`, env
  `PERFR_TRACK` / `PERFR_URL`). The scopes appear under a process named for
  the track. Screenshot: `18-agent-track.png`.
- **`POST /api/scope`** is what the CLI calls: `{"track": "agent",
  "action": "start"|"stop"|"instant"|"value", "name": ..., "value": ...,
  "timestamp_ns": ...}`. A `stop` with nothing open is refused, so a script
  cannot corrupt the track.
- **`POST /api/events`** takes a batch from a producer that knows its own
  structure: `{"clock": "monotonic_ns"|"unix_ns", "processes": [{pid,
  name}], "threads": [{pid, tid, name}], "spans": [{pid, tid, name,
  start_ns, duration_ns, depth, track: "scope"|"async"}], "instants": [{pid,
  tid, name, timestamp_ns}], "values": [{pid, tid, name, timestamp_ns,
  value}]}`. Every list is optional. Rows are named as given, so a work
  queue can show each task as a process and each agent as a thread of it;
  `unix_ns` timestamps are moved onto the capture clock by the service.
  The reply counts what was accepted and what was refused for starting
  before the running capture. The `q perfr` bridge in
  github.com/pierricgimmig/q is the first producer.
- **HTTP API.** `/api/status`, `/api/processes`, `/api/capture/start|stop|export|import|open|clear`,
  `/api/symbols/load|status|modules`, `/api/functions/search`,
  `/api/sampling/report` and `/api/sampling/tree` (with `t0`, `t1`, `tid`
  or `scope=<name id>`), `/api/timeline`, `/api/frame`, `/api/config`,
  `/api/self/start|stop`, `/api/demo/start|stop`, and the `/ws` event
  stream. There is no authentication, so the service decides by `Host` and
  `Origin` who it answers: its own viewer and clients that are not web
  pages (curl, `perfr mcp`, a peer), addressing it by IP address, as
  `localhost`, or by the machine's own host name (`name` or `name.local`).
  A page on another origin, or one whose DNS name was pointed at the
  service, gets 403 on every route including the WebSockets.
- **Readouts for a harness.** The page publishes `window.__perfr_sel`
  (selection, focus, tab, wire, socket rate, view, event count),
  `window.__perfr_ui` (the rectangle of every pill, report tab, menu item,
  Live row and track row painted this frame, by label such as `Clear`,
  `row:thread:<pid>:<tid>`, `menu:report`, `live:<name>`) and
  `window.__perfr_self` (the frame-phase breakdown while the Self pane is
  open). `tools/e2e/perfr_e2e.py` clicks by label through these.

- **The web site.** `python3 build_site.py` in the perfr-web repository builds a static
  directory: the [landing page](../index.html) (a capture embedded in
  the page, then four recordings), the [features page](../features.html),
  this manual, the blog, screenshots and the e2e report. `python3 serve.py --dir site
  --port 8081` serves it on the LAN. Regenerate the recordings with
  its `media-kit` (see that repository's README). Screenshot: `22-website.png`.

- **Benchmark.** More ▸ Benchmark (F3) opens a window that asks the service
  for fake scopes as fast as you like: `threads` (16) threads of nested call
  trees `depth` (8 to 16) deep, at a rate the slider sets, logarithmic from
  one event a second to a million, sent to the service as it moves while the
  benchmark runs. Start with nothing recording and it starts a capture of
  its own on pseudo-process `perfr-bench`; start during a capture and it
  joins it at the live edge. The readout is what the service achieved over
  the last second and the total. Agents use `POST /api/bench/start`
  (`threads`, `depth_min`, `depth_max`, `rate`, all optional),
  `POST /api/bench/rate` (`rate`), `POST /api/bench/stop` and
  `GET /api/bench`. A known, steady, adjustable load for the ring, the wire,
  the listing and the LOD.

## 10. Screenshot index

| File | Scenario | Shows |
|---|---|---|
| `01-viewer-idle.png` | viewer-idle | The page with no capture |
| `02-capture-live.png` | capture-scheduling | Scheduling slices streaming in |
| `03-report-flat.png` | report-tabs | Flat sampling report |
| `04-report-topdown.png` | report-tabs | Top-down tree |
| `05-report-bottomup.png` | report-tabs | Bottom-up tree |
| `06-report-modules.png` | report-tabs | Modules |
| `07-api-rust.png` .. `10-api-python.png` | api-* | Manual instrumentation from each language |
| `11-self-instrumentation.png` | self-instrumentation | The service's own scopes |
| `57-python-stacks.png`, `58-python-rows.png` | python-stacks | A Python program while it is captured, and once stopped: the GIL row and Python's names for the threads |
| `12-thread-focus.png` | thread-focus | A focused thread and its chip |
| `13-scope-menu.png` | scope-report | The right-click menu on a scope |
| `14-scope-report.png` | scope-report | The report over one scope's instances |
| `15-live-tab.png` | live-tab | Live statistics and a histogram |
| `16-flame-tab.png` | flame-tab | The flame graph |
| `17-opened-slice.png` | save-slice-open | A saved slice reopened |
| `18-agent-track.png` | agent-scopes | Scopes from `perfr-scope` on the agent track |
| `19-service-lanes.png` | service-lanes | The service's cpu and rss lanes |
| `20-cleared.png` | clear | The empty timeline after Clear |
| `21-self-pane.png` | wire-and-perf | The viewer's self-profile pane |
| `22-website.png` | website | The site's front page with the embedded capture |
| `23-static-viewer.png` | website | The viewer alone on a stream file, no service |
| `24-hook-from-report.png` | hook-from-report | The hook menu on a report row |
| `25-report-filter.png` | report-filter | The Flat report narrowed by the filter box |
| `26-code-both.png` | code-views | The Code tab in Both mode: the service's own function, source lines above the instructions they produced |
| `27-code-source.png` | code-views | The Code tab on an embedded Rust file, highlighted |
| `45-track-filter.png` | track-filter | The tracks box narrowing the rail to the physics threads |
