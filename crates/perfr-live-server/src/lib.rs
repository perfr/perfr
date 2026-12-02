// Copyright (c) 2026 The perfr Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! HTTP + WebSocket live viewer, served from the same process as the perfr service.

pub mod bench;
pub mod demo;
mod sharing;
pub mod http;
mod targets;
pub mod ingest;
pub mod peers;
pub mod settings;
mod stats;
pub use settings::Settings;

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

use perfr_live_event::{InternTable, LiveEvent, ScopePairer};
pub use perfr_live_protocol::{decode_frame, encode_event_batch_with, LiveFrame, WireFormat};
use perfr_live_protocol::{
    cpu_cores_frame_len, encode_frame, interned_string_frame_len, process_name_frame_len,
    thread_name_frame_len, track_order_frame_len,
    CAPTURE_FINISHED_FRAME_LEN, CAPTURE_STARTED_FRAME_LEN, HELLO_FRAME_LEN, STATUS_FRAME_LEN, VERSION,
};
use perfr_live_render::TrackIndex;
use perfr_live_ring::{Encoding, EventRing, RingStats, SharedRing};
use parking_lot::Mutex;
use tokio::sync::broadcast;

/// One selected time window for a sampling report: `(start_ns, end_ns, tid)`,
/// `tid` narrowing to a single thread when present. A report aggregates over a
/// slice of these -- the multi-select union.
pub type SampleRangeSpec = (u64, u64, Option<u32>);


pub const DEFAULT_HTTP_PORT: u16 = 44766;
/// The ring's budget by default: 500 MB of saved capture. See [`RingUnit`].
pub const DEFAULT_RING_BYTES: u64 = 500_000_000;

/// What a byte of [`ServerConfig::ring_buffer_bytes`] is.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RingUnit {
    /// A byte of the capture as [`LiveService::capture_stream`] writes it:
    /// the budget is the most a saved `.perfr.stream` weighs, its names
    /// included, and a capture that goes on past it keeps the newest events
    /// that fit. Events are dropped a batch of the stream at a time.
    #[default]
    Stream,
    /// [`perfr_live_event::LIVE_EVENT_SIZE`] bytes an event, dropped one at
    /// a time: a ring of an exact number of events, for a test or a tool
    /// that counts them.
    Events,
}

/// How the embedding service instruments this server's work -- one scope
/// per WebSocket send, one per event-batch encode -- without this crate
/// depending on the service's API crate (the two live in different Cargo
/// workspaces). The service installs `perfr_api::scope` and
/// `perfr_api::value` here at start-up; a server with nothing installed
/// measures nothing.
pub struct Instrument {
    /// Opens a scope; dropping the box closes it.
    pub scope: fn(&'static str) -> Box<dyn std::any::Any + Send>,
    /// One sample on a value lane.
    pub value: fn(&'static str, f64),
}

static INSTRUMENT: std::sync::OnceLock<Instrument> = std::sync::OnceLock::new();

/// Installs the instrumentation; a second call is ignored.
pub fn set_instrument(instrument: Instrument) {
    let _ = INSTRUMENT.set(instrument);
}

pub(crate) fn scope(name: &'static str) -> Option<Box<dyn std::any::Any + Send>> {
    INSTRUMENT.get().map(|i| (i.scope)(name))
}

pub(crate) fn value(name: &'static str, value: f64) {
    if let Some(i) = INSTRUMENT.get() {
        (i.value)(name, value);
    }
}

#[derive(Clone, Debug)]
pub struct ServerConfig {
    pub bind: SocketAddr,
    pub ring_buffer_bytes: u64,
    pub ring_unit: RingUnit,
    pub spill_path: Option<PathBuf>,
    /// How event batches go out on the WebSocket. `--wire raw|packed|deflate`
    /// / `PERFR_LIVE_WIRE`; packed by default.
    pub wire: WireFormat,
    /// Let every account on this machine call the API, not only the user
    /// who started the service (and root). Off unless asked for
    /// (`--any-local-user`): the API has no authentication, and acts with
    /// the service's rights for whoever calls it.
    pub any_local_user: bool,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            // This machine only. Nothing behind the port is authenticated,
            // so every interface is something a caller asks for by name,
            // never what leaving the field out gets.
            bind: SocketAddr::from(([127, 0, 0, 1], DEFAULT_HTTP_PORT)),
            ring_buffer_bytes: DEFAULT_RING_BYTES,
            ring_unit: RingUnit::default(),
            spill_path: None,
            wire: WireFormat::default(),
            any_local_user: false,
        }
    }
}

/// The kind and size of a decoded frame, for tools that only count.
pub enum LiveFrameRef {
    EventBatch(usize),
    Other,
}

pub fn frame_len(frame: &LiveFrame) -> LiveFrameRef {
    match frame {
        LiveFrame::EventBatch { events } => LiveFrameRef::EventBatch(events.len()),
        _ => LiveFrameRef::Other,
    }
}

/// `PERFR_LIVE_WIRE`, or the default when unset or unknown.
pub fn env_wire() -> WireFormat {
    std::env::var("PERFR_LIVE_WIRE")
        .ok()
        .and_then(|v| WireFormat::parse(&v))
        .unwrap_or_default()
}

/// Optional hooks so PerfrService can list processes, load symbols, and
/// start/stop a capture without the WASM client talking gRPC or parsing ELF.
#[derive(Clone)]
pub struct ControlHooks {
    pub list_processes_json: std::sync::Arc<dyn Fn() -> Result<String, String> + Send + Sync>,
    pub start_capture: std::sync::Arc<dyn Fn(&str) -> Result<(), String> + Send + Sync>,
    pub stop_capture: std::sync::Arc<dyn Fn() -> Result<(), String> + Send + Sync>,
    pub load_symbols: std::sync::Arc<dyn Fn(u32) -> Result<(), String> + Send + Sync>,
    pub symbols_status_json: std::sync::Arc<dyn Fn(u32) -> Result<String, String> + Send + Sync>,
    pub search_functions_json:
        std::sync::Arc<dyn Fn(u32, &str, u32) -> Result<String, String> + Send + Sync>,
    /// Exact portable preset keys, resolved against the entire symbol index.
    pub resolve_functions_json: std::sync::Arc<dyn Fn(u32, &str) -> Result<String, String> + Send + Sync>,
    /// The code views: a function of a process disassembled with its
    /// source lines, a source file a disassembly named, and an example
    /// disassembly of the service's own binary.
    pub disassemble_json: std::sync::Arc<dyn Fn(u32, u64) -> Result<String, String> + Send + Sync>,
    pub source_json: std::sync::Arc<dyn Fn(&str) -> Result<String, String> + Send + Sync>,
    pub example_disassembly_json: std::sync::Arc<dyn Fn() -> Result<String, String> + Send + Sync>,
}

/// What `POST /api/diff` is asked beside the capture in its body: the
/// query of the request. Everything left out is the comparison's default.
#[derive(Clone, Debug, Default, PartialEq, serde::Deserialize)]
#[serde(default)]
pub struct DiffRequest {
    /// What the capture in the body is called in the answer: its file name.
    pub name: String,
    /// What time is counted against: `sample`, `second`, `capture` or the
    /// name of a scope or frame series.
    pub per: String,
    /// Of the intervals, as a fraction.
    pub confidence: Option<f64>,
    /// The change a verdict needs, in percent.
    pub threshold: Option<f64>,
    /// The share of a capture a row needs to be tested, in percent.
    pub min_share: Option<f64>,
    /// Which side the service's own capture is: `new` (the default: the
    /// body is what it is judged against) or `base`.
    pub current: String,
}

