// Copyright (c) 2026 The perfr Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Serve mode: run the WASM live viewer and drive captures from its UI.
//!
//! Run with no arguments, the service starts the live-viewer server
//! (`perfr-live-server`), prints its URL, and waits. The viewer's Capture
//! strip lists real processes from `/proc`, and its Record button starts and
//! stops a real capture through this service: stack sampling, system-wide
//! scheduling, thread states, manual scopes, hooks, GPU telemetry and the
//! machine's own health (`health.rs`), read by one loop on a thread of its
//! own (`capture_loop`). The macOS and
//! Windows file-writing modes run that same loop headless; the Linux one is
//! a separate, older pipeline (`main.rs`).
//!
//! Everything captured is pushed into the viewer's ring as `LiveEvent`s,
//! which is what the timeline renders. The mapping is direct: a scheduling
//! slice, for one, is a `SCHEDULING_SLICE` on (pid, tid) with the core in
//! `extra`.

use crate::functions::FunctionIndex;
use crate::report::{FrameInfo, SampleRange, SampleStore, StoredSample, TreeMode};
use crate::scopes::ScopeSource;
#[cfg(target_os = "linux")]
use crate::telemetry::TelemetryHelper;
#[cfg(target_os = "linux")]
use crate::thread_state::{Focus, ThreadStateTracer};
use crate::hooks::{HookSpec, MAX_HOOKS};
#[cfg(target_os = "linux")]
use crate::uprobes::UprobeSession;
#[cfg(target_os = "linux")]
use crate::python::PythonStacks;
#[cfg(target_os = "macos")]
use crate::macos::capture_loop;
#[cfg(target_os = "windows")]
use crate::windows::capture_loop;
#[cfg(target_os = "linux")]
use crate::visible::VisibleProcesses;
#[cfg(target_os = "linux")]
use crate::symbolize::Symbolizer;
use perfr_live_event::LiveEvent;
#[cfg(any(test, target_os = "linux", target_os = "windows"))]
use perfr_live_event::{kind, thread_state};
#[cfg(target_os = "linux")]
use perfr_thread_states::Slice;
#[cfg(any(test, target_os = "linux"))]
use perfr_wire::{Event as WireEvent, METRIC_UNKNOWN_U32, METRIC_UNKNOWN_U64};
#[cfg(target_os = "linux")]
use perfr_perf_records::reader::{parse_record_sample_with, SampleFlags, REGS_USER_ALL_COUNT};
#[cfg(target_os = "linux")]
use perfr_unwind::unwinder::StartRegs;
#[cfg(target_os = "linux")]
use perfr_unwind::{ProcessUnwinder, UnwindEnd};
use std::collections::HashMap;
use perfr_live_server::{http, ControlHooks, LiveService, ServerConfig};
#[cfg(target_os = "linux")]
use perfr_perf_records::reader::{parse_context_switch, parse_mmap, MmapRecord};
#[cfg(target_os = "linux")]
use perfr_perf_records::{record_type, ForkExit, Lost};
#[cfg(target_os = "linux")]
use perfr_tracing_state::context_switches::{ContextSwitchManager, SwitchOut};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Arc, Mutex};

/// Default port, matching the C++ service so the URL is familiar.
pub const DEFAULT_PORT: u16 = 44766;

/// Name ids for symbolized frames start here, clear of the ids the server
/// assigns to its own lanes.
#[cfg(any(target_os = "linux", target_os = "windows"))]
pub(crate) const FRAME_NAME_ID_BASE: u32 = 1 << 20;

/// And end here, where the names of manual scopes begin (`scopes.rs`). Both
/// allocators write into the service's one table of names, so a frame id
/// past this renames a scope.
#[cfg(any(target_os = "linux", target_os = "windows"))]
const FRAME_NAME_ID_END: u32 = 2 << 20;

/// The last frame id, shared by every name that no longer fits the range.
#[cfg(any(target_os = "linux", target_os = "windows"))]
pub(crate) const FRAME_NAME_ID_OTHER: u32 = FRAME_NAME_ID_END - 1;

// The fixed lanes sit below the frames, and the frames below the agent
// names (hashed into the top half of the id space).
#[cfg(any(target_os = "linux", target_os = "windows"))]
const _: () = assert!(gpu_lane::JOB < FRAME_NAME_ID_BASE && FRAME_NAME_ID_END <= AGENT_NAME_ID_BASE);

/// A synthetic pid for machine-wide GPU tracks, so they lane on their own
/// rather than inside whatever process happened to be captured.
#[cfg(any(test, target_os = "linux"))]
const GPU_PID: u32 = 0xFFFF_FF01;

/// Name ids for the GPU metric lanes. Fixed, so a lane keeps its identity
/// across captures.
mod gpu_lane {
    pub const UTILIZATION: u32 = 4_000;
    pub const MEMORY_MIB: u32 = 4_001;
    pub const POWER_W: u32 = 4_002;
    pub const TEMPERATURE_C: u32 = 4_003;
    pub const SM_CLOCK_MHZ: u32 = 4_004;
    pub const PROCESS_MEMORY_MIB: u32 = 4_005;
    pub const JOB: u32 = 4_006;
}

/// Registers the GPU lane names once, so the viewer can label them.
fn intern_gpu_lane_names(service: &LiveService) {
    service.intern_id(gpu_lane::UTILIZATION, "GPU utilization %");
    service.intern_id(gpu_lane::MEMORY_MIB, "GPU memory MiB");
    service.intern_id(gpu_lane::POWER_W, "GPU power W");
    service.intern_id(gpu_lane::TEMPERATURE_C, "GPU temperature C");
    service.intern_id(gpu_lane::SM_CLOCK_MHZ, "GPU SM clock MHz");
    service.intern_id(gpu_lane::PROCESS_MEMORY_MIB, "GPU memory (process) MiB");
    service.intern_id(gpu_lane::JOB, "GPU job");
}

/// Names the Node Health track for the viewer: its process, one thread
/// per group, and the lanes. At every capture start, since a capture's
/// names are forgotten when the next one begins.
#[cfg(target_os = "linux")]
fn name_health_track(service: &LiveService) {
    use perfr_live_event::health;
    service.set_process_name(health::PID, health::PROCESS_NAME);
    for (tid, name) in health::GROUPS {
        service.set_thread_name(health::PID, *tid, name);
    }
    for lane in health::LANES {
        service.intern_id(lane.id, lane.name);
    }
}

/// Turns one pod telemetry/job event into viewer events.
///
/// Metrics become VALUE samples on their own named lanes -- the viewer draws
/// those as value-over-time tracks. Unsupported metrics (the sentinels) are
/// skipped rather than plotted as zero, so a card that cannot report power
/// leaves a gap instead of a flat line at the bottom.
#[cfg(any(test, target_os = "linux"))]
fn gpu_events(event: &WireEvent) -> Vec<LiveEvent> {
    let mut out = Vec::new();
    match event {
        WireEvent::GpuMetrics {
            timestamp_ns,
            device_index,
            gpu_utilization_percent,
            memory_used_bytes,
            process_memory_used_bytes,
            temperature_celsius,
            power_milliwatts,
            sm_clock_mhz,
            ..
        } => {
            let tid = *device_index;
            let mut value = |name_id: u32, v: f32| {
                out.push(LiveEvent::from_value(*timestamp_ns, GPU_PID, tid, name_id, v));
            };
            if *gpu_utilization_percent != METRIC_UNKNOWN_U32 {
                value(gpu_lane::UTILIZATION, *gpu_utilization_percent as f32);
            }
            if *memory_used_bytes != METRIC_UNKNOWN_U64 {
                value(gpu_lane::MEMORY_MIB, (*memory_used_bytes / (1 << 20)) as f32);
            }
            if *process_memory_used_bytes != METRIC_UNKNOWN_U64 {
                value(
                    gpu_lane::PROCESS_MEMORY_MIB,
                    (*process_memory_used_bytes / (1 << 20)) as f32,
                );
            }
            if *temperature_celsius != METRIC_UNKNOWN_U32 {
                value(gpu_lane::TEMPERATURE_C, *temperature_celsius as f32);
            }
            if *power_milliwatts != METRIC_UNKNOWN_U32 {
                value(gpu_lane::POWER_W, *power_milliwatts as f32 / 1000.0);
            }
            if *sm_clock_mhz != METRIC_UNKNOWN_U32 {
                value(gpu_lane::SM_CLOCK_MHZ, *sm_clock_mhz as f32);
            }
        }
        // A GPU job is a span on the device's own lane, from submission to
        // the fence signalling completion.
        WireEvent::GpuJob {
            tid,
            depth,
            amdgpu_cs_ioctl_time_ns,
            dma_fence_signaled_time_ns,
            ..
        } => {
            out.push(LiveEvent {
                start_ns: *amdgpu_cs_ioctl_time_ns,
                duration_ns: dma_fence_signaled_time_ns.saturating_sub(*amdgpu_cs_ioctl_time_ns),
                tid: *tid,
                pid: GPU_PID,
                kind: kind::API_SCOPE,
                depth: *depth as u8,
                extra: 0,
                _pad: 0,
                name_id: gpu_lane::JOB,
            });
        }
        _ => {}
    }
    out
}

/// Interns function names into the viewer's table, handing back the id the
/// LiveEvent carries. The viewer renders the name; we only allocate ids.
#[cfg(any(target_os = "linux", target_os = "windows"))]
pub(crate) struct FrameNames {
    service: Arc<LiveService>,
    store: Arc<SampleStore>,
    ids: HashMap<String, u32>,
    next: u32,
    /// The range ran out and the shared id has been named.
    overflowed: bool,
    /// The ids of the Python interpreter's eval function, under each name it
    /// was sampled by (it has a `.cold` part): the frames a Python stack
    /// takes the place of, see `python.rs`.
    #[cfg(any(target_os = "linux", target_os = "windows"))]
    python_eval: Vec<u32>,
    /// The ids of every other frame inside the interpreter's own image.
    #[cfg(any(target_os = "linux", target_os = "windows"))]
    python_image: std::collections::HashSet<u32>,
}

#[cfg(any(target_os = "linux", target_os = "windows"))]
impl FrameNames {
    pub(crate) fn new(service: Arc<LiveService>, store: Arc<SampleStore>) -> FrameNames {
        FrameNames {
            service,
            store,
            ids: HashMap::new(),
            next: FRAME_NAME_ID_BASE,
            overflowed: false,
            #[cfg(any(target_os = "linux", target_os = "windows"))]
            python_eval: Vec::new(),
            #[cfg(any(target_os = "linux", target_os = "windows"))]
            python_image: std::collections::HashSet::new(),
        }
    }

    /// What a frame id is to a Python stack: the interpreter's eval
    /// function, another frame of the interpreter, or anything else.
    #[cfg(any(target_os = "linux", target_os = "windows"))]
    pub(crate) fn python_kind(&self, id: u32) -> perfr_pystack::Native {
        if self.python_eval.contains(&id) {
            perfr_pystack::Native::Eval
        } else if self.python_image.contains(&id) {
            perfr_pystack::Native::Interpreter
        } else {
            perfr_pystack::Native::Other
        }
    }

    #[cfg(any(target_os = "linux", target_os = "windows"))]
    pub(crate) fn id_for(&mut self, name: &str) -> u32 {
        self.id_for_frame(&crate::symbolize::ResolvedFrame {
            name: name.to_string(),
            module: String::new(),
            address: 0,
            function_id: 0,
            language: perfr_live_event::language::NATIVE,
        })
    }

    /// Ids are keyed by name, not by address: two addresses inside one
    /// function must share a row in the report and a box on the timeline.
    /// The module and address kept alongside are the first ones seen for that
    /// name, which is what the call tree shows.
    pub(crate) fn id_for_frame(&mut self, frame: &crate::symbolize::ResolvedFrame) -> u32 {
        if let Some(id) = self.ids.get(&frame.name) {
            return *id;
        }
        // Names are per function when there are symbols, but per address
        // without them (JIT code, a stripped module), and a long capture
        // can see more distinct addresses than the range holds. What does
        // not fit shares one row rather than taking a scope's id, and is not
        // remembered: the map would grow without bound otherwise.
        if self.next >= FRAME_NAME_ID_OTHER {
            if !self.overflowed {
                self.overflowed = true;
                log::warn!(
                    "more than {} distinct frame names in this capture; further ones are shown as \"(other)\"",
                    FRAME_NAME_ID_OTHER - FRAME_NAME_ID_BASE
                );
                self.service.intern_id(FRAME_NAME_ID_OTHER, "(other)");
                self.store.record_frame(
                    FRAME_NAME_ID_OTHER,
                    FrameInfo { name: "(other)".to_string(), ..FrameInfo::default() },
                );
            }
            return FRAME_NAME_ID_OTHER;
        }
        let id = self.next;
        self.next += 1;
        // Both sides need the mapping: the viewer to draw the label, the
        // report to name the row.
        self.service.intern_id(id, &frame.name);
        self.store.record_frame(
            id,
            FrameInfo {
                name: frame.name.clone(),
                module: frame.module.clone(),
                address: frame.address,
                function_id: frame.function_id,
                language: frame.language,
            },
        );
        self.ids.insert(frame.name.clone(), id);
        #[cfg(any(target_os = "linux", target_os = "windows"))]
        if perfr_pystack::is_eval_frame(&frame.name) {
            self.python_eval.push(id);
        } else if perfr_pystack::is_python_image(&frame.module) {
            self.python_image.insert(id);
        }
        id
    }
}

/// The newest capture: the flag its thread watches, and who it follows.
struct CaptureState {
    /// Replaced by every start, see [`CaptureSlot`]. Read by the one
    /// question that must not wait for the slot: whether a loop is live.
    running: Arc<Mutex<Arc<AtomicBool>>>,
    target_pid: Arc<AtomicI32>,
}

/// A capture's thread and the flag that thread watches.
///
/// The flag is the capture's own. The loop clears it itself when its target
/// exits and then looks at it again; with one flag shared by every capture, a
/// Record that set it in between kept the old loop going, waited for it in
/// `join`, and had its own capture ended by the old loop's eventual stop.
///
/// A cleared flag means the loop was told to stop, not that the thread is
/// gone: the tail still pushes events and samples (for up to ten seconds
/// when it waits for symbols). Only the handle says the capture is over.
struct CaptureSlot {
    running: Arc<AtomicBool>,
    handle: std::thread::JoinHandle<()>,
}

/// The capture slot once nothing is writing into the ring and the sample
/// store, for Clear, Open and Import, which replace both. `None` while a
/// capture is running or one is being started or stopped. A capture whose
/// loop has ended is waited for: emptying the ring under its tail left the
/// tail's events in the opened capture, with a second "capture finished".
/// The guard keeps a Record from starting until the caller is done.
fn idle_capture_slot(worker: &Mutex<Option<CaptureSlot>>) -> Option<std::sync::MutexGuard<'_, Option<CaptureSlot>>> {
    let mut slot = match worker.try_lock() {
        Ok(slot) => slot,
        Err(std::sync::TryLockError::WouldBlock) => return None,
        Err(std::sync::TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
    };
    if slot.as_ref().is_some_and(|capture| capture.running.load(Ordering::SeqCst)) {
        return None;
    }
    if let Some(ended) = slot.take() {
        if ended.handle.join().is_err() {
            log::warn!("the previous capture worker panicked");
        }
    }
    Some(slot)
}

/// The function catalogue behind the viewer's hook picker.
///
/// Indexing a large process reads and parses every mapped ELF, which takes
/// long enough to be noticeable, so it runs on its own thread and the viewer
/// polls `/api/symbols/status` until it flips from `loading` to `ready`. That
/// three-state shape is the viewer's, not ours: it already knows how to wait.
#[derive(Default)]
pub(crate) struct SymbolState {
    started: Option<std::time::Instant>,
    elapsed_ms: Option<u64>,
    functions_loaded: usize,
    modules_loaded: usize,
    symbol_server: Option<crate::symbols::Stats>,
    pid: u32,
    status: String,
    error: String,
    index: Option<Arc<FunctionIndex>>,
}

impl SymbolState {
    fn status_json(&self) -> String {
        let (functions, modules) = match &self.index {
            Some(index) => (index.len(), index.module_count()),
            None => (self.functions_loaded, self.modules_loaded),
        };
        serde_json::json!({
            "pid": self.pid,
            "elapsed_ms": self.elapsed_ms.or_else(|| self.started.map(|t| t.elapsed().as_millis() as u64)),
            "status": if self.status.is_empty() { "idle" } else { self.status.as_str() },
            "module_count": modules,
            "function_count": functions,
            "symbol_server": self.symbol_server,
            "error": self.error,
        })
        .to_string()
    }
}

/// Tells the running capture, if there is one, to stop and waits until
/// `deadline` for its thread to finish. False when it had not by then, or
/// when a start or a stop held the slot for that long.
#[cfg(any(test, unix))]
fn stop_capture_before(worker: &Mutex<Option<CaptureSlot>>, deadline: std::time::Instant) -> bool {
    let pause = std::time::Duration::from_millis(10);
    loop {
        let mut slot = match worker.try_lock() {
            Ok(slot) => slot,
            Err(std::sync::TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => {
                if std::time::Instant::now() >= deadline {
                    return false;
                }
                std::thread::sleep(pause);
                continue;
            }
        };
        let Some(capture) = slot.take() else { return true };
        capture.running.store(false, Ordering::SeqCst);
        while !capture.handle.is_finished() {
            if std::time::Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(pause);
        }
        let _ = capture.handle.join();
        return true;
    }
}

/// The write end of the pipe the signal handler reports to; -1 until
/// [`stop_cleanly_on_signals`] has made it.
#[cfg(unix)]
static STOP_SIGNAL_PIPE: AtomicI32 = AtomicI32::new(-1);

/// SIGINT and SIGTERM land here. Only what a handler may do: one `write`,
/// of one byte to a pipe that is empty, which cannot fail and so leaves the
/// interrupted thread's `errno` alone.
#[cfg(unix)]
extern "C" fn on_stop_signal(signal: libc::c_int) {
    let byte = signal as u8;
    // SAFETY: `write` is async-signal-safe; the fd is a pipe this process
    // keeps open for its whole life.
    unsafe {
        libc::write(STOP_SIGNAL_PIPE.load(Ordering::Relaxed), std::ptr::from_ref(&byte).cast(), 1);
    }
}

/// How long a signalled service gives its capture to wind down: the tail
/// waits up to ten seconds for symbols and five for Frida to detach.
#[cfg(unix)]
const STOP_ON_SIGNAL_WITHIN: std::time::Duration = std::time::Duration::from_secs(20);

/// Makes Ctrl-C and `kill` end a running capture the way Stop does before
/// the process dies. Killed outright, nothing of a capture's tail ran: the
/// capturing leases on every instrumented process's scope ring stayed taken
/// (they keep recording until some later service frees them), a Frida target
/// stayed hooked unless the helper noticed, and the helper processes, the
/// transport file and the hook journal were left behind.
///
/// The process still dies of the signal, so whoever sent it sees the same
/// exit status as before. The handler is one-shot: a second Ctrl-C while the
/// capture winds down kills at once.
#[cfg(unix)]
fn stop_cleanly_on_signals(worker: Arc<Mutex<Option<CaptureSlot>>>) {
    let mut fds = [0 as libc::c_int; 2];
    // SAFETY: plain libc calls on fds this function owns.
    unsafe {
        if libc::pipe(fds.as_mut_ptr()) != 0 {
            log::warn!("no signal handling: {}", std::io::Error::last_os_error());
            return;
        }
        // Not for the helper processes the service spawns.
        for fd in fds {
            libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
        }
    }
    let read_fd = fds[0];
    STOP_SIGNAL_PIPE.store(fds[1], Ordering::SeqCst);
    let watcher = std::thread::Builder::new().name("perfr-signals".to_string()).spawn(move || {
        let mut byte = 0u8;
        loop {
            // SAFETY: reads one byte into a one-byte buffer.
            let n = unsafe { libc::read(read_fd, std::ptr::from_mut(&mut byte).cast(), 1) };
            if n == 1 {
                break;
            }
            if n == 0 || std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
                return;
            }
        }
        let signal = libc::c_int::from(byte);
        let capturing = worker.try_lock().map(|slot| slot.is_some()).unwrap_or(true);
        if capturing {
            log::info!("signal {signal}: stopping the capture before exiting");
            if !stop_capture_before(&worker, std::time::Instant::now() + STOP_ON_SIGNAL_WITHIN) {
                log::warn!("the capture did not stop in time; exiting anyway");
            }
        }
        // SAFETY: restores the default action and delivers the signal again,
        // which ends the process.
        unsafe {
            libc::signal(signal, libc::SIG_DFL);
            libc::raise(signal);
        }
        std::process::exit(128 + signal);
    });
    if let Err(error) = watcher {
        log::warn!("no signal handling: {error}");
        return;
    }
    for signal in [libc::SIGINT, libc::SIGTERM] {
        // SAFETY: installs a handler that only calls `write`.
        unsafe {
            // A signal the service was started with ignored stays ignored:
            // a shell does that to SIGINT for what a script runs with `&`.
            let mut inherited: libc::sigaction = std::mem::zeroed();
            if libc::sigaction(signal, std::ptr::null(), &mut inherited) == 0
                && inherited.sa_sigaction == libc::SIG_IGN
            {
                continue;
            }
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = on_stop_signal as extern "C" fn(libc::c_int) as usize;
            action.sa_flags = libc::SA_RESETHAND | libc::SA_RESTART;
            libc::sigemptyset(&mut action.sa_mask);
            libc::sigaction(signal, &action, std::ptr::null_mut());
        }
    }
}

/// Drops what the previous capture left on `/api/status` for the next one:
/// its auto-profiling status and its hook-crash report. The report outlives
/// the capture that produced it so the operator sees what happened, but only
/// until the next Record: kept longer, every later capture, of any process,
/// showed a fresh tab the old crash and handed it to an agent asking for
/// the status.
fn forget_previous_capture(service: &LiveService) {
    service.set_auto_profile_status(serde_json::Value::Null);
    service.set_hook_crash("");
    // The last capture's closing line ("target 1234 exited; capture
    // stopped") is not this capture's state: left until the loop wrote its
    // own, a client asking right after Record read it as the answer.
    service.set_instrumentation_status("");
}

/// The processes a capture of `pid` and `also_pids` is of, `pid` first and
/// each of them once: none when it has no target, whatever else was named.
pub(crate) fn capture_targets(pid: i32, also_pids: &[i32]) -> Vec<u32> {
    let mut targets: Vec<u32> = Vec::new();
    if pid <= 0 {
        return targets;
    }
    for pid in std::iter::once(pid).chain(also_pids.iter().copied()) {
        if pid > 0 && !targets.contains(&(pid as u32)) {
            targets.push(pid as u32);
        }
    }
    targets
}

/// The index loaded for `pid`, if there is one, and the load's status word.
///
/// Handed out as a clone so the caller works on it with the lock released: a
/// search over a large binary builds tens of megabytes of JSON and a
/// disassembly reads the module from disk, and under the lock either one
/// stalled every status poll, a starting capture and, with auto-profiling
/// on, the capture thread itself, which then drains nothing.
fn index_for(state: &Mutex<SymbolState>, pid: u32) -> Result<(Option<Arc<FunctionIndex>>, String), String> {
    let state = state.lock().map_err(|_| "symbol state poisoned".to_string())?;
    let index = if state.pid == pid { state.index.clone() } else { None };
    let status = if state.status.is_empty() { "idle" } else { state.status.as_str() };
    Ok((index, status.to_string()))
}

/// A capture owns one symbol index, the target's. Loading another pid
/// replaces that index and makes auto-profiling reload symbols mid-capture.
/// Viewers ask for whatever they have selected; that selection is not
/// allowed to swap the index out from under a running capture.
fn capture_refuses_symbol_load(capturing: bool, target_pid: i32, requested: u32) -> bool {
    capturing && target_pid != 0 && requested as i32 != target_pid
}

/// Starts indexing `pid` unless that has already been done or is under way.
fn load_symbols_for(state: &Arc<Mutex<SymbolState>>, pid: u32) -> Result<(), String> {
    if pid == 0 {
        return Err("a process must be selected before symbols can be loaded".to_string());
    }
    let started = std::time::Instant::now();
    {
        let mut guard = state.lock().map_err(|_| "symbol state poisoned".to_string())?;
        if guard.pid == pid && (guard.status == "ready" || guard.status == "loading") {
            return Ok(());
        }
        *guard = SymbolState {
            pid,
            status: "loading".to_string(),
            error: String::new(),
            index: None,
            started: Some(started),
            ..Default::default()
        };
    }
    let state = state.clone();
    let error_state = state.clone();
    std::thread::Builder::new()
        .name("perfr-symbols".to_string())
        .spawn(move || {
            // FunctionIndex::for_pid emits its own total "load symbols (N
            // modules)" scope around the parallel per-file loads.
            // Only the background indexer fetches remote files. Captures
            // and synchronous hook setup read whatever is already on disk.
            let client = crate::symbols::Client::for_index();
            let index = FunctionIndex::for_pid_with_progress(pid as i32, client.as_ref(), |functions, modules| {
                if let Ok(mut guard) = state.lock() {
                    if guard.pid == pid && guard.started == Some(started) {
                        guard.functions_loaded += functions;
                        guard.modules_loaded += modules;
                        guard.symbol_server = client.as_ref().map(crate::symbols::Client::stats);
                    }
                }
            });
            let Ok(mut guard) = state.lock() else { return };
            // A later selection may have superseded this one while it ran.
            if guard.pid != pid || guard.started != Some(started) {
                return;
            }
            guard.elapsed_ms = Some(started.elapsed().as_millis() as u64);
            if index.is_empty() {
                guard.status = "error".to_string();
                guard.error =
                    format!("no symbols found for pid {pid} (unreadable /proc, or stripped binaries)");
                return;
            }
            log::info!(
                "indexed {} functions across {} modules for pid {pid}",
                index.len(),
                index.module_count()
            );
            guard.status = "ready".to_string();
            guard.index = Some(Arc::new(index));
        })
        .map_err(|error| {
            if let Ok(mut guard) = error_state.lock() {
                if guard.pid == pid && guard.started == Some(started) {
                    guard.status = "error".into();
                    guard.error = error.to_string();
                    guard.elapsed_ms = Some(started.elapsed().as_millis() as u64);
                }
            }
            error.to_string()
        })?;
    Ok(())
}

/// Turns the ids the viewer selected into probe placements.
///
/// An id the index does not know is reported rather than skipped: silently
/// dropping a hook the user ticked is exactly the kind of quiet failure that
/// makes a profiler look broken.
fn hooks_from_ids(index: &FunctionIndex, ids: &[u64]) -> (Vec<HookSpec>, Vec<String>) {
    let mut hooks = Vec::new();
    let mut unknown = Vec::new();
    for id in ids {
        match index.by_id(*id) {
            Some(function) => hooks.push(HookSpec {
                function_id: function.id,
                module_path: function.module_path.clone(),
                file_offset: function.file_offset,
                name: function.name.clone(),
            }),
            None => unknown.push(format!("{id:#x}")),
        }
    }
    (hooks, unknown)
}

/// The log lines naming what a capture is about to hook: a header with the
/// engine and the count, then one line per function with where it lives.
/// Before this, a log said how many hooks armed but never which, and the
/// request line that carried the ids was cut off before them.
fn hook_list_lines(pid: i32, engine: crate::frida::Engine, hooks: &[HookSpec], sizes: &[u64]) -> Vec<String> {
    let method = match engine {
        crate::frida::Engine::Frida => "Frida",
        crate::frida::Engine::Uprobes => "uprobes",
    };
    let mut lines = vec![format!("hooking {} function(s) in pid {pid} with {method}:", hooks.len())];
    for (i, hook) in hooks.iter().enumerate() {
        let module = std::path::Path::new(&hook.module_path)
            .file_name()
            .map_or(hook.module_path.as_str(), |name| name.to_str().unwrap_or_default());
        let size = match sizes.get(i) {
            Some(&size) if size > 0 => format!(", {size} bytes"),
            _ => String::new(),
        };
        lines.push(format!("  {}. {} ({module} +{:#x}{size})", i + 1, hook.name, hook.file_offset));
    }
    lines
}

/// What the capture request asks for, read once from the body the viewer
/// posts (the server's `StartBody`, as JSON).
///
/// Every field has the default an older viewer gets by not sending it, and
/// a body that is not JSON is all defaults: the request then fails on its
/// pid like any other with none.
#[derive(Debug, PartialEq)]
struct StartRequest {
    pid: i32,
    /// The other processes of the capture, after `pid`: `pids` as sent,
    /// without `pid` and without repeats. Sampled like `pid` and given rows
    /// like it; the hooks, and everything else that is of one process, are
    /// of `pid`. A request that names only `pids` has its first as `pid`.
    also_pids: Vec<i32>,
    /// Sample the processes the targets launch, the ones they have already
    /// launched included. Absent means yes: work routinely lives in a child
    /// process, and its rows are shown either way.
    sample_children: bool,
    /// `dynamic_instrumentation_method`, as sent; see `frida::Engine::parse`.
    method: String,
    /// The function ids ticked in the hook picker.
    function_ids: Vec<u64>,
    /// Every process on the machine, not just the target. Absent means no:
    /// the narrow view is the safe default, since the widest one buries the
    /// target.
    show_all_processes: bool,
    /// Start with auto-profiling on. Absent means no.
    auto_profile: bool,
    /// The uprobe duplicate filter. Absent means on: the filter is the fix,
    /// the switch exists to see what it does.
    uprobe_duplicate_filter: bool,
    /// This capture's own auto-unhook limit, when the request carries one;
    /// see [`StartRequest::max_hook_calls_per_s`].
    max_hook_calls_per_s: Option<u64>,
    /// The Node Health track. Absent means on: it costs a few file
    /// reads twice a second, and it can only explain a stall if it was on
    /// when the stall happened.
    machine_health: bool,
    /// Python frames in the samples of a Python program, the names Python
    /// gives its threads, and the GIL row (`python.rs`). Absent means when
    /// the target has a Python interpreter mapped; `true` tries regardless,
    /// for one linked into a program under another name.
    python_stacks: Option<bool>,
    /// What the program writes to its standard output and error, as log
    /// lines on the threads that wrote them. Off unless asked for: it is
    /// read by an agent loaded into the program, as a hook is.
    program_output: bool,
    /// The kernels and memory copies the program's GPU runs, as spans under
    /// the threads that launched them (CUDA, read with CUPTI by the agent).
    /// Off unless asked for, like `program_output`.
    gpu_kernels: bool,
}