pub struct LiveService {
    pub config: Mutex<ServerConfig>,
    pub ring: Mutex<SharedRing>,
    pub pairer: Mutex<ScopePairer>,
    pub intern: Mutex<InternTable>,
    live_tx: broadcast::Sender<Vec<u8>>,
    /// Orders every change a viewer is told about against the moment a
    /// viewer joins. A change is two steps, the state (ring, names, capture
    /// marks) and then the frame that tells the viewers; whoever makes one
    /// holds this for reading across both. A joining viewer takes it for
    /// writing while it subscribes and copies the state
    /// (`subscribe_with_snapshot`), so each change is either wholly in its
    /// copy or wholly in the frames it receives afterwards, never in both
    /// and never in neither. Taken before the ring, intern and name locks,
    /// and never twice by one thread.
    feed: parking_lot::RwLock<()>,
    pub capturing: AtomicBool,
    /// The capture in progress is a stored one being read back
    /// (`restore_events`), not a live one: see `is_live_capture`.
    restoring: AtomicBool,
    pub demo: AtomicBool,
    /// The benchmark producer's knobs and counters (`bench.rs`).
    pub bench: bench::BenchState,
    pub hooks: Mutex<Option<ControlHooks>>,
    /// One line about dynamic instrumentation for the capture in progress:
    /// how many functions were armed, or why none were. The viewer shows it
    /// under the hook picker, because a hook that was ticked but never armed
    /// is otherwise indistinguishable from a function that simply never ran.
    pub instrumentation_status: Mutex<String>,
    /// A JSON summary of a target crash blamed on a hook, empty when none.
    pub hook_crash: Mutex<String>,
    /// Auto-profiling on: the capture loop hooks and unhooks functions on
    /// its own from the samples (`/api/auto_profile`, or `auto_profile` in
    /// the start body). Off leaves the hook set as it stands.
    pub auto_profile: AtomicBool,
    /// What auto-profiling is doing, as JSON for `/api/status`; null until
    /// it first runs.
    pub auto_profile_status: Mutex<serde_json::Value>,
    /// User settings kept on disk (`settings.rs`); the source of truth for
    /// choices made in the viewer, whichever browser made them.
    pub settings: Mutex<Settings>,
    /// Held across a save and the swap that follows (`update_settings`).
    settings_save: Mutex<()>,
    /// Optional: aggregates sampled callstacks over a time range into a
    /// sampling report. Set separately from `ControlHooks` so a service that
    /// does not sample (or predates this) needs no change.
    #[allow(clippy::type_complexity)]
    pub sampling_report:
        Mutex<Option<std::sync::Arc<dyn Fn(&[SampleRangeSpec]) -> Result<String, String> + Send + Sync>>>,
    /// Optional: the same samples as a call tree, top-down or bottom-up.
    /// Separate from `sampling_report` because it takes a mode.
    #[allow(clippy::type_complexity)]
    pub sampling_tree:
        Mutex<Option<std::sync::Arc<dyn Fn(&[SampleRangeSpec], &str) -> Result<String, String> + Send + Sync>>>,
    /// Optional: the report and tree over every sample inside any instance of
    /// one scope (by name id). Set by the service, which has the ring.
    #[allow(clippy::type_complexity)]
    pub sampling_report_scope:
        Mutex<Option<std::sync::Arc<dyn Fn(u32) -> Result<String, String> + Send + Sync>>>,
    #[allow(clippy::type_complexity)]
    pub sampling_tree_scope:
        Mutex<Option<std::sync::Arc<dyn Fn(u32, &str) -> Result<String, String> + Send + Sync>>>,
    /// Optional: the hottest distinct call stacks, paged. Separate from the
    /// tree because a tree is the whole shape and an agent wants a short list.
    #[allow(clippy::type_complexity)]
    pub sampling_callstacks: Mutex<
        Option<std::sync::Arc<dyn Fn(&[SampleRangeSpec], u32, u32) -> Result<String, String> + Send + Sync>>,
    >,
    /// Optional: the modules of the selected process and their symbol counts.
    #[allow(clippy::type_complexity)]
    pub modules_json:
        Mutex<Option<std::sync::Arc<dyn Fn(u32) -> Result<String, String> + Send + Sync>>>,
    /// Optional: the whole capture serialized for download, in the named
    /// format (`"ipc"` for an Arrow IPC file, `"parquet"` for Parquet). Set by
    /// the service, which owns the encoder (and its arrow dependency) so this
    /// crate need not.
    /// The second argument is a time window: `Some((t0, t1))` asks for the
    /// slice of the capture inside it, `None` for the whole capture.
    #[allow(clippy::type_complexity)]
    pub capture_export: Mutex<
        Option<std::sync::Arc<dyn Fn(&str, Option<(u64, u64)>) -> Result<Vec<u8>, String> + Send + Sync>>,
    >,
    /// The archive and browser stream encoded from one snapshot.
    #[allow(clippy::type_complexity)]
    pub capture_share_export: Mutex<Option<Arc<dyn Fn(Option<(u64, u64)>) -> Result<(Vec<u8>, Vec<u8>), String> + Send + Sync>>>,
    /// Optional: opens a self-contained capture (`.perfr.zip` bytes) as the
    /// current capture, replacing what the ring holds. Returns a short JSON
    /// summary. Set by the service, which owns the decoder.
    #[allow(clippy::type_complexity)]
    pub capture_import:
        Mutex<Option<std::sync::Arc<dyn Fn(Vec<u8>) -> Result<String, String> + Send + Sync>>>,
    /// The import and open hooks read a `perf.data` too; see
    /// [`Self::set_opens_perf_data`].
    opens_perf_data: AtomicBool,
    /// Optional: a scope opened, closed or stamped by an agent over HTTP
    /// (`POST /api/scope`), on a named track. The service owns the clock
    /// and the ring, so it handles it. See [`AgentScope`].
    #[allow(clippy::type_complexity)]
    pub agent_scope:
        Mutex<Option<std::sync::Arc<dyn Fn(AgentScope) -> Result<String, String> + Send + Sync>>>,
    /// Optional: where lines the browser viewer sends to `POST /api/log`
    /// go. The service owns the log file, so it installs this; without it
    /// the route prints the viewer's warnings and errors to stderr.
    #[allow(clippy::type_complexity)]
    pub viewer_log: Mutex<Option<std::sync::Arc<dyn Fn(ViewerLogBatch) + Send + Sync>>>,
    /// What is left of the allowance for lines from `POST /api/log`.
    pub(crate) viewer_log_budget: Mutex<http::ViewerLogBudget>,
    /// The service's log file, for `/api/status`; empty when it has none.
    pub log_path: Mutex<Option<String>>,
    /// Optional: what the service does before the ring is emptied by
    /// `/api/capture/clear` -- refuse while capturing, drop its sample
    /// store. The ring, names and viewers are the server's own business.
    #[allow(clippy::type_complexity)]
    pub capture_clear: Mutex<Option<std::sync::Arc<dyn Fn() -> Result<(), String> + Send + Sync>>>,
    /// Optional: compares a capture given as `.perfr.zip` bytes with the
    /// one the service holds, and answers with the comparison as JSON. Set
    /// by the service, which owns the decoder and the statistics.
    #[allow(clippy::type_complexity)]
    pub capture_diff:
        Mutex<Option<std::sync::Arc<dyn Fn(Vec<u8>, &DiffRequest) -> Result<String, String> + Send + Sync>>>,
    /// Optional: opens a bundle from a path on the service's machine,
    /// whole or cut to a window by the file's own row-group statistics.
    #[allow(clippy::type_complexity)]
    pub capture_open:
        Mutex<Option<std::sync::Arc<dyn Fn(&str, Option<(u64, u64)>) -> Result<String, String> + Send + Sync>>>,
    /// Thread and process names the producer told us, replayed to every
    /// subscriber after the intern table so a reopened capture labels its
    /// tracks without the process being alive.
    names: Mutex<CaptureNames>,
    /// What the thread and process names weigh as frames of a saved
    /// capture, kept as they change so that nobody walks them to know.
    names_bytes: AtomicU64,
    demo_stop: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
    /// Incremented on non-self `push_events` (demo / capture). Timeline cache key.
    data_gen: AtomicU64,
    /// Capture/demo clock, ignoring self-profile events on the ring.
    live_end_ns: AtomicU64,
    /// When the current capture began on the capture clock, 0 until the
    /// capture loop says. Every event pushed while it is set must start at
    /// or after it; the ones that do not are dropped and counted, so a
    /// scope drained from an app's ring that was open before Record, or an
    /// agent's back-dated timestamp, cannot put anything left of the start.
    capture_start_ns: AtomicU64,
    /// How many captures have marked a start with a clock: see
    /// `mark_capture_requested`.
    capture_starts: AtomicU64,
    dropped_before_start: AtomicU64,
    /// The pid the running (or last) capture targets; 0 when none.
    capture_pid: AtomicU64,
    /// Every process the capture was started on, `capture_pid` first.
    capture_targets: Mutex<Vec<u32>>,
    index_cache: Mutex<Option<CachedIndex>>,
    pub(crate) timeline_cache: Mutex<Option<CachedTimeline>>,
    /// The machines linked to this service (`peers.rs`): empty on a
    /// service that is nobody's hub.
    pub peers: peers::Peers,
    /// The capture clock, when the service behind this server has one
    /// (CLOCK_MONOTONIC on Unix, QueryPerformanceCounter on Windows). The
    /// clock probes between machines read it on both ends.
    clock: Mutex<Option<Arc<dyn Fn() -> u64 + Send + Sync>>>,
    /// This machine's name, as other machines' viewers label its rows.
    machine_name: Mutex<String>,
}