impl StartRequest {
    fn parse(body: &str) -> StartRequest {
        let value = serde_json::from_str::<serde_json::Value>(body).unwrap_or(serde_json::Value::Null);
        let flag = |name: &str| value.get(name).and_then(|v| v.as_bool());
        let as_pid = |p: &serde_json::Value| p.as_i64().and_then(|p| i32::try_from(p).ok()).filter(|p| *p > 0);
        let mut also_pids: Vec<i32> = Vec::new();
        for pid in value.get("pids").and_then(|v| v.as_array()).into_iter().flatten().filter_map(as_pid) {
            if !also_pids.contains(&pid) {
                also_pids.push(pid);
            }
        }
        let mut pid = value.get("pid").and_then(|p| p.as_i64()).unwrap_or(0) as i32;
        if pid == 0 && !also_pids.is_empty() {
            pid = also_pids.remove(0);
        }
        also_pids.retain(|other| *other != pid);
        StartRequest {
            pid,
            also_pids,
            sample_children: flag("sample_children").unwrap_or(true),
            method: value
                .get("dynamic_instrumentation_method")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
            function_ids: value
                .get("instrumented_functions")
                .and_then(|v| v.as_array())
                .map(|entries| {
                    entries
                        .iter()
                        .filter_map(|entry| entry.get("function_id").and_then(|id| id.as_u64()))
                        .collect()
                })
                .unwrap_or_default(),
            show_all_processes: flag("show_all_processes").unwrap_or(false),
            auto_profile: flag("auto_profile").unwrap_or(false),
            uprobe_duplicate_filter: flag("uprobe_duplicate_filter").unwrap_or(true),
            max_hook_calls_per_s: value.get("max_hook_calls_per_s").and_then(|v| v.as_u64()),
            machine_health: flag("machine_health").unwrap_or(true),
            python_stacks: flag("python_stacks"),
            program_output: flag("program_output").unwrap_or(false),
            gpu_kernels: flag("gpu_kernels").unwrap_or(false),
        }
    }

    /// Calls per second past which a hooked function is switched off
    /// mid-capture; 0 means never. The persisted user setting (on at 100k by
    /// default; the viewer's Settings and `PUT /api/settings` change it, and
    /// it is kept in `~/.config/perfr/settings.json`) unless the capture
    /// request carries its own `max_hook_calls_per_s`. Both engines enforce
    /// it: the Frida agent in the target, the uprobe session by disabling
    /// probes.
    fn max_hook_calls_per_s(&self, service: &LiveService) -> u64 {
        self.max_hook_calls_per_s.unwrap_or_else(|| service.settings().effective_max_hook_calls_per_s())
    }
}

/// A scheduling slice becomes two events: the core lane it occupied, and the
/// same interval projected onto the thread that held it.
///
/// The projection is what gives every thread a state bar. We do not trace
/// `sched_switch`'s `prev_state` yet, so RUNNING is the only state we can
/// claim; the gaps between these slices are "not on a core", which is the
/// useful half of the signal and honest about the rest.
///
/// The two halves have different audiences, which is why the caller pushes
/// them separately. A `SCHEDULING_SLICE` lanes by its *core*, ignoring pid
/// and tid, so the first event belongs to a capture-global row and is always
/// worth keeping -- what a core was doing includes the processes competing
/// with the target. The second lanes by `(pid, tid)`, so keeping it for every
/// process on the machine is what buries the target under hundreds of rows.
#[cfg(any(test, target_os = "linux", target_os = "windows"))]
pub(crate) fn scheduling_events(slice: &perfr_tracing_state::context_switches::SchedulingSlice) -> [LiveEvent; 2] {
    let start_ns = slice.out_timestamp_ns.saturating_sub(slice.duration_ns);
    let base = LiveEvent {
        start_ns,
        duration_ns: slice.duration_ns,
        tid: slice.tid as u32,
        pid: slice.pid as u32,
        kind: kind::SCHEDULING_SLICE,
        depth: 0,
        extra: slice.core as u8,
        _pad: 0,
        name_id: 0,
    };
    let on_thread = LiveEvent {
        kind: kind::THREAD_STATE,
        extra: thread_state::RUNNING,
        ..base
    };
    [base, on_thread]
}

/// A closed thread-state interval as a bar segment on its thread's row.
///
/// Returns `None` for threads outside the visible set, which is the same rule
/// the scheduling projection follows: the trace is machine-wide, the rows are
/// not. The service's own pid is always allowed, so its threads get state bars
/// like any other process's -- introspection into the capture loop. A state
/// slice carries only a tid; its pid comes from the focus, which keeps a
/// thread that has exited until its last slices are out, and from `/proc`
/// only for a capture that tracks everything -- there a thread that has
/// already exited resolves to nothing and its slice is dropped.
#[cfg(target_os = "linux")]
fn thread_state_event(
    slice: &Slice,
    focus: &Focus,
    visible: &VisibleProcesses,
    self_pid: u32,
) -> Option<LiveEvent> {
    // The focus knows every tracked thread's process; the `/proc` read is
    // only for a capture that tracks everything.
    let pid = focus.pid_of(slice.tid).or_else(|| pid_of_tid(slice.tid))?;
    if !visible.contains(pid) && pid != self_pid {
        return None;
    }
    Some(LiveEvent {
        start_ns: slice.end_timestamp_ns.saturating_sub(slice.duration_ns),
        duration_ns: slice.duration_ns,
        tid: slice.tid as u32,
        pid,
        kind: kind::THREAD_STATE,
        depth: 0,
        extra: slice.thread_state.clamp(0, u8::MAX as i32) as u8,
        _pad: 0,
        name_id: 0,
    })
}

/// The process a thread belongs to, from `/proc/self/task` upwards.
#[cfg(target_os = "linux")]
fn pid_of_tid(tid: i32) -> Option<u32> {
    let status = std::fs::read_to_string(format!("/proc/{tid}/status")).ok()?;
    for line in status.lines() {
        if let Some(value) = line.strip_prefix("Tgid:") {
            return value.trim().parse().ok();
        }
    }
    None
}

/// Enumerates processes for the viewer's Capture strip. The viewer expects
/// `[{"pid":N,"name":"...","cpu":F,"path":"..."}]`.
///
/// Every platform's list, with CPU, busiest first. The per-OS probes and the
/// shared rate arithmetic live in `procs.rs`.
fn list_processes_json() -> Result<String, String> {
    crate::procs::list_processes_json()
}

/// Where the ids of agent scope names start; see [`agent_name_id`].
const AGENT_NAME_ID_BASE: u32 = 0x8000_0000;

/// A name id for an agent scope, in a range of its own. The server's
/// sequential allocator and a scope ring's are separate tables that both
/// start low, so an id handed out here would be overwritten by an
/// instrumented process's next name; a hash of the text in the top half
/// of the id space keeps clear of both, and of the frame ids from 2^20 and
/// the scope ids from 2^21.
fn agent_name_id(service: &LiveService, name: &str) -> u32 {
    let mut h: u32 = 0x811C_9DC5;
    for b in name.bytes() {
        h ^= u32::from(b);
        h = h.wrapping_mul(0x0100_0193);
    }
    let id = AGENT_NAME_ID_BASE | (h & 0x3FFF_FFFF);
    service.intern_id(id, name);
    id
}

/// The agent tracks: each named track is one synthetic thread of the agents
/// process, named on first use, with a count of its open scopes so a stray
/// stop is refused rather than unbalancing the pairer.
#[derive(Default)]
struct AgentTracks {
    tids: HashMap<String, u32>,
    open: HashMap<u32, u32>,
}

impl AgentTracks {
    fn tid_for(&mut self, service: &LiveService, track: &str) -> u32 {
        let tid = match self.tids.get(track) {
            Some(t) => *t,
            None => {
                let tid = perfr_live_event::AGENT_PID + 1 + self.tids.len() as u32;
                self.tids.insert(track.to_string(), tid);
                tid
            }
        };
        // Names are per capture on the service (a capture start clears
        // them), and an agent outlives captures: re-send whenever the
        // service no longer has them.
        let (threads, processes) = service.capture_names();
        if !processes.iter().any(|(p, _)| *p == perfr_live_event::AGENT_PID) {
            service.set_process_name(perfr_live_event::AGENT_PID, "agents");
        }
        if !threads.iter().any(|((_, t), _)| *t == tid) {
            service.set_thread_name(perfr_live_event::AGENT_PID, tid, track);
        }
        tid
    }
}

/// Whether a manually instrumented event belongs to a capture that began at
/// `capture_start_ns`: it must have started inside it. An app's ring holds
/// scopes from before Record; draining them now does not make them this
/// capture's, and a scope that was open across the start would put its
/// start left of the capture's, which nothing may.
pub(crate) fn started_in_capture(e: &LiveEvent, capture_start_ns: u64) -> bool {
    e.start_ns >= capture_start_ns
}

/// Whether a *sustained* scope-ring overflow should stop the capture, and the
/// updated start-of-overload marker.
///
/// `losing` is whether this drain lost any records. Overflow must be
/// unbroken: a drain that loses nothing resets the run (returns `None`), so a
/// bursty or steady-but-recovering producer never trips it -- only one that
/// loses on every drain for `window_ns` straight does. `window_ns == 0`
/// disables the stop entirely (the default).
#[cfg(any(test, target_os = "linux"))]
fn overflow_should_stop(
    overload_since_ns: Option<u64>,
    losing: bool,
    now_ns: u64,
    window_ns: u64,
) -> (Option<u64>, bool) {
    if window_ns == 0 || !losing {
        return (None, false);
    }
    let start = overload_since_ns.unwrap_or(now_ns);
    (Some(start), now_ns.saturating_sub(start) >= window_ns)
}

/// Makes an opened bundle the current capture: the ring is emptied and
/// refilled with its events, the names and the sample store replaced, and
/// every viewer sees it as a capture that started and finished at once.
/// Returns a JSON summary for the caller.
fn open_bundle(
    service: &Arc<LiveService>,
    store: &Arc<SampleStore>,
    target: &Arc<AtomicI32>,
    bundle: perfr_capture::CaptureBundle,
) -> Result<String, String> {
    service.clear_ring()?;
    service.clear_names();
    let bounds = bundle.time_bounds();
    let start = bundle.slice_ns.map(|(a, _)| a).or(bounds.map(|(a, _)| a)).unwrap_or(0);
    target.store(bundle.target_pid as i32, Ordering::Relaxed);
    // A file names one process; the others of the capture before are not
    // this one's.
    service.set_capture_targets(&[bundle.target_pid]);
    service.mark_capture_started(bundle.target_pid, start);
    for (id, name) in bundle.names() {
        service.intern_id(id, &name);
    }
    // Frame ids are intern ids too (the capture loop interns each frame's
    // name under its id): the report names its
    // rows through the same table.
    for f in &bundle.frames {
        if !f.name.is_empty() {
            service.intern_id(f.id, &f.name);
        }
    }
    for t in &bundle.threads {
        service.set_thread_name(t.pid, t.tid, &t.name);
    }
    for p in &bundle.processes {
        service.set_process_name(p.pid, &p.name);
    }
    let events: Vec<LiveEvent> = bundle.events.iter().map(|r| r.event).collect();
    // Restored, not pushed: a slice's start is its window's, and the events
    // that were already running there start before it.
    for chunk in events.chunks(4096) {
        service.restore_events(chunk);
    }
    store.replace(
        bundle
            .samples
            .iter()
            .map(|s| StoredSample { timestamp_ns: s.timestamp_ns, tid: s.tid, frames: s.frames.clone() })
            .collect(),
        bundle
            .frames
            .iter()
            .map(|f| (f.id, FrameInfo { name: f.name.clone(), module: f.module.clone(), address: f.address, function_id: 0, language: f.language }))
            .collect(),
    );
    // The order the capture was saved in, after everything else of it: a
    // viewer drops the order it holds at each start of a capture.
    service.restore_track_order(&bundle.track_order);
    // And the cores of the machine it was captured on.
    service.set_cpu_cores(&bundle.cores);
    service.set_cpu_topology(&bundle.topology);
    service.mark_capture_finished();
    service.broadcast_status();
    Ok(serde_json::json!({
        "events": events.len(),
        "samples": bundle.samples.len(),
        "frames": bundle.frames.len(),
        "threads": bundle.threads.len(),
        "processes": bundle.processes.len(),
        "target_pid": bundle.target_pid,
        "slice_ns": bundle.slice_ns.map(|(a, b)| serde_json::json!({"start": a, "end": b})),
        "time_bounds_ns": bounds.map(|(a, b)| serde_json::json!({"start": a, "end": b})),
    })
    .to_string())
}

/// The capture loop the Record button starts: read per-CPU context-switch
/// rings, pair them into scheduling slices, and push each slice into the
/// viewer's ring so it appears on the timeline as it happens.
/// One thread of the target under sampling: its sampling ring and, when
/// it could be opened, its task-event ring (fork and exit records).
#[cfg(target_os = "linux")]
struct SampledThread {
    tid: i32,
    sample: perfr_perf_ring::RingBuffer,
    task: Option<perfr_perf_ring::RingBuffer>,
    /// Its exit record has been read. The sampling ring still holds what the
    /// thread took since the last drain, so the thread stays in the list
    /// until `retire_dead_threads` lets it go.
    dead: bool,
}

/// Lets go of the threads whose exit record has been read. Called after the
/// sample drain, never where the exit is noticed: the sampling ring still
/// holds what the thread took since the previous pass -- all of it, for a
/// thread shorter-lived than a pass -- and dropping the thread ahead of the
/// drain lost those samples.
#[cfg(target_os = "linux")]
fn retire_dead_threads(threads: &mut Vec<SampledThread>) {
    threads.retain(|t| !t.dead);
}

/// How many processes a capture samples at once: the ones it was started
/// on and the ones those launch. Each costs two rings per thread, an
/// unwinder and its symbols, so a target that is a build system, launching
/// a compiler a millisecond, does not take the capture with it: the
/// children past this are not sampled, and the capture says how many.
#[cfg(target_os = "linux")]
const MAX_SAMPLED_PROCESSES: usize = 64;

/// How many samples of one process wait, stacks and all, for an unwinder
/// that is still being built (a child's, see [`SampledProcess`]). Four
/// seconds of one busy thread; the ones past it are their sampled pc alone.
#[cfg(target_os = "linux")]
const MAX_HELD_FOR_UNWINDER: usize = 4096;

/// How many launches of a child get a log line of their own.
#[cfg(target_os = "linux")]
const CHILDREN_LOGGED: u64 = 32;

/// Opens the two rings of a sampled thread, and counts the ones the kernel
/// refused.
#[cfg(target_os = "linux")]
struct RingOpener {
    period_ns: u64,
    sample_failures: RingOpenFailures,
    task_failures: RingOpenFailures,
}

#[cfg(target_os = "linux")]
impl RingOpener {
    fn new(period_ns: u64) -> RingOpener {
        RingOpener {
            period_ns,
            sample_failures: RingOpenFailures::default(),
            task_failures: RingOpenFailures::default(),
        }
    }

    /// One sampled thread = two per-task rings: the sampling ring, and a
    /// task-event ring (`mmap_task`: PERF_RECORD_FORK / EXIT / MMAP for that
    /// task) that says when the thread clones another, when it forks a
    /// process and when it maps code (see the task-event block of the
    /// loop). A fork record names the new tid and it is sampled from that
    /// pass on, the way C++ perfr's tracer reacts to PERF_RECORD_FORK,
    /// rather than found by polling /proc. A per-task event with `inherit`
    /// would follow children by itself, but the kernel refuses to mmap one
    /// (cpu -1 + inherit), and per-CPU inherited events cost threads x CPUs
    /// rings. A slow /proc scan stays as the safety net for a clone that
    /// lands between a thread's birth and its own task ring being armed; it
    /// logs when it finds anything, so a gap would show.
    ///
    /// `sample_now` is false for the threads found during setup. A sampling
    /// ring holds 65 ms of one thread's CPU, and the rest of the setup --
    /// the unwinder, the scheduler rings, the hooks -- takes longer than
    /// that before the first pass can read anything: a thread sampled from
    /// here on kept those 65 ms and lost what followed, a few hundred
    /// milliseconds of every busy thread at the start of every capture.
    /// Their sampling is switched on where the loop starts instead. The task
    /// rings are enabled here, so no thread born meanwhile goes unnoticed.
    fn sample_thread(&mut self, threads: &mut Vec<SampledThread>, tid: i32, sample_now: bool) -> bool {
        if threads.iter().any(|t| t.tid == tid && !t.dead) {
            return false;
        }
        let sample = match perfr_perf_ring::ring::open_stack_sample(self.period_ns, SAMPLE_STACK_BYTES, tid, -1, 4096) {
            Ok(sample) => sample,
            Err(error) => {
                self.sample_failures.note(format_args!("the sampling ring of thread {tid}"), &error);
                return false;
            }
        };
        if sample_now {
            if let Err(error) = sample.enable() {
                self.sample_failures.note(format_args!("the sampling ring of thread {tid}"), &error);
                return false;
            }
        }
        let task = match perfr_perf_ring::ring::open_mmap_task(tid, -1, 64) {
            Ok(task) => Some(task),
            Err(error) => {
                // Sampled all the same; its forks, exit and new code are
                // then found by the slower /proc scan or not at all.
                self.task_failures.note(format_args!("the task-event ring of thread {tid}"), &error);
                None
            }
        };
        if let Some(task) = &task {
            let _ = task.enable();
        }
        threads.push(SampledThread { tid, sample, task, dead: false });
        true
    }

    /// Samples every thread of `pid` that is not sampled yet; how many
    /// that was.
    fn scan_threads(&mut self, pid: i32, threads: &mut Vec<SampledThread>, sample_now: bool) -> usize {
        let Ok(tasks) = std::fs::read_dir(format!("/proc/{pid}/task")) else { return 0 };
        let mut opened = 0;
        for entry in tasks.flatten() {
            if let Some(tid) = entry.file_name().to_str().and_then(|s| s.parse::<i32>().ok()) {
                if self.sample_thread(threads, tid, sample_now) {
                    opened += 1;
                }
            }
        }
        opened
    }
}

/// What the capture asks of the thread that builds unwinders and symbols.
/// A process is named by the serial it was adopted under, not by its pid:
/// a pid comes round again.
#[cfg(target_os = "linux")]
enum AttachJob {
    /// The unwinder of a process with these maps.
    Unwinder { serial: u64, maps: Arc<Vec<u8>> },
    /// The symbols of a process: of these maps, or of its maps as they are
    /// when the job is taken up.
    Symbols { serial: u64, pid: i32, maps: Option<Arc<Vec<u8>>> },
}

#[cfg(target_os = "linux")]
enum Attached {
    Unwinder(u64, ProcessUnwinder),
    Symbols(u64, Symbolizer),
}

/// The thread that builds what a sampled process needs before its samples
/// can be unwound and named: one for the whole capture, taking the
/// processes in turn.
///
/// The symbols never were loaded on the capture thread: a big split debug
/// file would delay the whole capture, so it starts with an empty
/// symbolizer and swaps the real one in. A child's unwinder is built here
/// too. Reading the unwind tables of everything a process maps is a few
/// milliseconds for a small program and some hundreds for a Python
/// interpreter with a framework loaded, and a target that forks eight
/// workers would have stopped the capture thread, the one that has to be
/// back at the kernel's rings every few milliseconds, for eight times that.
///
/// One thread, not one per process: a target that launches a process a
/// millisecond then costs the service one core, and what cannot be built
/// in time waits its turn.
#[cfg(target_os = "linux")]
struct AttachWorker {
    jobs: std::sync::mpsc::Sender<AttachJob>,
    built: std::sync::mpsc::Receiver<Attached>,
}

#[cfg(target_os = "linux")]
impl AttachWorker {
    fn start() -> Option<AttachWorker> {
        let (jobs, todo) = std::sync::mpsc::channel::<AttachJob>();
        let (done, built) = std::sync::mpsc::channel::<Attached>();
        let spawned = std::thread::Builder::new().name("perfr-symbolize".to_string()).spawn(move || {
            for job in todo {
                // Something is always sent back: a process whose build
                // panicked would otherwise wait for it to the capture's end.
                let out = match job {
                    AttachJob::Unwinder { serial, maps } => Attached::Unwinder(
                        serial,
                        std::panic::catch_unwind(|| ProcessUnwinder::from_maps_content(&maps))
                            .unwrap_or_else(|_| ProcessUnwinder::from_maps_content(b"")),
                    ),
                    AttachJob::Symbols { serial, pid, maps } => Attached::Symbols(
                        serial,
                        std::panic::catch_unwind(|| match &maps {
                            Some(maps) => Symbolizer::from_maps_content(maps),
                            None => Symbolizer::for_pid(pid),
                        })
                        .unwrap_or_else(|_| Symbolizer::empty()),
                    ),
                };
                // The capture is over: what is still queued is for nobody.
                if done.send(out).is_err() {
                    break;
                }
            }
        });
        match spawned {
            Ok(_) => Some(AttachWorker { jobs, built }),
            Err(error) => {
                log::warn!("the symbol loads could not be started: {error}");
                None
            }
        }
    }
}

/// One sampled process's symbols, and which of its samples they can name.
///
/// Samples are not named until the symbolizer is ready: the empty one
/// names every address as bare hex, so a function sampled both before and
/// after the load split into a hex ghost and its real name. They are read
/// and unwound from the first pass all the same (`drain_samples`), and
/// their frames wait: they keep their timestamps and appear, correctly
/// named, once the symbols land.
///
/// A process keeps mapping code while it is captured, so the first load is
/// not the only one: each time the unwinder takes on a module mapped
/// since, the symbolizer is built again from the maps as they are then --
/// cheaply, the files it already read are cached -- and swapped in.
#[cfg(target_os = "linux")]
struct ProcessSymbols {
    symbolizer: Symbolizer,
    /// The instant up to which the symbolizer in hand can name samples:
    /// zero until the first load lands, `u64::MAX` when it is current, and
    /// otherwise when the first module it does not know was mapped.
    named_through_ns: u64,
    /// When the earliest module was mapped that no load has yet been
    /// started for.
    stale_since_ns: Option<u64>,
    /// When the load under way was asked for.
    load_started_ns: Option<u64>,
}

#[cfg(target_os = "linux")]
impl ProcessSymbols {
    fn new() -> ProcessSymbols {
        ProcessSymbols {
            symbolizer: Symbolizer::empty(),
            named_through_ns: 0,
            stale_since_ns: None,
            load_started_ns: None,
        }
    }

    /// Asks for a load. `asked_ns` is taken before the maps the load works
    /// from are read, so it knows whatever was mapped before then. When no
    /// load can be had the samples are named by address, not kept waiting.
    fn request(&mut self, attach: Option<&AttachWorker>, serial: u64, pid: i32, maps: Option<Arc<Vec<u8>>>, asked_ns: u64) {
        let sent = attach.is_some_and(|worker| worker.jobs.send(AttachJob::Symbols { serial, pid, maps }).is_ok());
        if sent {
            self.load_started_ns = Some(asked_ns);
        } else {
            self.named_through_ns = u64::MAX;
        }
    }

    /// The load that new code asked for, once the one under way is in.
    fn reload_if_stale(&mut self, attach: Option<&AttachWorker>, serial: u64, pid: i32) {
        if self.stale_since_ns.is_some() && self.load_started_ns.is_none() {
            self.stale_since_ns = None;
            self.request(attach, serial, pid, None, crate::now_monotonic_ns());
        }
    }

    /// A load finished: the samples unwound while it built get their names
    /// in the next drain. Even a stripped binary resolves to module+offset
    /// here, not bare hex.
    fn landed(&mut self, built: Symbolizer) {
        self.symbolizer = built;
        let started_ns = self.load_started_ns.take().unwrap_or(0);
        self.named_through_ns = match self.stale_since_ns {
            // More code was mapped while this one was being built. It
            // read the maps after it was asked for, so it knows whatever
            // was mapped before that; the first module mapped later is
            // where its knowledge ends.
            Some(mapped_ns) => mapped_ns.max(started_ns),
            None => u64::MAX,
        };
    }

    /// Code was mapped at `mapped_ns` that the symbolizer in hand would
    /// name by address: the samples from there on wait for the next load.
    fn code_mapped(&mut self, mapped_ns: u64) {
        self.named_through_ns = self.named_through_ns.min(mapped_ns);
        self.stale_since_ns = Some(self.stale_since_ns.map_or(mapped_ns, |since| since.min(mapped_ns)));
    }
}

/// One process under sampling: one the capture was started on, or one such
/// a process launched. Everything a sample needs is the process's own --
/// two processes have two address spaces, so an unwinder, a symbolizer and
/// the cache of what an address resolved to cannot be shared between them.
#[cfg(target_os = "linux")]
struct SampledProcess {
    /// What the attach worker's answers are addressed to.
    serial: u64,
    pid: i32,
    /// The capture was started on it; the others are children.
    target: bool,
    threads: Vec<SampledThread>,
    /// A ring opened when it was adopted. Without one (no permission) its
    /// threads are not looked for again.
    sampled: bool,
    unwinder: Option<ProcessUnwinder>,
    /// The unwinder is being built: the samples wait for it, stacks and all.
    unwinder_pending: bool,
    symbols: ProcessSymbols,
    /// Sampled pcs repeat: a hot loop is the same few thousand addresses
    /// over and over. Resolving one means two module scans, a symbol search
    /// and two string allocations, then a hash of the name -- all to arrive
    /// at an id that address already had. Remembered per address, for as
    /// long as the symbolizer in hand is the same one.
    pc_ids: crate::report::FastMap<u64, u32>,
    /// In a Python program a native stack is the interpreter; its Python
    /// stacks are read alongside and joined to the samples (`python.rs`).
    python: Option<PythonStacks>,
    scratch: SampleScratch,
    /// Code it mapped that the unwinder has not been shown yet.
    mapped: Vec<MmapRecord>,
    /// Executable mappings that have already caused a look at the maps, by
    /// file and address, so that one the unwinder cannot use (a file that is
    /// gone again by the time the maps are read) asks only once.
    announced_mappings: std::collections::HashSet<(Vec<u8>, u64)>,
    last_thread_scan_ns: u64,
    /// It has exited. It stays until the samples it left are named.
    exited: bool,
}

#[cfg(target_os = "linux")]
impl SampledProcess {
    /// Starts sampling `pid`: its threads' rings, then its maps, then what
    /// is built from them. In that order: code mapped after the rings are
    /// open is announced in them, so nothing mapped falls between the maps
    /// as read here and the first announcement.
    ///
    /// A target's unwinder is built here and now, during the capture's
    /// setup; a child's on the attach worker, its samples waiting.
    /// `at_start` is whether the loop has yet to begin (see
    /// [`RingOpener::sample_thread`]). `None` for a child no ring opened
    /// for: it has exited already, or may not be sampled.
    #[allow(clippy::too_many_arguments)]
    fn adopt(
        serial: u64,
        pid: i32,
        target: bool,
        at_start: bool,
        opener: &mut RingOpener,
        attach: Option<&AttachWorker>,
        period_ns: u64,
        python_stacks: Option<bool>,
    ) -> Option<SampledProcess> {
        let mut threads = Vec::new();
        opener.scan_threads(pid, &mut threads, !at_start);
        if threads.is_empty() && !target {
            return None;
        }
        let sampled = !threads.is_empty();
        let asked_ns = crate::now_monotonic_ns();
        let maps = std::fs::read(format!("/proc/{pid}/maps")).map(Arc::new);
        let mut process = SampledProcess {
            serial,
            pid,
            target,
            threads,
            sampled,
            unwinder: None,
            unwinder_pending: false,
            symbols: ProcessSymbols::new(),
            pc_ids: crate::report::FastMap::default(),
            // Started whether or not the sampling rings opened: Python's
            // thread names and the GIL row need no samples. A child is
            // read when it has an interpreter mapped, unless the capture
            // was told to read none.
            python: PythonStacks::start(pid, period_ns, if target { python_stacks } else { python_stacks.filter(|on| !on) }),
            scratch: SampleScratch::new(),
            mapped: Vec::new(),
            announced_mappings: std::collections::HashSet::new(),
            last_thread_scan_ns: asked_ns,
            exited: false,
        };
        match maps {
            Ok(maps) => {
                let queued = !target
                    && attach.is_some_and(|worker| {
                        worker.jobs.send(AttachJob::Unwinder { serial, maps: maps.clone() }).is_ok()
                    });
                if queued {
                    process.unwinder_pending = true;
                    process.scratch.held_limit = MAX_HELD_FOR_UNWINDER;
                } else {
                    let _phase = perfr_api::scope("open unwinder");
                    process.unwinder = Some(ProcessUnwinder::from_maps_content(&maps));
                }
                process.symbols.request(attach, serial, pid, Some(maps), asked_ns);
            }
            Err(error) => {
                // Not fatal, and worth saying out loud for a target: without
                // an unwinder there are no callstacks, but the sample bar
                // still works -- each sample is a tick named by the function
                // it was in. A child whose maps cannot be read has exited.
                if target {
                    log::warn!("no unwinder for pid {pid} ({error}); sample ticks only, no callstacks");
                }
                process.symbols.named_through_ns = u64::MAX;
            }
        }
        Some(process)
    }