struct CachedIndex {
    data_gen: u64,
    index: Arc<TrackIndex>,
    /// What the index was built from, so that it can be grown rather than
    /// rebuilt: the ring (by identity; a replaced ring starts its numbers
    /// over), the ring's oldest event then, the position read up to, and
    /// the extent floor it was given.
    ring: std::sync::Weak<EventRing>,
    tail: u64,
    cursor: u64,
    floor: u64,
}

pub(crate) struct CachedTimeline {
    pub t0: u64,
    pub t1: u64,
    pub width: u32,
    pub data_gen: u64,
    pub lod: &'static str,
    pub height: u32,
    pub lane_count: u32,
    pub instance_count: u32,
    pub instances: Vec<crate::http::InstanceJson>,
}

/// One request on the agent scope interface: what to do on which track.
/// Tracks are named by the caller ("agent", "ci", a tool's name) and each
/// is one thread of the agents process in the viewer. A missing timestamp
/// means "now" on the service's clock.
#[derive(Clone, Debug, PartialEq)]
pub struct AgentScope {
    pub track: String,
    pub action: AgentAction,
    pub timestamp_ns: Option<u64>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum AgentAction {
    /// Opens a scope; nests under the track's open scopes.
    Start { name: String },
    /// Closes the track's innermost open scope.
    Stop,
    /// A zero-length mark.
    Instant { name: String },
    /// A point on a value lane of that name.
    Value { name: String, value: f64 },
}

/// Log lines from one browser viewer page, as `POST /api/log` receives
/// them. The viewer batches what it logged (its console lines) and sends
/// them every so often, so the service's log file holds both ends of a
/// session. `page` is a short id the page picks for itself, telling two
/// open tabs apart.
#[derive(Clone, Debug, Default, PartialEq, serde::Deserialize)]
pub struct ViewerLogBatch {
    #[serde(default)]
    pub page: String,
    #[serde(default)]
    pub lines: Vec<ViewerLogLine>,
}

#[derive(Clone, Debug, Default, PartialEq, serde::Deserialize)]
pub struct ViewerLogLine {
    /// The viewer's wall clock (`Date.now()`), milliseconds since the epoch.
    #[serde(default)]
    pub t_ms: u64,
    /// `error`, `warn`, `info`, `debug` or `trace`.
    #[serde(default)]
    pub level: String,
    /// The Rust module (or JS file) the line came from.
    #[serde(default)]
    pub target: String,
    #[serde(default)]
    pub message: String,
}

/// The state a viewer starts from (`LiveService::subscribe_with_snapshot`).
pub struct ViewerSnapshot {
    /// Hello, every interned string and name, the status: encoded frames,
    /// joined into messages (`join_frames`).
    pub head: Vec<Vec<u8>>,
    /// The ring, oldest first. Not encoded: a ring is hundreds of megabytes,
    /// and encoding all of it up front held a second copy for as long as a
    /// slow viewer took to read the first.
    events: Vec<LiveEvent>,
    wire: WireFormat,
}

impl ViewerSnapshot {
    pub fn event_count(&self) -> usize {
        self.events.len()
    }

    /// The events as batch frames, each encoded when it is asked for, in
    /// chunks that keep one WebSocket message reasonable.
    pub fn event_frames(&self) -> impl Iterator<Item = Vec<u8>> + '_ {
        self.events.chunks(SNAPSHOT_BATCH_EVENTS).map(|chunk| encode_event_batch_with(chunk, self.wire))
    }
}

/// Events per batch frame of a snapshot. The ring counts its bytes in
/// chunks of the same size, and drops whole ones, so the batches of a saved
/// capture are the chunks it measured.
const SNAPSHOT_BATCH_EVENTS: usize = 2048;

/// The ring a configuration asks for.
fn make_ring(config: &ServerConfig) -> Result<EventRing, String> {
    let spill = config.spill_path.as_deref();
    match config.ring_unit {
        RingUnit::Events => EventRing::with_bytes(config.ring_buffer_bytes, spill),
        RingUnit::Stream => {
            let wire = config.wire;
            let encoding = Encoding {
                chunk_events: SNAPSHOT_BATCH_EVENTS,
                size: Arc::new(move |events| encode_event_batch_with(events, wire).len()),
            };
            EventRing::with_encoded_bytes(config.ring_buffer_bytes, encoding, spill)
        }
    }
    .map_err(|e| e.to_string())
}

/// About how large a message of joined frames is made.
const JOINED_MESSAGE_BYTES: usize = 64 << 10;

/// Frames joined back to back into messages of about 64 KiB, in order. A
/// frame says its own length, so a reader takes a message of several the
/// way it takes a stream file. Sent one per message, the names of a
/// sampled capture were tens of thousands of sends for each viewer that
/// connected or was started over.
pub fn join_frames(frames: Vec<Vec<u8>>) -> Vec<Vec<u8>> {
    let mut messages: Vec<Vec<u8>> = Vec::new();
    for frame in frames {
        match messages.last_mut() {
            Some(last) if last.len() + frame.len() <= JOINED_MESSAGE_BYTES => last.extend_from_slice(&frame),
            _ => messages.push(frame),
        }
    }
    messages
}

/// Thread and process names of the current capture.
#[derive(Default)]
struct CaptureNames {
    threads: std::collections::HashMap<(u32, u32), String>,
    processes: std::collections::HashMap<u32, String>,
    /// The order the capture's tracks were last seen in, as the viewer
    /// wrote it; empty when no viewer has said. The service only keeps it.
    track_order: String,
    /// What each core of the captured machine is, in the order of their
    /// numbers; empty when the capture's source did not say.
    cores: Vec<perfr_live_event::CoreInfo>,
    /// One entry per machine of the capture. Empty when none was read.
    topology: Vec<perfr_live_event::CpuTopology>,
}

impl LiveService {
    pub fn new(config: ServerConfig) -> Result<Arc<Self>, String> {
        let ring = make_ring(&config)?;
        // Frames a viewer may fall behind by before it is told it lagged.
        // A capture's drain pass is one batch every few milliseconds plus a
        // frame per new name, so 256 was under a second of slack -- and
        // the moment symbols landed and thousands of frame names went out
        // at once, every viewer lagged.
        let (live_tx, _) = broadcast::channel(2048);
        let svc = Arc::new(Self {
            config: Mutex::new(config),
            ring: Mutex::new(Arc::new(ring)),
            pairer: Mutex::new(ScopePairer::default()),
            intern: Mutex::new(InternTable::default()),
            live_tx,
            feed: parking_lot::RwLock::new(()),
            capturing: AtomicBool::new(false),
            restoring: AtomicBool::new(false),
            demo: AtomicBool::new(false),
            bench: bench::BenchState::default(),
            hooks: Mutex::new(None),
            instrumentation_status: Mutex::new(String::new()),
            hook_crash: Mutex::new(String::new()),
            auto_profile: AtomicBool::new(false),
            auto_profile_status: Mutex::new(serde_json::Value::Null),
            settings: Mutex::new(Settings::load()),
            settings_save: Mutex::new(()),
            sampling_report: Mutex::new(None),
            sampling_tree: Mutex::new(None),
            sampling_report_scope: Mutex::new(None),
            sampling_tree_scope: Mutex::new(None),
            sampling_callstacks: Mutex::new(None),
            modules_json: Mutex::new(None),
            capture_export: Mutex::new(None),
            capture_share_export: Mutex::new(None),
            capture_import: Mutex::new(None),
            opens_perf_data: AtomicBool::new(false),
            capture_open: Mutex::new(None),
            capture_diff: Mutex::new(None),
            capture_clear: Mutex::new(None),
            agent_scope: Mutex::new(None),
            viewer_log: Mutex::new(None),
            viewer_log_budget: Mutex::new(http::ViewerLogBudget::new(std::time::Instant::now())),
            log_path: Mutex::new(None),
            names: Mutex::new(CaptureNames::default()),
            names_bytes: AtomicU64::new(0),
            demo_stop: Mutex::new(None),
            data_gen: AtomicU64::new(0),
            live_end_ns: AtomicU64::new(0),
            capture_start_ns: AtomicU64::new(0),
            capture_starts: AtomicU64::new(0),
            dropped_before_start: AtomicU64::new(0),
            capture_pid: AtomicU64::new(0),
            capture_targets: Mutex::new(Vec::new()),
            index_cache: Mutex::new(None),
            timeline_cache: Mutex::new(None),
            peers: peers::Peers::default(),
            clock: Mutex::new(None),
            machine_name: Mutex::new(default_machine_name()),
        });
        svc.reserve_stream_overhead();
        Ok(svc)
    }

    /// Installs the capture clock. Without one, `now_ns` is the server's
    /// own monotonic reading (`ingest::now_monotonic_ns`).
    pub fn set_clock(&self, clock: Arc<dyn Fn() -> u64 + Send + Sync>) {
        *self.clock.lock() = Some(clock);
    }

    /// Now, on the capture clock.
    pub fn now_ns(&self) -> u64 {
        let clock = self.clock.lock().clone();
        match clock {
            Some(clock) => clock(),
            None => ingest::now_monotonic_ns(),
        }
    }

    pub fn set_machine_name(&self, name: impl Into<String>) {
        let name = name.into();
        if !name.trim().is_empty() {
            *self.machine_name.lock() = name;
        }
    }

    pub fn machine_name(&self) -> String {
        self.machine_name.lock().clone()
    }

    pub fn set_instrumentation_status(&self, status: impl Into<String>) {
        *self.instrumentation_status.lock() = status.into();
    }

    pub fn instrumentation_status(&self) -> String {
        self.instrumentation_status.lock().clone()
    }

    /// A JSON summary of a target crash blamed on dynamic instrumentation
    /// (the culprit hook and where it faulted), empty when none. The service
    /// sets it; `/api/status` carries it; the viewer shows a banner and marks
    /// the function. Not cleared on its own -- it survives the capture that
    /// produced it so the operator sees what happened.
    pub fn set_hook_crash(&self, summary: impl Into<String>) {
        *self.hook_crash.lock() = summary.into();
    }

    pub fn hook_crash(&self) -> String {
        self.hook_crash.lock().clone()
    }

    pub fn auto_profile(&self) -> bool {
        self.auto_profile.load(std::sync::atomic::Ordering::Relaxed)
    }

    pub fn set_auto_profile(&self, on: bool) {
        self.auto_profile.store(on, std::sync::atomic::Ordering::Relaxed);
    }

    pub fn set_auto_profile_status(&self, status: serde_json::Value) {
        *self.auto_profile_status.lock() = status;
    }

    pub fn auto_profile_status(&self) -> serde_json::Value {
        self.auto_profile_status.lock().clone()
    }

    pub fn settings(&self) -> Settings {
        self.settings.lock().clone()
    }

    /// Replaces the settings and writes them to disk; the in-memory copy
    /// changes only when the write succeeded, so what a client reads back
    /// is what will survive a restart.
    pub fn update_settings(&self, new: Settings) -> Result<Settings, String> {
        // One update at a time, from the write to the swap: of two that
        // overlap, the one saved last is also the one kept in memory. Not
        // under the settings lock itself, which the capture loop reads on
        // its way and must not wait on a disk for.
        let _saving = self.settings_save.lock();
        new.save()?;
        *self.settings.lock() = new.clone();
        Ok(new)
    }

    #[allow(clippy::type_complexity)]
    pub fn set_sampling_tree(
        &self,
        tree: std::sync::Arc<dyn Fn(&[SampleRangeSpec], &str) -> Result<String, String> + Send + Sync>,
    ) {
        *self.sampling_tree.lock() = Some(tree);
    }

    /// Installs `GET /api/sampling/callstacks`. `offset` and `limit` page the
    /// hottest distinct stacks.
    #[allow(clippy::type_complexity)]
    pub fn set_sampling_callstacks(
        &self,
        stacks: std::sync::Arc<dyn Fn(&[SampleRangeSpec], u32, u32) -> Result<String, String> + Send + Sync>,
    ) {
        *self.sampling_callstacks.lock() = Some(stacks);
    }

    #[allow(clippy::type_complexity)]
    pub fn set_modules_json(
        &self,
        modules: std::sync::Arc<dyn Fn(u32) -> Result<String, String> + Send + Sync>,
    ) {
        *self.modules_json.lock() = Some(modules);
    }

    pub fn set_capture_export(
        &self,
        export: std::sync::Arc<
            dyn Fn(&str, Option<(u64, u64)>) -> Result<Vec<u8>, String> + Send + Sync,
        >,
    ) {
        *self.capture_export.lock() = Some(export);
    }

    pub fn set_agent_scope(&self, hook: std::sync::Arc<dyn Fn(AgentScope) -> Result<String, String> + Send + Sync>) {
        *self.agent_scope.lock() = Some(hook);
    }

    pub fn set_capture_clear(&self, clear: std::sync::Arc<dyn Fn() -> Result<(), String> + Send + Sync>) {
        *self.capture_clear.lock() = Some(clear);
    }

    /// Installs the sink for viewer log lines (`POST /api/log`).
    pub fn set_viewer_log(&self, sink: std::sync::Arc<dyn Fn(ViewerLogBatch) + Send + Sync>) {
        *self.viewer_log.lock() = Some(sink);
    }

    /// Names the service's log file in `/api/status`.
    pub fn set_log_path(&self, path: impl Into<String>) {
        *self.log_path.lock() = Some(path.into());
    }

    /// Empties the capture: ring and names gone, every viewer told to start
    /// from nothing (a capture that started and finished at once, with no
    /// clock), and the status pushed.
    pub fn clear_capture(&self) -> Result<(), String> {
        let _feed = self.feed.read();
        self.clear_ring()?;
        self.clear_names();
        self.capturing.store(false, Ordering::Relaxed);
        self.restoring.store(false, Ordering::Relaxed);
        self.capture_start_ns.store(0, Ordering::Relaxed);
        self.dropped_before_start.store(0, Ordering::Relaxed);
        self.capture_pid.store(0, Ordering::Relaxed);
        self.capture_targets.lock().clear();
        self.live_end_ns.store(0, Ordering::Relaxed);
        self.broadcast_frame(&LiveFrame::CaptureStarted { pid: 0, start_ns: 0 });
        self.broadcast_frame(&LiveFrame::CaptureFinished);
        self.broadcast_status();
        Ok(())
    }

    pub fn set_capture_open(
        &self,
        open: std::sync::Arc<dyn Fn(&str, Option<(u64, u64)>) -> Result<String, String> + Send + Sync>,
    ) {
        *self.capture_open.lock() = Some(open);
    }

    pub fn set_capture_diff(
        &self,
        diff: std::sync::Arc<dyn Fn(Vec<u8>, &DiffRequest) -> Result<String, String> + Send + Sync>,
    ) {
        *self.capture_diff.lock() = Some(diff);
    }

    pub fn set_capture_import(
        &self,
        import: std::sync::Arc<dyn Fn(Vec<u8>) -> Result<String, String> + Send + Sync>,
    ) {
        *self.capture_import.lock() = Some(import);
    }

    /// Says that the import and open hooks also take a Linux `perf.data`
    /// and name its frames from the files of this machine. A page sends
    /// one here rather than reading it itself, which it can only do
    /// without names.
    pub fn set_opens_perf_data(&self, opens: bool) {
        self.opens_perf_data.store(opens, Ordering::Relaxed);
    }

    pub fn opens_perf_data(&self) -> bool {
        self.opens_perf_data.load(Ordering::Relaxed)
    }