    /// The reorder horizon of its samples: `shared` is what the hooks of
    /// the capture ask for, which only the process they are in waits on.
    fn horizon_ns(&self, shared: u64, now_ns: u64) -> u64 {
        if self.unwinder_pending {
            return 0;
        }
        // An exited process's Python reader has read its last.
        if self.exited {
            return u64::MAX;
        }
        shared.min(self.python.as_ref().map_or(u64::MAX, |python| python.horizon_ns(now_ns)))
    }

    /// Whether every sample it took has been pushed.
    fn settled(&self) -> bool {
        !self.unwinder_pending && self.scratch.held.is_empty() && self.scratch.unnamed.is_empty()
    }
}

/// How full the fullest sampling ring of any thread is.
#[cfg(target_os = "linux")]
fn worst_sample_ring_fill(processes: &[SampledProcess]) -> f32 {
    processes
        .iter()
        .flat_map(|process| process.threads.iter())
        .map(|thread| thread.sample.fill_fraction())
        .fold(0.0f32, f32::max)
}

/// Hands what the attach worker built to the process it was built for. One
/// that has been let go since has no use for it.
#[cfg(target_os = "linux")]
fn take_attached(processes: &mut [SampledProcess], built: Attached) {
    match built {
        Attached::Unwinder(serial, unwinder) => {
            if let Some(process) = processes.iter_mut().find(|p| p.serial == serial) {
                process.unwinder = Some(unwinder);
                process.unwinder_pending = false;
                process.scratch.held_limit = usize::MAX;
            }
        }
        Attached::Symbols(serial, symbolizer) => {
            if let Some(process) = processes.iter_mut().find(|p| p.serial == serial) {
                if process.target {
                    announce_symbols(&symbolizer);
                }
                process.symbols.landed(symbolizer);
                // An address the previous symbolizer had no module for was
                // cached as its hex form; the new one may know it.
                process.pc_ids.clear();
            }
        }
    }
}

/// What a capture's sampling rings yielded, for the summary at its end.
#[cfg(target_os = "linux")]
#[derive(Default)]
struct SampleCounters {
    records: u64,
    parsed: u64,
    short_regs: u64,
    failed_drains: u64,
    /// Samples the kernel could not write because a thread's ring was full.
    lost: u64,
    /// Samples named by address because too many were already waiting for
    /// the symbols.
    named_early: u64,
    /// How the unwinds ended: at the root of the stack, at the frame limit
    /// with callers still above it, or on an error part-way up.
    unwound_whole: u64,
    unwound_cut: u64,
    unwind_failed: u64,
    /// Of the failed ones, those that stopped where the copy of the stack
    /// taken with the sample ends: a stack deeper in bytes than the kernel
    /// copies.
    stack_copy_short: u64,
    /// Samples whose stack, once named, was deeper than a sample keeps
    /// ([`MAX_SAMPLE_FRAMES`]) and lost its outermost frames.
    trimmed: u64,
    /// Samples taken with no unwinder at all: their sampled pc only.
    not_unwound: u64,
}

/// The deepest stack a sample keeps. One timeline event per frame per sample
/// is what this bounds; a stack deeper than it loses its outermost frames
/// and is counted (`SampleCounters::trimmed`). At 64, one sample in fourteen
/// of a PyTorch training run was trimmed with its Python frames already in
/// place of the interpreter's: a compiled model's forward pass is forty
/// Python functions deep before it reaches the first C++ one.
#[cfg(target_os = "linux")]
const MAX_SAMPLE_FRAMES: usize = 128;

/// How far up a stack the unwinder walks: further than a sample keeps. In a
/// Python program each Python call is three or four frames of the
/// interpreter, which give way to one Python function when the sample is
/// named (`python.rs`), so a stack of sixty frames to keep is two hundred to
/// walk. Stopping the walk at what a sample keeps cut one sample in six of a
/// PyTorch training loop off from its root, and its Python frames were then
/// paired from the wrong end. A walk that stops here is counted
/// (`SampleCounters::unwound_cut`).
#[cfg(target_os = "linux")]
const MAX_UNWOUND_FRAMES: usize = 512;

/// How much of a thread's stack the kernel copies into each sample, from the
/// stack pointer up. The unwinder walks that copy, so a stack deeper than
/// this in bytes stops part-way (`SampleCounters::stack_copy_short`). The
/// field is sixteen bits and the kernel wants a multiple of eight.
#[cfg(target_os = "linux")]
const SAMPLE_STACK_BYTES: u16 = 64_000;

/// The open-file limit a capture asks for. Its rings are descriptors: two
/// per sampled thread, four per CPU for the scheduler and its tracepoints,
/// two per CPU for every hooked function -- 1152 on 32 CPUs with 16 hooks
/// before the first thread, against a customary soft limit of 1024. Enough
/// for a thousand threads and sixty-four hooks on sixty-four CPUs.
///
/// Not simply the hard limit: that is 2^30 on some distributions, the soft
/// limit is inherited by the helpers the service starts, and a program that
/// walks every possible descriptor at start-up does not come back from that.
#[cfg(target_os = "linux")]
const CAPTURE_OPEN_FILES: u64 = 65_536;

/// The soft limit to set, given the current soft and hard ones: up to
/// `CAPTURE_OPEN_FILES` or the hard limit, whichever is lower, and never
/// down. `None` when there is nothing to gain.
#[cfg(target_os = "linux")]
fn open_file_limit_to_ask_for(soft: u64, hard: u64) -> Option<u64> {
    let wanted = CAPTURE_OPEN_FILES.min(hard);
    (wanted > soft).then_some(wanted)
}

/// Raises the soft open-file limit for the capture's rings. Without it the
/// rings past the limit fail with EMFILE part-way through: some threads
/// unsampled, a hook armed on some CPUs and not on others, and -- the
/// target's liveness being read from /proc -- a capture that takes its
/// target for dead. Stays raised: hooks are added mid-capture and the next
/// capture needs it again.
#[cfg(target_os = "linux")]
fn raise_open_file_limit() {
    let mut limit = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
    // SAFETY: getrlimit and setrlimit read and write the struct passed.
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) } != 0 {
        return;
    }
    let Some(wanted) = open_file_limit_to_ask_for(limit.rlim_cur, limit.rlim_max) else { return };
    let before = limit.rlim_cur;
    limit.rlim_cur = wanted;
    if unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limit) } == 0 {
        log::info!("raised the open-file limit from {before} to {wanted} for the capture's rings");
    } else {
        log::warn!(
            "the open-file limit stays at {before} ({}); a capture of many threads or hooks may run out",
            std::io::Error::last_os_error()
        );
    }
}

/// The perf rings of one kind that a capture could not open. Each ring is
/// an event the kernel may refuse and a mapping it may refuse, per thread or
/// per CPU, so a capture can run with some of them missing; these used to
/// fail without a word, and a thread that was not sampled looked idle.
/// The first failure of each cause is logged where it happens, with the
/// kernel's reason, and the count goes into the summary lines.
#[cfg(target_os = "linux")]
#[derive(Default)]
struct RingOpenFailures {
    failed: u64,
    causes_logged: Vec<Option<i32>>,
}

#[cfg(target_os = "linux")]
impl RingOpenFailures {
    /// Records that `what` could not be opened. A thread that has exited
    /// since it was listed is not a failure: there is nothing to sample.
    fn note(&mut self, what: std::fmt::Arguments<'_>, error: &std::io::Error) {
        let cause =
            perfr_perf_ring::ring::map_refused(error).map(|refused| refused.errno).or(error.raw_os_error());
        if cause == Some(libc::ESRCH) {
            return;
        }
        self.failed += 1;
        // Mapping and opening can fail with the same errno for different
        // reasons, so they are different causes.
        let key = cause.map(|errno| if perfr_perf_ring::ring::map_refused(error).is_some() { -errno } else { errno });
        if !self.causes_logged.contains(&key) {
            self.causes_logged.push(key);
            log::warn!("{what} could not be opened: {error}");
        }
    }
}

/// `extra` of a `DROP` marker for a loss that is not of a scope-ring record
/// kind: here, stack samples the kernel dropped.
#[cfg(target_os = "linux")]
const DROP_KIND_UNKNOWN: u8 = 0xFF;

/// Counts the drains of one kind of perf ring that ended in a read error,
/// and logs the first. The ring skips what it could not walk and reads on,
/// so one line says what happened and the count at the end says how often;
/// the errors used to be taken for an empty ring, which left the ring full
/// and silent for the rest of the capture.
#[cfg(target_os = "linux")]
fn note_ring_error(failed_drains: &mut u64, what: &str, error: &std::io::Error) {
    if *failed_drains == 0 {
        log::warn!("reading a {what} ring failed: {error}");
    }
    *failed_drains += 1;
}

/// One stack sample held until the uprobe reorder horizon catches up to it.
#[cfg(target_os = "linux")]
struct HeldSample {
    time: u64,
    tid: u32,
    regs: Vec<u64>,
    stack: Vec<u8>,
}

/// One sample unwound while the symbols were still loading: its frames,
/// innermost first, waiting for names.
#[cfg(target_os = "linux")]
struct UnnamedSample {
    time: u64,
    tid: u32,
    frames: Vec<u64>,
    /// The unwind reached the root of the stack.
    whole: bool,
    /// The thread's Python stacks around the sample, fetched when it was
    /// unwound: they are not kept as long as a symbol load can take.
    python: perfr_pystack::Near,
}

/// How many unwound samples may wait for the symbols. A few hundred bytes
/// each, so this is some tens of megabytes: thirty busy threads for eight
/// seconds. A load slower than that has its later samples named by address
/// rather than held without bound.
#[cfg(target_os = "linux")]
const MAX_UNNAMED_SAMPLES: usize = 250_000;

/// Buffers reused across a capture. A 1 kHz sample with a 64 KiB stack used
/// to allocate a fresh perf record and a fresh stack copy every time; those
/// sit below glibc's mmap threshold, so a few minutes of capture fragmented
/// the heap into a gigabyte of RSS and the service was OOM-killed on a 2 GiB
/// machine. The record is now read where it lies in the ring, and `stack` is
/// the steady-state path (the used part of the stack, unwound in place).
/// `pool` keeps the stacks of samples held for the ~100 ms uprobe reorder
/// window and takes them back after unwind, so a long capture stops
/// allocating once the high-water mark of that window is reached.
#[cfg(target_os = "linux")]
struct SampleScratch {
    stack: Vec<u8>,
    held: Vec<HeldSample>,
    pool: Vec<Vec<u8>>,
    /// Samples unwound before the symbolizer was ready.
    unnamed: Vec<UnnamedSample>,
    /// The frames of the sample being unwound.
    frames: Vec<u64>,
    /// How many samples `held` may keep. Without bound for the reorder
    /// window, which is a tenth of a second; bounded while they wait for an
    /// unwinder ([`MAX_HELD_FOR_UNWINDER`]).
    held_limit: usize,
}

#[cfg(target_os = "linux")]
impl SampleScratch {
    fn new() -> SampleScratch {
        SampleScratch {
            stack: Vec::new(),
            held: Vec::new(),
            pool: Vec::new(),
            unnamed: Vec::new(),
            frames: Vec::new(),
            held_limit: usize::MAX,
        }
    }
}

#[cfg(target_os = "linux")]
const STACK_POOL_MAX: usize = 2048;

/// Reads sampling rings. Samples at or before `horizon_ns` are unwound now;
/// newer ones wait in `scratch` until a later pass, so a uretprobe entry
/// that is still inside the reorder window can patch the return slot first.
/// `returns` is the uprobe session, when one is armed.
///
/// The rings are read whether or not the symbols have loaded. A ring holds
/// 65 samples -- the kernel reserves the whole stack area in every record --
/// so a thread that waited in its ring for a symbol load kept its first
/// 65 ms of CPU and lost the rest. Unwinding needs the unwinder, not the
/// symbolizer: a sample taken during the load is unwound at once and its
/// frames, a few hundred bytes, wait for their names in `scratch.unnamed`.
/// Naming them early instead would split every function sampled both before
/// and after the load into a hex ghost and its real name.
///
/// `named_through_ns` says which samples `symbolizer` can name: those taken
/// up to that instant. Zero while the first load runs, `u64::MAX` once the
/// symbols are current, and in between when modules were mapped since the
/// symbolizer in hand read the maps -- it knows everything a sample from
/// before its snapshot can have run in, and not what came after.
#[cfg(target_os = "linux")]
#[allow(clippy::too_many_arguments)]
fn drain_samples(
    threads: &mut [SampledThread],
    mut unwinder: Option<&mut ProcessUnwinder>,
    symbolizer: &Symbolizer,
    named_through_ns: u64,
    pc_ids: &mut crate::report::FastMap<u64, u32>,
    names: &mut FrameNames,
    store: &SampleStore,
    target_pid: i32,
    period_ns: u64,
    sample_flags: SampleFlags,
    counters: &mut SampleCounters,
    batch: &mut Vec<LiveEvent>,
    horizon_ns: u64,
    returns: Option<&UprobeSession>,
    frida_returns: Option<&crate::frida::FridaSession>,
    scratch: &mut SampleScratch,
    mut python: Option<&mut PythonStacks>,
) {
    name_waiting_samples(
        symbolizer,
        named_through_ns,
        pc_ids,
        names,
        store,
        target_pid,
        period_ns,
        batch,
        scratch,
        counters,
        python.as_deref_mut(),
    );
    // Samples the reorder horizon has caught up to.
    let mut i = 0;
    while i < scratch.held.len() {
        if scratch.held[i].time > horizon_ns {
            i += 1;
            continue;
        }
        let mut held = scratch.held.swap_remove(i);
        push_sample(
            held.time,
            held.tid,
            &held.regs,
            &mut held.stack,
            unwinder.as_deref_mut(),
            symbolizer,
            named_through_ns,
            pc_ids,
            names,
            store,
            target_pid,
            period_ns,
            counters,
            batch,
            returns,
            frida_returns,
            &mut scratch.unnamed,
            &mut scratch.frames,
            python.as_deref_mut(),
        );
        if scratch.pool.len() < STACK_POOL_MAX {
            held.stack.clear();
            scratch.pool.push(held.stack);
        }
    }
    for thread in threads.iter_mut() {
        let tid = thread.tid;
        let read = thread.sample.drain(|kind, record| {
            if kind == record_type::LOST {
                // The ring was full and the kernel dropped samples of this
                // thread. Without a mark the gap reads as the thread having
                // been idle; the record is stamped when writing resumed,
                // which is where the gap ends.
                if let Some(lost) = Lost::parse(record) {
                    batch.push(LiveEvent {
                        start_ns: lost.sample_id.time,
                        duration_ns: lost.lost,
                        tid: tid as u32,
                        pid: target_pid as u32,
                        kind: kind::DROP,
                        depth: 0,
                        extra: DROP_KIND_UNKNOWN,
                        _pad: 0,
                        name_id: 0,
                    });
                }
                return;
            }
            if kind != record_type::SAMPLE {
                return;
            }
            counters.records += 1;
            let Some(sample) = parse_record_sample_with(record, sample_flags, true, Some(&mut scratch.stack)) else {
                return;
            };
            counters.parsed += 1;
            let Some(regs) = sample.regs else { return };
            if regs.len() < REGS_USER_ALL_COUNT || scratch.stack.is_empty() {
                if regs.len() < REGS_USER_ALL_COUNT {
                    counters.short_regs += 1;
                }
                return;
            }
            if sample.time <= horizon_ns || scratch.held.len() >= scratch.held_limit {
                push_sample(
                    sample.time,
                    sample.tid,
                    &regs,
                    &mut scratch.stack,
                    unwinder.as_deref_mut(),
                    symbolizer,
                    named_through_ns,
                    pc_ids,
                    names,
                    store,
                    target_pid,
                    period_ns,
                    counters,
                    batch,
                    returns,
                    frida_returns,
                    &mut scratch.unnamed,
                    &mut scratch.frames,
                    python.as_deref_mut(),
                );
            } else {
                let mut owned = scratch.pool.pop().unwrap_or_default();
                owned.clear();
                owned.extend_from_slice(&scratch.stack);
                scratch.held.push(HeldSample { time: sample.time, tid: sample.tid, regs, stack: owned });
            }
        });
        match read {
            Ok(drained) => {
                if drained.lost > 0 && counters.lost == 0 {
                    log::warn!(
                        "the kernel dropped {} sample(s) of thread {tid}: its sampling ring was full",
                        drained.lost
                    );
                }
                counters.lost += drained.lost;
            }
            Err(error) => note_ring_error(&mut counters.failed_drains, "sampling", &error),
        }
    }
}

/// Names the samples that were unwound while the symbols loaded, those taken
/// up to `named_through_ns`, and pushes their timeline events. They keep the
/// timestamps they were taken at.
#[cfg(target_os = "linux")]
#[allow(clippy::too_many_arguments)]
fn name_waiting_samples(
    symbolizer: &Symbolizer,
    named_through_ns: u64,
    pc_ids: &mut crate::report::FastMap<u64, u32>,
    names: &mut FrameNames,
    store: &SampleStore,
    target_pid: i32,
    period_ns: u64,
    batch: &mut Vec<LiveEvent>,
    scratch: &mut SampleScratch,
    counters: &mut SampleCounters,
    mut python: Option<&mut PythonStacks>,
) {
    scratch.unnamed.retain(|sample| {
        if sample.time > named_through_ns {
            return true;
        }
        counters.trimmed += u64::from(name_sample(
            sample.time,
            sample.tid,
            &sample.frames,
            sample.whole,
            &sample.python,
            symbolizer,
            pc_ids,
            names,
            store,
            target_pid,
            period_ns,
            batch,
            python.as_deref_mut(),
        ));
        false
    });
}

/// Unwind one sample and, when the symbols are there to name its frames,
/// push its timeline events; otherwise its frames wait in `unnamed`. `stack`
/// is patched in place for return addresses intercepted by uprobes or Frida.
///
/// Without an unwinder (the target's maps could not be read) the sample is
/// its sampled pc alone: a tick on the thread's bar that says what was
/// running, and no callers.
#[cfg(target_os = "linux")]
#[allow(clippy::too_many_arguments)]
fn push_sample(
    time: u64,
    tid: u32,
    regs: &[u64],
    stack: &mut [u8],
    unwinder: Option<&mut ProcessUnwinder>,
    symbolizer: &Symbolizer,
    named_through_ns: u64,
    pc_ids: &mut crate::report::FastMap<u64, u32>,
    names: &mut FrameNames,
    store: &SampleStore,
    target_pid: i32,
    period_ns: u64,
    counters: &mut SampleCounters,
    batch: &mut Vec<LiveEvent>,
    returns: Option<&UprobeSession>,
    frida_returns: Option<&crate::frida::FridaSession>,
    unnamed: &mut Vec<UnnamedSample>,
    frames: &mut Vec<u64>,
    python: Option<&mut PythonStacks>,
) {
    #[cfg(target_arch = "x86_64")]
    let start = StartRegs {
        ip: regs[8],
        sp: regs[7],
        frame_pointer: regs[6],
        link: 0,
    };
    #[cfg(target_arch = "aarch64")]
    let start = StartRegs {
        ip: regs[32],
        sp: regs[31],
        frame_pointer: regs[29],
        link: regs[30],
    };
    if let Some(session) = returns {
        session.patch_user_stack(tid as i32, start.sp, time, stack);
    }
    let mut whole = false;
    let walkable = frida_returns.is_none_or(|r| r.patch_returns(tid, start.sp, time, stack));
    // frames[0] is the sampled pc. A thread that may be inside a hook whose
    // trampoline nobody can recognise is that pc alone, not a plausible but
    // untrustworthy caller chain through the trampoline. A call the history
    // has no entry for is something less: the walk below stops at it.
    if !walkable {
        frames.clear();
        frames.push(start.ip);
        counters.unwind_failed += 1;
        if let Some(r) = frida_returns {
            r.note_incomplete_return();
        }
    } else {
        match unwinder {
            Some(unwinder) => {
                let end = {
                    let _unwind = perfr_api::scope("unwind");
                    unwinder.unwind_into_avoiding(
                        start,
                        start.sp,
                        stack,
                        MAX_UNWOUND_FRAMES,
                        frames,
                        frida_returns.map_or(&[], |r| r.return_trampolines()),
                    )
                };
                match end {
                    UnwindEnd::Root => {
                        whole = true;
                        counters.unwound_whole += 1
                    }
                    UnwindEnd::Truncated => counters.unwound_cut += 1,
                    UnwindEnd::Failed(_) => {
                        counters.unwind_failed += 1;
                        counters.stack_copy_short += u64::from(end.ran_out_of_stack(start.sp, stack.len()));
                    }
                    UnwindEnd::UnresolvedReturn => {
                        counters.unwind_failed += 1;
                        if let Some(r) = frida_returns {
                            r.note_incomplete_return();
                        }
                    }
                }
            }
            None => {
                frames.clear();
                frames.push(start.ip);
                counters.not_unwound += 1;
            }
        }
    }
    // The thread's Python stacks around this instant, while they are kept.
    let near = python
        .as_ref()
        .map(|python| python.near(tid, time))
        .unwrap_or_default();
    if time <= named_through_ns {
        counters.trimmed += u64::from(name_sample(
            time, tid, frames, whole, &near, symbolizer, pc_ids, names, store, target_pid, period_ns, batch, python,
        ));
    } else if unnamed.len() < MAX_UNNAMED_SAMPLES {
        unnamed.push(UnnamedSample {
            time,
            tid,
            frames: frames.clone(),
            whole,
            python: near,
        });
    } else {
        if counters.named_early == 0 {
            log::warn!(
                "{MAX_UNNAMED_SAMPLES} samples are waiting for the symbols; \
                 further ones are named by address until the load finishes"
            );
        }
        counters.named_early += 1;
        counters.trimmed += u64::from(name_sample(
            time, tid, frames, whole, &near, symbolizer, pc_ids, names, store, target_pid, period_ns, batch, python,
        ));
    }
}

/// Push the timeline events of one unwound sample: `frames` are its pcs,
/// innermost first. In a Python program the interpreter's eval frames give
/// way to the Python functions they were running, when `near` has a Python
/// stack of the thread that fits (`python.rs`); `whole` is whether the
/// unwind reached the root. Returns true when the stack was deeper than a
/// sample keeps and lost its outermost frames.
#[cfg(target_os = "linux")]
#[allow(clippy::too_many_arguments)]
fn name_sample(
    time: u64,
    tid: u32,
    frames: &[u64],
    whole: bool,
    near: &perfr_pystack::Near,
    symbolizer: &Symbolizer,
    pc_ids: &mut crate::report::FastMap<u64, u32>,
    names: &mut FrameNames,
    store: &SampleStore,
    target_pid: i32,
    period_ns: u64,
    batch: &mut Vec<LiveEvent>,
    python: Option<&mut PythonStacks>,
) -> bool {
    // Innermost-first ids, for the report's self/inclusive
    // counts; the timeline spans below want them reversed.
    let mut frame_ids: Vec<u32> = {
        let _symbolize = perfr_api::scope("symbolize");
        frames
            .iter()
            .map(|pc| *pc_ids.entry(*pc).or_insert_with(|| names.id_for_frame(&symbolizer.resolve_frame(*pc))))
            .collect()
    };
    if let Some(python) = python {
        python.merge(tid, time, &mut frame_ids, whole, near, names, usize::MAX);
    }
    // Only now, with the interpreter's frames gone: the walk went further
    // than this so that there was a whole stack to put the Python frames in.
    let trimmed = frame_ids.len() > MAX_SAMPLE_FRAMES;
    frame_ids.truncate(MAX_SAMPLE_FRAMES);
    // One tick on the thread's sample bar, named by the leaf
    // frame so hovering it says what was running without a
    // lookup. Drawn as an instant: see LiveEvent::end_ns.
    batch.push(LiveEvent {
        start_ns: time,
        duration_ns: period_ns,
        tid,
        pid: target_pid as u32,
        kind: kind::SAMPLE,
        depth: 0,
        extra: 0,
        _pad: 0,
        name_id: frame_ids.first().copied().unwrap_or(0),
    });
    // A flame graph stacks the outermost caller at depth 0, so walk the
    // frames in reverse.
    for (index, name_id) in frame_ids.iter().rev().copied().enumerate() {
        batch.push(LiveEvent {
            start_ns: time,
            duration_ns: period_ns,
            tid,
            pid: target_pid as u32,
            kind: kind::FUNCTION_CALL,
            depth: index as u8,
            extra: perfr_live_event::extra::SAMPLED_FRAME,
            _pad: 0,
            name_id,
        });
    }
    store.push(StoredSample { timestamp_ns: time, tid, frames: frame_ids });
    trimmed
}

/// The line a capture logs when its symbols land.
#[cfg(target_os = "linux")]
fn announce_symbols(built: &Symbolizer) {
    if built.module_count() > 0 {
        log::info!(
            "symbolizing {} files ({} mappings), {} symbols",
            built.file_count(),
            built.module_count(),
            built.symbol_count()
        );
    }
}

/// How often auto-profiling looks again.
#[cfg(target_os = "linux")]
const AUTO_PROFILE_STEP_NS: u64 = 2_000_000_000;
/// The soonest a hot hook can cut a step short.
#[cfg(target_os = "linux")]
const AUTO_PROFILE_MIN_STEP_NS: u64 = 100_000_000;
/// The samples it picks candidates from: the last few seconds, so a new code
/// path shows up and an old one fades.
#[cfg(target_os = "linux")]
const AUTO_PROFILE_SAMPLES_NS: u64 = 5_000_000_000;

/// Auto-profiling's state across a capture: the controller, the calls each
/// hook completed since the last step, and what it did lately.
#[cfg(target_os = "linux")]
struct AutoRun {
    profiler: crate::auto_profile::AutoProfiler,
    counts: HashMap<u64, u64>,
    /// When each live hook was actually armed. The step clock starts before
    /// the unhooks, which can take longer than the step; a hook added at the
    /// end is timed from here.
    armed_at: HashMap<u64, u64>,
    /// Start of the interval whose calls are still in `counts`. Advances only
    /// when those counts are handed to the controller, so a step that returns
    /// early does not shrink the denominator under calls it did not consume.
    counted_through_ns: u64,
    last_step_ns: u64,
    steps: u32,
    /// How much of the session's `auto_unhooked` the controller has been told.
    limited_seen: usize,
    /// The last few things it did, newest last.
    log: std::collections::VecDeque<String>,
    error: String,
    /// The uprobe engine itself cannot arm anything (no PMU, no permission).
    /// Further candidates are not tried.
    engine_down: bool,
    /// The PMU was looked up once; a missing one is an engine failure.
    probes_checked: bool,
    on: bool,
}

/// What one step reads and changes, borrowed from the capture loop.
#[cfg(target_os = "linux")]
struct AutoStep<'a> {
    now_ns: u64,
    target_pid: i32,
    service: &'a Arc<LiveService>,
    store: &'a Arc<SampleStore>,
    symbols: &'a Arc<Mutex<SymbolState>>,
    session: &'a mut UprobeSession,
    names: &'a mut FrameNames,
    hook_names: &'a mut HashMap<u64, u32>,
    armed_hooks: &'a mut Vec<crate::hook_journal::ArmedHook>,
    batch: &'a mut Vec<LiveEvent>,
}

#[cfg(target_os = "linux")]
impl AutoRun {
    fn new(now_ns: u64) -> AutoRun {
        AutoRun {
            profiler: crate::auto_profile::AutoProfiler::new(crate::auto_profile::Config::with_budget(
                perfr_live_server::settings::DEFAULT_AUTO_PROFILE_SCOPES_PER_S,
                MAX_HOOKS,
            )),
            counts: HashMap::new(),
            armed_at: HashMap::new(),
            counted_through_ns: now_ns,
            last_step_ns: now_ns,
            steps: 0,
            limited_seen: 0,
            log: Default::default(),
            error: String::new(),
            engine_down: false,
            probes_checked: false,
            on: true,
        }
    }

    fn push_log(&mut self, line: String) {
        self.log.push_back(line);
        while self.log.len() > 12 {
            self.log.pop_front();
        }
    }

    fn engine_failed(&mut self, error: String) {
        self.engine_down = true;
        self.error = format!("uprobes unavailable: {error}");
        self.push_log(self.error.clone());
    }