    /// Names a thread for every viewer, now and for late subscribers.
    pub fn set_thread_name(&self, pid: u32, tid: u32, name: &str) {
        let _feed = self.feed.read();
        let was = self.names.lock().threads.insert((pid, tid), name.to_string());
        self.names_bytes.fetch_add(thread_name_frame_len(name.len()) as u64, Ordering::Relaxed);
        if let Some(was) = was {
            self.names_bytes.fetch_sub(thread_name_frame_len(was.len()) as u64, Ordering::Relaxed);
        }
        self.reserve_stream_overhead();
        self.broadcast_frame(&LiveFrame::ThreadName { pid, tid, name: name.to_string() });
    }

    /// Names a process for every viewer, now and for late subscribers.
    pub fn set_process_name(&self, pid: u32, name: &str) {
        let _feed = self.feed.read();
        let was = self.names.lock().processes.insert(pid, name.to_string());
        self.names_bytes.fetch_add(process_name_frame_len(name.len()) as u64, Ordering::Relaxed);
        if let Some(was) = was {
            self.names_bytes.fetch_sub(process_name_frame_len(was.len()) as u64, Ordering::Relaxed);
        }
        self.reserve_stream_overhead();
        self.broadcast_frame(&LiveFrame::ProcessName { pid, name: name.to_string() });
    }

    /// Keeps the order a viewer shows the capture's tracks in, so that every
    /// copy of the capture made from here on (a save, a share, the snapshot
    /// a page gets when it connects) opens the same way. Not broadcast: the
    /// viewer that said it has it, and another one open on the same capture
    /// keeps the arrangement its own user made. Empty forgets it.
    pub fn set_track_order(&self, text: &str) {
        let _feed = self.feed.read();
        let frame_len = |text: &str| if text.is_empty() { 0 } else { track_order_frame_len(text.len()) as u64 };
        let mut names = self.names.lock();
        if names.track_order == text {
            return;
        }
        self.names_bytes.fetch_add(frame_len(text), Ordering::Relaxed);
        self.names_bytes.fetch_sub(frame_len(&names.track_order), Ordering::Relaxed);
        names.track_order = text.to_string();
        drop(names);
        self.reserve_stream_overhead();
    }

    /// The order a capture came with when it was opened from a file: kept
    /// as [`Self::set_track_order`] keeps one, and sent to the viewers that
    /// are connected, which are being shown that capture now and have no
    /// arrangement of it of their own.
    pub fn restore_track_order(&self, text: &str) {
        self.set_track_order(text);
        if !text.is_empty() {
            let _feed = self.feed.read();
            self.broadcast_frame(&LiveFrame::TrackOrder { text: text.to_string() });
        }
    }

    /// The track order the capture carries; empty when it has none.
    pub fn track_order(&self) -> String {
        self.names.lock().track_order.clone()
    }

    /// Says what cores of the captured machine are, for every viewer, now
    /// and for late subscribers, and for every copy of the capture. Cores
    /// said before are kept, and one said again is replaced: the machines
    /// of a capture each tell of their own, on the lanes they draw as.
    pub fn set_cpu_cores(&self, cores: &[perfr_live_event::CoreInfo]) {
        let _feed = self.feed.read();
        let frame_len = |cores: &[perfr_live_event::CoreInfo]| if cores.is_empty() { 0 } else { cpu_cores_frame_len(cores.len()) as u64 };
        let mut names = self.names.lock();
        let mut merged = names.cores.clone();
        for core in cores {
            match merged.binary_search_by_key(&core.cpu, |c| c.cpu) {
                Ok(at) => merged[at] = *core,
                Err(at) => merged.insert(at, *core),
            }
        }
        if merged == names.cores {
            return;
        }
        self.names_bytes.fetch_add(frame_len(&merged), Ordering::Relaxed);
        self.names_bytes.fetch_sub(frame_len(&names.cores), Ordering::Relaxed);
        names.cores = merged;
        drop(names);
        self.reserve_stream_overhead();
        self.broadcast_frame(&LiveFrame::CpuCores { cores: cores.to_vec() });
    }

    /// What is known of the captured machine's cores, in the order of their
    /// numbers; empty when nothing.
    pub fn cpu_cores(&self) -> Vec<perfr_live_event::CoreInfo> {
        self.names.lock().cores.clone()
    }

    fn topology_bytes(topologies: &[perfr_live_event::CpuTopology]) -> u64 {
        topologies
            .iter()
            .map(|topology| encode_frame(&LiveFrame::CpuTopology { topology: Box::new(topology.clone()) }).len() as u64)
            .sum()
    }

    /// Replaces the capture's machines. An empty list clears them. For a
    /// capture that is opened, which says all of its machines at once; one
    /// that is being recorded adds each as it is known
    /// ([`Self::adopt_cpu_topology`]).
    pub fn set_cpu_topology(&self, topologies: &[perfr_live_event::CpuTopology]) {
        let topologies: Vec<_> = topologies.iter().filter(|t| !t.is_empty()).cloned().collect();
        let _feed = self.feed.read();
        let mut names = self.names.lock();
        if names.topology == topologies {
            return;
        }
        self.names_bytes.fetch_add(Self::topology_bytes(&topologies), Ordering::Relaxed);
        self.names_bytes.fetch_sub(Self::topology_bytes(&names.topology), Ordering::Relaxed);
        names.topology = topologies.clone();
        drop(names);
        self.reserve_stream_overhead();
        for topology in topologies {
            self.broadcast_frame(&LiveFrame::CpuTopology { topology: Box::new(topology) });
        }
    }

    /// Adds one machine to the capture's, in the place of what was said of
    /// the same machine before (`CpuTopology::same_machine`) and beside the
    /// others. A capture says its own machine this way after it starts, and
    /// a hub each remote's, its lanes already shifted: whichever is said
    /// first, both are kept. A viewer keeps its list by the same rule, so
    /// the one frame is all it is sent.
    pub fn adopt_cpu_topology(&self, topology: &perfr_live_event::CpuTopology) {
        if topology.is_empty() {
            return;
        }
        let _feed = self.feed.read();
        let mut names = self.names.lock();
        let mut next = names.topology.clone();
        perfr_live_event::topology::adopt_machine(&mut next, topology.clone());
        if next == names.topology {
            return;
        }
        self.names_bytes.fetch_add(Self::topology_bytes(&next), Ordering::Relaxed);
        self.names_bytes.fetch_sub(Self::topology_bytes(&names.topology), Ordering::Relaxed);
        names.topology = next;
        drop(names);
        self.reserve_stream_overhead();
        self.broadcast_frame(&LiveFrame::CpuTopology { topology: Box::new(topology.clone()) });
    }

    /// Which capture the service holds, for [`Self::amend_cpu_topology`]:
    /// read once the capture has marked its start.
    pub fn capture_token(&self) -> (u64, u64) {
        (self.capture_starts(), self.capture_start_ns())
    }

    /// What became known of a machine after its capture began, from a thread
    /// that had to wait for it: adopted when the service still holds the
    /// capture `token` was read in, and dropped when another has started, a
    /// file was opened or the capture was cleared since. The machine of one
    /// capture is not said into the next.
    pub fn amend_cpu_topology(&self, token: (u64, u64), topology: &perfr_live_event::CpuTopology) {
        if token.1 != 0 && self.capture_token() == token {
            self.adopt_cpu_topology(topology);
        }
    }

    /// The machines of the capture, in the order they were recorded.
    pub fn cpu_topology(&self) -> Vec<perfr_live_event::CpuTopology> {
        self.names.lock().topology.clone()
    }

    /// Forgets the names of the previous capture.
    pub fn clear_names(&self) {
        let mut names = self.names.lock();
        *names = CaptureNames::default();
        self.names_bytes.store(0, Ordering::Relaxed);
        drop(names);
        self.reserve_stream_overhead();
    }

    /// The names known so far: `((pid, tid), name)` threads and `(pid, name)`
    /// processes, sorted.
    pub fn capture_names(&self) -> (Vec<((u32, u32), String)>, Vec<(u32, String)>) {
        let names = self.names.lock();
        let mut threads: Vec<_> = names.threads.iter().map(|(k, v)| (*k, v.clone())).collect();
        threads.sort();
        let mut processes: Vec<_> = names.processes.iter().map(|(k, v)| (*k, v.clone())).collect();
        processes.sort();
        (threads, processes)
    }