    fn step(&mut self, s: AutoStep<'_>) {
        use crate::auto_profile::{candidates_from_report, Action};
        self.profiler
            .set_budget(s.service.settings().auto_profile_scopes_per_s);
        // The step clock throttles the loop. It is not the rate denominator:
        // that waits until the counts are actually consumed.
        self.last_step_ns = s.now_ns;
        self.steps += 1;
        if self.engine_down {
            return;
        }
        if !self.probes_checked {
            self.probes_checked = true;
            if perfr_perf_ring::attr::uprobe_pmu_type().is_none() {
                self.engine_failed("this kernel has no uprobe PMU (CONFIG_UPROBE_EVENTS)".into());
                return;
            }
        }
        // The functions it can hook come from the symbol index: load it in
        // the background if nobody has, and wait for it.
        let index = s
            .symbols
            .lock()
            .ok()
            .and_then(|state| (state.pid == s.target_pid as u32).then(|| state.index.clone()).flatten());
        let Some(index) = index else {
            let _ = load_symbols_for(s.symbols, s.target_pid as u32);
            self.error = "auto-profiling: loading symbols".into();
            return;
        };
        self.error.clear();
        let since = s.now_ns.saturating_sub(AUTO_PROFILE_SAMPLES_NS);
        let report = s
            .store
            .report_json_for_ranges(&[SampleRange::new(since, u64::MAX, None)]);
        // Unsafe entries stay out: nobody chose these by hand. A risky verdict
        // that only warns about an inline trampoline is fine, auto-profiling
        // hooks with uprobes. A function too small for a return probe is not.
        let candidates = candidates_from_report(&report, |id| {
            index.by_id(id).is_some() && index.safety_of(id).allows_uprobe()
        });
        let limited: Vec<u64> = s.session.auto_unhooked[self.limited_seen..]
            .iter()
            .map(|(id, _)| *id)
            .collect();
        self.limited_seen = s.session.auto_unhooked.len();
        // How long each hook was really armed while these counts accumulated.
        // A hook added at the end of the previous step was not armed for the
        // unhooks before it, and those can take longer than the step.
        let window_s = s.now_ns.saturating_sub(self.counted_through_ns) as f64 / 1e9;
        let mut watched: HashMap<u64, f64> = HashMap::new();
        for id in self.profiler.hooked_ids() {
            let armed = self
                .armed_at
                .get(&id)
                .copied()
                .unwrap_or(self.counted_through_ns);
            let start = armed.max(self.counted_through_ns);
            let secs = if s.now_ns > start {
                (s.now_ns - start) as f64 / 1e9
            } else {
                0.0
            };
            watched.insert(id, secs);
        }
        self.counted_through_ns = s.now_ns;
        let entries = s.session.take_entry_hits();
        // A flooded ring drops the other hooks' hits with the flood: without
        // this the controller reads the gap as "no calls" and bans them.
        self.profiler.records_lost(s.session.report().records_lost);
        let actions = self.profiler.step(
            &candidates,
            &self.counts,
            window_s,
            &watched,
            &entries,
            &limited,
        );
        self.counts.clear();
        let mut give_up = false;
        for action in actions {
            if give_up {
                if let Action::Hook { function_id, .. } = action {
                    self.profiler.hook_failed(function_id);
                }
                continue;
            }
            let line = match action {
                Action::Hook { function_id, name, why } => {
                    let (specs, _) = hooks_from_ids(&index, &[function_id]);
                    match specs.into_iter().next() {
                        Some(spec) => match s.session.add_hook(&spec) {
                            Ok(_) => {
                                s.hook_names.insert(function_id, s.names.id_for(&spec.name));
                                self.armed_at.insert(function_id, crate::now_monotonic_ns());
                                crate::hook_journal::set_hook(
                                    s.armed_hooks,
                                    function_id,
                                    Some(crate::hook_journal::ArmedHook {
                                        size: index.by_id(function_id).map(|f| f.size).unwrap_or(0),
                                        safety: index.safety_of(function_id),
                                        spec,
                                    }),
                                );
                                format!("hooked {name}: {}", why.text())
                            }
                            Err(error) => {
                                self.profiler.hook_failed(function_id);
                                self.armed_at.remove(&function_id);
                                if crate::auto_profile::uprobe_engine_unavailable(&error) {
                                    self.engine_failed(error.clone());
                                    give_up = true;
                                }
                                format!("could not hook {name}: {error}")
                            }
                        },
                        None => {
                            self.profiler.hook_failed(function_id);
                            format!("could not hook {name}: not in the symbol index")
                        }
                    }
                }
                Action::Unhook { function_id, name, why } => {
                    s.session.remove_hook(function_id);
                    self.armed_at.remove(&function_id);
                    crate::hook_journal::set_hook(s.armed_hooks, function_id, None);
                    format!("unhooked {name}: {}", why.text())
                }
            };
            log::info!("auto-profile: {line}");
            // An instant on the target's row, as auto-unhook leaves one.
            s.batch.push(LiveEvent {
                start_ns: s.now_ns,
                duration_ns: 0,
                tid: s.target_pid as u32,
                pid: s.target_pid as u32,
                kind: kind::API_SCOPE,
                depth: 0,
                extra: 0,
                _pad: 0,
                name_id: s.names.id_for(&format!("auto-profile: {line}")),
            });
            self.push_log(line);
        }
    }

    /// The instrumentation status line while auto-profiling.
    fn status_line(&self) -> String {
        let st = self.profiler.status();
        format!(
            "auto-profiling: {} function(s) hooked, {} of {} scopes/s{}",
            st.hooked.len(),
            crate::auto_profile::format_scopes_per_s(st.total_per_s),
            crate::auto_profile::format_scopes_per_s(st.budget_per_s),
            if st.converged { ", converged" } else { "" }
        )
    }

    fn status_json(&self, on: bool) -> serde_json::Value {
        let st = self.profiler.status();
        serde_json::json!({
            "on": on,
            "step": st.step,
            "budget_per_s": st.budget_per_s,
            "total_per_s": st.total_per_s,
            "converged": st.converged,
            "unhooked": st.unhooked,
            "hooked": st.hooked.iter().map(|(name, per_s)| serde_json::json!({"name": name, "per_s": per_s})).collect::<Vec<_>>(),
            "log": self.log.iter().collect::<Vec<_>>(),
            "error": self.error,
        })
    }
}

/// The GPU helper's command line. It is told the target so it can attribute
/// GPU memory to it; without a target (a capture of the machine alone) it is
/// told nothing and reports that figure as unknown.
#[cfg(target_os = "linux")]
pub(crate) fn gpu_helper_args(interval_ms: Option<u64>, target_pid: i32) -> Vec<String> {
    let mut args = Vec::new();
    if let Some(ms) = interval_ms {
        args.extend(["--interval-ms".to_string(), ms.to_string()]);
    }
    if target_pid > 0 {
        args.extend(["--pid".to_string(), target_pid.to_string()]);
    }
    args
}

#[cfg(target_os = "linux")]
fn capture_loop(
    service: Arc<LiveService>,
    running: Arc<AtomicBool>,
    target_pid: i32,
    store: Arc<SampleStore>,
    gpu_helper: Option<String>,
    mut armed_hooks: Vec<crate::hook_journal::ArmedHook>,
    show_all_processes: bool,
    uprobe_duplicate_filter: bool,
    max_hook_calls_per_s: u64,
    mut frida: Option<crate::frida::FridaSession>,
    mut scopes: ScopeSource,
    capture_start_ns: u64,
    symbols: Arc<Mutex<SymbolState>>,
    machine_health: bool,
    python_stacks: Option<bool>,
    also_pids: Vec<i32>,
    sample_children: bool,
) {
    // The hook specs the engines arm; the armed set also carries each hook's
    // size and safety verdict, kept for the crash journal.
    let hooks: Vec<HookSpec> = armed_hooks.iter().map(|a| a.spec.clone()).collect();
    raise_open_file_limit();
    // GPU telemetry rides the same helper-process path the file mode uses:
    // the static service cannot dlopen NVML, so a helper streams pod events
    // in and they are converted to viewer lanes here.
    let mut telemetry = gpu_helper.as_deref().and_then(|path| {
        match TelemetryHelper::spawn(path, &gpu_helper_args(Some(100), target_pid)) {
            Ok(helper) => Some(helper),
            Err(error) => {
                log::warn!("GPU helper {path} did not start: {error}");
                None
            }
        }
    });
    // Sampling follows the chosen processes; scheduling is machine-wide.
    const SAMPLE_HZ: u64 = 1000;
    let period_ns = 1_000_000_000 / SAMPLE_HZ;
    let mut names = FrameNames::new(service.clone(), store.clone());
    // A capture need not have a target: then it is the scheduler, the
    // service's own scopes, and every process instrumenting itself. Sampling,
    // unwinding, symbols and hooks all follow a process, so they are skipped.
    let has_target = target_pid > 0;
    // The processes the capture was started on. The first is the one whose
    // functions are hooked, and the one the hook engines, auto-profiling
    // and the GPU helper are told; all of them are sampled, and so is what
    // they launch.
    let target_ids = capture_targets(target_pid, &also_pids);
    let targets: Vec<i32> = target_ids.iter().map(|pid| *pid as i32).collect();
    service.set_capture_targets(&target_ids);
    // The scope reader and epoch were established before Frida attachment.
    service.mark_capture_started(target_pid.max(0) as u32, capture_start_ns);
    // What each core is, for the scheduler's lanes. Said after the start:
    // a viewer drops what it holds of the last capture there.
    crate::cpu_topology::record(&service);
    // The machine's own state, twice a second, as the value lanes of a
    // process of their own (`health.rs`).
    let mut health = machine_health.then(|| {
        name_health_track(&service);
        crate::health::HealthSampler::new()
    });
    // A Frida target has been writing since its hooks armed; empty its rings
    // once now, before the setup below takes its half second.
    {
        let mut early: Vec<LiveEvent> = Vec::new();
        scopes.drain_now(crate::now_monotonic_ns(), &mut early);
        if !early.is_empty() {
            service.push_events(&early);
        }
    }
    // Which processes get rows. Scheduling is traced machine-wide either way;
    // this decides whose slices are also projected onto a thread bar. It is
    // also where the processes the targets have already launched are read.
    let mut visible = VisibleProcesses::new(&target_ids, show_all_processes);
    // Do not block the capture on symbol loading: every process starts with
    // an empty symbolizer and the real one is built on a thread of its own
    // (`AttachWorker`, `ProcessSymbols`). This is what keeps a big split
    // debug file from delaying the whole capture. The build emits its own
    // "load symbols (N files)" scope around the parallel per-file loads.
    // Scheduling and thread states need no symbols and stream from the
    // first pass.
    crate::symbolize::begin_capture();
    let attach = has_target.then(AttachWorker::start).flatten();
    let mut opener = RingOpener::new(period_ns);
    let mut processes: Vec<SampledProcess> = Vec::new();
    // Every process sampling was tried for, so that one that could not be
    // sampled, or went past the limit, is not asked about again each second.
    let mut considered: std::collections::HashSet<u32> = std::collections::HashSet::new();
    let mut next_serial: u64 = 0;
    let mut children_sampled: u64 = 0;
    let mut children_past_limit: u64 = 0;
    {
        let _phase = perfr_api::scope("open sampling rings");
        for pid in targets.iter().copied() {
            considered.insert(pid as u32);
            next_serial += 1;
            if let Some(process) =
                SampledProcess::adopt(next_serial, pid, true, true, &mut opener, attach.as_ref(), period_ns, python_stacks)
            {
                if !process.sampled {
                    log::warn!("no sampling rings for pid {pid} (permissions?)");
                }
                processes.push(process);
            }
        }
        // What the targets launched before the capture: sampled like what
        // they launch during it.
        if sample_children {
            for pid in visible.family() {
                if !considered.insert(pid) {
                    continue;
                }
                if processes.len() >= MAX_SAMPLED_PROCESSES {
                    children_past_limit += 1;
                    continue;
                }
                next_serial += 1;
                if let Some(process) = SampledProcess::adopt(
                    next_serial,
                    pid as i32,
                    false,
                    true,
                    &mut opener,
                    attach.as_ref(),
                    period_ns,
                    python_stacks,
                ) {
                    children_sampled += 1;
                    processes.push(process);
                }
            }
        }
    }
    const THREAD_SCAN_EVERY_NS: u64 = 2_000_000_000;
    {
        let (unsampled, unfollowed) = (opener.sample_failures.failed, opener.task_failures.failed);
        let opened: usize = processes.iter().map(|p| p.threads.len()).sum();
        if unsampled + unfollowed > 0 {
            log::warn!(
                "sampling rings opened for {opened} of {} thread(s) of pid {target_pid}{}; \
                 {unfollowed} of those without a task-event ring",
                opened as u64 + unsampled,
                if processes.len() > 1 { format!(" and {} more process(es)", processes.len() - 1) } else { String::new() }
            );
        }
        log::info!(
            "{opened} sampling ring(s) at {SAMPLE_HZ} Hz in {} process(es), unwinder {}",
            processes.len(),
            if processes.iter().any(|p| p.target && p.unwinder.is_some()) { "ready" } else { "unavailable" }
        );
        if children_sampled > 0 {
            log::info!("{children_sampled} process(es) the target had already launched are sampled with it");
        }
    }
    let sample_flags = SampleFlags::stack_sample();
    // The per-CPU rings go on the CPUs that are online, by number: with one
    // offline in the middle, counting from zero opens a CPU that is not
    // there and never the last one that is.
    let online_cpus = perfr_perf_ring::attr::online_cpus(crate::num_cpus_hint());
    let mut switch_rings = Vec::new();
    let mut switch_ring_failures = RingOpenFailures::default();
    {
        let _phase = perfr_api::scope("open scheduler rings");
        for cpu in online_cpus.iter().copied() {
            match perfr_perf_ring::ring::open_context_switch(-1, cpu, 8192).and_then(|ring| ring.enable().map(|()| ring))
            {
                Ok(ring) => switch_rings.push(ring),
                Err(error) => {
                    switch_ring_failures.note(format_args!("the context-switch ring of CPU {cpu}"), &error)
                }
            }
        }
    }
    if switch_rings.is_empty() {
        log::warn!(
            "capture started but no context-switch rings opened \
             (needs perf_event_paranoid <= 0); the timeline will stay empty"
        );
    } else if switch_ring_failures.failed > 0 {
        log::warn!(
            "context-switch rings opened on {} of {} CPUs; the Scheduler track has no slices for the others",
            switch_rings.len(),
            switch_rings.len() as u64 + switch_ring_failures.failed
        );
    }

    // `scopes` (the manual-instrumentation drain) was created up front so the
    // service's own setup scopes are recorded; a target's or descendant's
    // segment is discovered and opened lazily during the loop.
    if show_all_processes {
        log::info!(
            "every process was requested; rows stay with the target, \
             perfr and instrumented processes (the Scheduler track is machine-wide)"
        );
    }
    if has_target {
        log::info!(
            "showing pid {}{} and {} related process(es); \
             the Scheduler track stays machine-wide",
            target_pid,
            targets[1..].iter().map(|pid| format!(", pid {pid}")).collect::<String>(),
            visible.len().saturating_sub(targets.len())
        );
    } else {
        log::info!(
            "no target process: capturing the scheduler, perfr, \
             and every process with manual instrumentation"
        );
    }

    // Dynamic instrumentation. Each hooked function gets a name id up front,
    // so a span can be labelled the moment it closes.
    let mut hook_names: HashMap<u64, u32> = HashMap::new();
    for hook in &hooks {
        hook_names.insert(hook.function_id, names.id_for(&hook.name));
    }
    // The uprobe status line as armed; an auto-unhook appends to it.
    let mut uprobe_status = String::new();
    let mut uprobes = {
      let _phase = perfr_api::scope("arm instrumentation");
      if let Some(session) = frida.as_ref() {
        service.set_instrumentation_status(session.status(0, &[]));
        visible.add_instrumented(target_pid as u32);
        None
      } else if hooks.is_empty() || !has_target {
        service.set_instrumentation_status("");
        None
    } else {
        let (session, report) = UprobeSession::arm(target_pid, &hooks, uprobe_duplicate_filter);
        log::info!(
            "armed {} of {} hooks ({} probes)",
            report.armed_functions,
            hooks.len(),
            report.probe_count
        );
        for failure in &report.failures {
            log::warn!("hook not armed -- {failure}");
        }
        if report.probe_count == 0 {
            // The kernel gates the uprobe PMU on capable(CAP_SYS_ADMIN) in
            // perf_uprobe_event_init (kernel/events/core.c), before
            // perf_event_paranoid is even consulted: lowering paranoid does
            // not help, and neither does CAP_PERFMON, which the rest of perf
            // honours -- a process with only that capability gets EACCES
            // from the very same call (measured on 7.0, 2026-09-05).
            let message = concat!(
                "no hooks armed: uprobes need CAP_SYS_ADMIN. Run the service with sudo, ",
                "or: sudo setcap cap_sys_admin,cap_perfmon,cap_dac_read_search+ep <perfr>"
            );
            log::info!("{message}");
            service.set_instrumentation_status(message);
            None
        } else {
            // A hooked process is interesting by definition, even while idle.
            if has_target {
                visible.add_instrumented(target_pid as u32);
            }
            let mut message = format!(
                "instrumenting {} of {} functions ({} probes{})",
                report.armed_functions,
                hooks.len(),
                report.probe_count,
                if uprobe_duplicate_filter { "" } else { ", duplicate filter off" }
            );
            for failure in &report.failures {
                message.push_str(&format!("; {failure}"));
            }
            service.set_instrumentation_status(message.clone());
            uprobe_status = message;
            Some(session)
        }
      }
    };

    // The crash journal: which functions were armed, with their entry bytes
    // and safety verdicts, plus a maps snapshot -- written now, while the
    // target is alive, so that if a hook kills it the loop below can name the
    // suspect. Engine label matches the request vocabulary.
    let engine_label = if frida.is_some() { "frida" } else { "kernel_uprobes" };
    let mut hooks_armed = has_target && !armed_hooks.is_empty() && (uprobes.is_some() || frida.is_some());
    if hooks_armed {
        if let Some(path) = crate::hook_journal::write_journal(target_pid, engine_label, &armed_hooks) {
            log::info!("hook journal written to {}", path.display());
        }
    }
    // Set once, when the target is first seen to have died with hooks armed.
    let mut crash_reported = false;

    // Real thread states, from the scheduler's tracepoints. When they cannot
    // be opened the projection below still gives every thread a RUNNING bar,
    // so the timeline degrades rather than emptying. The capture's epoch was
    // taken and broadcast up front (before the setup above); the initial
    // states are seeded on that same CLOCK_MONOTONIC instant so they line up
    // with the perf transitions rather than looking decades older.
    let (mut thread_states, tracepoint_report) = {
        let _phase = perfr_api::scope("open thread states");
        ThreadStateTracer::open(&online_cpus)
    };
    // The service's own pid, so its threads get state bars like anything else.
    let self_pid = std::process::id();
    let mut focus_pids: Vec<u32> = visible.pids();
    focus_pids.push(self_pid);
    match thread_states.as_mut() {
        Some(tracer) => {
            let mut seeded = 0;
            for pid in &focus_pids {
                seeded += tracer.seed_initial_states(*pid as i32, capture_start_ns);
            }
            tracer.set_focus(Focus::from_pids(focus_pids.iter().copied()));
            log::info!(
                "thread states from {} tracepoint ring(s) for {} thread(s) of {} process(es), {seeded} initial state(s); other processes get RUNNING from context switches",
                tracepoint_report.rings,
                tracer.focus().thread_count(),
                focus_pids.len()
            );
        }
        None => {
            log::info!(
                "no scheduling tracepoints; thread bars will show only \
                 RUNNING (tracepoints need CAP_PERFMON and a readable tracefs)"
            );
        }
    }
    for failure in &tracepoint_report.failures {
        log::warn!("tracepoint unavailable -- {failure}");
    }
    // Threads whose real states are traced need no projection; everything
    // else visible -- the rest of the machine when "all processes" is on, or
    // every thread when the tracepoints could not be opened -- gets RUNNING
    // bars projected from context switches.
    let mut last_focus_refresh = std::time::Instant::now();
    // Thread and process names, read from /proc once a second for the
    // processes shown and sent to the viewer as they appear, so tracks are
    // labelled live and a saved capture keeps the labels.
    let mut comm_names = crate::names::NameSync::default();
    let mut last_name_refresh: Option<std::time::Instant> = None;
    // The service's own CPU and memory, once a second, as value lanes.
    let mut self_stat = crate::selfstat::SelfStat::default();

    let mut switches = ContextSwitchManager::new();
    let mut switch_failed_drains: u64 = 0;
    let mut task_failed_drains: u64 = 0;
    let mut modules_mapped_late: u64 = 0;
    // Records the kernel dropped because a ring was full, by kind of ring.
    // The sampling rings' count is in `samples`, the tracepoints' in the
    // thread-state tracer.
    let mut switches_lost: u64 = 0;
    let mut task_events_lost: u64 = 0;
    let mut instrumented_calls: u64 = 0;
    let mut samples = SampleCounters::default();
    let mut batch: Vec<LiveEvent> = Vec::with_capacity(256);
    let mut scope_batch: Vec<LiveEvent> = Vec::with_capacity(256);
    // How long the loop sleeps between drains. This is also how often events
    // are batched to the live viewer, so it is not simply minimised: a
    // shorter interval drains the uprobe rings sooner (fewer overflows under
    // load) at the cost of more WebSocket traffic. Default 5 ms;
    // `PERFR_DRAIN_MS` overrides it, clamped to 1..=100. See
    // `perfr::uprobes::uprobe_ring_kb` for the ring-size / drain
    // tradeoff measured on the stress test.
    let drain_interval = std::time::Duration::from_millis(
        std::env::var("PERFR_DRAIN_MS")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(5)
            .clamp(1, 100),
    );
    // Buffer fullness is graphed as values on the service's own lanes. Read
    // every pass, pushed twenty times a second: enough to see a ring climbing
    // towards a lap, few enough not to be the busiest lane in the capture.
    let mut last_fill_push_ns: u64 = 0;
    const FILL_EVERY_NS: u64 = 50_000_000;

    // Overflow fallback. While the scope (or perf) rings fill toward a lap,
    // draining sooner -- down to `min_drain` -- laps less and loses nothing; it
    // costs only more frequent viewer batches, and only under load.
    //
    // Dropping records under sustained overload is by design (the rings never
    // block the producer), and the drain clamps depth and bounds open scopes,
    // so an overflow does not corrupt the timeline. So the capture keeps
    // running through bursts and steady high rates -- exactly what hooking a
    // hot function is. Only a *continuously* overflowing capture, losing on
    // every drain for a long unbroken stretch, is stopped, and only if
    // `PERFR_OVERFLOW_STOP_MS` sets a window (0, the default, never stops --
    // an earlier build stopped once cumulative loss crossed a fixed budget,
    // which killed legitimate hot-function captures after a few seconds).
    let min_drain = std::time::Duration::from_millis(1);
    let overflow_stop_window_ns: u64 = std::env::var("PERFR_OVERFLOW_STOP_MS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(0)
        .saturating_mul(1_000_000);
    let mut overflow_stopped = false;
    // Start of the current unbroken run of lossy drains; reset whenever a
    // drain loses nothing. `last_events_lost` turns the cumulative counter
    // into a per-pass delta.
    let mut overload_since_ns: Option<u64> = None;
    let mut last_events_lost: u64 = 0;
    // When adaptive draining is boosting (rings past half-full, so we come back
    // sooner), mark it on the service's own track: one async span per boost
    // stretch, opened when boosting begins and closed when it ends, so its
    // width on the timeline is exactly the time spent draining faster.
    const DRAIN_BOOST_AT: f32 = 0.5;
    let mut boost_start_ns: Option<u64> = None;
    // A loud async span on the service's own track for each unbroken stretch
    // the scope rings are dropping records, so a capture that is losing events
    // shows it plainly on the timeline -- not only on a value lane. Opened on
    // the first lossy drain, closed and labelled with the count when a drain
    // finally loses nothing. (Plain text, no glyph: the timeline font has no
    // warning emoji and would draw tofu.)
    let mut dropping_since_ns: Option<u64> = None;
    let mut dropping_start_lost: u64 = 0;

    // The targets' liveness is read from /proc a few times a second, not
    // every pass: cheap, and fast enough that a capture ends within a
    // refresh of the process list when its process does.
    let mut last_alive_check_ns: u64 = 0;
    let mut targets_alive: Vec<bool> = vec![true; targets.len()];
    // The processes the targets launch are also looked for in /proc once a
    // second, for the ones no fork record announced.
    let mut last_family_scan_ns: u64 = crate::now_monotonic_ns();
    // Auto-profiling, from the first pass it is on (`auto_profile.rs`).
    let mut auto: Option<AutoRun> = None;
    // The setup is done and the loop is about to read: start sampling the
    // threads it found (see `sample_thread`).
    for process in processes.iter_mut() {
        process.threads.retain(|thread| match thread.sample.enable() {
            Ok(()) => true,
            Err(error) => {
                log::warn!("sampling of thread {} could not be switched on: {error}", thread.tid);
                false
            }
        });
    }
    while running.load(Ordering::Relaxed) {
        let _pass = perfr_api::scope("capture pass");
        // `target_gone` is the process the hooks are in; the capture goes
        // on for as long as any process it was started on is running.
        let (target_gone, targets_gone) = if has_target {
            let now = crate::now_monotonic_ns();
            if now.saturating_sub(last_alive_check_ns) >= 250_000_000 {
                last_alive_check_ns = now;
                for (pid, alive) in targets.iter().zip(targets_alive.iter_mut()) {
                    if *alive && !crate::hook_journal::process_alive(*pid) {
                        *alive = false;
                        if targets.len() > 1 {
                            log::info!("pid {pid} exited");
                        }
                    }
                }
            }
            (!targets_alive[0], targets_alive.iter().all(|alive| !alive))
        } else {
            (false, false)
        };
        // Did a hook just kill the target? If the process is gone while a
        // capture with hooks armed is still running, read the kernel's crash
        // line and, when there is one or a dangerous hook was armed, name the
        // suspect and publish the report. Once per capture.
        if hooks_armed && !crash_reported && target_gone {
            crash_reported = true;
            let kernel = crate::hook_journal::scan_kernel_crash(target_pid);
            let blame = kernel.is_some() || armed_hooks.iter().any(|h| !h.safety.is_safe());
            let report = crate::hook_journal::build_and_write(target_pid, engine_label, &armed_hooks, kernel);
            log::warn!("{}", report.summary);
            if let Some(path) = &report.path {
                log::warn!("hook crash report written to {}", path.display());
            }
            if blame {
                service.set_hook_crash(report.json.to_string());
            }
        }
        // The target exited (or was killed): the capture ends with it, the
        // same way Stop ends it, instead of running on against a pid that no
        // longer exists -- which left the viewer showing a recording of a
        // process the refresh had already dropped. The loop's tail below
        // flushes and marks the capture finished.
        if targets_gone {
            let who = if targets.len() == 1 {
                format!("target {target_pid}")
            } else {
                format!("targets {}", targets.iter().map(|pid| pid.to_string()).collect::<Vec<_>>().join(", "))
            };
            log::warn!("{who} exited; capture stopped");
            service.set_instrumentation_status(format!("{who} exited; capture stopped"));
            running.store(false, Ordering::Relaxed);
            continue;
        }
        // What the attach worker finished since the last pass: a child's
        // unwinder, any process's symbols.
        if let Some(worker) = attach.as_ref() {
            while let Ok(built) = worker.built.try_recv() {
                take_attached(&mut processes, built);
            }
        }
        for process in processes.iter_mut() {
            process.symbols.reload_if_stale(attach.as_ref(), process.serial, process.pid);
        }
        batch.clear();
        // Children appear mid-capture; the refresh is rate-limited internally.
        visible.maybe_refresh();
        if last_name_refresh.is_none_or(|t| t.elapsed() >= std::time::Duration::from_secs(1)) {
            last_name_refresh = Some(std::time::Instant::now());
            let svc = &service;
            // Include the service's own pid so its threads read by name
            // (perfr-capture, perfr-symbols, perfr-http, ...) rather than as
            // raw tids; visible.pids() is only the target and what it spawned.
            let mut name_pids = visible.pids();
            if !name_pids.contains(&self_pid) {
                name_pids.push(self_pid);
            }
            comm_names.refresh(
                &name_pids,
                |pid, name| svc.set_process_name(pid, name),
                |pid, tid, name| svc.set_thread_name(pid, tid, name),
            );
            if let Some((cpu, rss)) = self_stat.sample() {
                perfr_api::value("service cpu %", cpu);
                perfr_api::value("service rss MiB", rss);
            }
        }
        // The state focus follows the visible set (new descendants, newly
        // instrumented processes) once a second; threads born in between are
        // picked up live from task_newtask.
        if let Some(tracer) = thread_states.as_mut() {
            if last_focus_refresh.elapsed() >= std::time::Duration::from_secs(1) {
                last_focus_refresh = std::time::Instant::now();
                let mut pids = visible.pids();
                pids.push(self_pid);
                tracer.set_focus(Focus::from_pids(pids));
            }
        }
        let _switches = perfr_api::scope("read context switches");
        for ring in switch_rings.iter_mut() {
            let read = ring.drain(|kind, record| {
                if kind == record_type::LOST {
                    // Among what was dropped may be the switch-out of the
                    // thread this core last switched in.
                    if let Some(lost) = Lost::parse(record) {
                        switches.forget_core(lost.sample_id.cpu as u16);
                    }
                    return;
                }
                if kind != record_type::SWITCH && kind != record_type::SWITCH_CPU_WIDE {
                    return;
                }
                let Some(switch) = parse_context_switch(record) else { return };
                if switch.is_switch_out {
                    if let SwitchOut::Slice(slice) = switches.process_context_switch_out(
                        switch.pid,
                        switch.tid,
                        switch.core,
                        switch.timestamp_ns,
                    ) {
                        // Skip the idle task. tid 0 is the per-core swapper, so
                        // a slice for it is a core doing nothing -- which the
                        // timeline should show as an empty gap, not a bar.
                        // Emitting them filled every core lane wall to wall and
                        // cost size and render time for no information.
                        if slice.tid == 0 {
                            return;
                        }
                        // Every real slice reaches the core lanes: the
                        // Scheduler track is system-wide, and a core row does
                        // not care whose thread it was running.
                        let [on_core, on_thread] = scheduling_events(&slice);
                        batch.push(on_core);
                        // The per-thread projection is the half that creates
                        // rows, so it is the half that is filtered -- to the
                        // shown processes, plus the service's own threads, so
                        // perfr gets state bars like anything else.
                        // Only needed when tracepoints are unavailable, which
                        // report real states instead of RUNNING for everything.
                        let shown = visible.contains(on_thread.pid) || on_thread.pid == self_pid;
                        let traced = thread_states
                            .as_ref()
                            .is_some_and(|t| t.focus().contains_tid(on_thread.tid as i32));
                        if shown && !traced {
                            batch.push(on_thread);
                        }
                    }
                } else {
                    switches.process_context_switch_in(
                        Some(switch.pid),
                        switch.tid,
                        switch.core,
                        switch.timestamp_ns,
                    );
                }
            });
            match read {
                Ok(drained) => {
                    if drained.lost > 0 && switches_lost == 0 {
                        log::warn!(
                            "the kernel dropped {} context switch(es): a scheduler ring was full",
                            drained.lost
                        );
                    }
                    switches_lost += drained.lost;
                }
                Err(error) => note_ring_error(&mut switch_failed_drains, "context-switch", &error),
            }
        }
        drop(_switches);
        {
            // Thread births and deaths, from every sampled thread's task
            // ring: a fork is sampled from this pass, an exit frees its
            // rings once the sample drain below has read them. A fork that
            // made a process is in the same ring, under the new pid.
            let _task = perfr_api::scope("read task events");
            let mut launched: Vec<(i32, i32)> = Vec::new();
            for process in processes.iter_mut().filter(|p| p.sampled && !p.exited) {
                let pid = process.pid;
                let mut born: Vec<i32> = Vec::new();
                let mut lost_now: u64 = 0;
                // Code the process mapped since the last pass.
                let mapped = &mut process.mapped;
                for thread in process.threads.iter_mut() {
                    let Some(task) = thread.task.as_mut() else { continue };
                    let (own_tid, dead) = (thread.tid, &mut thread.dead);
                    let read = task.drain(|kind, record| {
                        if kind == record_type::MMAP {
                            if let Some(mmap) = parse_mmap(record) {
                                // Only files: there are no unwind tables to
                                // read for anonymous (JIT) code.
                                if mmap.pid == pid && mmap.executable && mmap.filename.first() == Some(&b'/') {
                                    mapped.push(mmap);
                                }
                            }
                            return;
                        }
                        if kind != record_type::FORK && kind != record_type::EXIT {
                            return;
                        }
                        let Some(fe) = ForkExit::parse(record) else { return };
                        let tid = { fe.tid } as i32;
                        if { fe.pid } as i32 != pid {
                            // Not a thread of this process: a process it
                            // launched, which the fork gave a pid of its own.
                            if kind == record_type::FORK {
                                launched.push(({ fe.pid } as i32, pid));
                            }
                            return;
                        }
                        if kind == record_type::FORK {
                            born.push(tid);
                        } else if tid == own_tid {
                            *dead = true;
                        }
                    });
                    match read {
                        Ok(drained) => lost_now += drained.lost,
                        Err(error) => note_ring_error(&mut task_failed_drains, "task-event", &error),
                    }
                }
                if lost_now > 0 {
                    if task_events_lost == 0 {
                        log::warn!("the kernel dropped {lost_now} task event(s): a thread's task ring was full");
                    }
                    task_events_lost += lost_now;
                    // A dropped fork is a thread nobody announced: the scan
                    // below finds it, so it runs now instead of on its timer. A
                    // dropped exit is a thread that would keep its rings to the
                    // end of the capture: /proc says which are gone. A dropped
                    // launch is found by the walk of the targets' children.
                    process.last_thread_scan_ns = 0;
                    last_family_scan_ns = 0;
                    if let Ok(tasks) = std::fs::read_dir(format!("/proc/{pid}/task")) {
                        let alive: std::collections::HashSet<i32> = tasks
                            .flatten()
                            .filter_map(|entry| entry.file_name().to_str().and_then(|s| s.parse().ok()))
                            .collect();
                        for thread in process.threads.iter_mut().filter(|t| !alive.contains(&t.tid)) {
                            thread.dead = true;
                        }
                    }
                }
                // New code: a plugin, an interpreter's extension module, a
                // level's worth of game, or all of it when the process is
                // a child that has just called exec. The unwinder and the
                // symbolizer were built from the maps as they were when the
                // process was adopted, and without this every sample in
                // such a module was a stack cut off at its first frame,
                // named by a bare address. The unwinder takes the module on
                // here, before this pass unwinds the samples that may be in
                // it; the symbolizer is rebuilt in the background.
                //
                // The kernel announces a mapping again whenever its protection
                // changes, which a hook engine does to every page it patches, so
                // the maps are read only for a file (or a place) not seen yet.
                if let Some(unwinder) = process.unwinder.as_mut() {
                    let announced = &mut process.announced_mappings;
                    process.mapped.retain(|mmap| {
                        !unwinder.covers(&mmap.filename, mmap.address, mmap.address.saturating_add(mmap.length))
                            && announced.insert((mmap.filename.clone(), mmap.address))
                    });
                    if !process.mapped.is_empty() {
                        let _load = perfr_api::scope("load new modules");
                        match unwinder.refresh(pid) {
                            Ok(change) if change.added + change.removed > 0 => {
                                let what = format!(
                                    "pid {pid} mapped new code ({}{}): {} module(s) loaded for unwinding, {} dropped; reloading symbols",
                                    String::from_utf8_lossy(&process.mapped[0].filename),
                                    if process.mapped.len() > 1 {
                                        format!(" and {} more", process.mapped.len() - 1)
                                    } else {
                                        String::new()
                                    },
                                    change.added,
                                    change.removed
                                );
                                if process.target {
                                    log::info!("{what}");
                                } else {
                                    log::debug!("{what}");
                                }
                                modules_mapped_late += change.added as u64;
                                // A sample taken after the mapping may be in the
                                // new code, which the symbolizer in hand would
                                // name by address: from there on they wait.
                                let mapped_ns = process.mapped.iter().map(|mmap| mmap.timestamp).min().unwrap_or(0);
                                process.symbols.code_mapped(mapped_ns);
                                // Modules went as well as came: the process
                                // called exec, and is another program under
                                // another name. Said now, for a child that
                                // does not live to the next reading of names.
                                if change.removed > 0 {
                                    comm_names.refresh(
                                        &[pid as u32],
                                        |pid, name| service.set_process_name(pid, name),
                                        |pid, tid, name| service.set_thread_name(pid, tid, name),
                                    );
                                }
                            }
                            Ok(_) => {}
                            Err(error) => log::debug!("could not re-read the maps of pid {pid}: {error}"),
                        }
                        // A child that was launched to run Python has an
                        // interpreter only now that it has called exec.
                        if process.python.is_none()
                            && python_stacks != Some(false)
                            && process.mapped.iter().any(|mmap| {
                                std::str::from_utf8(&mmap.filename).is_ok_and(perfr_pystack::is_python_image)
                            })
                        {
                            process.python = PythonStacks::start(pid, period_ns, None);
                        }
                    }
                    process.mapped.clear();
                } else if !process.unwinder_pending {
                    process.mapped.clear();
                }
                for tid in born {
                    if opener.sample_thread(&mut process.threads, tid, true) {
                        if process.target {
                            log::info!("thread {tid} born, sampling it ({} threads)", process.threads.len());
                        } else {
                            log::debug!("thread {tid} of pid {pid} born, sampling it ({} threads)", process.threads.len());
                        }
                        // A thread of a child is known to be the child's
                        // by its name being told: the names are otherwise
                        // read once a second, and a thread shorter-lived
                        // than that would be taken for the target's when
                        // the capture is saved.
                        if pid != target_pid {
                            if let Some(name) = crate::names::thread_comm(pid as u32, tid as u32) {
                                service.set_thread_name(pid as u32, tid as u32, &name);
                            }
                        }
                    }
                }
                let now = crate::now_monotonic_ns();
                if now.saturating_sub(process.last_thread_scan_ns) >= THREAD_SCAN_EVERY_NS {
                    process.last_thread_scan_ns = now;
                    let _scan = perfr_api::scope("scan threads");
                    let opened = opener.scan_threads(pid, &mut process.threads, true);
                    if opened > 0 {
                        log::info!(
                            "the /proc scan found {opened} thread(s) of pid {pid} no fork record announced ({} threads)",
                            process.threads.len()
                        );
                    }
                }
            }
            // The processes the targets launched: the ones a fork record
            // just announced, and once a second the ones a walk of /proc
            // finds under the targets, for a launch whose record was lost
            // or was made before its parent's rings were open.
            if sample_children {
                let now = crate::now_monotonic_ns();
                if now.saturating_sub(last_family_scan_ns) >= 1_000_000_000 {
                    last_family_scan_ns = now;
                    launched.extend(visible.family().into_iter().map(|pid| (pid as i32, 0)));
                }
                for (pid, parent) in launched {
                    if pid <= 0 || !considered.insert(pid as u32) {
                        continue;
                    }
                    // Its rows, and its thread states at the next focus
                    // refresh, whether or not it can be sampled.
                    visible.add_child(pid as u32);
                    if processes.iter().filter(|p| !p.exited).count() >= MAX_SAMPLED_PROCESSES {
                        if children_past_limit == 0 {
                            log::warn!(
                                "{MAX_SAMPLED_PROCESSES} processes are being sampled; \
                                 the ones the target launches from here on are not"
                            );
                        }
                        children_past_limit += 1;
                        continue;
                    }
                    next_serial += 1;
                    let Some(process) = SampledProcess::adopt(
                        next_serial,
                        pid,
                        false,
                        false,
                        &mut opener,
                        attach.as_ref(),
                        period_ns,
                        python_stacks,
                    ) else {
                        continue;
                    };
                    children_sampled += 1;
                    if children_sampled <= CHILDREN_LOGGED {
                        let by = if parent > 0 { format!(" by pid {parent}") } else { String::new() };
                        log::info!(
                            "pid {pid} launched{by}: sampling it ({} thread(s), {} processes){}",
                            process.threads.len(),
                            processes.len() + 1,
                            if children_sampled == CHILDREN_LOGGED { "; further launches are not logged" } else { "" }
                        );
                    }
                    // Named now, not at the next refresh: a child that runs
                    // for less than a second would have a row with no name.
                    comm_names.refresh(
                        &[pid as u32],
                        |pid, name| service.set_process_name(pid, name),
                        |pid, tid, name| service.set_thread_name(pid, tid, name),
                    );
                    processes.push(process);
                }
            }
        }
        // Uprobe hits first. Entry samples carry the real return address,
        // and stack samples taken while that frame is live still have the
        // uretprobe trampoline in its place. Pairing the hits (and holding
        // the newest 100 ms) before the unwind is what puts the hooked
        // function back on the callstack instead of the trampoline address.
        let probe_now_ns = crate::now_monotonic_ns();
        let mut uprobe_calls = Vec::new();
        if let Some(session) = uprobes.as_mut() {
            let _probes = perfr_api::scope("read uprobes");
            // A function firing past the limit is switched off and named on
            // the status line; the rest of the hooks carry on.
            for (name, rate) in session.enforce_call_limit(max_hook_calls_per_s) {
                let line = format!("auto-unhooked {name}: {rate} calls/s (limit {max_hook_calls_per_s})");
                log::info!("{line}");
                uprobe_status.push_str("; ");
                uprobe_status.push_str(&line);
                service.set_instrumentation_status(uprobe_status.clone());
                // And an instant on the target's row, so the moment shows on
                // the timeline as well as on the status line.
                batch.push(LiveEvent {
                    start_ns: probe_now_ns,
                    duration_ns: 0,
                    tid: target_pid as u32,
                    pid: target_pid as u32,
                    kind: kind::API_SCOPE,
                    depth: 0,
                    extra: 0,
                    _pad: 0,
                    name_id: names.id_for(&format!("auto-unhooked: {name}")),
                });
            }
            uprobe_calls = session.poll_at(probe_now_ns);
        }
        if let Some(session) = frida.as_mut() { session.poll_returns(); }
        // Retain return history until every consumer, including Python
        // enrichment, has released its older copied samples.
        // What the hooks ask the samples of their process to wait for.
        let hook_horizon = uprobes.as_ref().map(|s| s.sample_horizon(probe_now_ns)).unwrap_or(u64::MAX)
            .min(frida.as_ref().map_or(u64::MAX, |s| s.sample_horizon()));
        let mut sample_horizon = hook_horizon;
        // Read and unwound every pass; named once the symbols are ready, so
        // they arrive named rather than as bare addresses.
        let _samples = perfr_api::scope("read samples");
        for process in processes.iter_mut() {
            // The hooks are in the first target: only its stacks have
            // return addresses to put back.
            let hooked = process.pid == target_pid;
            // A sample waits for the Python reading that follows it.
            let horizon = process.horizon_ns(if hooked { hook_horizon } else { u64::MAX }, probe_now_ns);
            if hooked {
                sample_horizon = horizon;
            }
            if process.sampled {
                drain_samples(
                    &mut process.threads,
                    process.unwinder.as_mut(),
                    &process.symbols.symbolizer,
                    process.symbols.named_through_ns,
                    &mut process.pc_ids,
                    &mut names,
                    &store,
                    process.pid,
                    period_ns,
                    sample_flags,
                    &mut samples,
                    &mut batch,
                    horizon,
                    if hooked { uprobes.as_ref() } else { None },
                    if hooked { frida.as_ref() } else { None },
                    &mut process.scratch,
                    process.python.as_mut(),
                );
            }
            if let Some(python) = process.python.as_mut() {
                python.pump(&service, &mut names, &mut comm_names, &mut batch);
            }
            retire_dead_threads(&mut process.threads);
            // Every thread's exit has been read and /proc agrees: the
            // process is over. What it left waiting is read out in the
            // passes that follow, and then it is let go.
            if process.sampled
                && !process.exited
                && process.threads.is_empty()
                && !crate::hook_journal::process_alive(process.pid)
            {
                process.exited = true;
            }
        }
        // The ones that have exited and have nothing left to push. A target
        // stays: the capture's end reads its Python reader out.
        processes.retain_mut(|process| {
            if !(process.exited && !process.target && process.settled()) {
                return true;
            }
            if let Some(python) = process.python.as_mut() {
                python.finish(&service, &mut names, &mut comm_names, &mut batch);
            }
            false
        });
        if let Some(session) = frida.as_mut() { session.retire_returns(sample_horizon); }
        drop(_samples);
        if let Some(session) = uprobes.as_mut() {
            session.retire_returns_before(sample_horizon);
        }
        // Instrumented calls. API_SCOPE rather than FUNCTION_CALL: these are
        // exact spans the target actually executed, and they belong above the
        // sampled flame graph rather than mixed into it.
        for call in uprobe_calls {
            instrumented_calls += 1;
            if let Some(run) = auto.as_mut().filter(|run| run.profiler.is_hooked(call.function_id)) {
                *run.counts.entry(call.function_id).or_insert(0) += 1;
            }
            batch.push(LiveEvent {
                start_ns: call.start_ns,
                duration_ns: call.duration_ns,
                tid: call.tid as u32,
                pid: target_pid as u32,
                kind: kind::API_SCOPE,
                depth: call.depth,
                extra: 0,
                _pad: perfr_live_event::event_flags::DYNAMIC,
                name_id: hook_names.get(&call.function_id).copied().unwrap_or(0),
            });
        }
        if let Some(tracer) = thread_states.as_mut() {
            let _states = perfr_api::scope("read thread states");
            for slice in tracer.poll() {
                if let Some(event) = thread_state_event(&slice, tracer.focus(), &visible, self_pid) {
                    batch.push(event);
                }
            }
        }

        {
            let _drain = perfr_api::scope("drain scope rings");
            // A process's scope ring holds whatever it wrote since the last
            // drain -- including, for the service's own ring and any app
            // instrumented before Record was pressed, scopes from before
            // this capture began. Those are not this capture's; letting
            // them through put the first events seconds before the start
            // and stretched the timeline back into the previous session.
            scope_batch.clear();
            scopes.poll(&mut visible, crate::now_monotonic_ns(), &mut scope_batch);
            batch.extend(scope_batch.iter().copied().filter(|e| started_in_capture(e, capture_start_ns)));
        }

        if let Some(session) = frida.as_mut() {
            session.poll();
            service.set_instrumentation_status(session.status(scopes.events_lost, &scopes.auto_unhooked));
        }

        if has_target && service.auto_profile() {
            let now_ns = crate::now_monotonic_ns();
            let run = auto.get_or_insert_with(|| AutoRun::new(now_ns));
            run.on = true;
            // A hook that has already burned a whole step's budget on its own
            // is too hot to leave in until the step is up: step now, at most
            // ten times a second.
            let burning = now_ns.saturating_sub(run.last_step_ns) >= AUTO_PROFILE_MIN_STEP_NS
                && run.counts.values().any(|c| *c as f64 >= run.profiler.hot_per_s() * 2.0);
            if now_ns.saturating_sub(run.last_step_ns) >= AUTO_PROFILE_STEP_NS || run.steps == 0 || burning {
                let _auto = perfr_api::scope("auto-profile step");
                if frida.is_some() {
                    run.error = "auto-profiling hooks with kernel uprobes: start the capture with it on".into();
                } else {
                    // The session is made the first time it is needed, so a
                    // capture that never auto-profiles is armed as before.
                    let session = uprobes.get_or_insert_with(|| {
                        UprobeSession::arm(target_pid, &[], uprobe_duplicate_filter).0
                    });
                    let armed_before: Vec<u64> =
                        armed_hooks.iter().map(|h| h.spec.function_id).collect();
                    run.step(AutoStep {
                        now_ns,
                        target_pid,
                        service: &service,
                        store: &store,
                        symbols: &symbols,
                        session,
                        names: &mut names,
                        hook_names: &mut hook_names,
                        armed_hooks: &mut armed_hooks,
                        batch: &mut batch,
                    });
                    let armed_after: Vec<u64> =
                        armed_hooks.iter().map(|h| h.spec.function_id).collect();
                    if armed_before != armed_after {
                        // Removals rewrite the file too, so a crash after an
                        // unhook does not report hooks that are no longer armed.
                        hooks_armed = !armed_hooks.is_empty();
                        if hooks_armed {
                            visible.add_instrumented(target_pid as u32);
                        }
                        if let Some(path) = crate::hook_journal::write_journal(
                            target_pid,
                            engine_label,
                            &armed_hooks,
                        ) {
                            log::debug!("hook journal rewritten to {}", path.display());
                        }
                    }
                }
                service.set_auto_profile_status(run.status_json(true));
                if run.error.is_empty() {
                    service.set_instrumentation_status(run.status_line());
                } else {
                    service.set_instrumentation_status(run.error.clone());
                }
            }
        } else if let Some(run) = auto.as_mut().filter(|run| run.on) {
            // Switched off: the hooks stay as they are; the status says so once.
            run.on = false;
            service.set_auto_profile_status(run.status_json(false));
        }

        if let Some(helper) = telemetry.as_mut() {
            let _gpu = perfr_api::scope("read gpu telemetry");
            for event in helper.drain() {
                // NVIDIA's figures are not in sysfs; the health track takes
                // them from here.
                if let Some(health) = health.as_mut() {
                    health.note_gpu(&event);
                }
                batch.extend(gpu_events(&event));
            }
        }
        if let Some(health) = health.as_mut() {
            let now_ns = crate::now_monotonic_ns();
            if health.due(now_ns) {
                let _health = perfr_api::scope("read node health");
                health.sample(now_ns, &mut batch);
            }
        }

        // How full is everything? The perf rings the kernel writes, the
        // scope rings the instrumented process writes, and the ring the
        // viewer reads. Each is a value lane on the service's own process.
        let now_ns = crate::now_monotonic_ns();
        if now_ns.saturating_sub(last_fill_push_ns) >= FILL_EVERY_NS {
            last_fill_push_ns = now_ns;
            let worst = |rings: &[perfr_perf_ring::RingBuffer]| {
                rings.iter().map(|r| r.fill_fraction()).fold(0.0f32, f32::max)
            };
            perfr_api::value("perf switch rings fill %", f64::from(worst(&switch_rings)) * 100.0);
            perfr_api::value(
                "perf sample rings fill %",
                f64::from(worst_sample_ring_fill(&processes)) * 100.0,
            );
            perfr_api::value("scope rings fill %", f64::from(scopes.fill_fraction()) * 100.0);
            // Troubleshooting the shared scope path: how many records the rings
            // lost to a lap, and how many scopes are open (started, not yet
            // stopped). Either climbing steadily means STOPs are going missing.
            perfr_api::value("scope records lost", scopes.events_lost as f64);
            // And what the kernel dropped from the perf rings, all kinds
            // together; the end-of-capture line splits it up.
            perfr_api::value(
                "perf records lost",
                (samples.lost
                    + switches_lost
                    + task_events_lost
                    + thread_states.as_ref().map_or(0, |tracer| tracer.records_lost())) as f64,
            );
            perfr_api::value("scope open scopes", scopes.open_scopes() as f64);
            let stats = service.stats();
            let viewer_fill = if stats.events_capacity > 0 {
                stats.events_live as f64 / stats.events_capacity as f64 * 100.0
            } else {
                0.0
            };
            perfr_api::value("viewer ring fill %", viewer_fill);
            perfr_api::value("events per pass", batch.len() as f64);
        }

        // Overflow fallback: stop only if the scope rings have been losing on
        // every drain, without a break, for the configured window -- a capture
        // that is not just bursty but hopelessly behind. A drain that loses
        // nothing resets the run, so steady hot-function hooking (which drops
        // records but recovers between drains) keeps capturing.
        let lost_delta = scopes.events_lost.saturating_sub(last_events_lost);
        last_events_lost = scopes.events_lost;
        let now_lost_ns = crate::now_monotonic_ns();
        let (since, stop) =
            overflow_should_stop(overload_since_ns, lost_delta > 0, now_lost_ns, overflow_stop_window_ns);
        overload_since_ns = since;
        if stop && !overflow_stopped {
            overflow_stopped = true;
            let msg = format!(
                "capture stopped: scope rings overflowed continuously for {} s ({} records \
                 lost) -- the instrumented process is producing scopes faster than the \
                 buffers drain. Hook fewer functions, lower the call rate, or set \
                 PERFR_OVERFLOW_STOP_MS=0 to keep capturing.",
                overflow_stop_window_ns / 1_000_000_000,
                scopes.events_lost
            );
            log::info!("{msg}");
            // The frida status is re-set after the loop, so park the reason on
            // the session's error where status() keeps surfacing it; set the
            // status directly too for the no-frida (manual API) case.
            if let Some(session) = frida.as_mut() {
                session.error = Some(msg.clone());
            }
            service.set_instrumentation_status(msg);
            running.store(false, Ordering::Relaxed);
        }

        // Drop indicator. An async span on the service track for each unbroken
        // losing stretch, plus a loud status line while it is happening, so it
        // is unmistakable that perfr is dropping events. A drain that loses
        // nothing closes the span.
        match (lost_delta > 0, dropping_since_ns) {
            (true, None) => {
                dropping_since_ns = Some(now_lost_ns);
                dropping_start_lost = scopes.events_lost.saturating_sub(lost_delta);
            }
            (false, Some(start)) => {
                let lost = scopes.events_lost.saturating_sub(dropping_start_lost);
                perfr_api::span_async(format!("DROPPED {lost} events"), start, now_lost_ns);
                dropping_since_ns = None;
            }
            _ => {}
        }
        if lost_delta > 0 && !overflow_stopped {
            service.set_instrumentation_status(format!(
                "DROPPING EVENTS: {} records lost ({}); {} open scopes discarded -- hook fewer or colder functions, or hook with Uprobes (kernel), which does not go through the shared ring",
                scopes.events_lost,
                scopes.loss_summary(),
                scopes.scopes_discarded_on_loss
            ));
        }

        if !batch.is_empty() {
            // push_events, NOT ring().push_many(): the former also advances
            // the live-end marker the viewer positions its window by, bumps
            // the data generation it polls, and broadcasts the batch over the
            // WebSocket. Pushing straight into the ring stores the events
            // where nothing will ever look at them.
            let _push = perfr_api::scope("push to viewer");
            service.push_events(&batch);
        }

        // Adaptive drain: the fuller the rings, the sooner we come back, from
        // the base interval at half-full down to `min_drain` at a lap. Below
        // half-full nothing is at risk, so pay the full interval and keep the
        // viewer batches large.
        let fill = scopes.fill_fraction().max(worst_sample_ring_fill(&processes));
        let boosting = fill >= DRAIN_BOOST_AT;
        // Open the boost marker on the rising edge, close it on the falling
        // edge; one async span covers the whole stretch.
        let mark_ns = crate::now_monotonic_ns();
        match (boosting, boost_start_ns) {
            (true, None) => boost_start_ns = Some(mark_ns),
            (false, Some(start)) => {
                perfr_api::span_async("drain boost", start, mark_ns);
                boost_start_ns = None;
            }
            _ => {}
        }
        let sleep = if boosting {
            let t = ((fill - DRAIN_BOOST_AT) / (1.0 - DRAIN_BOOST_AT)).clamp(0.0, 1.0);
            let base = drain_interval.as_secs_f32();
            let lo = min_drain.as_secs_f32();
            std::time::Duration::from_secs_f32(base + (lo - base) * t)
        } else {
            drain_interval
        };
        std::thread::sleep(sleep);
    }

    // A boost still open when the capture ends: close it at the end so its bar
    // is drawn, while the segment is still capturing (before `finish`).
    if let Some(start) = boost_start_ns.take() {
        perfr_api::span_async("drain boost", start, crate::now_monotonic_ns());
    }
    // Likewise a drop stretch that ran to the end of the capture.
    if let Some(start) = dropping_since_ns.take() {
        let lost = scopes.events_lost.saturating_sub(dropping_start_lost);
        perfr_api::span_async(format!("DROPPED {lost} events"), start, crate::now_monotonic_ns());
    }

    // Freeze copied samples, then read the return journal up to there: the
    // tail below is unwound against a history that covers every sample.
    // The hooks themselves stay armed until the scopes are finished, far
    // below. Detached here, a hooked call in flight would lose its STOP
    // and be drawn to wherever the symbol wait and the rest of the
    // shutdown had got to, seconds past its real end.
    for thread in processes.iter().flat_map(|process| process.threads.iter()) {
        let _ = perfr_perf_ring::ring::disable_fd(thread.sample.fd());
    }
    let sampling_stopped_ns = crate::now_monotonic_ns();
    if let Some(session) = frida.as_mut() {
        session.finish_returns(sampling_stopped_ns);
    }

    // Pair every uprobe hit still inside the reorder window before the
    // final unwind, so the last samples are patched with the same return
    // addresses as the rest of the capture.
    let flushed_calls = uprobes.as_mut().map(|session| session.flush()).unwrap_or_default();
    // The last samples: what the rings took since the final pass, and what
    // the reorder horizon was still holding. Read out first, then named: a
    // capture stopped before its symbol load finished -- the first capture
    // of a big binary, stopped within a second or two -- has every sample
    // it took waiting for names. Wait for the load, within reason; one that
    // is still not done has them named by address rather than lost.
    {
        let mut tail: Vec<LiveEvent> = Vec::new();
        // One wait for everything the attach worker still owes, within
        // reason: first the unwinders of children adopted in the last
        // moments, whose samples are still stacks, then the symbols.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let wait_while = |processes: &mut Vec<SampledProcess>, waiting: &dyn Fn(&SampledProcess) -> bool| -> bool {
            let Some(worker) = attach.as_ref() else { return false };
            while processes.iter().any(waiting) {
                let left = deadline.saturating_duration_since(std::time::Instant::now());
                match worker.built.recv_timeout(left) {
                    Ok(built) => take_attached(processes, built),
                    Err(_) => return false,
                }
            }
            true
        };
        if processes.iter().any(|p| p.unwinder_pending) {
            let _wait = perfr_api::scope("wait for unwinders");
            wait_while(&mut processes, &|p| p.unwinder_pending);
        }
        for process in processes.iter_mut() {
            // An unwinder that did not come leaves its samples their pc.
            process.unwinder_pending = false;
            if !process.sampled {
                continue;
            }
            let hooked = process.pid == target_pid;
            drain_samples(
                &mut process.threads,
                process.unwinder.as_mut(),
                &process.symbols.symbolizer,
                process.symbols.named_through_ns,
                &mut process.pc_ids,
                &mut names,
                &store,
                process.pid,
                period_ns,
                sample_flags,
                &mut samples,
                &mut tail,
                u64::MAX,
                if hooked { uprobes.as_ref() } else { None },
                if hooked { frida.as_ref() } else { None },
                &mut process.scratch,
                process.python.as_mut(),
            );
            // Modules mapped in the last pass have no load under way yet.
            if !process.scratch.unnamed.is_empty() {
                process.symbols.reload_if_stale(attach.as_ref(), process.serial, process.pid);
            }
        }
        // A load matters here only to a process with samples waiting on it.
        let loading = |p: &SampledProcess| p.symbols.load_started_ns.is_some() && !p.scratch.unnamed.is_empty();
        if processes.iter().any(loading) {
            let _wait = perfr_api::scope("wait for symbols");
            if !wait_while(&mut processes, &loading) {
                log::warn!(
                    "symbols were still loading when the capture stopped; \
                     the samples that waited for them are named by address"
                );
            }
        }
        for process in processes.iter_mut() {
            name_waiting_samples(
                &process.symbols.symbolizer,
                u64::MAX,
                &mut process.pc_ids,
                &mut names,
                &store,
                process.pid,
                period_ns,
                &mut tail,
                &mut process.scratch,
                &mut samples,
                process.python.as_mut(),
            );
            // Every sample has been joined to its Python stack: the reader
            // can go, push the last GIL span, and say what it saw.
            if let Some(python) = process.python.as_mut() {
                python.finish(&service, &mut names, &mut comm_names, &mut tail);
            }
        }
        if !tail.is_empty() {
            service.push_events(&tail);
        }
    }
    // The helper is a child process: stopped and reaped here, or it lingers
    // as a zombie for every capture the service has run.
    if let Some(helper) = telemetry.take() {
        let mut tail: Vec<LiveEvent> = Vec::new();
        for event in helper.shutdown() {
            tail.extend(gpu_events(&event));
        }
        if !tail.is_empty() {
            service.push_events(&tail);
        }
    }

    if let Some(tracer) = thread_states.as_mut() {
        let end_ns = crate::now_monotonic_ns();
        let tail: Vec<LiveEvent> = tracer
            .flush(end_ns)
            .iter()
            .filter_map(|slice| thread_state_event(slice, tracer.focus(), &visible, self_pid))
            .collect();
        if !tail.is_empty() {
            service.push_events(&tail);
        }
    }

    if let Some(session) = frida.as_mut() {
        session.stop();
        session.poll();
        service.set_instrumentation_status(session.status(scopes.events_lost, &scopes.auto_unhooked));
    }

    // Manual scopes still open when the capture stops are closed at its end
    // timestamp, so the last frame is drawn rather than lost.
    {
        let mut tail = Vec::new();
        scopes.finish(crate::now_monotonic_ns(), &mut tail);
        if !tail.is_empty() {
            service.push_events(&tail);
        }
        if scopes.segment_count() > 0 {
            log::info!(
                "manual instrumentation: {} segment(s), {} events, {} links (not drawn yet)",
                scopes.segment_count(),
                scopes.events_pushed,
                scopes.links_seen
            );
        }
        if scopes.events_lost > 0 {
            log::warn!(
                "capture lost {} events: {}",
                scopes.events_lost,
                scopes.loss_summary()
            );
        }
        let refused = service.dropped_before_start();
        if refused > 0 {
            log::warn!("{refused} event(s) started before the capture and were dropped");
        }
    }

    // Calls held back for reordering would otherwise be lost with the
    // session: the last spans of a capture are as real as the first.
    if let Some(session) = uprobes.as_mut() {
        let tail: Vec<LiveEvent> = flushed_calls
            .into_iter()
            .map(|call| LiveEvent {
                start_ns: call.start_ns,
                duration_ns: call.duration_ns,
                tid: call.tid as u32,
                pid: target_pid as u32,
                kind: kind::API_SCOPE,
                depth: call.depth,
                extra: 0,
                _pad: perfr_live_event::event_flags::DYNAMIC,
                name_id: hook_names.get(&call.function_id).copied().unwrap_or(0),
            })
            .collect();
        instrumented_calls += tail.len() as u64;
        if !tail.is_empty() {
            service.push_events(&tail);
        }
        // What the pairing did, on the status line the viewer shows, so
        // switching the filter off and on has numbers to compare.
        let report = session.report();
        let mut summary = if uprobe_duplicate_filter {
            format!(
                "{instrumented_calls} calls; {} duplicate entries dropped, {} entries with no return discarded, {} returns with no entry dropped",
                report.dropped_migration, report.discarded_unclosed, report.orphan_returns
            )
        } else {
            format!(
                "{instrumented_calls} calls; filter off, {} migration duplicates went through",
                report.seen_off
            )
        };
        if uprobe_duplicate_filter && report.dropped() > 0 {
            summary.push_str(&format!(" ({} hits refused in all)", report.dropped()));
        }
        if report.records_lost > 0 {
            summary.push_str(&format!("; {} records lost by the kernel", report.records_lost));
        }
        if report.parse_failures + report.unknown_stream + report.without_regs > 0 {
            summary.push_str(&format!(
                "; {} unparsed, {} unknown stream, {} without registers",
                report.parse_failures, report.unknown_stream, report.without_regs
            ));
        }
        log::info!("{summary}");
        let mut status = service.instrumentation_status();
        if !status.is_empty() {
            status.push_str("; ");
        }
        status.push_str(&summary);
        service.set_instrumentation_status(status);
    }
    log::info!("{} callstack samples recorded", samples.parsed);
    // How good the stacks are, which a count of samples does not say: a
    // walk cut at its limit or a stack deeper than a sample keeps has lost
    // its outermost frames, and a walk that failed stops wherever the unwind
    // tables or the stack copy ran out.
    if samples.not_unwound > 0 {
        log::info!("{} of those have no callstack: there was no unwinder", samples.not_unwound);
    }
    if samples.unwound_cut + samples.unwind_failed > 0 {
        log::info!(
            "of those, {} unwound to the root of their stack, {} were cut at {MAX_UNWOUND_FRAMES} frames \
             and {} stopped part-way up ({} of them where the {SAMPLE_STACK_BYTES} bytes of stack copied \
             with a sample ended)",
            samples.unwound_whole,
            samples.unwound_cut,
            samples.unwind_failed,
            samples.stack_copy_short
        );
    }
    if samples.trimmed > 0 {
        log::info!(
            "{} stack(s) were deeper than the {MAX_SAMPLE_FRAMES} frames a sample keeps and lost their outermost frames",
            samples.trimmed
        );
    }
    {
        let (unsampled, unfollowed) = (opener.sample_failures.failed, opener.task_failures.failed);
        if unsampled + unfollowed > 0 {
            log::warn!(
                "{unsampled} thread(s) could not be sampled and {unfollowed} could not be followed \
                 (their rings did not open; the first failure of each cause is logged above)"
            );
        }
    }
    if children_sampled > 0 {
        log::info!("{children_sampled} process(es) the target launched were sampled with it");
    }
    if children_past_limit > 0 {
        log::warn!(
            "{children_past_limit} process(es) the target launched were not sampled: \
             {MAX_SAMPLED_PROCESSES} were being sampled already"
        );
    }
    if modules_mapped_late > 0 {
        log::info!("{modules_mapped_late} module(s) were mapped during the capture and loaded as they appeared");
    }
    // Only worth a line when it happened: a sample whose register set came
    // back short is one the unwinder could not start from.
    if samples.named_early > 0 {
        log::warn!(
            "{} sample(s) were named by address: more than {MAX_UNNAMED_SAMPLES} were waiting for the symbols",
            samples.named_early
        );
    }
    let unparsed = samples.records.saturating_sub(samples.parsed);
    if unparsed > 0 || samples.short_regs > 0 {
        log::warn!(
            "{unparsed} sample(s) failed to parse, {} had too few registers",
            samples.short_regs
        );
    }
    // Loss on the perf rings, said as plainly as the scope rings' is: a
    // capture with samples missing otherwise reads as threads that were idle.
    let states_lost = thread_states.as_ref().map_or(0, |tracer| tracer.records_lost());
    if samples.lost + switches_lost + task_events_lost + states_lost > 0 {
        log::warn!(
            "the kernel dropped records because perf rings were full: {} sample(s), \
             {switches_lost} context switch(es), {task_events_lost} task event(s), \
             {states_lost} scheduler tracepoint record(s)",
            samples.lost
        );
    }
    let failed_drains = samples.failed_drains + switch_failed_drains + task_failed_drains;
    if failed_drains > 0 {
        log::warn!(
            "{failed_drains} drain(s) of a perf ring hit a record that could not be read and skipped to the newest \
             ({} sampling, {switch_failed_drains} context-switch, {task_failed_drains} task-event)",
            samples.failed_drains
        );
    }
    if !hooks.is_empty() {
        log::info!("{instrumented_calls} instrumented calls recorded");
    }
    // The capture is over whichever way the loop ended: Stop from the API
    // (whose handler also marks it, idempotently, after joining this thread)
    // or the target exiting on its own. Without this the status kept saying
    // "capturing" for a process that no longer existed.
    service.mark_capture_finished();
}