    /// Empties the ring, keeping its size and spill path: what an import does
    /// before it fills it with the opened capture.
    pub fn clear_ring(&self) -> Result<(), String> {
        let (bytes, spill) = {
            let cfg = self.config.lock();
            (cfg.ring_buffer_bytes, cfg.spill_path.clone())
        };
        self.replace_ring(bytes, spill)
    }

    pub fn set_sampling_report_scope(
        &self,
        report: std::sync::Arc<dyn Fn(u32) -> Result<String, String> + Send + Sync>,
    ) {
        *self.sampling_report_scope.lock() = Some(report);
    }

    pub fn set_sampling_tree_scope(
        &self,
        tree: std::sync::Arc<dyn Fn(u32, &str) -> Result<String, String> + Send + Sync>,
    ) {
        *self.sampling_tree_scope.lock() = Some(tree);
    }

    pub fn set_sampling_report(
        &self,
        report: std::sync::Arc<dyn Fn(&[SampleRangeSpec]) -> Result<String, String> + Send + Sync>,
    ) {
        *self.sampling_report.lock() = Some(report);
    }

    pub fn set_hooks(&self, hooks: ControlHooks) {
        *self.hooks.lock() = Some(hooks);
    }

    pub fn has_hooks(&self) -> bool {
        self.hooks.lock().is_some()
    }

    pub fn ring(&self) -> SharedRing {
        self.ring.lock().clone()
    }

    pub fn stats(&self) -> RingStats {
        // Names can also be put in the table directly (it is public); this
        // is where the ring hears of those.
        self.reserve_stream_overhead();
        self.ring().stats()
    }

    /// What a saved capture holds besides its events, in bytes: the hello,
    /// the start, every interned string and name, the status and the
    /// closing frame. Counted, not encoded.
    pub fn stream_overhead_bytes(&self) -> u64 {
        let interned = {
            let intern = self.intern.lock();
            intern.len() as u64 * interned_string_frame_len(0) as u64 + intern.text_bytes()
        };
        (HELLO_FRAME_LEN + CAPTURE_STARTED_FRAME_LEN + STATUS_FRAME_LEN + CAPTURE_FINISHED_FRAME_LEN) as u64
            + interned
            + self.names_bytes.load(Ordering::Relaxed)
    }

    /// Takes the room of those frames out of the ring's budget, so that the
    /// budget bounds the whole saved capture and not its events alone.
    fn reserve_stream_overhead(&self) {
        let overhead = self.stream_overhead_bytes();
        self.ring().set_reserved(overhead);
    }

    /// How many bytes [`Self::capture_stream`] would return now for the
    /// whole capture, without building it: what the ring measured as it
    /// filled, plus the names. Exact for a ring counted in stream bytes
    /// ([`RingUnit::Stream`]); for one counted by the event, the events at
    /// their size in memory.
    pub fn stream_bytes(&self) -> u64 {
        self.stats().encoded_bytes + self.stream_overhead_bytes()
    }

    pub fn intern_string(&self, text: &str) -> u32 {
        let _feed = self.feed.read();
        let mut intern = self.intern.lock();
        let known = intern.len();
        let id = intern.intern(text);
        let new = intern.len() != known;
        drop(intern);
        if new {
            self.reserve_stream_overhead();
        }
        self.broadcast_frame(&LiveFrame::InternedString {
            id,
            text: text.to_string(),
        });
        id
    }

    pub fn intern_id(&self, id: u32, text: &str) {
        let _feed = self.feed.read();
        self.intern.lock().insert_id(id, text);
        self.reserve_stream_overhead();
        self.broadcast_frame(&LiveFrame::InternedString {
            id,
            text: text.to_string(),
        });
    }

    /// One event: a batch of one, with everything a batch does. On a path
    /// of its own this skipped the generation count and the live edge, so
    /// an agent's scope posted outside a capture reached the viewers and
    /// the ring but never the timeline index or the scope reports, which
    /// are cached by generation.
    pub fn push_event(&self, event: LiveEvent) {
        self.push_events(std::slice::from_ref(&event));
    }

    /// True for an event that starts before the current capture did.
    fn before_capture_start(&self, event: &LiveEvent) -> bool {
        let start = self.capture_start_ns.load(Ordering::Relaxed);
        start > 0 && event.start_ns < start
    }

    /// When the current capture began, 0 when unknown.
    pub fn capture_start_ns(&self) -> u64 {
        self.capture_start_ns.load(Ordering::Relaxed)
    }

    /// Events refused for starting before the capture, since it began.
    pub fn dropped_before_start(&self) -> u64 {
        self.dropped_before_start.load(Ordering::Relaxed)
    }

    /// Sends a batch to the live viewers, encoding straight from the slice.
    /// With nobody subscribed there is nothing to send, so nothing is encoded
    /// either -- a capture with no viewer attached should cost the ring push
    /// and no more.
    fn broadcast_events(&self, events: &[LiveEvent]) {
        if self.live_tx.receiver_count() == 0 {
            return;
        }
        // Encoding is its own scope: the packed and deflate formats cost
        // CPU here, the sends cost it in every viewer's ws task.
        let _encode = crate::scope("encode events");
        let _ = self.live_tx.send(encode_event_batch_with(events, self.wire()));
    }

    /// The batch format this server sends.
    pub fn wire(&self) -> WireFormat {
        self.config.lock().wire
    }

    /// Pushes a batch and returns how many of its events were kept: the
    /// rest started before the capture did, and were counted as dropped.
    pub fn push_events(&self, events: &[LiveEvent]) -> usize {
        if events.is_empty() {
            return 0;
        }
        let kept: Vec<LiveEvent>;
        let events = if events.iter().any(|e| self.before_capture_start(e)) {
            kept = events.iter().copied().filter(|e| !self.before_capture_start(e)).collect();
            self.dropped_before_start
                .fetch_add((events.len() - kept.len()) as u64, Ordering::Relaxed);
            if kept.is_empty() {
                return 0;
            }
            kept.as_slice()
        } else {
            events
        };
        self.admit_events(events);
        events.len()
    }

    /// Loads events read back from a stored capture. Nothing is refused for
    /// starting before the capture did: that guard keeps a previous
    /// session's backlog out of a live capture, while a stored one already
    /// holds exactly what belongs to it. A capture cut to a window keeps the
    /// events that overlap the window whole, and its start is the window's,
    /// so through `push_events` every scope already running at the left edge
    /// was dropped on reopening.
    pub fn restore_events(&self, events: &[LiveEvent]) {
        if !events.is_empty() {
            self.restoring.store(true, Ordering::Relaxed);
            self.admit_events(events);
        }
    }

    fn admit_events(&self, events: &[LiveEvent]) {
        let _feed = self.feed.read();
        self.ring().push_many(events);
        self.data_gen.fetch_add(1, Ordering::Relaxed);
        let mut end = 0u64;
        for e in events {
            // An event that was already running when the capture began (a
            // restored one: a push has none) does not say where it ends. One
            // that spans a capture cut to a window ends well after it.
            if !perfr_live_event::dev::is_self_pid(e.pid) && !self.before_capture_start(e) {
                end = end.max(e.end_ns());
            }
        }
        if end > 0 {
            self.note_live_end(end);
        }
        self.broadcast_events(events);
    }

    pub fn note_live_end(&self, end_ns: u64) {
        self.live_end_ns.fetch_max(end_ns, Ordering::Relaxed);
    }

    pub fn live_end_ns(&self) -> u64 {
        self.live_end_ns.load(Ordering::Relaxed)
    }

    pub fn data_gen(&self) -> u64 {
        self.data_gen.load(Ordering::Relaxed)
    }

    pub fn ingest_scope_start(
        &self,
        pid: u32,
        tid: u32,
        timestamp_ns: u64,
        color_rgba: u32,
        name_id: u32,
    ) {
        // A start from before the capture would pair with a stop inside it
        // into a scope straddling the start; it is not this capture's.
        let start = self.capture_start_ns.load(Ordering::Relaxed);
        if start > 0 && timestamp_ns < start {
            self.dropped_before_start.fetch_add(1, Ordering::Relaxed);
            return;
        }
        self.pairer
            .lock()
            .on_scope_start(pid, tid, timestamp_ns, color_rgba, name_id);
    }

    pub fn ingest_scope_stop(&self, pid: u32, tid: u32, timestamp_ns: u64) {
        if let Some(ev) = self.pairer.lock().on_scope_stop(pid, tid, timestamp_ns) {
            self.push_event(ev);
        }
    }

    /// A capture began. The HTTP handler calls this with `start_ns` 0 when
    /// the start request returns; the capture loop calls it with the real
    /// clock once it has one, and that is the value the guard on every
    /// push uses. A 0 never overwrites a real start -- and once the real
    /// one is in, a 0 is not even broadcast: the two race (the loop's
    /// thread is spawned before the request returns), and a viewer that got
    /// the real start and then a 0 threw away everything it had received
    /// and put the capture's origin at zero, which showed as an empty pane.
    ///
    /// The pid is recorded either way: the handler's is the one the viewer
    /// asked for, which for a process on another machine is the packed pid
    /// the loop never sees (it captures with no target), and the loop can
    /// have marked first.
    pub fn mark_capture_started(&self, pid: u32, start_ns: u64) {
        let _feed = self.feed.read();
        // Every capture, live or opened, begins with a start; an opened
        // one says what it is with its first restored event.
        self.restoring.store(false, Ordering::Relaxed);
        let was_capturing = self.capturing.swap(true, Ordering::Relaxed);
        if pid > 0 {
            self.capture_pid.store(pid as u64, Ordering::Relaxed);
        }
        if start_ns == 0 && was_capturing && self.capture_start_ns.load(Ordering::Relaxed) > 0 {
            return;
        }
        if start_ns > 0 {
            self.capture_starts.fetch_add(1, Ordering::Relaxed);
            self.capture_start_ns.store(start_ns, Ordering::Relaxed);
            self.dropped_before_start.store(0, Ordering::Relaxed);
        }
        self.live_end_ns.store(start_ns, Ordering::Relaxed);
        self.broadcast_frame(&LiveFrame::CaptureStarted { pid, start_ns });
    }

    /// How many captures have marked their start with a clock so far. Read
    /// before asking the service to start one, for `mark_capture_requested`.
    pub fn capture_starts(&self) -> u64 {
        self.capture_starts.load(Ordering::Relaxed)
    }

    /// The provisional mark of a request whose capture the service has
    /// just agreed to start: `mark_capture_started(pid, 0)`, unless that
    /// capture has marked its own start since `starts_before` was read.
    /// The capture runs on its own thread from the moment the start hook
    /// spawns it, and can be ahead of the request by its whole life: it
    /// marks its start, finds its target gone, and marks its end. A
    /// provisional mark after that said "capturing" with nothing running,
    /// for good, and told every viewer to start over on a capture that
    /// was already finished. Only the pid is recorded then, as it is when
    /// the capture is ahead and still running.
    pub fn mark_capture_requested(&self, pid: u32, starts_before: u64) {
        if self.capture_starts() != starts_before {
            if pid > 0 {
                self.capture_pid.store(pid as u64, Ordering::Relaxed);
            }
            return;
        }
        self.mark_capture_started(pid, 0);
    }

    /// Whether a capture is running now.
    pub fn is_capturing(&self) -> bool {
        self.capturing.load(Ordering::Relaxed)
    }

    /// Whether events are arriving from a capture that is running, for as
    /// long as it runs: true between a start and its end, except while the
    /// events are a stored capture's being read back. That is "capturing"
    /// to everything else, but it is a burst with an end, and what a
    /// viewer that fell behind it should be given differs (`http::ws_loop`).
    pub fn is_live_capture(&self) -> bool {
        self.is_capturing() && !self.restoring.load(Ordering::Relaxed)
    }

    /// The pid of the running or last capture; 0 when there is none.
    pub fn capture_pid(&self) -> u32 {
        self.capture_pid.load(Ordering::Relaxed) as u32
    }

    /// Says which processes a capture was started on: the first is the one
    /// `capture_pid` names, and a capture of one process has that one alone.
    pub fn set_capture_targets(&self, pids: &[u32]) {
        *self.capture_targets.lock() = pids.to_vec();
    }

    /// The processes of the running or last capture. When nobody said (an
    /// opened capture, another platform's loop) it is `capture_pid` alone.
    pub fn capture_targets(&self) -> Vec<u32> {
        let pid = self.capture_pid();
        let said = self.capture_targets.lock().clone();
        if said.first() == Some(&pid) {
            said
        } else if pid > 0 {
            vec![pid]
        } else {
            Vec::new()
        }
    }