/// Starts the live-viewer server and blocks. Returns only on error.
pub fn run(port: u16, gpu_helper: Option<String>) -> Result<(), String> {
    run_on("127.0.0.1", port, gpu_helper, perfr_live_server::env_wire(), Links::default(), false)
}

/// The other machines this service links to at startup (`--join`,
/// `--connect`); see `perfr_live_server::peers`.
#[derive(Clone, Debug, Default)]
pub struct Links {
    pub join: Option<String>,
    pub connect: Vec<String>,
}

/// Whether this process has root's rights, for the warning a network bind
/// gets.
fn running_as_root() -> bool {
    #[cfg(unix)]
    {
        // SAFETY: no arguments, cannot fail.
        unsafe { libc::geteuid() == 0 }
    }
    #[cfg(not(unix))]
    {
        false
    }
}

/// As [`run`], on a chosen host. `0.0.0.0` exposes the viewer on the LAN;
/// `127.0.0.1` (the command line's default) keeps it to this machine, the
/// choice for something with no authentication in front of it. On this
/// machine it answers the user who started it and root; `any_local_user`
/// (`--any-local-user`) lets every account in.
pub fn run_on(
    host: &str,
    port: u16,
    gpu_helper: Option<String>,
    wire: perfr_live_server::WireFormat,
    links: Links,
    any_local_user: bool,
) -> Result<(), String> {
    let log_path = match crate::logging::open_file(None) {
        Ok(path) => Some(path),
        Err(error) => {
            log::warn!("no log file: {error}");
            None
        }
    };
    let config = ServerConfig {
        bind: format!("{host}:{port}").parse().map_err(|_| "bad bind address".to_string())?,
        // The size last chosen in the viewer, 500 MB of saved capture until
        // one is.
        ring_buffer_bytes: perfr_live_server::http::startup_ring_bytes(&perfr_live_server::Settings::load()),
        ring_unit: perfr_live_server::RingUnit::Stream,
        spill_path: None,
        wire,
        any_local_user,
    };
    if !config.bind.ip().is_loopback() {
        // Said where it is seen, at start, and not only in --help.
        log::warn!(
            "listening on {}: anyone who can reach that address can use the whole API, which has no \
             authentication{}. Leave --host out to serve this machine only.",
            config.bind,
            if running_as_root() { " and acts as root" } else { "" }
        );
    }
    let service = LiveService::new(config)?;
    intern_gpu_lane_names(&service);
    // The capture clock for the clock probes between machines, and this
    // machine's name for the other machines' rails.
    service.set_clock(Arc::new(crate::now_monotonic_ns));
    if let Some(name) = crate::logging::hostname() {
        service.set_machine_name(name);
    }
    // The viewer's own log lines (POST /api/log) go into the same file, so
    // one file has both ends of a session.
    service.set_viewer_log(Arc::new(|batch| {
        for line in &batch.lines {
            let level = match line.level.as_str() {
                "error" => log::Level::Error,
                "warn" => log::Level::Warn,
                "debug" => log::Level::Debug,
                "trace" => log::Level::Trace,
                _ => log::Level::Info,
            };
            crate::logging::relay(&batch.page, line.t_ms, level, &line.target, &line.message);
        }
    }));
    if let Some(path) = &log_path {
        service.set_log_path(path.display().to_string());
    }
    // The service instruments its own capture loop with the public API, so
    // it appears in the viewer as one more process using it. Failing here
    // only means the service goes unprofiled; it is not a reason to stop.
    if let Err(errno) = perfr_api::init() {
        log::warn!("self-instrumentation off (perfr_init errno {errno})");
    }
    // And the live server's sends and encodes with the same API: the server
    // crate has a hook rather than a dependency on perfr-api.
    perfr_live_server::set_instrument(perfr_live_server::Instrument {
        scope: |name| Box::new(perfr_api::scope(name)),
        value: |name, value| perfr_api::value(name, value),
    });

    let symbols: Arc<Mutex<SymbolState>> = Arc::new(Mutex::new(SymbolState::default()));
    // 64 MiB of callstack rows. The event ring is already capped (by the
    // size of the saved capture). This stops the sampling report from retaining every
    // sample for the life of a live capture; `SampleStore::new` stays
    // unlimited for tests and for the bench that pushes a million rows.
    let store = Arc::new(SampleStore::with_byte_limit(64 << 20));
    let report_store = store.clone();
    service.set_sampling_report(Arc::new(move |ranges| {
        let ranges: Vec<SampleRange> = ranges
            .iter()
            .map(|&(start_ns, end_ns, tid)| SampleRange::new(start_ns, end_ns, tid))
            .collect();
        Ok(report_store.report_json_for_ranges(&ranges))
    }));
    let tree_store = store.clone();
    service.set_sampling_tree(Arc::new(move |ranges, mode| {
        let ranges: Vec<SampleRange> = ranges
            .iter()
            .map(|&(start_ns, end_ns, tid)| SampleRange::new(start_ns, end_ns, tid))
            .collect();
        Ok(tree_store.tree_json_for_ranges(&ranges, TreeMode::parse(mode)))
    }));
    let stacks_store = store.clone();
    service.set_sampling_callstacks(Arc::new(move |ranges, offset, limit| {
        let ranges: Vec<SampleRange> = ranges
            .iter()
            .map(|&(start_ns, end_ns, tid)| SampleRange::new(start_ns, end_ns, tid))
            .collect();
        Ok(stacks_store.callstacks_json_for_ranges(&ranges, offset as usize, limit as usize))
    }));
    // Scope-scoped reports: every sample taken while the named scope was
    // running on the sample's thread. The instances come from the ring
    // through an index built once per ring generation.
    let scope_index = Arc::new(crate::scope_index::ScopeIndex::default());
    let scope_store = store.clone();
    let scope_service = service.clone();
    let scope_idx = scope_index.clone();
    service.set_sampling_report_scope(Arc::new(move |name_id| {
        let gen = scope_service.data_gen();
        let ranges = scope_idx.ranges_for(name_id, gen, || scope_service.ring().snapshot().1);
        let name = scope_service.intern.lock().get(name_id).unwrap_or("?").to_string();
        Ok(scope_store.report_json_for_scope(&ranges, &name))
    }));
    let scope_store = store.clone();
    let scope_service = service.clone();
    service.set_sampling_tree_scope(Arc::new(move |name_id, mode| {
        let gen = scope_service.data_gen();
        let ranges = scope_index.ranges_for(name_id, gen, || scope_service.ring().snapshot().1);
        Ok(scope_store.tree_json_for_scope(&ranges, TreeMode::parse(mode)))
    }));
    let export_service = service.clone();
    let modules_state = symbols.clone();
    service.set_modules_json(Arc::new(move |pid| {
        // pid 0 means "whatever symbols are loaded", which is what a reloaded
        // page asking for the modules view has: a deep link carries no
        // process selection.
        let pid = if pid == 0 {
            modules_state.lock().map_err(|_| "symbol state poisoned".to_string())?.pid
        } else {
            pid
        };
        match index_for(&modules_state, pid)? {
            (Some(index), _) if pid != 0 => Ok(index.modules_json(pid)),
            (_, status) => Ok(serde_json::json!({
                "pid": pid,
                "status": status,
                "modules": [],
            })
            .to_string()),
        }
    }));

    let capture = CaptureState {
        running: Arc::new(Mutex::new(Arc::new(AtomicBool::new(false)))),
        target_pid: Arc::new(AtomicI32::new(0)),
    };
    // Start and stop are serialized through this, and hold it for as long as
    // they take.
    let worker = Arc::new(Mutex::new(None::<CaptureSlot>));
    #[cfg(unix)]
    stop_cleanly_on_signals(worker.clone());

    // The ring as a self-contained capture: events with their names, the
    // sample store, thread and process names; with a window, only the slice
    // inside it. The intern lock covers the name lookups only -- encoding a
    // large bundle takes long enough that holding it would stall every
    // producer of new names.
    let bundle_service = service.clone();
    let bundle_store = store.clone();
    let bundle_target = capture.target_pid.clone();
    let bundle_for = Arc::new(move |window: Option<(u64, u64)>| -> perfr_capture::CaptureBundle {
        let (_, events) = bundle_service.ring().snapshot();
        let (threads, processes) = bundle_service.capture_names();
        let target_pid = bundle_target.load(Ordering::Relaxed).max(0) as u32;
        let mut bundle = {
            let intern = bundle_service.intern.lock();
            crate::names::capture_bundle(&events, &intern, &bundle_store, &threads, &processes, target_pid)
        };
        // The order the viewer shows the tracks in: the file opens as the
        // capture looked.
        bundle.track_order = bundle_service.track_order();
        // What the machine's cores are: the file is read where they cannot
        // be asked.
        bundle.cores = bundle_service.cpu_cores();
        bundle.topology = bundle_service.cpu_topology();
        match window {
            Some((a, b)) => bundle.slice(a, b),
            None => bundle,
        }
    });

    let share_bundle = bundle_for.clone();
    *service.capture_share_export.lock() = Some(Arc::new(move |window| {
        let bundle = share_bundle(window);
        Ok((bundle.to_zip().map_err(|e| e.to_string())?, bundle.to_stream()))
    }));

    // What changed between a capture someone sends and this one. Read
    // from a snapshot, as an export is: a capture that is running is
    // compared as far as it has got.
    let diff_bundle = bundle_for.clone();
    service.set_capture_diff(Arc::new(move |bytes, request| {
        let other = perfr_capture::CaptureBundle::from_zip(&bytes).map_err(|e| format!("not a capture: {e}"))?;
        let name = if request.name.is_empty() { "baseline" } else { request.name.as_str() };
        let other = crate::diff::input_of(name, other);
        let current = crate::diff::input_of("this capture", diff_bundle(None));
        let options = crate::diff::options(&request.per, request.confidence, request.threshold, request.min_share)?;
        let (base, new) = if request.current == "base" { (current, other) } else { (other, current) };
        let diff = perfr_diff::diff(&[base], &[new], &options)?;
        serde_json::to_string(&diff).map_err(|e| e.to_string())
    }));

    let export_bundle = bundle_for;
    service.set_capture_export(Arc::new(move |format, window| {
        // The ring, with each scope's name resolved from the intern table, as
        // one file in the asked-for format; with a window, only the slice
        // inside it.
        if format == "bundle" {
            return export_bundle(window).to_zip().map_err(|e| e.to_string());
        }
        let (_, events) = export_service.ring().snapshot();
        let intern = export_service.intern.lock();
        let events: Vec<LiveEvent> = match window {
            Some((a, b)) => events.into_iter().filter(|e| e.start_ns <= b && e.end_ns() >= a).collect(),
            None => events,
        };
        let resolve = |id: u32| intern.get(id).map(str::to_string).unwrap_or_default();
        match format {
            "parquet" => perfr_capture::write_events_parquet_to_vec(&events, resolve)
                .map_err(|e| e.to_string()),
            _ => perfr_capture::write_events_ipc_to_vec(&events, resolve).map_err(|e| e.to_string()),
        }
    }));

    // Agent scopes: manual instrumentation over HTTP, filed under a process
    // of their own with one thread per named track (TODO item 12).
    let agent_service = service.clone();
    let agent_tracks = Arc::new(Mutex::new(AgentTracks::default()));
    service.set_agent_scope(Arc::new(move |req| {
        let mut tracks = agent_tracks.lock().map_err(|_| "agent tracks poisoned".to_string())?;
        let ts = req.timestamp_ns.unwrap_or_else(crate::now_monotonic_ns);
        let tid = tracks.tid_for(&agent_service, &req.track);
        let pid = perfr_live_event::AGENT_PID;
        use perfr_live_server::AgentAction;
        match req.action {
            AgentAction::Start { name } => {
                let name_id = agent_name_id(&agent_service, &name);
                agent_service.ingest_scope_start(pid, tid, ts, 0, name_id);
                tracks.open.entry(tid).and_modify(|n| *n += 1).or_insert(1);
            }
            AgentAction::Stop => {
                let open = tracks.open.get(&tid).copied().unwrap_or(0);
                if open == 0 {
                    return Err(format!("track {:?} has no open scope to stop", req.track));
                }
                agent_service.ingest_scope_stop(pid, tid, ts);
                tracks.open.insert(tid, open - 1);
            }
            AgentAction::Instant { name } => {
                let name_id = agent_name_id(&agent_service, &name);
                agent_service.ingest_scope_start(pid, tid, ts, 0, name_id);
                agent_service.ingest_scope_stop(pid, tid, ts);
            }
            AgentAction::Value { name, value } => {
                let name_id = agent_name_id(&agent_service, &name);
                agent_service.push_event(LiveEvent::from_value(ts, pid, tid, name_id, value as f32));
            }
        }
        Ok(serde_json::json!({"track": req.track, "tid": tid, "timestamp_ns": ts, "open": tracks.open.get(&tid).copied().unwrap_or(0)}).to_string())
    }));

    let clear_store = store.clone();
    let clear_worker = worker.clone();
    service.set_capture_clear(Arc::new(move || {
        let Some(_idle) = idle_capture_slot(&clear_worker) else {
            return Err("busy: stop the capture before clearing".to_string());
        };
        clear_store.clear();
        Ok(())
    }));

    let open_service = service.clone();
    let open_store = store.clone();
    let open_worker = worker.clone();
    let open_target = capture.target_pid.clone();
    service.set_capture_open(Arc::new(move |path, window| {
        let Some(_idle) = idle_capture_slot(&open_worker) else {
            return Err("busy: stop the capture before opening one".to_string());
        };
        let bundle = match window {
            // The file's row-group statistics decide what is read; a slice
            // of a large capture touches a few groups and the footer.
            Some((a, b)) => perfr_capture::slice_bundle_file(path, a, b).map(|(b, _)| b),
            None => {
                let bytes = std::fs::read(path).map_err(|e| format!("{path}: {e}"))?;
                #[cfg(target_os = "linux")]
                if perfr_perf_data::is_perf_data(&bytes) {
                    return crate::perf_data::open_perf_data(&open_service, &open_store, &open_target, &bytes).map_err(|e| format!("{path}: {e}"));
                }
                perfr_capture::CaptureBundle::from_zip(&bytes)
            }
        }
        .map_err(|e| format!("{path}: {e}"))?;
        open_bundle(&open_service, &open_store, &open_target, bundle)
    }));

    let import_service = service.clone();
    let import_store = store.clone();
    let import_worker = worker.clone();
    let import_target = capture.target_pid.clone();
    service.set_capture_import(Arc::new(move |bytes| {
        let Some(_idle) = idle_capture_slot(&import_worker) else {
            return Err("busy: stop the capture before opening one".to_string());
        };
        // What `perf record` wrote, opened like a capture of our own.
        #[cfg(target_os = "linux")]
        if perfr_perf_data::is_perf_data(&bytes) {
            return crate::perf_data::open_perf_data(&import_service, &import_store, &import_target, &bytes);
        }
        let bundle = perfr_capture::CaptureBundle::from_zip(&bytes).map_err(|e| format!("not a capture: {e}"))?;
        open_bundle(&import_service, &import_store, &import_target, bundle)
    }));
    #[cfg(target_os = "linux")]
    service.set_opens_perf_data(true);


    let start_service = service.clone();
    let start_store = store.clone();
    let start_helper = gpu_helper.clone();
    let start_running = capture.running.clone();
    let start_pid = capture.target_pid.clone();
    let start_worker = worker.clone();
    let stop_worker = worker;
    let start_symbols = symbols.clone();
    let load_state = symbols.clone();
    let load_running = capture.running.clone();
    let load_target = capture.target_pid.clone();
    let status_state = symbols.clone();
    let search_state = symbols.clone();
    let resolve_state = symbols.clone();

    let code_state = symbols.clone();
    let source_allow: crate::code::SourceAllowList = Arc::new(Mutex::new(std::collections::HashSet::new()));
    let code_allow = source_allow.clone();
    let example_allow = source_allow.clone();
    service.set_hooks(ControlHooks {
        list_processes_json: Arc::new(list_processes_json),
        start_capture: Arc::new(move |body: &str| {
            let request = StartRequest::parse(body);
            let pid = request.pid;
            let engine = crate::frida::Engine::parse(&request.method)?;
            // Auto-profiling hooks and unhooks mid-capture, which only the
            // uprobe session can do; a capture started with it on uses it for
            // every hook.
            #[cfg(target_os = "linux")]
            let engine = if request.auto_profile { crate::frida::Engine::Uprobes } else { engine };
            if cfg!(any(target_os = "macos", target_os = "windows")) && engine == crate::frida::Engine::Uprobes && !request.function_ids.is_empty() {
                return Err("Kernel uprobes are only available on Linux; select Frida".into());
            }
            if cfg!(target_os = "windows") && request.auto_profile {
                return Err("Auto-profiling is not available on Windows yet; pick functions to hook".into());
            }
            let mut worker = start_worker.lock().map_err(|_| "capture worker poisoned".to_string())?;
            if worker.as_ref().is_some_and(|capture| capture.running.load(Ordering::SeqCst)) {
                return Err("a capture is already running".to_string());
            }
            let capture_running = Arc::new(AtomicBool::new(true));
            if let Ok(mut newest) = start_running.lock() {
                *newest = capture_running.clone();
            }
            if let Some(previous) = worker.take() {
                if previous.handle.join().is_err() {
                    capture_running.store(false, Ordering::SeqCst);
                    start_service.set_auto_profile_status(serde_json::Value::Null);
                    return Err("previous capture worker panicked".into());
                }
            }
            // The previous capture is finished. Clear what it left on the
            // status before anything else can fail, or a failed start keeps
            // showing it.
            forget_previous_capture(&start_service);
            start_pid.store(pid, Ordering::SeqCst);
            // Said here and not left to the capture's thread: the status
            // is asked for as soon as this returns, and until the thread
            // had run it named the first process alone.
            start_service.set_capture_targets(&capture_targets(pid, &request.also_pids));
            // Whatever the viewer ticked in the hook picker. The picker only
            // offers functions once symbols are ready, so an index is there
            // whenever the list is non-empty.
            let ids = &request.function_ids;
            let show_all_processes = request.show_all_processes;
            let uprobe_duplicate_filter = request.uprobe_duplicate_filter;
            let machine_health = request.machine_health;
            let python_stacks = request.python_stacks;
            let also_pids = request.also_pids.clone();
            let sample_children = request.sample_children;
            let taps = crate::frida::Taps {
                output: request.program_output && pid > 0,
                gpu: request.gpu_kernels && pid > 0,
            };
            let max_hook_calls_per_s = request.max_hook_calls_per_s(&start_service);
            let mut hooks = Vec::new();
            // Per-hook size and safety verdict, in the same order as `hooks`,
            // gathered while the index is here so the crash journal can name a
            // suspect without re-reading symbols.
            let mut hook_meta: Vec<(u64, crate::hook_safety::HookSafety)> = Vec::new();
            if !ids.is_empty() {
                // The index for this process, loading it now if the viewer
                // never asked (a hook picked from a report needs no search
                // first). A few hundred milliseconds at most, once.
                let mut index = start_symbols
                    .lock()
                    .ok()
                    .and_then(|state| (state.pid == pid as u32).then(|| state.index.clone()).flatten());
                if index.is_none() && pid > 0 {
                    log::info!("loading symbols for pid {pid} before arming {} hook(s)", ids.len());
                    let symbol_started = std::time::Instant::now();
                    let fresh = FunctionIndex::for_pid(pid);
                    if !fresh.is_empty() {
                        let fresh = Arc::new(fresh);
                        if let Ok(mut state) = start_symbols.lock() {
                            *state = SymbolState {
                                pid: pid as u32,
                                status: "ready".to_string(),
                                error: String::new(),
                                index: Some(fresh.clone()),
                                elapsed_ms: Some(symbol_started.elapsed().as_millis() as u64),
                                ..Default::default()
                            };
                        }
                        index = Some(fresh);
                    }
                }
                match index {
                    Some(index) => {
                        let (resolved, unknown) = hooks_from_ids(&index, ids);
                        for id in &unknown {
                            log::warn!("no such function id {id}, hook skipped");
                        }
                        if resolved.len() > MAX_HOOKS {
                            log::info!(
                                "{} functions selected, instrumenting the first {MAX_HOOKS}",
                                resolved.len()
                            );
                        }
                        hook_meta = resolved
                            .iter()
                            .map(|h| {
                                let size = index.by_id(h.function_id).map(|f| f.size).unwrap_or(0);
                                (size, index.safety_of(h.function_id))
                            })
                            .collect();
                        hooks = resolved;
                    }
                    None => log::warn!(
                        "{} functions selected but no symbols could be loaded for pid {pid}; \
                         starting without instrumentation",
                        ids.len()
                    ),
                }
            }
            if !ids.is_empty() && hooks.is_empty() {
                capture_running.store(false, Ordering::SeqCst);
                return Err("No selected functions could be resolved".into());
            }
            hooks.truncate(MAX_HOOKS);
            hook_meta.truncate(hooks.len());
            if !hooks.is_empty() {
                let sizes: Vec<u64> = hook_meta.iter().map(|(size, _)| *size).collect();
                for line in hook_list_lines(pid, engine, &hooks, &sizes) {
                    log::info!("{line}");
                }
            }
            // The armed set with its evidence, for the crash journal.
            let armed_hooks: Vec<crate::hook_journal::ArmedHook> = hooks
                .iter()
                .cloned()
                .zip(hook_meta.into_iter().chain(std::iter::repeat((0, crate::hook_safety::HookSafety::not_analysed()))))
                .map(|(spec, (size, safety))| crate::hook_journal::ArmedHook { spec, size, safety })
                .collect();
            // Include synchronous injection and trampoline installation in
            // self-profiling. Transfer this reader into the worker so its
            // cursors and capture flag have one owner, including error paths.
            let capture_start_ns = crate::now_monotonic_ns();
            let mut scopes = ScopeSource::new(start_service.clone());
            scopes.begin_self_capture();
            let _capture = perfr_api::start("capture");
            // The agent goes into the program for its hooks, and for what it
            // prints or what its GPU runs when that was asked for: with
            // kernel uprobes doing the hooks, or no hooks at all, it is
            // loaded for those alone.
            let frida_hooks: &[HookSpec] = if engine == crate::frida::Engine::Frida { &hooks } else { &[] };
            let frida = if !frida_hooks.is_empty() || taps.any() {
                // Each hook names its scopes by a service-interned id (one
                // record per call, see scopes.rs); the agent switches a hook
                // off itself past the call-rate limit.
                let name_ids: Vec<u32> = frida_hooks.iter().map(|h| scopes.intern_name(&h.name)).collect();
                let label_ids: Vec<u32> =
                    frida_hooks.iter().map(|h| scopes.intern_name(&format!("auto-unhooked: {}", h.name))).collect();
                match crate::frida::FridaSession::arm(pid, frida_hooks, &name_ids, &label_ids, max_hook_calls_per_s, taps) {
                    Ok(session) => {
                        // The agent is live: read the target's segment from
                        // now on, not from the loop's first discovery tick.
                        scopes.adopt(pid as u32);
                        Some(session)
                    }
                    // Without hooks the capture is still a capture: it says
                    // what it is missing and goes on.
                    Err(error) if frida_hooks.is_empty() => {
                        let what = match (taps.output, taps.gpu) {
                            (true, true) => "what the program prints and its GPU kernels are not recorded",
                            (false, true) => "GPU kernels are not recorded",
                            _ => "what the program prints is not recorded",
                        };
                        log::warn!("pid {pid}: {what}: {error}");
                        start_service.set_instrumentation_status(format!("{what}: {error}"));
                        None
                    }
                    Err(error) => {
                        capture_running.store(false, Ordering::SeqCst);
                        start_service.set_instrumentation_status(&error);
                        return Err(error);
                    }
                }
            } else { None };
            let service = start_service.clone();
            let running = capture_running.clone();
            // A new capture replaces the previous one's samples, so a report
            // describes the capture you are looking at.
            start_store.clear();
            // Names belong to a capture; the new one re-learns them.
            start_service.clear_names();
            // And so do the events: a capture replaces the previous one, as
            // in C++ perfr. Leaving the old ring behind let the view pan
            // into the previous session's time.
            if let Err(error) = start_service.clear_ring() {
                log::warn!("could not clear the ring: {error}");
            }
            let store = start_store.clone();
            let helper = start_helper.clone();
            let symbols = start_symbols.clone();
            let handle = std::thread::Builder::new()
                .name("perfr-capture".to_string())
                .spawn(move || {
                    capture_loop(
                        service,
                        running,
                        pid,
                        store,
                        helper,
                        armed_hooks,
                        show_all_processes,
                        uprobe_duplicate_filter,
                        max_hook_calls_per_s,
                        frida,
                        scopes,
                        capture_start_ns,
                        symbols,
                        machine_health,
                        python_stacks,
                        also_pids,
                        sample_children,
                    );
                    // However the capture ended: its hook journal has done
                    // its job unless a crash report now points at it.
                    crate::hook_journal::discard_journal(pid);
                })
                .map_err(|error| {
                    capture_running.store(false, Ordering::SeqCst);
                    error.to_string()
                })?;
            *worker = Some(CaptureSlot { running: capture_running, handle });
            log::info!(
                "capture started (pid {pid}{})",
                request.also_pids.iter().map(|other| format!(", pid {other}")).collect::<String>()
            );
            Ok(())
        }),
        stop_capture: Arc::new(move || {
            let mut worker = stop_worker.lock().map_err(|_| "capture worker poisoned".to_string())?;
            // A second Stop -- the viewer's, after the worker already ended
            // with its target, or a double click while the first joins --
            // has nothing to stop and nothing to say.
            if let Some(capture) = worker.take() {
                capture.running.store(false, Ordering::SeqCst);
                capture.handle.join().map_err(|_| "capture worker panicked".to_string())?;
                log::info!("capture stopped");
            }
            Ok(())
        }),
        load_symbols: Arc::new(move |pid| {
            if capture_refuses_symbol_load(
                load_running.lock().map(|newest| newest.load(Ordering::Relaxed)).unwrap_or(false),
                load_target.load(Ordering::Relaxed),
                pid,
            ) {
                log::info!(
                    "keeping capture symbols for pid {}; ignoring a load for pid {pid}",
                    load_target.load(Ordering::Relaxed)
                );
                return Ok(());
            }
            load_symbols_for(&load_state, pid)
        }),
        symbols_status_json: Arc::new(move |pid| {
            let state = status_state.lock().map_err(|_| "symbol state poisoned".to_string())?;
            // A status for a process nobody has asked about is "idle", not
            // the previous process's answer.
            if state.pid != pid {
                return Ok(SymbolState { pid, ..Default::default() }.status_json());
            }
            Ok(state.status_json())
        }),
        disassemble_json: Arc::new(move |pid, function_id| {
            match index_for(&code_state, pid)?.0 {
                Some(index) => crate::code::disassemble_json(&index, function_id, &code_allow),
                None => Err(format!("symbols for pid {pid} are not loaded")),
            }
        }),
        source_json: Arc::new(move |path| crate::code::source_json(path, &source_allow)),
        example_disassembly_json: Arc::new(move || crate::code::example_disassembly_json(&example_allow)),
        resolve_functions_json: Arc::new(move |pid, keys| {
            match index_for(&resolve_state, pid)?.0 {
                Some(index) => index.resolve_json(pid, keys),
                None => Err("Load symbols for the selected process before applying presets".into()),
            }
        }),
        search_functions_json: Arc::new(move |pid, query, limit| {
            match index_for(&search_state, pid)? {
                (Some(index), _) => Ok(index.search_json(pid, query, limit as usize)),
                (None, status) => Ok(serde_json::json!({
                    "pid": pid,
                    "status": status,
                    "functions": [],
                })
                .to_string()),
            }
        }),
    });

    println!();
    for line in crate::lan::banner_lines(host, port, &crate::lan::lan_interfaces()) {
        println!("{line}");
    }
    println!();
    println!("  Pick a process in the Capture strip and press Record.");
    println!("  Ctrl-C to stop the server.");
    if let Some(path) = &log_path {
        println!("  Log: {}", path.display());
    }
    println!();
    log::info!("serving the live viewer on {host}:{port}");

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        // Name the HTTP worker threads so they read as "perfr-http" on the
        // service's own track rather than the default "tokio-runtime-worker".
        .thread_name("perfr-http")
        .build()
        .map_err(|error| error.to_string())?;
    if let Some(hub) = links.join {
        let info = perfr_live_server::peers::RemoteInfo {
            host: service.machine_name(),
            cores: crate::num_cpus_hint() as u32,
            os: std::env::consts::OS.into(),
        };
        println!("  Joining the service at {hub}: this machine's capture streams into its timeline.");
        log::info!("joining {hub}");
        runtime.spawn(perfr_live_server::peers::join(service.clone(), hub, info));
    }
    for target in links.connect {
        println!("  Linking {target}: its processes join this timeline.");
        log::info!("connecting to {target}");
        runtime.spawn(perfr_live_server::peers::connect(service.clone(), target));
    }
    runtime.block_on(http::serve(service))
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_hook_list_names_every_function_and_where_it_lives() {
        let hook = |name: &str, module: &str, offset| HookSpec {
            function_id: 1,
            module_path: module.to_string(),
            file_offset: offset,
            name: name.to_string(),
        };
        let hooks = [hook("b3World_Step", "/home/me/box3d/build/bin/samples", 0x1a2b0), hook("main", "/usr/bin/app", 0x40)];
        assert!(capture_refuses_symbol_load(true, 4242, 1));
        assert!(!capture_refuses_symbol_load(true, 4242, 4242));
        assert!(!capture_refuses_symbol_load(false, 4242, 1));
        assert!(!capture_refuses_symbol_load(true, 0, 1));
        let lines = hook_list_lines(1234, crate::frida::Engine::Uprobes, &hooks, &[96]);
        assert_eq!(
            lines,
            [
                "hooking 2 function(s) in pid 1234 with uprobes:",
                "  1. b3World_Step (samples +0x1a2b0, 96 bytes)",
                "  2. main (app +0x40)",
            ]
        );
    }

    use super::*;
    use perfr_tracing_state::context_switches::SchedulingSlice;

    const S: u64 = 1_000_000_000;

    #[test]
    fn a_new_capture_does_not_inherit_the_last_ones_hook_crash() {
        let service = LiveService::new(ServerConfig { ring_buffer_bytes: 1 << 20, ..Default::default() }).unwrap();
        service.set_hook_crash(r#"{"summary":"target 7 crashed (segfault) with 1 hook(s) armed"}"#);
        service.set_auto_profile_status(serde_json::json!({"on": true}));
        service.set_instrumentation_status("target 7 exited; capture stopped");
        super::forget_previous_capture(&service);
        assert_eq!(service.hook_crash(), "");
        assert_eq!(service.instrumentation_status(), "", "the last capture's closing line");
        assert!(service.auto_profile_status.lock().is_null());
    }

    /// A stand-in for a capture thread: loops until its flag clears, then
    /// spends `tail_ms` in its tail and says so.
    fn capture_with_a_tail(tail_ms: u64) -> (super::CaptureSlot, Arc<AtomicBool>) {
        use std::sync::atomic::Ordering;
        let running = Arc::new(AtomicBool::new(true));
        let tail_done = Arc::new(AtomicBool::new(false));
        let (flag, done) = (running.clone(), tail_done.clone());
        let handle = std::thread::spawn(move || {
            while flag.load(Ordering::SeqCst) {
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            std::thread::sleep(std::time::Duration::from_millis(tail_ms));
            done.store(true, Ordering::SeqCst);
        });
        (super::CaptureSlot { running, handle }, tail_done)
    }

    #[test]
    fn an_open_waits_for_the_tail_of_a_capture_whose_loop_has_ended() {
        use std::sync::atomic::Ordering;
        let (capture, tail_done) = capture_with_a_tail(150);
        let running = capture.running.clone();
        let worker = Mutex::new(Some(capture));
        assert!(super::idle_capture_slot(&worker).is_none(), "a running capture is busy");
        // The loop saw its target exit: the flag is clear, the tail has
        // only begun.
        running.store(false, Ordering::SeqCst);
        let slot = super::idle_capture_slot(&worker).expect("a capture that is ending is waited for, not refused");
        assert!(tail_done.load(Ordering::SeqCst), "nothing is handed out while the tail still writes");
        assert!(slot.is_none(), "and the capture is gone from the slot");
    }

    #[test]
    fn a_signalled_service_lets_the_capture_finish_its_tail_but_not_forever() {
        use std::sync::atomic::Ordering;
        use std::time::{Duration, Instant};
        let (capture, tail_done) = capture_with_a_tail(100);
        let worker = Mutex::new(Some(capture));
        assert!(super::stop_capture_before(&worker, Instant::now() + Duration::from_secs(10)));
        assert!(tail_done.load(Ordering::SeqCst), "the tail ran to its end");
        assert!(worker.lock().unwrap().is_none());
        // Nothing to stop is done at once.
        assert!(super::stop_capture_before(&worker, Instant::now()));
        // A tail that takes too long is given up on, not waited for.
        let (stuck, tail_done) = capture_with_a_tail(2_000);
        let worker = Mutex::new(Some(stuck));
        let started = Instant::now();
        assert!(!super::stop_capture_before(&worker, started + Duration::from_millis(100)));
        assert!(started.elapsed() < Duration::from_millis(1_500));
        assert!(!tail_done.load(Ordering::SeqCst));
        // And so is a start that holds the slot.
        let held = Mutex::new(None::<super::CaptureSlot>);
        let _starting = held.lock().unwrap();
        assert!(!super::stop_capture_before(&held, Instant::now() + Duration::from_millis(50)));
    }

    #[test]
    fn the_slot_is_busy_while_a_start_or_a_stop_holds_it_and_idle_when_empty() {
        let worker = Mutex::new(None::<super::CaptureSlot>);
        {
            let _starting = worker.lock().unwrap();
            assert!(super::idle_capture_slot(&worker).is_none());
        }
        let idle = super::idle_capture_slot(&worker).expect("nothing captured, nothing to wait for");
        // While an open holds it, a Record waits its turn.
        assert!(worker.try_lock().is_err());
        drop(idle);
        assert!(worker.try_lock().is_ok());
    }

    /// A frame as the symbolizer hands it over, for the name-id tests.
    #[cfg(any(target_os = "linux", target_os = "windows"))]
    fn frame_named(name: &str) -> crate::symbolize::ResolvedFrame {
        crate::symbolize::ResolvedFrame { name: name.to_string(), module: "m".into(), address: 1, function_id: 0, language: 0 }
    }

    #[cfg(any(target_os = "linux", target_os = "windows"))]
    #[test]
    fn each_kind_of_name_keeps_its_own_range_of_ids() {
        // The ids are in saved captures and on the wire, and the ranges
        // only stay apart by starting where they do: GPU lanes at 4000,
        // frames at 2^20, scope names at 2^21, agent names in the top half.
        let service = LiveService::new(ServerConfig { ring_buffer_bytes: 1 << 20, ..Default::default() }).unwrap();
        let store = Arc::new(SampleStore::new());
        let mut frames = FrameNames::new(service.clone(), store);
        assert_eq!(frames.id_for_frame(&frame_named("first")), 1 << 20);
        assert_eq!(frames.id_for_frame(&frame_named("second")), (1 << 20) + 1);
        assert_eq!(frames.id_for_frame(&frame_named("first")), 1 << 20, "one id per name");
        let mut scopes = ScopeSource::new(service.clone());
        assert_eq!(scopes.intern_name("a scope"), 2 << 20);
        assert_eq!(scopes.intern_name("another"), (2 << 20) + 1);
        assert_eq!(
            [
                gpu_lane::UTILIZATION,
                gpu_lane::MEMORY_MIB,
                gpu_lane::POWER_W,
                gpu_lane::TEMPERATURE_C,
                gpu_lane::SM_CLOCK_MHZ,
                gpu_lane::PROCESS_MEMORY_MIB,
                gpu_lane::JOB,
            ],
            [4000, 4001, 4002, 4003, 4004, 4005, 4006]
        );
        let agent = agent_name_id(&service, "an agent scope");
        assert_eq!(agent, 0x8000_0000 | (agent & 0x3FFF_FFFF), "top half, below the last quarter");
        assert_eq!(agent, agent_name_id(&service, "an agent scope"), "a hash of the text, the same every time");
        let intern = service.intern.lock();
        assert_eq!(intern.get(1 << 20), Some("first"));
        assert_eq!(intern.get(2 << 20), Some("a scope"));
        assert_eq!(intern.get(agent), Some("an agent scope"));
    }

    #[cfg(any(target_os = "linux", target_os = "windows"))]
    #[test]
    fn frame_names_past_the_end_of_their_range_share_one_id_instead_of_renaming_scopes() {
        // A JIT or a stripped module names frames by address, one name per
        // pc, and a long capture can see more than the million the range
        // holds. The next id would be the first scope name's.
        let service = LiveService::new(ServerConfig { ring_buffer_bytes: 1 << 20, ..Default::default() }).unwrap();
        let store = Arc::new(SampleStore::new());
        let mut scopes = ScopeSource::new(service.clone());
        let scope_id = scopes.intern_name("render frame");
        let mut frames = FrameNames::new(service.clone(), store);
        frames.next = scope_id - 2;
        let last = frames.id_for_frame(&frame_named("0x7f0000001000"));
        assert_eq!(last, scope_id - 2, "the range is used to its end");
        let over = frames.id_for_frame(&frame_named("0x7f0000002000"));
        let more = frames.id_for_frame(&frame_named("0x7f0000003000"));
        assert_eq!(over, scope_id - 1);
        assert_eq!(more, over, "every further name shares the last id");
        assert_eq!(frames.id_for_frame(&frame_named("0x7f0000001000")), last, "names seen before keep theirs");
        let intern = service.intern.lock();
        assert_eq!(intern.get(scope_id), Some("render frame"), "the scope keeps its name");
        assert_eq!(intern.get(over), Some("(other)"));
        assert_eq!(intern.get(last), Some("0x7f0000001000"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_index_is_handed_out_with_the_symbol_lock_released() {
        use std::sync::{Arc, Mutex};
        // No such process: an empty index, which is all this needs.
        let index = Arc::new(crate::functions::FunctionIndex::for_pid(-1));
        let state = Mutex::new(super::SymbolState {
            pid: 42,
            status: "ready".into(),
            index: Some(index.clone()),
            ..Default::default()
        });
        let (held, status) = super::index_for(&state, 42).unwrap();
        assert!(Arc::ptr_eq(&held.expect("the index of the pid that was loaded"), &index));
        assert_eq!(status, "ready");
        // Whatever the caller now does with it, a status poll gets the lock.
        assert!(state.try_lock().is_ok());
        // Another process's question is answered with the status alone.
        let (other, status) = super::index_for(&state, 7).unwrap();
        assert!(other.is_none());
        assert_eq!(status, "ready");
        let idle = Mutex::new(super::SymbolState::default());
        assert_eq!(super::index_for(&idle, 7).unwrap().1, "idle");
    }

    #[test]
    fn symbol_status_reports_progress_and_freezes_completion_time() {
        let mut state = SymbolState {
            pid: 42, status: "loading".into(),
            started: Some(std::time::Instant::now()),
            functions_loaded: 123, modules_loaded: 2,
            ..Default::default()
        };
        let json: serde_json::Value = serde_json::from_str(&state.status_json()).unwrap();
        assert_eq!(json["pid"], 42);
        assert_eq!(json["function_count"], 123);
        assert_eq!(json["module_count"], 2);
        assert!(json["elapsed_ms"].is_u64());
        state.status = "ready".into();
        state.elapsed_ms = Some(73);
        let json: serde_json::Value = serde_json::from_str(&state.status_json()).unwrap();
        assert_eq!(json["elapsed_ms"], 73);
    }

    #[test]
    fn overflow_stop_needs_unbroken_loss_for_the_whole_window() {
        let window = 10 * S;
        // First lossy drain: mark the start, do not stop.
        let (since, stop) = overflow_should_stop(None, true, 100 * S, window);
        assert_eq!((since, stop), (Some(100 * S), false));
        // Still losing, but only 5 s in: keep waiting.
        let (since, stop) = overflow_should_stop(since, true, 105 * S, window);
        assert_eq!((since, stop), (Some(100 * S), false));
        // 10 s of unbroken loss: stop.
        let (_since, stop) = overflow_should_stop(since, true, 110 * S, window);
        assert!(stop);
    }

    #[test]
    fn a_drain_that_loses_nothing_resets_the_run() {
        let window = 10 * S;
        let (since, _) = overflow_should_stop(None, true, 100 * S, window);
        // A recovered drain (lost nothing) clears the run...
        let (since, stop) = overflow_should_stop(since, false, 108 * S, window);
        assert_eq!((since, stop), (None, false));
        // ...so the clock restarts and 8 s of prior loss does not count.
        let (_since, stop) = overflow_should_stop(since, true, 109 * S, window);
        assert!(!stop, "a single lossy drain after a reset must not stop");
    }

    #[test]
    fn a_zero_window_never_stops_however_long_it_overflows() {
        // The default: hooking a hot function drops records forever and the
        // capture keeps running.
        let mut since = None;
        for t in 0..1000u64 {
            let (s, stop) = overflow_should_stop(since, true, t * S, 0);
            since = s;
            assert!(!stop);
            assert_eq!(since, None);
        }
    }

    #[test]
    fn scopes_drained_from_before_the_capture_are_dropped() {
        let ev = |start: u64, dur: u64| LiveEvent {
            start_ns: start, duration_ns: dur, tid: 1, pid: 1, kind: kind::API_SCOPE, depth: 0, extra: 0, _pad: 0, name_id: 1,
        };
        let start = 1_000_000;
        assert!(!started_in_capture(&ev(900_000, 50_000), start), "closed before the capture");
        assert!(!started_in_capture(&ev(990_000, 20_000), start), "open across the start: not this capture's");
        assert!(started_in_capture(&ev(1_000_000, 0), start));
        assert!(started_in_capture(&ev(2_000_000, 10), start));
    }

    #[test]
    fn a_slice_lands_on_both_the_core_and_its_thread() {
        let slice = SchedulingSlice {
            pid: 1234,
            tid: 5678,
            core: 3,
            duration_ns: 400,
            out_timestamp_ns: 1000,
        };
        let [on_core, on_thread] = scheduling_events(&slice);

        // Same interval on both.
        assert_eq!(on_core.start_ns, 600);
        assert_eq!(on_core.duration_ns, 400);
        assert_eq!(on_thread.start_ns, on_core.start_ns);
        assert_eq!(on_thread.duration_ns, on_core.duration_ns);

        // The core lane carries the core; the thread bar carries the state.
        assert_eq!(on_core.kind, kind::SCHEDULING_SLICE);
        assert_eq!(on_core.extra, 3);
        assert_eq!(on_thread.kind, kind::THREAD_STATE);
        assert_eq!(on_thread.extra, thread_state::RUNNING);

        // Both belong to the same thread, so they lane together.
        assert_eq!(on_thread.pid, 1234);
        assert_eq!(on_thread.tid, 5678);
    }

    #[test]
    fn gpu_metrics_become_named_value_lanes() {
        let event = WireEvent::GpuMetrics {
            timestamp_ns: 500,
            device_index: 0,
            gpu_utilization_percent: 87,
            memory_utilization_percent: 40,
            memory_used_bytes: 3 << 30,
            memory_total_bytes: 24 << 30,
            process_memory_used_bytes: 1 << 30,
            temperature_celsius: 71,
            power_milliwatts: 220_000,
            sm_clock_mhz: 2520,
            memory_clock_mhz: 10501,
        };
        let events = gpu_events(&event);
        assert!(events.iter().all(|e| e.kind == kind::VALUE));
        assert!(events.iter().all(|e| e.pid == GPU_PID));
        let by_name = |id: u32| events.iter().find(|e| e.name_id == id).and_then(|e| e.value_f32());
        assert_eq!(by_name(gpu_lane::UTILIZATION), Some(87.0));
        // Bytes are reported in MiB, milliwatts in watts: the axis should read
        // in units a human recognises.
        assert_eq!(by_name(gpu_lane::MEMORY_MIB), Some(3072.0));
        assert_eq!(by_name(gpu_lane::POWER_W), Some(220.0));
        assert_eq!(by_name(gpu_lane::TEMPERATURE_C), Some(71.0));
    }

    #[test]
    fn opening_a_bundle_restores_the_order_it_was_saved_in_and_tells_the_viewers() {
        use perfr_live_server::{decode_frame, LiveFrame};
        let service = LiveService::new(ServerConfig { ring_buffer_bytes: 1 << 20, ..Default::default() }).unwrap();
        let store = Arc::new(SampleStore::new());
        let target = Arc::new(AtomicI32::new(0));
        let event = LiveEvent {
            start_ns: 10,
            duration_ns: 30,
            tid: 8,
            pid: 7,
            kind: kind::API_SCOPE,
            depth: 0,
            extra: 0,
            _pad: 0,
            name_id: 1,
        };
        let saved = perfr_capture::CaptureBundle {
            target_pid: 7,
            events: vec![perfr_capture::EventRow { event, name: "frame".to_string() }],
            track_order: "[@7]\n@8\n".to_string(),
            ..Default::default()
        };
        // Through the file, as a save and an open go.
        let saved = perfr_capture::CaptureBundle::from_zip(&saved.to_zip().unwrap()).unwrap();
        // A viewer that is connected, with an order of the last capture.
        service.set_track_order("[@1]\n");
        let mut viewer = service.subscribe();
        open_bundle(&service, &store, &target, saved).unwrap();
        assert_eq!(service.track_order(), "[@7]\n@8\n");
        let mut frames = Vec::new();
        while let Ok(bytes) = viewer.try_recv() {
            let mut rest = bytes.as_slice();
            while !rest.is_empty() {
                let (frame, used) = decode_frame(rest).unwrap();
                frames.push(frame);
                rest = &rest[used..];
            }
        }
        let at = |wanted: &dyn Fn(&LiveFrame) -> bool| frames.iter().rposition(wanted);
        let order = at(&|f| matches!(f, LiveFrame::TrackOrder { text } if text == "[@7]\n@8\n")).expect("the order is sent");
        let started = at(&|f| matches!(f, LiveFrame::CaptureStarted { .. })).expect("a start");
        let finished = at(&|f| matches!(f, LiveFrame::CaptureFinished)).expect("an end");
        assert!(started < order && order < finished, "start {started}, order {order}, end {finished}");
        // A capture saved without one clears what was held and sends none.
        let plain = perfr_capture::CaptureBundle {
            target_pid: 7,
            events: vec![perfr_capture::EventRow { event, name: "frame".to_string() }],
            ..Default::default()
        };
        open_bundle(&service, &store, &target, plain).unwrap();
        assert_eq!(service.track_order(), "");
        assert!(std::iter::from_fn(|| viewer.try_recv().ok())
            .all(|bytes| !matches!(decode_frame(&bytes), Ok((LiveFrame::TrackOrder { .. }, _)))));
    }

    #[test]
    fn opening_a_bundle_says_what_the_cores_of_its_machine_are_and_not_of_this_one() {
        use perfr_live_event::{core_kind, CoreInfo};
        let service = LiveService::new(ServerConfig { ring_buffer_bytes: 1 << 20, ..Default::default() }).unwrap();
        let store = Arc::new(SampleStore::new());
        let target = Arc::new(AtomicI32::new(0));
        let event = LiveEvent {
            start_ns: 10,
            duration_ns: 30,
            tid: 8,
            pid: 7,
            kind: kind::SCHEDULING_SLICE,
            depth: 0,
            extra: 1,
            _pad: 0,
            name_id: 1,
        };
        let cores = vec![
            CoreInfo { cpu: 0, kind: core_kind::PERFORMANCE, max_freq_khz: 5_800_000, l3_kb: 36_864 },
            CoreInfo { cpu: 1, kind: core_kind::EFFICIENCY, max_freq_khz: 4_300_000, l3_kb: 36_864 },
        ];
        let saved = perfr_capture::CaptureBundle {
            target_pid: 7,
            events: vec![perfr_capture::EventRow { event, name: "game".to_string() }],
            cores: cores.clone(),
            ..Default::default()
        };
        // Through the file, as a save and an open go.
        let saved = perfr_capture::CaptureBundle::from_zip(&saved.to_zip().unwrap()).unwrap();
        // The service's own machine, from the capture before: more cores
        // than the file's, and of another kind.
        let own: Vec<CoreInfo> = (0..4).map(|cpu| CoreInfo { cpu, kind: core_kind::UNKNOWN, max_freq_khz: 3_000_000, l3_kb: 8_192 }).collect();
        service.set_cpu_cores(&own);
        open_bundle(&service, &store, &target, saved).unwrap();
        assert_eq!(service.cpu_cores(), cores);
        // A capture saved by a machine that told nothing has none.
        let plain = perfr_capture::CaptureBundle {
            target_pid: 7,
            events: vec![perfr_capture::EventRow { event, name: "game".to_string() }],
            ..Default::default()
        };
        open_bundle(&service, &store, &target, plain).unwrap();
        assert!(service.cpu_cores().is_empty());
    }

    #[test]
    fn opening_a_sliced_bundle_restores_the_events_that_begin_before_its_window() {
        let service = LiveService::new(ServerConfig { ring_buffer_bytes: 1 << 20, ..Default::default() }).unwrap();
        let store = Arc::new(SampleStore::new());
        let target = Arc::new(AtomicI32::new(0));
        let span = |start_ns: u64, end_ns: u64| LiveEvent {
            start_ns,
            duration_ns: end_ns - start_ns,
            tid: 8,
            pid: 7,
            kind: kind::API_SCOPE,
            depth: 0,
            extra: 0,
            _pad: 0,
            name_id: 1,
        };
        let row = |event| perfr_capture::EventRow { event, name: "frame".to_string() };
        let whole = perfr_capture::CaptureBundle {
            target_pid: 7,
            events: vec![
                row(span(5, 900)),   // spans the window
                row(span(10, 40)),
                row(span(50, 150)),  // straddles the left edge
                row(span(120, 130)), // inside
                row(span(190, 260)), // straddles the right edge
                row(span(300, 320)),
            ],
            ..Default::default()
        };
        let slice = whole.slice(100, 200);
        let stored: Vec<LiveEvent> = slice.events.iter().map(|r| r.event).collect();
        assert_eq!(stored, [span(5, 900), span(50, 150), span(120, 130), span(190, 260)]);

        open_bundle(&service, &store, &target, slice).unwrap();
        assert_eq!(service.ring().snapshot().1, stored, "what the file holds is what is shown");
        assert_eq!(service.dropped_before_start(), 0);
        // What was already running at the window's start is shown without
        // stretching the capture: it still ends where the events that begin
        // in the window do, not at 900.
        assert_eq!(service.live_end_ns(), 260);
        assert_eq!(service.cached_index().time_bounds(), Some((120, 260)));

        // The window's start is still the capture's start for a live push:
        // only the restore is exempt.
        assert_eq!(service.capture_start_ns(), 100);
        service.push_events(&[span(50, 150)]);
        assert_eq!(service.ring().snapshot().1, stored);
        assert_eq!(service.dropped_before_start(), 1);
    }

    /// What `drain_samples` needs around it, with nothing of the kernel in
    /// it: sampled threads whose rings the test fills, an unwinder that
    /// knows no module (so a frame is whatever the registers said), and a
    /// service and store to receive the result.
    #[cfg(target_os = "linux")]
    struct SampleRig {
        threads: Vec<SampledThread>,
        unwinder: Option<ProcessUnwinder>,
        symbolizer: Symbolizer,
        pc_ids: crate::report::FastMap<u64, u32>,
        names: FrameNames,
        store: Arc<SampleStore>,
        counters: SampleCounters,
        scratch: SampleScratch,
    }

    #[cfg(target_os = "linux")]
    impl SampleRig {
        const TARGET_PID: i32 = 4000;

        fn new(tids: &[i32]) -> SampleRig {
            let service = LiveService::new(ServerConfig { ring_buffer_bytes: 1 << 20, ..Default::default() }).unwrap();
            let store = Arc::new(SampleStore::new());
            SampleRig {
                threads: tids
                    .iter()
                    .map(|tid| SampledThread {
                        tid: *tid,
                        sample: perfr_perf_ring::ring::synthetic(1 << 16).unwrap(),
                        task: None,
                        dead: false,
                    })
                    .collect(),
                unwinder: Some(ProcessUnwinder::from_maps_content(b"")),
                symbolizer: Symbolizer::empty(),
                pc_ids: Default::default(),
                names: FrameNames::new(service, store.clone()),
                store,
                counters: SampleCounters::default(),
                scratch: SampleScratch::new(),
            }
        }

        fn ring(&self, tid: i32) -> &perfr_perf_ring::RingBuffer {
            &self.threads.iter().find(|t| t.tid == tid).unwrap().sample
        }

        /// One pass of the sample drain, returning the events it pushed.
        fn drain(&mut self, horizon_ns: u64) -> Vec<LiveEvent> {
            self.drain_with(u64::MAX, horizon_ns)
        }

        /// One pass with a symbolizer that can name the samples taken up to
        /// `named_through_ns`: none while the first load runs (0), all once
        /// the symbols are current (`u64::MAX`).
        fn drain_with(&mut self, named_through_ns: u64, horizon_ns: u64) -> Vec<LiveEvent> {
            let mut batch = Vec::new();
            drain_samples(
                &mut self.threads,
                self.unwinder.as_mut(),
                &self.symbolizer,
                named_through_ns,
                &mut self.pc_ids,
                &mut self.names,
                &self.store,
                Self::TARGET_PID,
                1_000_000,
                SampleFlags::stack_sample(),
                &mut self.counters,
                &mut batch,
                horizon_ns,
                None,
                None,
                &mut self.scratch,
                None,
            );
            batch
        }
    }

    #[cfg(target_os = "linux")]
    fn perf_header(kind: u32, size: usize) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(size);
        bytes.extend_from_slice(&kind.to_le_bytes());
        bytes.extend_from_slice(&0u16.to_le_bytes());
        bytes.extend_from_slice(&(size as u16).to_le_bytes());
        bytes
    }

    /// The id block `sample_id_all` puts in every record.
    #[cfg(target_os = "linux")]
    fn sample_id(bytes: &mut Vec<u8>, tid: u32, time: u64, cpu: u32) {
        bytes.extend_from_slice(&(SampleRig::TARGET_PID as u32).to_le_bytes());
        bytes.extend_from_slice(&tid.to_le_bytes());
        bytes.extend_from_slice(&time.to_le_bytes());
        bytes.extend_from_slice(&7u64.to_le_bytes());
        bytes.extend_from_slice(&cpu.to_le_bytes());
        bytes.extend_from_slice(&0u32.to_le_bytes());
    }

    /// A stack sample as the kernel writes one for `attr::stack_sample`:
    /// every user register, then a stack area of which `stack` is in use.
    #[cfg(target_os = "linux")]
    fn stack_sample_record(tid: u32, time: u64, ip: u64, stack: &[u8]) -> Vec<u8> {
        stack_sample_record_with_area(tid, time, ip, stack, 256)
    }

    /// As `stack_sample_record`, with the size of the stack area the event
    /// was opened with.
    #[cfg(target_os = "linux")]
    fn stack_sample_record_with_area(tid: u32, time: u64, ip: u64, stack: &[u8], area_size: usize) -> Vec<u8> {
        let size = 8 + 32 + 8 + 8 * REGS_USER_ALL_COUNT + 8 + area_size + 8;
        let mut bytes = perf_header(record_type::SAMPLE, size);
        sample_id(&mut bytes, tid, time, 0);
        bytes.extend_from_slice(&2u64.to_le_bytes()); // PERF_SAMPLE_REGS_ABI_64
        let mut regs = [0u64; REGS_USER_ALL_COUNT];
        #[cfg(target_arch = "x86_64")]
        {
            regs[8] = ip;
            regs[7] = 0x7fff_0000_1000;
        }
        #[cfg(target_arch = "aarch64")]
        {
            regs[32] = ip;
            regs[31] = 0x7fff_0000_1000;
        }
        for reg in regs {
            bytes.extend_from_slice(&reg.to_le_bytes());
        }
        bytes.extend_from_slice(&(area_size as u64).to_le_bytes());
        let mut area = vec![0u8; area_size];
        area[..stack.len()].copy_from_slice(stack);
        bytes.extend_from_slice(&area);
        bytes.extend_from_slice(&(stack.len() as u64).to_le_bytes());
        assert_eq!(bytes.len(), size);
        bytes
    }

    /// `PERF_RECORD_LOST`: `count` records did not fit, noticed at `time`.
    #[cfg(target_os = "linux")]
    fn lost_record(tid: u32, time: u64, cpu: u32, count: u64) -> Vec<u8> {
        let mut bytes = perf_header(record_type::LOST, perfr_perf_records::Lost::SIZE);
        bytes.extend_from_slice(&7u64.to_le_bytes());
        bytes.extend_from_slice(&count.to_le_bytes());
        sample_id(&mut bytes, tid, time, cpu);
        bytes
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_open_file_limit_is_raised_to_what_a_capture_needs_and_never_lowered() {
        // The customary default: 1024 soft, far more allowed.
        assert_eq!(open_file_limit_to_ask_for(1024, 524_288), Some(CAPTURE_OPEN_FILES));
        // A hard limit of 2^30 is not a number to hand to child processes.
        assert_eq!(open_file_limit_to_ask_for(1024, 1 << 30), Some(CAPTURE_OPEN_FILES));
        // A hard limit below what is wanted is all there is to have.
        assert_eq!(open_file_limit_to_ask_for(1024, 4096), Some(4096));
        // Already enough, or already more: left alone.
        assert_eq!(open_file_limit_to_ask_for(CAPTURE_OPEN_FILES, 524_288), None);
        assert_eq!(open_file_limit_to_ask_for(524_288, 524_288), None);
        assert_eq!(open_file_limit_to_ask_for(4096, 4096), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn rings_that_did_not_open_are_counted_and_a_thread_that_exited_is_not_one() {
        let mut failures = RingOpenFailures::default();
        let emfile = std::io::Error::from_raw_os_error(libc::EMFILE);
        failures.note(format_args!("the sampling ring of thread 1"), &emfile);
        failures.note(format_args!("the sampling ring of thread 2"), &emfile);
        // Listed in /proc a moment ago, gone by the time its ring is opened.
        failures.note(format_args!("the sampling ring of thread 3"), &std::io::Error::from_raw_os_error(libc::ESRCH));
        assert_eq!(failures.failed, 2);
        assert_eq!(failures.causes_logged, [Some(libc::EMFILE)], "one line per cause, not per thread");
        // EPERM from mmap (the mlock budget) is another cause than EPERM
        // from perf_event_open (not allowed to trace at all).
        let refused = perfr_perf_ring::ring::RingMapRefused { size_kb: 4096, errno: libc::EPERM };
        failures.note(format_args!("the sampling ring of thread 4"), &std::io::Error::other(refused));
        failures.note(format_args!("the sampling ring of thread 5"), &std::io::Error::from_raw_os_error(libc::EPERM));
        assert_eq!(failures.failed, 4);
        assert_eq!(failures.causes_logged.len(), 3);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_sample_becomes_a_tick_and_its_frames() {
        let mut rig = SampleRig::new(&[4001]);
        assert!(rig.ring(4001).publish(&stack_sample_record(4001, 5_000, 0x401000, &[0u8; 64])));
        let batch = rig.drain(u64::MAX);
        let ticks: Vec<&LiveEvent> = batch.iter().filter(|e| e.kind == kind::SAMPLE).collect();
        assert_eq!(ticks.len(), 1);
        assert_eq!((ticks[0].start_ns, ticks[0].tid, ticks[0].pid), (5_000, 4001, 4000));
        assert!(batch.iter().any(|e| e.kind == kind::FUNCTION_CALL && e.name_id == ticks[0].name_id));
        assert_eq!(rig.counters.parsed, 1);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn samples_taken_while_the_symbols_load_leave_the_ring_at_once_and_are_named_later() {
        let mut rig = SampleRig::new(&[4001]);
        for i in 0..3 {
            assert!(rig.ring(4001).publish(&stack_sample_record(4001, 5_000 + i, 0x401000 + i, &[0u8; 64])));
        }
        // The symbols are not there yet. Nothing may be drawn -- a frame
        // named now would be named again, differently, after the load --
        // but nothing may stay in the ring either: it holds 65 samples.
        let during = rig.drain_with(0, u64::MAX);
        assert!(during.iter().all(|e| e.kind != kind::SAMPLE && e.kind != kind::FUNCTION_CALL));
        assert_eq!(rig.ring(4001).fill_fraction(), 0.0, "the samples waited in the kernel's ring");
        assert_eq!(rig.scratch.unnamed.len(), 3);
        assert_eq!(rig.store.export_rows().0.len(), 0);

        // The load lands: they appear, at the times they were taken.
        let after = rig.drain_with(u64::MAX, u64::MAX);
        let mut ticks: Vec<u64> = after.iter().filter(|e| e.kind == kind::SAMPLE).map(|e| e.start_ns).collect();
        ticks.sort_unstable();
        assert_eq!(ticks, [5_000, 5_001, 5_002]);
        assert!(rig.scratch.unnamed.is_empty());
        assert_eq!(rig.store.export_rows().0.len(), 3);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn samples_taken_after_new_code_was_mapped_wait_for_the_symbols_that_know_it() {
        let mut rig = SampleRig::new(&[4001]);
        // A module was mapped at 6000 and a reload of the symbols is under
        // way; the symbolizer in hand read the maps before that.
        assert!(rig.ring(4001).publish(&stack_sample_record(4001, 5_000, 0x401000, &[0u8; 64])));
        assert!(rig.ring(4001).publish(&stack_sample_record(4001, 7_000, 0x7f00_0000_1000, &[0u8; 64])));
        let during = rig.drain_with(6_000, u64::MAX);
        let ticks = |batch: &[LiveEvent]| -> Vec<u64> {
            batch.iter().filter(|e| e.kind == kind::SAMPLE).map(|e| e.start_ns).collect()
        };
        assert_eq!(ticks(&during), [5_000], "a sample from before the mapping needs no newer symbols");
        assert_eq!(rig.scratch.unnamed.len(), 1);
        // The reload lands.
        assert_eq!(ticks(&rig.drain_with(u64::MAX, u64::MAX)), [7_000]);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_symbol_load_that_never_ends_does_not_hold_samples_without_bound() {
        let mut rig = SampleRig::new(&[4001]);
        rig.scratch.unnamed = (0..MAX_UNNAMED_SAMPLES as u64)
            .map(|i| UnnamedSample {
                time: 1_000 + i,
                tid: 4001,
                frames: Vec::new(),
                whole: false,
                python: perfr_pystack::Near::default(),
            })
            .collect();
        assert!(rig.ring(4001).publish(&stack_sample_record(4001, 900_000, 0x401000, &[0u8; 64])));
        let batch = rig.drain_with(0, u64::MAX);
        assert_eq!(rig.scratch.unnamed.len(), MAX_UNNAMED_SAMPLES);
        assert_eq!(batch.iter().filter(|e| e.kind == kind::SAMPLE).count(), 1, "named by address, not dropped");
        assert_eq!(rig.counters.named_early, 1);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_sample_inside_the_reorder_window_waits_for_the_horizon() {
        let mut rig = SampleRig::new(&[4001]);
        assert!(rig.ring(4001).publish(&stack_sample_record(4001, 5_000, 0x401000, &[0u8; 64])));
        assert!(rig.ring(4001).publish(&stack_sample_record(4001, 9_000, 0x401000, &[0u8; 64])));
        let first = rig.drain(6_000);
        assert_eq!(first.iter().filter(|e| e.kind == kind::SAMPLE).map(|e| e.start_ns).collect::<Vec<_>>(), [5_000]);
        assert_eq!(rig.scratch.held.len(), 1);
        let second = rig.drain(u64::MAX);
        assert_eq!(second.iter().filter(|e| e.kind == kind::SAMPLE).map(|e| e.start_ns).collect::<Vec<_>>(), [9_000]);
        assert!(rig.scratch.held.is_empty());
        assert_eq!(rig.scratch.pool.len(), 1, "the held stack's buffer goes back to the pool");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn an_exited_thread_is_let_go_only_after_its_last_samples_were_read() {
        let mut rig = SampleRig::new(&[4001, 4002]);
        assert!(rig.ring(4002).publish(&stack_sample_record(4002, 5_000, 0x401000, &[0u8; 64])));
        // The pass that reads the exit record marks the thread; what it
        // sampled since the previous pass is still in its ring.
        rig.threads[1].dead = true;
        let batch = rig.drain(u64::MAX);
        retire_dead_threads(&mut rig.threads);
        assert_eq!(batch.iter().filter(|e| e.kind == kind::SAMPLE && e.tid == 4002).count(), 1);
        assert_eq!(rig.threads.iter().map(|t| t.tid).collect::<Vec<_>>(), [4001]);
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    #[test]
    fn a_capture_counts_how_its_unwinds_ended() {
        let mut rig = SampleRig::new(&[4001]);
        // No module is loaded, so the unwinder follows frame pointers; the
        // samples' frame pointer is 0, which is the root at once.
        assert!(rig.ring(4001).publish(&stack_sample_record(4001, 5_000, 0x401000, &[0u8; 64])));
        // A stack linked by frame pointers that is six frames deeper than
        // a sample keeps.
        let depth = MAX_SAMPLE_FRAMES as u64 + 6;
        let mut deep = vec![0u8; depth as usize * 16];
        for frame in 0..depth {
            let at = (frame * 16) as usize;
            let caller = if frame + 1 < depth { 0x7fff_0000_1000 + (frame + 1) * 16 } else { 0 };
            deep[at..at + 8].copy_from_slice(&caller.to_le_bytes());
            deep[at + 8..at + 16].copy_from_slice(&(0x402000 + frame * 16).to_le_bytes());
        }
        let mut record = stack_sample_record_with_area(4001, 6_000, 0x401000, &deep, deep.len().next_multiple_of(1024));
        // rbp = the stack pointer the helper sets: the chain starts there.
        record[8 + 32 + 8 + 6 * 8..][..8].copy_from_slice(&0x7fff_0000_1000u64.to_le_bytes());
        assert!(rig.ring(4001).publish(&record));
        let batch = rig.drain(u64::MAX);
        // The walk goes further than a sample keeps, so it reached the root
        // of both; the deep one was trimmed to what a sample keeps.
        assert_eq!((rig.counters.unwound_whole, rig.counters.unwound_cut, rig.counters.unwind_failed), (2, 0, 0));
        assert_eq!(rig.counters.trimmed, 1);
        let deepest = batch.iter().filter(|e| e.kind == kind::FUNCTION_CALL && e.start_ns == 6_000).count();
        assert_eq!(deepest, MAX_SAMPLE_FRAMES);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn without_an_unwinder_a_sample_is_still_a_tick_naming_what_ran() {
        let mut rig = SampleRig::new(&[4001]);
        // The target's maps could not be read: the rings are open and
        // sampling, and there is nothing to unwind with.
        rig.unwinder = None;
        assert!(rig.ring(4001).publish(&stack_sample_record(4001, 5_000, 0x401000, &[0u8; 64])));
        let batch = rig.drain(u64::MAX);
        let ticks: Vec<&LiveEvent> = batch.iter().filter(|e| e.kind == kind::SAMPLE).collect();
        assert_eq!(ticks.len(), 1, "the sample was left in a ring nobody reads");
        assert_eq!((ticks[0].start_ns, ticks[0].tid), (5_000, 4001));
        assert_eq!(rig.ring(4001).fill_fraction(), 0.0);
        // One frame: the pc it was sampled at, and no callers.
        let rows = rig.store.export_rows().0;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].2.len(), 1);
        assert_eq!(rig.counters.not_unwound, 1);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn samples_the_kernel_dropped_are_marked_on_the_thread_that_lost_them() {
        let mut rig = SampleRig::new(&[4001, 4002]);
        assert!(rig.ring(4002).publish(&stack_sample_record(4002, 5_000, 0x401000, &[0u8; 64])));
        // The ring was full for a while; the kernel says so with the first
        // record it could write again.
        assert!(rig.ring(4002).publish(&lost_record(4002, 9_000, 3, 37)));
        assert!(rig.ring(4002).publish(&stack_sample_record(4002, 9_000, 0x401000, &[0u8; 64])));
        let batch = rig.drain(u64::MAX);
        let drops: Vec<&LiveEvent> = batch.iter().filter(|e| e.kind == kind::DROP).collect();
        assert_eq!(drops.len(), 1, "37 lost samples left no mark on the timeline");
        assert_eq!((drops[0].tid, drops[0].pid, drops[0].start_ns), (4002, 4000, 9_000));
        assert_eq!(drops[0].drop_count(), Some(37));
        assert_eq!(batch.iter().filter(|e| e.kind == kind::SAMPLE).count(), 2, "the samples around the gap are kept");
        assert_eq!(rig.counters.lost, 37);
        assert_eq!(rig.counters.parsed, 2, "a lost record is not a sample that failed to parse");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_gpu_helper_is_told_which_process_to_attribute_memory_to() {
        assert_eq!(gpu_helper_args(Some(100), 4321), ["--interval-ms", "100", "--pid", "4321"]);
        assert_eq!(gpu_helper_args(None, 4321), ["--pid", "4321"]);
        // A capture with no target names none, and the helper then reports
        // the process figure as unknown instead of as zero.
        assert_eq!(gpu_helper_args(Some(100), 0), ["--interval-ms", "100"]);
        assert!(gpu_helper_args(None, -1).is_empty());
    }

    #[test]
    fn unsupported_metrics_are_skipped_not_plotted_as_zero() {
        let event = WireEvent::GpuMetrics {
            timestamp_ns: 500,
            device_index: 0,
            gpu_utilization_percent: METRIC_UNKNOWN_U32,
            memory_utilization_percent: METRIC_UNKNOWN_U32,
            memory_used_bytes: METRIC_UNKNOWN_U64,
            memory_total_bytes: METRIC_UNKNOWN_U64,
            process_memory_used_bytes: METRIC_UNKNOWN_U64,
            temperature_celsius: METRIC_UNKNOWN_U32,
            power_milliwatts: METRIC_UNKNOWN_U32,
            sm_clock_mhz: METRIC_UNKNOWN_U32,
            memory_clock_mhz: METRIC_UNKNOWN_U32,
        };
        assert!(gpu_events(&event).is_empty(), "a gap, not a flat line at zero");
    }

    #[test]
    fn a_gpu_job_spans_submission_to_fence() {
        let event = WireEvent::GpuJob {
            pid: 10,
            tid: 2,
            context: 1,
            seqno: 7,
            depth: 1,
            amdgpu_cs_ioctl_time_ns: 1_000,
            amdgpu_sched_run_job_time_ns: 1_500,
            gpu_hardware_start_time_ns: 1_500,
            dma_fence_signaled_time_ns: 9_000,
            timeline: b"gfx".to_vec(),
        };
        let events = gpu_events(&event);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].start_ns, 1_000);
        assert_eq!(events[0].duration_ns, 8_000);
        assert_eq!(events[0].depth, 1);
        assert_eq!(events[0].name_id, gpu_lane::JOB);
    }

    #[test]
    fn a_slice_longer_than_its_end_timestamp_does_not_underflow() {
        let slice = SchedulingSlice {
            pid: 1,
            tid: 1,
            core: 0,
            duration_ns: 5_000,
            out_timestamp_ns: 100,
        };
        let [on_core, _] = scheduling_events(&slice);
        assert_eq!(on_core.start_ns, 0, "saturating, not wrapped");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn samples_that_wait_for_an_unwinder_are_held_up_to_a_limit_and_then_are_their_pc() {
        let mut rig = SampleRig::new(&[4001]);
        // A child whose unwinder is still being built: nothing can be
        // unwound, so nothing is let through the horizon.
        rig.unwinder = None;
        rig.scratch.held_limit = 2;
        for time in [1_000, 2_000, 3_000] {
            assert!(rig.ring(4001).publish(&stack_sample_record(4001, time, 0x401000, &[0u8; 64])));
        }
        let pushed = rig.drain(0);
        assert_eq!(rig.scratch.held.len(), 2);
        assert_eq!(pushed.iter().filter(|e| e.kind == kind::SAMPLE).map(|e| e.start_ns).collect::<Vec<_>>(), [3_000]);
        assert_eq!(rig.counters.not_unwound, 1, "the one past the limit has no callstack");
        // The unwinder arrives: the two that waited are unwound with it.
        rig.unwinder = Some(ProcessUnwinder::from_maps_content(b""));
        rig.scratch.held_limit = usize::MAX;
        let mut waited: Vec<u64> =
            rig.drain(u64::MAX).iter().filter(|e| e.kind == kind::SAMPLE).map(|e| e.start_ns).collect();
        waited.sort_unstable();
        assert_eq!(waited, [1_000, 2_000]);
        assert_eq!(rig.counters.not_unwound, 1);
        assert!(rig.scratch.held.is_empty());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_process_symbols_name_samples_up_to_the_code_they_have_not_seen() {
        let mut symbols = ProcessSymbols::new();
        assert_eq!(symbols.named_through_ns, 0, "nothing is named before the first load");
        // No worker to load them: named by address, not kept waiting.
        symbols.request(None, 1, 4000, None, 100);
        assert_eq!((symbols.named_through_ns, symbols.load_started_ns), (u64::MAX, None));

        let worker = AttachWorker::start().expect("a thread");
        let mut symbols = ProcessSymbols::new();
        symbols.request(Some(&worker), 1, 4000, Some(Arc::new(Vec::new())), 100);
        assert_eq!((symbols.named_through_ns, symbols.load_started_ns), (0, Some(100)));
        // Code mapped while the load runs, after it read the maps: the
        // load names what came before, and another is due.
        symbols.code_mapped(500);
        symbols.code_mapped(300);
        symbols.reload_if_stale(Some(&worker), 1, 4000);
        assert_eq!(symbols.load_started_ns, Some(100), "one load at a time");
        symbols.landed(Symbolizer::empty());
        assert_eq!((symbols.named_through_ns, symbols.load_started_ns), (300, None));
        symbols.reload_if_stale(Some(&worker), 1, 4000);
        assert!(symbols.load_started_ns.is_some() && symbols.stale_since_ns.is_none());
        symbols.landed(Symbolizer::empty());
        assert_eq!(symbols.named_through_ns, u64::MAX);
        // Code mapped before the load was asked for is code it has seen.
        symbols.code_mapped(700);
        symbols.request(Some(&worker), 1, 4000, None, 900);
        symbols.landed(Symbolizer::empty());
        assert_eq!(symbols.named_through_ns, 900);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_attach_worker_answers_each_process_by_its_serial_and_stops_with_the_capture() {
        let worker = AttachWorker::start().expect("a thread");
        let maps = Arc::new(std::fs::read("/proc/self/maps").unwrap());
        worker.jobs.send(AttachJob::Unwinder { serial: 7, maps: maps.clone() }).unwrap();
        worker.jobs.send(AttachJob::Symbols { serial: 8, pid: 0, maps: Some(Arc::new(Vec::new())) }).unwrap();
        let wait = std::time::Duration::from_secs(60);
        match worker.built.recv_timeout(wait) {
            Ok(Attached::Unwinder(7, unwinder)) => assert!(unwinder.modules_loaded() > 0),
            _ => panic!("the unwinder of serial 7 comes first"),
        }
        assert!(matches!(worker.built.recv_timeout(wait), Ok(Attached::Symbols(8, _))));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_child_is_adopted_with_its_threads_and_a_process_that_is_gone_is_not() {
        let mut child = std::process::Command::new("sleep").arg("60").spawn().unwrap();
        let pid = child.id() as i32;
        let mut opener = RingOpener::new(1_000_000);
        let worker = AttachWorker::start();
        let adopted = SampledProcess::adopt(1, pid, false, false, &mut opener, worker.as_ref(), 1_000_000, None);
        child.kill().unwrap();
        child.wait().unwrap();
        // Where the kernel lets nobody sample (perf_event_paranoid), there
        // is no ring and so no child; a target is kept all the same.
        if let Some(mut process) = adopted {
            assert!(process.sampled && !process.target && process.threads.len() == 1);
            assert!(process.unwinder_pending && process.unwinder.is_none(), "a child's unwinder is built off the loop");
            assert_eq!(process.horizon_ns(u64::MAX, 0), 0, "its samples wait for the unwinder");
            assert!(!process.settled());
            let built = worker.as_ref().unwrap().built.recv_timeout(std::time::Duration::from_secs(60)).unwrap();
            take_attached(std::slice::from_mut(&mut process), built);
            assert!(!process.unwinder_pending && process.unwinder.is_some());
            assert_eq!(process.scratch.held_limit, usize::MAX);
            assert_eq!(process.horizon_ns(5, 0), 5);
            process.exited = true;
            assert_eq!(process.horizon_ns(5, 0), u64::MAX, "nothing more is coming to wait for");
        } else {
            assert!(opener.sample_failures.failed > 0, "a live child with no ring is a ring the kernel refused");
        }
        // The same pid, now that nothing has it.
        assert!(SampledProcess::adopt(2, pid, false, false, &mut opener, worker.as_ref(), 1_000_000, None).is_none());
        let target = SampledProcess::adopt(3, pid, true, true, &mut opener, worker.as_ref(), 1_000_000, None).unwrap();
        assert!(target.target && !target.sampled && target.unwinder.is_none());
        assert_eq!(target.symbols.named_through_ns, u64::MAX, "no maps, so no symbols to wait for");
    }

    #[test]
    fn a_capture_request_is_read_field_by_field_with_an_older_viewers_defaults() {
        let request = |pid: i32| StartRequest {
            pid,
            also_pids: Vec::new(),
            sample_children: true,
            method: String::new(),
            function_ids: Vec::new(),
            show_all_processes: false,
            auto_profile: false,
            uprobe_duplicate_filter: true,
            max_hook_calls_per_s: None,
            machine_health: true,
            python_stacks: None,
            program_output: false,
            gpu_kernels: false,
        };
        // What the server sends: its typed body, as JSON.
        let full = perfr_live_server::http::StartBody {
            pid: 4242,
            pids: vec![4242, 17, 17, 99],
            sample_children: false,
            enable_api: true,
            context_switches: true,
            thread_states: true,
            sampling: true,
            samples_per_second: 1000.0,
            unwinding: "dwarf".into(),
            dynamic_instrumentation_method: "kernel_uprobes".into(),
            instrumented_functions: Vec::new(),
            show_all_processes: true,
            uprobe_duplicate_filter: false,
            max_hook_calls_per_s: Some(5),
            auto_profile: true,
            machine_health: false,
            python_stacks: Some(false),
            program_output: true,
            gpu_kernels: true,
        };
        assert_eq!(
            StartRequest::parse(&full.to_json()),
            StartRequest {
                also_pids: vec![17, 99],
                sample_children: false,
                method: "kernel_uprobes".into(),
                show_all_processes: true,
                auto_profile: true,
                uprobe_duplicate_filter: false,
                max_hook_calls_per_s: Some(5),
                machine_health: false,
                python_stacks: Some(false),
                program_output: true,
                gpu_kernels: true,
                ..request(4242)
            }
        );
        // The program's output is asked for or it is not recorded.
        assert!(StartRequest::parse(r#"{"pid":7,"program_output":true}"#).program_output);
        assert!(!StartRequest::parse(r#"{"pid":7,"program_output":"yes"}"#).program_output);
        assert!(StartRequest::parse(r#"{"pid":7,"gpu_kernels":true}"#).gpu_kernels);
        assert!(!StartRequest::parse(r#"{"pid":7}"#).gpu_kernels);
        // Python stacks are asked for outright, refused, or left to what
        // the target is.
        assert_eq!(StartRequest::parse(r#"{"pid":7,"python_stacks":true}"#).python_stacks, Some(true));
        assert_eq!(StartRequest::parse(r#"{"pid":7,"python_stacks":"yes"}"#).python_stacks, None);
        // Several processes: the first is the one the hooks are in, whether
        // `pid` says so or the list does, and none is named twice.
        let several = |body: &str| {
            let request = StartRequest::parse(body);
            (request.pid, request.also_pids)
        };
        assert_eq!(several(r#"{"pid":7,"pids":[9,7,11]}"#), (7, vec![9, 11]));
        assert_eq!(several(r#"{"pid":0,"pids":[9,7,9]}"#), (9, vec![7]));
        assert_eq!(several(r#"{"pids":[9]}"#), (9, vec![]));
        assert_eq!(several(r#"{"pid":7,"pids":[0,-4,"9",4294967296,8]}"#), (7, vec![8]));
        assert_eq!(several(r#"{"pid":7,"pids":9}"#), (7, vec![]));
        // What the status names from the moment the start is accepted:
        // the target first, each process once, and nothing without one.
        assert_eq!(capture_targets(7, &[9, 7, 9, -3, 0, 11]), [7, 9, 11]);
        assert_eq!(capture_targets(7, &[]), [7]);
        assert_eq!(capture_targets(0, &[9]), Vec::<u32>::new());
        assert_eq!(capture_targets(-1, &[9]), Vec::<u32>::new());
        assert!(!StartRequest::parse(r#"{"pid":7,"sample_children":false}"#).sample_children);
        assert!(StartRequest::parse(r#"{"pid":7,"sample_children":0}"#).sample_children);
        // What an older viewer sends, and what is not a request at all.
        assert_eq!(StartRequest::parse(r#"{"pid":7}"#), request(7));
        for not_a_request in ["not json at all", "", "[]", r#"{"pid":"7"}"#] {
            assert_eq!(StartRequest::parse(not_a_request), request(0), "{not_a_request}");
        }
        // A field of the wrong type is an absent field.
        assert_eq!(
            StartRequest::parse(
                r#"{"pid":-3,"show_all_processes":"yes","auto_profile":1,"uprobe_duplicate_filter":null,"machine_health":0,
                    "max_hook_calls_per_s":-1,"dynamic_instrumentation_method":7,"instrumented_functions":{"function_id":1}}"#
            ),
            request(-3)
        );
        // Hook ids: the entries that carry a numeric id, in order.
        assert_eq!(
            StartRequest::parse(
                r#"{"pid":7,"dynamic_instrumentation_method":"frida","max_hook_calls_per_s":0,"instrumented_functions":
                    [{"function_id":18446744073709551615},{"function_id":"x"},{"name":"f"},{"function_id":12}]}"#
            ),
            StartRequest {
                method: "frida".into(),
                function_ids: vec![u64::MAX, 12],
                max_hook_calls_per_s: Some(0),
                ..request(7)
            }
        );
    }

    #[test]
    fn a_requests_own_call_limit_wins_over_the_setting() {
        let service = LiveService::new(ServerConfig { ring_buffer_bytes: 1 << 20, ..Default::default() }).unwrap();
        let setting = service.settings().effective_max_hook_calls_per_s();
        assert_eq!(StartRequest::parse(r#"{"pid":7}"#).max_hook_calls_per_s(&service), setting);
        assert_eq!(StartRequest::parse(r#"{"pid":7,"max_hook_calls_per_s":0}"#).max_hook_calls_per_s(&service), 0);
        assert_eq!(
            StartRequest::parse(r#"{"pid":7,"max_hook_calls_per_s":250000}"#).max_hook_calls_per_s(&service),
            250_000
        );
    }
}