    /// Idempotent: the capture worker marks the end itself (it may end on its
    /// own when the target exits) and the Stop handler marks it again after
    /// joining the worker; viewers must see one CaptureFinished, not two.
    pub fn mark_capture_finished(&self) {
        let _feed = self.feed.read();
        if self.capturing.swap(false, Ordering::Relaxed) {
            self.broadcast_frame(&LiveFrame::CaptureFinished);
        }
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Vec<u8>> {
        self.live_tx.subscribe()
    }

    /// A subscription and the state it continues from: what a viewer is
    /// sent first, and the receiver of everything that changes afterwards.
    /// The two are taken at one moment (see `feed`). Taken one after the
    /// other, in either order, they overlap or leave a gap: a viewer that
    /// was sent the ring and subscribed afterwards never saw what was
    /// broadcast while the ring was on its way to it, which for a page
    /// reloaded during a capture was a hole in the timeline as long as the
    /// transfer, and names that stayed numbers for good.
    pub fn subscribe_with_snapshot(&self) -> (broadcast::Receiver<Vec<u8>>, ViewerSnapshot) {
        let _feed = self.feed.write();
        let rx = self.live_tx.subscribe();
        let mut head = vec![self.hello_frame()];
        head.extend(self.names_and_status_frames());
        let (_, events) = self.ring().snapshot();
        (rx, ViewerSnapshot { head: join_frames(head), events, wire: self.wire() })
    }

    fn hello_frame(&self) -> Vec<u8> {
        encode_frame(&LiveFrame::Hello {
            version: VERSION,
            event_size: perfr_live_event::LIVE_EVENT_SIZE as u16,
        })
    }

    pub fn hello_and_snapshot_frames(&self) -> Vec<Vec<u8>> {
        self.hello_and_snapshot_frames_in(None)
    }

    /// The whole capture as one byte string of wire frames: what a viewer
    /// receives when it connects, ended by `CaptureFinished` so a viewer
    /// opening it from a file fits the view. A static web page serves this
    /// next to the viewer pack and needs no service. With `window`, only the
    /// events overlapping it, kept whole.
    pub fn capture_stream(&self, window: Option<(u64, u64)>) -> Vec<u8> {
        self.capture_stream_as(window, self.wire())
    }

    /// [`Self::capture_stream`] with its event batches in `wire`, whatever
    /// the service sends its viewers. A viewer reads every format, and a
    /// file may be asked for smaller than the socket's batches are: a
    /// capture on its way to a website is, deflated.
    pub fn capture_stream_as(&self, window: Option<(u64, u64)>, wire: WireFormat) -> Vec<u8> {
        // Written straight into the one buffer, sized up front: a full ring
        // is hundreds of megabytes, and a list of frames joined afterwards
        // was a second copy of all of them. The size is the ring's count,
        // which is in the service's own format: right for that one, and for
        // another a first guess the buffer grows from or is cut back to.
        let mut out = Vec::with_capacity(match window {
            None if wire == self.wire() => self.stream_bytes() as usize,
            None if wire == WireFormat::Deflate => self.stream_bytes() as usize / 2,
            _ => 0,
        });
        out.extend_from_slice(&self.hello_frame());
        // Before the names: a viewer drops those it holds at a start.
        out.extend_from_slice(&encode_frame(&self.saved_start_frame(window)));
        for frame in self.names_and_status_frames() {
            out.extend_from_slice(&frame);
        }
        for chunk in self.snapshot_in(window).chunks(SNAPSHOT_BATCH_EVENTS) {
            out.extend_from_slice(&encode_event_batch_with(chunk, wire));
        }
        out.extend_from_slice(&encode_frame(&LiveFrame::CaptureFinished));
        out
    }

    /// The start a saved capture opens with. A viewer of the service is
    /// told the capture's target and where its time begins by the status;
    /// a file has this frame alone to say them, and without it a viewer
    /// could not tell the target's threads from the rest of the machine's.
    /// The demo names no target: it has none while it runs either. The time
    /// is the capture's start, or the window's when the file is a cut, or
    /// the oldest event's for events that came with no capture started.
    fn saved_start_frame(&self, window: Option<(u64, u64)>) -> LiveFrame {
        let pid = if self.demo.load(Ordering::Relaxed) { 0 } else { self.capture_pid() };
        let mut start_ns = self.capture_start_ns.load(Ordering::Relaxed);
        if start_ns == 0 {
            start_ns = self.stats().oldest_start_ns;
        }
        if let Some((a, b)) = window {
            start_ns = start_ns.max(a.min(b));
        }
        LiveFrame::CaptureStarted { pid, start_ns }
    }

    /// The ring's events, oldest first; with `window`, those overlapping it.
    fn snapshot_in(&self, window: Option<(u64, u64)>) -> Vec<LiveEvent> {
        let (_, mut events) = self.ring().snapshot();
        if let Some((a, b)) = window {
            let (a, b) = (a.min(b), a.max(b));
            events.retain(|e| e.start_ns <= b && e.end_ns() >= a);
        }
        events
    }

    pub fn hello_and_snapshot_frames_in(&self, window: Option<(u64, u64)>) -> Vec<Vec<u8>> {
        let mut frames = vec![self.hello_frame()];
        frames.extend(self.names_and_status_frames());
        // Chunked so one WS message stays reasonable.
        let wire = self.wire();
        for chunk in self.snapshot_in(window).chunks(SNAPSHOT_BATCH_EVENTS) {
            frames.push(encode_event_batch_with(chunk, wire));
        }
        frames
    }

    /// Every interned string, thread and process name, and the status: what
    /// a viewer needs to label what it has. Idempotent on the viewer's side,
    /// so a viewer that fell behind can be sent them again without a reset.
    pub fn names_and_status_frames(&self) -> Vec<Vec<u8>> {
        let mut frames = Vec::new();
        {
            let intern = self.intern.lock();
            for (id, text) in intern.iter() {
                frames.push(encode_frame(&LiveFrame::InternedString {
                    id,
                    text: text.to_string(),
                }));
            }
        }
        {
            let names = self.names.lock();
            for ((pid, tid), name) in names.threads.iter() {
                frames.push(encode_frame(&LiveFrame::ThreadName {
                    pid: *pid,
                    tid: *tid,
                    name: name.clone(),
                }));
            }
            for (pid, name) in names.processes.iter() {
                frames.push(encode_frame(&LiveFrame::ProcessName { pid: *pid, name: name.clone() }));
            }
            if !names.track_order.is_empty() {
                frames.push(encode_frame(&LiveFrame::TrackOrder { text: names.track_order.clone() }));
            }
            if !names.cores.is_empty() {
                frames.push(encode_frame(&LiveFrame::CpuCores { cores: names.cores.clone() }));
            }
            for topology in &names.topology {
                frames.push(encode_frame(&LiveFrame::CpuTopology { topology: Box::new(topology.clone()) }));
            }
        }
        let stats = self.stats();
        frames.push(encode_frame(&self.status_frame(&stats)));
        frames
    }

    pub fn status_frame(&self, stats: &RingStats) -> LiveFrame {
        LiveFrame::Status {
            capturing: self.capturing.load(Ordering::Relaxed),
            demo: self.demo.load(Ordering::Relaxed),
            events_live: stats.events_live,
            events_capacity: stats.events_capacity,
            dropped: stats.dropped,
            spilled: stats.spilled,
            produced: stats.produced,
            oldest_start_ns: stats.oldest_start_ns,
            newest_end_ns: stats.newest_end_ns,
            ring_bytes: stats.bytes_capacity,
        }
    }

    pub fn build_index(&self) -> TrackIndex {
        (*self.cached_index()).clone()
    }

    pub fn cached_index(&self) -> Arc<TrackIndex> {
        let data = self.data_gen.load(Ordering::Relaxed);
        let mut cache = self.index_cache.lock();
        if let Some(c) = cache.as_ref() {
            if c.data_gen == data {
                return Arc::clone(&c.index);
            }
        }
        let ring = self.ring();
        let floor = self.capture_start_ns();
        // The generation moves with every push, so during a capture every
        // request found the index stale, and rebuilding it is a pass over
        // the whole ring. While the ring only grows, the index built last
        // time is still right for everything it holds: add what was pushed
        // since. Once the ring is full each push also evicts, the index
        // has no way to forget an event, and it is rebuilt as before.
        if let Some(c) = cache.as_mut() {
            if std::ptr::eq(c.ring.as_ptr(), Arc::as_ptr(&ring)) && c.floor == floor {
                let mut appended = Vec::new();
                if let Some(cursor) = ring.read_appended(c.tail, c.cursor, &mut appended) {
                    // In place unless a request still reads the old index,
                    // which then keeps it and this one grows a copy.
                    Arc::make_mut(&mut c.index).extend(appended);
                    c.cursor = cursor;
                    c.data_gen = data;
                    return Arc::clone(&c.index);
                }
            }
        }
        let (tail, events) = ring.snapshot();
        let cursor = tail + events.len() as u64;
        let mut index = TrackIndex::default();
        index.set_extent_floor(floor);
        index.extend(events);
        let index = Arc::new(index);
        *cache = Some(CachedIndex {
            data_gen: data,
            index: Arc::clone(&index),
            ring: Arc::downgrade(&ring),
            tail,
            cursor,
            floor,
        });
        index
    }

    pub fn rasterize_frame(
        &self,
        t0: Option<u64>,
        t1: Option<u64>,
        width: usize,
    ) -> perfr_live_render::RasterizedFrame {
        let index = self.cached_index();
        let (auto0, auto1) = index.time_bounds().unwrap_or((0, 1));
        let t0 = t0.unwrap_or(auto0);
        let t1 = t1.unwrap_or(auto1.max(t0 + 1));
        let intern = self.intern.lock();
        index.rasterize_pixel(t0, t1, width.max(1), Some(&*intern))
    }

    pub fn replace_ring(&self, bytes: u64, spill: Option<PathBuf>) -> Result<(), String> {
        let config = ServerConfig { ring_buffer_bytes: bytes, spill_path: spill.clone(), ..self.config.lock().clone() };
        // The spill directory is whatever `PUT /api/config` was given. As
        // the user who started the service, it can be made and written
        // where that user could have, and nowhere root alone can.
        let ring = settings::as_the_invoking_user(|| make_ring(&config))?;
        *self.ring.lock() = Arc::new(ring);
        let mut cfg = self.config.lock();
        cfg.ring_buffer_bytes = bytes;
        cfg.spill_path = spill;
        drop(cfg);
        self.reserve_stream_overhead();
        self.ring_changed();
        Ok(())
    }

    /// Gives the ring another budget and keeps the capture it holds: a
    /// smaller one drops the oldest events that no longer fit, a larger one
    /// drops nothing.
    pub fn resize_ring(&self, bytes: u64) -> Result<(), String> {
        let _feed = self.feed.read();
        self.ring().set_bytes(bytes).map_err(|e| e.to_string())?;
        self.config.lock().ring_buffer_bytes = bytes;
        self.ring_changed();
        self.broadcast_status();
        Ok(())
    }

    /// What was built from the ring is stale.
    fn ring_changed(&self) {
        self.data_gen.fetch_add(1, Ordering::Relaxed);
        *self.index_cache.lock() = None;
        *self.timeline_cache.lock() = None;
    }

    pub fn broadcast_status(&self) {
        let stats = self.stats();
        self.broadcast_frame(&self.status_frame(&stats));
    }

    fn broadcast_frame(&self, frame: &LiveFrame) {
        let bytes = encode_frame(frame);
        let _ = self.live_tx.send(bytes);
    }
}

/// The host's name from the environment: what a hub shows before the
/// service behind this server says better.
fn default_machine_name() -> String {
    for key in ["COMPUTERNAME", "HOSTNAME", "HOST"] {
        if let Ok(name) = std::env::var(key) {
            if !name.trim().is_empty() {
                return name;
            }
        }
    }
    if let Ok(name) = std::fs::read_to_string("/proc/sys/kernel/hostname") {
        if !name.trim().is_empty() {
            return name.trim().to_string();
        }
    }
    "local".into()
}

#[cfg(test)]
mod tests;
