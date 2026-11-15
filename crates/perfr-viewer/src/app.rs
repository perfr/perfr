// Copyright (c) 2026 The perfr Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! perfr Fusion chrome as egui widgets. The timeline is one PaintCallback.

use crate::chrome_load::{self, TraceLoad};
use eframe::egui::{
    self, scroll_area::ScrollSource, Align, Align2, Color32, Context, FontFamily, FontId, Frame,
    Galley, Key, Layout, Margin, PointerButton, PopupCloseBehavior, Pos2, Rect, RichText, Sense,
    SetOpenCommand, Shape, Stroke, StrokeKind, Ui, Vec2,
};
use perfr_live_chrome::{ArgKey, FlowEdge};
use perfr_live_event::dev::{
    NAME_FRAME_PERIOD_US, NAME_GPU_PAINT_US, NAME_GPU_PREPARE_US, NAME_OUTSIDE_FRAME_US, NAME_REPORT_PANEL,
    NAME_SELF_PANE, NAME_SELF_TIMELINE,
};
use perfr_live_event::dev::{
    intern_self_names, is_self_pid, DEMO_ORIGIN_NS, NAME_APPLY_HL, NAME_CHROME,
    NAME_CLIP_LABELS, NAME_COLLECT_DRAG, NAME_DRAIN_NET, NAME_FPS, NAME_FRAME, NAME_HANDLE_INPUT,
    NAME_LANES_KEPT, NAME_LOD, NAME_NET, NAME_N_PRIMS, NAME_PAINT_CALLBACK, NAME_PAINT_HEADERS,
    NAME_PAYLOAD, NAME_POOL_THREADS, NAME_PRIMITIVE_LISTING, NAME_RASTERIZE, NAME_SCALE_PPP,
    NAME_SCHEDULER, NAME_SHIFT_INST, NAME_SPANS_DROPPED, NAME_SPLIT_DRAG, NAME_TICK_FOLLOW,
    NAME_TRACKS, NAME_UPLOAD, NAME_UPLOAD_INST_BYTES, NAME_UPLOAD_INST_US, NAME_WASM_MEM,
    NAME_WORKER_SPANS, NAME_LISTING_DISPATCH, NAME_LISTING_FLATTEN, NAME_LISTING_SORT, NAME_POOL_WAKE_US,
    NAME_POOL_TAIL_US, NAME_LISTING_INLINE, MachineId, TID_NET, TID_RENDER, TID_STATS, TID_UI, VIEWER_PID,
};
use perfr_live_event::{kind, InternTable, LaneKey, LiveEvent};
use perfr_live_protocol::LiveFrame;
use perfr_live_render::{ThreadFocus, 
    apply_highlight_flags, choose_lod_hint, collect_instances_cached, collect_instances_layout_opts,
    instance_for_event,
    lane_height, leaf_label, pick_column_event, pick_instance_at, value_lanes_in_view, CollectOpts,
    ScopeInstance, ScopePick, TrackIndex, YCull, FLAG_HOVER, FLAG_SELECTED, INSTANCE_MIN_PX,
    Y_CULL_PAD,
};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use crate::dev::DevFrame;
use crate::fonts;
use crate::net::{
    instances_from_timeline, scale_frame_rgba, CaptureStart, FunctionHit, Host, Net, ProcessJson,
    ServiceFrame, StatusJson, SymbolsStatusJson, TimelineJson,
};
use crate::theme;
use crate::timeline::{
    paint_callback, paint_overlay_callback, pick_key, quant_px, shift_instances_to_layout,
    snap_instances_to_layout, split_drag_instances, upload_mode, GpuDirtyKey, TimelineGpu,
    TimelineGpuSlot, TimelinePayload, UploadMode, ViewUniforms,
};
use crate::tracks::{RowId, TrackKey, TrackRow, TrackStrip, THREAD_H};
use crate::vscroll::{clamp_offset, max_offset, VScrollInertia};

const FOLLOW_NS: f64 = 2_000_000_000.0;
const HEADER_W_WIDE: f32 = 196.0;
/// iPhone (~390) and iPad portrait (~768–834). A laptop at 1280 stays wide.
const NARROW_MAX_PX: f32 = 840.0;
const HEADER_W_NARROW_MIN: f32 = 76.0;
const HEADER_W_NARROW_MAX: f32 = 112.0;
const TIME_SLIDER_H: f32 = 13.0;
const TIME_SLIDER_MIN_THUMB: f32 = 8.0;
/// `CaptureWindow` overlay: Color(0,0,0,128).
const MEASURE_DIM: Color32 = Color32::from_black_alpha(128);
/// Translucent fill marking a committed multi-select band (accent, low alpha).
const MEASURE_FILL: Color32 = Color32::from_rgba_premultiplied(0x2C, 0x3B, 0x47, 0x50);
const RADIUS: f32 = theme::RADIUS;
/// `TimeGraph::ZoomTime` `kIncrementalZoomTimeRatio`.
const ZOOM_TIME_RATIO: f64 = 0.1;
/// `TimeGraph::kTimeGraphMinTimeWindowsUs` = 0.1 µs = 100 ns.
const ZOOM_MIN_NS: f64 = 100.0;
/// Hard cap so a zoom-out storm cannot grow the window without bound.
const ZOOM_MAX_NS: f64 = 60_000_000_000.0;
/// `TimeGraph::Zoom` window = 1.1 × [min, max].
const ZOOM_SCOPE_PAD: f64 = 1.1;
/// `CaptureWindow::Pan` / arrow keys: one discrete step (wheel, not hold).
const PAN_RATIO: f64 = 0.1;
/// Typical OS key-repeat. Hold-to-pan used to apply `PAN_RATIO` at this rate.
const KEY_REPEAT_HZ: f64 = 30.0;
/// Cap so an idle wake does not dump a large window jump on key-down.
const KEY_HOLD_DT_MAX: f32 = 1.0 / 60.0;
/// `CaptureWindow` Up/Down and PageUp/PageDown.
const VSCROLL_ARROW: f32 = 0.05;
const VSCROLL_PAGE: f32 = 0.9;
/// Capture process list: `/api/processes` about once a second, not every frame.
const PROCESS_POLL_S: f64 = 1.0;
/// Minimum spacing of sampling-report requests while a selection drag is live.
const REPORT_DRAG_THROTTLE_S: f64 = 0.2;
/// How long without a status answer before the link dot turns red. Status is
/// polled four times a second, so this is many misses, not one.
const LINK_STALE_S: f64 = 2.0;
const LINK_GREEN: Color32 = Color32::from_rgb(0x4C, 0xC0, 0x6A);
const LINK_AMBER: Color32 = Color32::from_rgb(0xD9, 0xA4, 0x3B);
const LINK_RED: Color32 = Color32::from_rgb(0xE0, 0x4A, 0x3F);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LinkState {
    Connecting,
    Connected,
    Lost,
}
/// How often the primitive listing re-measures the mode it is not using.
const LISTING_PROBE_FRAMES: u32 = 90;
/// The self-profile pane keeps this much of the viewer's own past.
const SELF_TIMELINE_RETAIN_NS: u64 = 60_000_000_000;

/// Fixed height of the Live view's bottom histogram panel: the 96px bars plus
/// their label and tick row. Fixed so selecting a function never reflows the
/// table above it (C++ perfr's layout).
const LIVE_HISTOGRAM_H: f32 = 132.0;
/// The self-profile pane's surfaces: a teal-dark canvas and rail, distinct
/// from the capture's near-black, so the two timelines never read as one.
const SELF_PANE_CANVAS: Color32 = Color32::from_rgb(0x10, 0x1A, 0x20);
const SELF_PANE_RAIL: Color32 = Color32::from_rgb(0x14, 0x1E, 0x25);

/// Native perfr `ProcessListWidget` filter: case-insensitive substring on
/// pid / name / path (`QSortFilterProxyModel::setFilterFixedString`).
fn process_matches_filter(pid: u32, name: &str, path: &str, query: &str) -> bool {
    // Case-insensitive and multi-token: every whitespace-separated token must
    // appear somewhere in the pid, name or path. Empty query matches all.
    let hay = format!("{pid} {name} {path}").to_ascii_lowercase();
    query
        .split_whitespace()
        .all(|token| hay.contains(&token.to_ascii_lowercase()))
}

/// Keep the current pick across a process-list refresh. If that pid exited,
/// leave the selection empty — do not silently substitute another process.
/// The other ticked processes are the user's picks too: those that exited
/// are dropped, and when the selected one did, the first of the rest takes
/// its place.
fn selection_after_process_refresh(
    selected: Option<u32>,
    also: &[u32],
    incoming: &[ProcessJson],
) -> (Option<u32>, Vec<u32>) {
    let running = |pid: &u32| incoming.iter().any(|p| p.pid == *pid);
    let mut also: Vec<u32> = also.iter().copied().filter(running).collect();
    match selected.filter(running) {
        Some(pid) => (Some(pid), also),
        None if also.is_empty() => (None, also),
        None => (Some(also.remove(0)), also),
    }
}

/// What was clicked in the process picker.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ProcessPick {
    /// A process's row: that process, alone. Unless it is one of the ticked
    /// already, which is asking for it to be the selected one of them.
    Row(u32),
    /// Its box, or its row with Ctrl held: in the capture or out of it.
    Tick(u32),
}

/// The selection after a pick: the selected process, whose functions are
/// listed and hooked, and the others that are captured with it.
fn pick_process(selected: Option<u32>, also: &[u32], pick: ProcessPick) -> (Option<u32>, Vec<u32>) {
    let mut also = also.to_vec();
    match pick {
        ProcessPick::Row(pid) if selected == Some(pid) => (selected, also),
        ProcessPick::Row(pid) => match also.iter().position(|other| *other == pid) {
            // The two trade places, so the rest keep theirs.
            Some(at) => {
                match selected {
                    Some(previous) => also[at] = previous,
                    None => {
                        also.remove(at);
                    }
                }
                (Some(pid), also)
            }
            None => (Some(pid), Vec::new()),
        },
        ProcessPick::Tick(pid) if selected == Some(pid) => {
            if also.is_empty() {
                (None, also)
            } else {
                (Some(also.remove(0)), also)
            }
        }
        ProcessPick::Tick(pid) => {
            match also.iter().position(|other| *other == pid) {
                Some(at) => {
                    also.remove(at);
                }
                None if selected.is_none() => return (Some(pid), also),
                None => also.push(pid),
            }
            (selected, also)
        }
    }
}

/// The order the picker lists processes in: the ticked first, then the rest
/// as they come (busiest first). The list is sorted again every second, and
/// without this what was ticked a moment ago is somewhere else in it.
fn picker_order(processes: &[ProcessJson], selected: Option<u32>, also: &[u32]) -> Vec<usize> {
    let ticked = |p: &ProcessJson| selected == Some(p.pid) || also.contains(&p.pid);
    let mut order: Vec<usize> = (0..processes.len()).filter(|i| ticked(&processes[*i])).collect();
    order.extend((0..processes.len()).filter(|i| !ticked(&processes[*i])));
    order
}

/// Demo convenience: the first process list may select pid 1. Never before
/// the service has spoken, and never while a capture is running or already
/// names a target — that race used to select systemd (pid 1) and the viewer
/// then asked the service to swap its symbol index off the captured process.
/// A real service (`hooks`) does not get the demo default either.
fn default_pid_for_first_list(
    got_status: bool,
    hooks: bool,
    capturing: bool,
    target_pid: u32,
    has_pid_one: bool,
) -> Option<u32> {
    if !got_status || hooks || capturing || target_pid > 0 || !has_pid_one {
        None
    } else {
        Some(1)
    }
}

/// While a capture is on a known target, selecting another pid must not ask
/// the service to reload symbols. That reload replaces the capture's index.
fn capture_blocks_symbol_load(capturing: bool, target_pid: u32, selected: u32) -> bool {
    capturing && target_pid > 0 && selected != target_pid
}

/// A capture that names a target (status `target_pid`, or a CaptureStarted
/// frame) picks that process when nothing is picked -- but only once per
/// target. The process refresh drops a pid that has exited; if the next
/// status poll adopted the same pid again, a killed target would flicker in
/// and out of the picker at the refresh rate. Returns the new selection and
/// the target now considered adopted.
fn adopt_capture_target(
    selected: Option<u32>,
    adopted: Option<u32>,
    target: u32,
) -> (Option<u32>, Option<u32>) {
    if target == 0 {
        return (selected, adopted);
    }
    if selected.is_none() && adopted != Some(target) {
        return (Some(target), Some(target));
    }
    (selected, Some(target))
}

/// The process the rail treats as the target: the first of `named`, in
/// their order of say, that has rows, and the first named at all while
/// none has (a capture that has just started).
fn rail_target<const N: usize>(named: [Option<u32>; N], has_rows: impl Fn(u32) -> bool) -> Option<u32> {
    let mut named = named.into_iter().flatten();
    let first = named.next()?;
    if has_rows(first) {
        return Some(first);
    }
    named.find(|pid| has_rows(*pid)).or(Some(first))
}

fn sort_processes_by_cpu(processes: &mut [ProcessJson]) {
    processes.sort_by(|a, b| b.cpu.total_cmp(&a.cpu).then(a.pid.cmp(&b.pid)));
}

/// Refresh even while the picker is open, keeping busiest processes first.
fn should_poll_processes(now: f64, last: f64) -> bool {
    now - last >= PROCESS_POLL_S
}

pub(crate) fn c32(argb: u32) -> Color32 {
    Color32::from_rgba_unmultiplied(
        ((argb >> 16) & 0xFF) as u8,
        ((argb >> 8) & 0xFF) as u8,
        (argb & 0xFF) as u8,
        ((argb >> 24) & 0xFF) as u8,
    )
}

fn hairline() -> Stroke {
    theme::hairline()
}

fn muted() -> Color32 {
    theme::MUTED()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum HeaderPass {
    All,
    Rest,
    Dragged,
}

impl HeaderPass {
    /// Whether this pass draws a row, given whether the row is on the track
    /// being dragged.
    fn draws(self, on_dragged: bool) -> bool {
        match self {
            HeaderPass::All => true,
            HeaderPass::Rest => !on_dragged,
            HeaderPass::Dragged => on_dragged,
        }
    }
}

/// A capture file that is coming down (`?capture=`, a story's `capture`),
/// shown as it arrives. See `PerfrLiveApp::pump_stream_load`.
struct StreamLoad {
    /// The download's number: the pieces of another are not this file's.
    /// See [`crate::net::Downloads`].
    id: u64,
    /// Every byte so far, in order. Kept whole: once the file is all here
    /// these are what Share posts.
    bytes: Vec<u8>,
    /// How many of them have been handed on as frames.
    fed: usize,
    /// The file's size, when the server said.
    total: Option<u64>,
    /// The last byte is in `bytes`, or no more are coming.
    complete: bool,
    /// Why no more are coming, when the download broke off.
    failed: Option<String>,
    /// Pieces have come since the page last handed frames on: more may be
    /// right behind them.
    arrived: bool,
    /// The replay, while one is running. See [`Replay`].
    replay: Option<Replay>,
    /// The window on screen is the one the replay has been following the
    /// newest events with, and nothing has shown the whole capture since.
    /// It is then kept when the file is all in: going from two seconds of
    /// the capture to all of it at the last frame is a jump, and a capture
    /// that was being watched arrive is not one the reader asked to see
    /// whole.
    followed: bool,
}

impl StreamLoad {
    fn new(id: u64, total: Option<u64>, replay_speed: Option<f64>) -> Self {
        Self {
            id,
            // The size is the server's word: taken as a hint, up to a point.
            bytes: Vec::with_capacity(total.unwrap_or(0).min(STREAM_RESERVE_MAX) as usize),
            fed: 0,
            total,
            complete: false,
            failed: None,
            arrived: false,
            replay: replay_speed.map(|speed| Replay { speed, origin: None }),
            followed: false,
        }
    }

    /// What the status line says while the file is coming in.
    fn progress_line(&self) -> String {
        let mb = |bytes: u64| bytes as f64 / 1e6;
        let got = self.bytes.len() as u64;
        if self.complete && self.replay.is_some() {
            // All here, and not all shown: the replay holds the rest back.
            return "Replaying the capture".into();
        }
        if self.complete {
            // All here, and more of it than a frame can read: a file from
            // the cache, or the last of one that came faster than it reads.
            return format!("Reading the capture: {:.1} of {:.1} MB", mb(self.fed as u64), mb(got));
        }
        // A length counted in compressed bytes is passed by what arrives.
        match self.total.filter(|total| *total >= got) {
            Some(total) => format!("Loading the capture: {:.1} of {:.1} MB", mb(got), mb(total)),
            None => format!("Loading the capture: {:.1} MB", mb(got)),
        }
    }
}

/// How long the page goes between two frames when nothing asks for one:
/// what a backend has received in the meantime is taken then.
const IDLE_POLL_S: f64 = 0.1;

/// The most that is set aside for a capture file on the word of its
/// `Content-Length`, before any of it has arrived.
const STREAM_RESERVE_MAX: u64 = 256 << 20;

/// Playing a capture file in at a multiple of the speed it was recorded at
/// (`?replay=`): a frame is shown when the replay's clock reaches the events
/// before it, so the file's events appear the way a recording's do.
struct Replay {
    /// Capture seconds a second.
    speed: f64,
    /// The page's time and the capture's time when the first events were
    /// shown: where the replay's clock starts.
    origin: Option<(f64, f64)>,
}

impl Replay {
    /// Whether the next frame waits. `shown` is the span of the events on
    /// screen and `now_s` the page's time. Until there are events nothing
    /// waits: names and the status are not what is being replayed.
    fn holds_back(&mut self, shown: Option<(f64, f64)>, now_s: f64) -> bool {
        let Some((first_ns, edge_ns)) = shown else { return false };
        let (began_s, began_ns) = *self.origin.get_or_insert((now_s, first_ns));
        edge_ns > began_ns + (now_s - began_s) * self.speed * 1e9
    }

    /// How many seconds of the page's time from `now_s` until the frame
    /// that [`holds_back`](Self::holds_back) is keeping is due. None before
    /// the clock has started.
    fn due_in_s(&self, shown: Option<(f64, f64)>, now_s: f64) -> Option<f64> {
        let ((began_s, began_ns), (_, edge_ns)) = (self.origin?, shown?);
        Some((began_s + (edge_ns - began_ns) / (self.speed * 1e9) - now_s).max(0.0))
    }
}

/// How far the ground of a lifted track is drawn from where the track is,
/// which with the shadow under it is what makes it look lifted.
const LIFT_NUDGE: Vec2 = Vec2::new(1.0, -1.0);

#[derive(Clone, Copy, PartialEq, Eq)]
enum ClipLabelSet {
    All,
    Rest,
    Dragged,
}

/// A target crash the service blamed on a hook, parsed from `/api/status`'s
/// `hook_crash` JSON. Just what the banner and the row cue need.
#[derive(Clone, Debug, Default)]
struct HookCrash {
    summary: String,
    /// The suspected function's id, so its row gets the ☠. 0 when unknown.
    suspect_id: u64,
}

impl HookCrash {
    fn parse(json: &str) -> Option<HookCrash> {
        if json.trim().is_empty() {
            return None;
        }
        let value: serde_json::Value = serde_json::from_str(json).ok()?;
        Some(HookCrash {
            summary: value.get("summary").and_then(|v| v.as_str()).unwrap_or("a hook crashed the target").to_string(),
            suspect_id: value.get("suspect").and_then(|s| s.get("function_id")).and_then(|v| v.as_u64()).unwrap_or(0),
        })
    }
}

/// Native `TimeGraph::OnMouseWheel` vs `TimelineUi::OnMouseWheel`.
#[derive(Clone, Copy)]
enum WheelMode {
    /// Track / capture body: Ctrl/Cmd+wheel zooms; plain wheel pans vertically.
    CtrlZoom,
    /// Time ruler: wheel always zooms time (TimeGraphTest MouseWheel).
    AlwaysZoom,
}

/// Where a point on the capture track sits inside the current view window, as
/// the 0..1 fraction `zoom_time` anchors on. The track spans the whole capture,
/// so a pinch outside the visible window clamps to the nearest edge.
fn capture_anchor_ratio(x_frac: f32, cap0: f64, cap1: f64, t0: f64, t1: f64) -> f64 {
    let cap_span = (cap1 - cap0).max(1.0);
    let at = cap0 + (x_frac.clamp(0.0, 1.0) as f64) * cap_span;
    ((at - t0) / (t1 - t0).max(1.0)).clamp(0.0, 1.0)
}

/// Lane-scroll offset after a touch pan of `drag_y`. Content follows the
/// finger: dragging down reveals what is above, so the offset decreases.
#[cfg(test)]
fn touch_vscroll_target(current: f32, drag_y: f32, max: f32) -> f32 {
    crate::vscroll::drag_offset(current, drag_y, max)
}

/// Phone-width (and real fingers) move the track list; a mouse on a wide
/// desktop window keeps panning time only.
fn vscroll_from_primary_drag(any_touches: bool, narrow: bool) -> bool {
    any_touches || narrow
}

/// Whether `pos` is on the panels themselves rather than on a window, a
/// menu or a popup above them. Input read straight from the pointer, with
/// no widget to be covered, has to ask.
fn nothing_floats_over(ctx: &Context, pos: Pos2) -> bool {
    ctx.layer_id_at(pos).is_none_or(|layer| layer == egui::LayerId::background())
}

/// The clock handed to the timeline's shader, which only uses it for the
/// selection's pulse. Seconds since the page opened lose their fraction as
/// an `f32`: after a day one step is 8 ms, and the pulse moves in jerks.
/// Wrapped at a thousand pulse periods (the shader's `PULSE_PERIOD`), it
/// stays under 1,200 and the pulse does not notice the wrap.
fn shader_time(now_s: f64) -> f32 {
    const WRAP_S: f64 = 1.2f32 as f64 * 1000.0;
    (now_s % WRAP_S) as f32
}

fn consume_scroll_y(ctx: &Context) {
    ctx.input_mut(|i| {
        i.raw_scroll_delta.y = 0.0;
        i.smooth_scroll_delta.y = 0.0;
    });
}

fn consume_scroll(ctx: &Context) {
    ctx.input_mut(|i| {
        i.raw_scroll_delta = Vec2::ZERO;
        i.smooth_scroll_delta = Vec2::ZERO;
    });
}

/// Discrete ±1 step matching `TimeGraph::ZoomTime` (`kIncrementalZoomTimeRatio`).
/// Positive `scroll_y` zooms in (same sign as the previous live-viewer mapping).
fn time_zoom_step(scroll_y: f32, zoom_delta: f32) -> i32 {
    if scroll_y != 0.0 {
        if scroll_y > 0.0 {
            1
        } else {
            -1
        }
    } else if (zoom_delta - 1.0).abs() > 1e-3 {
        if zoom_delta > 1.0 {
            1
        } else {
            -1
        }
    } else {
        0
    }
}

/// Wheel / pinch / W-S this frame: do not let Follow slide the window.
/// `key_w` / `key_s` are held-state (`key_down`), not OS-repeat `key_pressed`.
fn is_time_zoom_gesture(scroll_y: f32, zoom_delta: f32, key_w: bool, key_s: bool) -> bool {
    key_w || key_s || time_zoom_step(scroll_y, zoom_delta) != 0
}

/// A/D (and arrows when they pan time) are held: Follow must not fight.
fn any_time_pan_held(a: bool, d: bool, left: bool, right: bool, arrows_pan: bool) -> bool {
    a || d || (arrows_pan && (left || right))
}

/// Net hold-to-pan direction: +1 earlier, −1 later, 0 none or cancel.
fn held_time_pan_dir(a: bool, d: bool, left: bool, right: bool, arrows_pan: bool) -> f64 {
    let mut dir = 0.0;
    if a || (arrows_pan && left) {
        dir += 1.0;
    }
    if d || (arrows_pan && right) {
        dir -= 1.0;
    }
    dir
}

/// Window fraction to shift this frame while a pan key is held.
///
/// `PAN_RATIO` was applied once per OS key-repeat (~30 Hz). Scaling that
/// rate by real frame `dt` keeps 60 Hz and 120 Hz at the same speed.
fn pan_ratio_for_dt(dt: f32) -> f64 {
    PAN_RATIO * KEY_REPEAT_HZ * f64::from(dt.clamp(0.0, KEY_HOLD_DT_MAX))
}

/// Vertical-scroll view-height fraction this frame while an arrow is held.
fn vscroll_ratio_for_dt(dt: f32) -> f32 {
    VSCROLL_ARROW * KEY_REPEAT_HZ as f32 * dt.clamp(0.0, KEY_HOLD_DT_MAX)
}

/// Net hold-to-zoom direction: +1 in (W), −1 out (S), 0 none or cancel.
fn held_time_zoom_dir(w: bool, s: bool) -> f64 {
    let mut dir = 0.0;
    if w {
        dir += 1.0;
    }
    if s {
        dir -= 1.0;
    }
    dir
}

/// Multiplicative `ZoomTime` scale for one held frame.
///
/// One OS-repeat step is 1.1× (`ZOOM_TIME_RATIO`). Raising that to
/// `KEY_REPEAT_HZ * dt` keeps 60 Hz and 120 Hz at the same speed.
/// `dir` > 0 zooms in (span shrinks), < 0 zooms out.
fn zoom_scale_for_dt(dt: f32, dir: f64) -> f64 {
    if dir == 0.0 {
        return 1.0;
    }
    let steps = KEY_REPEAT_HZ * f64::from(dt.clamp(0.0, KEY_HOLD_DT_MAX));
    let base = 1.0 + ZOOM_TIME_RATIO;
    if dir > 0.0 {
        base.powf(steps)
    } else {
        base.powf(-steps)
    }
}

/// Capture time at a 0..1 position in the visible window `[t0, t1]`.
///
/// This is the zoom invariant: after any number of scale-around-cursor steps
/// the same `frac` must still map to the same time.
fn view_time_at(t0: f64, t1: f64, frac: f64) -> f64 {
    let frac = frac.clamp(0.0, 1.0);
    // lerp(t0, t1, frac) — slightly stabler than `t0 + frac * (t1 - t0)` when
    // `t0` and `t1` are large and the span is small.
    t0.mul_add(1.0 - frac, t1 * frac)
}

/// `TimeGraph::ZoomTime`: scale 1.1 or 1/1.1 around the time at `center_ratio`.
///
/// The window is rebuilt from `(t_mouse, new_span, frac)` so the cursor time
/// stays put. `t0` is allowed to go negative: clamping it to 0 (or recentering
/// like native `SetMinMax`) expands only one side and walks the lock. Span
/// clamps keep that same pivot.
#[cfg(test)]
fn zoom_time(t0: f64, t1: f64, zoom_delta: i32, center_ratio: f64) -> (f64, f64) {
    if zoom_delta == 0 {
        return (t0, t1);
    }
    let scale = if zoom_delta > 0 {
        1.0 + ZOOM_TIME_RATIO
    } else {
        1.0 / (1.0 + ZOOM_TIME_RATIO)
    };
    zoom_time_by_scale(t0, t1, scale, center_ratio)
}

/// Scale the window around the time at `center_ratio`. `scale` > 1 zooms in.
///
/// Same rebuild as `zoom_time`: `t_mouse` stays at `frac` so the pointer
/// time does not walk. `t0` may go negative.
#[cfg(test)]
fn zoom_time_by_scale(t0: f64, t1: f64, scale: f64, center_ratio: f64) -> (f64, f64) {
    zoom_time_by_scale_limited(t0, t1, scale, center_ratio, ZOOM_MAX_NS)
}

/// Like [`zoom_time_by_scale`], but the zoom-out ceiling is the capture
/// span of real timed events — never 60 s of empty time around an 8 s
/// cluster, and never past the last (or before the first) timestamp.
fn zoom_time_by_scale_limited(
    t0: f64,
    t1: f64,
    scale: f64,
    center_ratio: f64,
    max_span: f64,
) -> (f64, f64) {
    if !scale.is_finite() || (scale - 1.0).abs() < f64::EPSILON {
        return (t0, t1);
    }
    let center_ratio = center_ratio.clamp(0.0, 1.0);
    let span = t1 - t0;
    if !span.is_finite() || span <= 0.0 {
        return (t0, t1);
    }
    let t_mouse = view_time_at(t0, t1, center_ratio);
    let max_span = max_span.max(ZOOM_MIN_NS);
    let new_span = (span / scale).clamp(ZOOM_MIN_NS, max_span);
    let new_t0 = t_mouse - center_ratio * new_span;
    (new_t0, new_t0 + new_span)
}

/// Fit the visible window to a content cluster. No pad: empty time after
/// the last (or before the first) real timestamp must not be on screen.
fn fit_content_window(min_ns: f64, max_ns: f64) -> (f64, f64) {
    let lo = min_ns.min(max_ns);
    let hi = min_ns.max(max_ns);
    // Never narrower than a microsecond. Content of one instant (the first
    // event of a capture still arriving, a single sample) used to fit to a
    // 1 ns window, and at 10^14 ns a tick step under a nanosecond is below
    // an f64 ulp: the ruler's `t += step` never advanced and the viewer
    // spun forever on the next paint.
    (lo, hi.max(lo + MIN_FIT_SPAN_NS))
}

/// The narrowest window Home fits to.
const MIN_FIT_SPAN_NS: f64 = 1_000.0;

/// Zoom-out ceiling: the capture itself. A shorter cluster must not open
/// out to the 60 s default (or any 1.1× pad) of empty time.
fn zoom_max_for_capture(content_span: f64) -> f64 {
    content_span.abs().max(ZOOM_MIN_NS)
}

/// Keep `[t0, t1]` inside a capture `[cap0, cap1]` of real timed events.
///
/// Zoomed in (`span` < capture): both edges stay inside the cluster, so
/// drag / WASD / the slider cannot reveal empty time before the first
/// event or after the last. Zoomed out (`span` ≥ capture): pin both
/// edges to the cluster — leftover pad is dropped, not shown.
fn clamp_window_contain(t0: f64, t1: f64, cap0: f64, cap1: f64) -> (f64, f64) {
    let span = (t1 - t0).max(1.0);
    if !cap0.is_finite() || !cap1.is_finite() || cap1 <= cap0 {
        return (t0, t0 + span);
    }
    let content = cap1 - cap0;
    if span >= content {
        return (cap0, cap1);
    }
    let nt0 = t0.clamp(cap0, cap1 - span);
    (nt0, nt0 + span)
}

/// Arrowhead size, the gap between the label and the line, and the length
/// of an arrow that stands outside a narrow span.
const MEASURE_HEAD: f32 = 5.0;
const MEASURE_PAD: f32 = 6.0;
const MEASURE_TAIL: f32 = 14.0;

/// How the dimension line of a measured span is laid out.
#[derive(Clone, Copy, Debug, PartialEq)]
enum MeasureLine {
    /// The span holds its label: the line runs from edge to edge, broken
    /// around the label, with an arrowhead inside each edge.
    Inside { text_left: f32 },
    /// The span is narrower than its label and the arrowheads that go with
    /// it: the arrows stand outside the span, pointing in at its edges, and
    /// the label is beside one of them.
    Outside { text_left: f32 },
}

/// The layout for a span from `x0` to `x1` whose label is `text_w` wide, on
/// a ruler from `left` to `right`. `None` when the span is off the ruler.
///
/// Inside, the label is centred on the part of the span that is on screen,
/// so a span zoomed into past both edges still says what it measures. A
/// label that goes outside goes after the span, or before it when the
/// ruler's end is in the way.
fn measure_line(x0: f32, x1: f32, text_w: f32, left: f32, right: f32) -> Option<MeasureLine> {
    if x1 < left || x0 > right {
        return None;
    }
    let (shown0, shown1) = (x0.max(left), x1.min(right));
    if shown1 - shown0 >= text_w + 2.0 * (MEASURE_PAD + MEASURE_HEAD) {
        return Some(MeasureLine::Inside { text_left: (shown0 + shown1 - text_w) / 2.0 });
    }
    let after = x1 + MEASURE_TAIL + MEASURE_PAD;
    let before = x0 - MEASURE_TAIL - MEASURE_PAD - text_w;
    let text_left = if after + text_w <= right {
        after
    } else if before >= left {
        before
    } else {
        // A ruler with room on neither side: as far after as it goes.
        (right - text_w).max(left)
    };
    Some(MeasureLine::Outside { text_left })
}

/// `TimeGraph::Zoom(min, max)`: window = 1.1 × duration, scope centered.
fn zoom_scope_window(start_ns: f64, end_ns: f64) -> (f64, f64) {
    let start = start_ns.min(end_ns);
    let end = start_ns.max(end_ns);
    let mid = start + (end - start) / 2.0;
    let extent = ZOOM_SCOPE_PAD * (end - start) / 2.0;
    let t0 = (mid - extent).max(0.0);
    let t1 = (mid + extent).max(t0 + 1.0);
    (t0, t1)
}

/// `CaptureWindow::Pan(ratio)`: positive ratio reveals earlier time.
fn pan_time(t0: f64, t1: f64, ratio: f64) -> (f64, f64) {
    let span = (t1 - t0).max(1.0);
    let new_t0 = (t0 - ratio * span).max(0.0);
    (new_t0, new_t0 + span)
}

/// Capture span for the time slider: oldest → demo/capture `live_edge`.
fn slider_capture_span(oldest_ns: u64, live_edge_ns: u64, t0: f64, t1: f64) -> (f64, f64) {
    let cap0 = (oldest_ns as f64).min(t0).max(0.0);
    let cap1 = (live_edge_ns as f64).max(t1).max(cap0 + 1.0);
    (cap0, cap1)
}

/// Thumb left/width in track pixels. Visible window / capture span.
fn slider_thumb_x(t0: f64, t1: f64, cap0: f64, cap1: f64, track_w: f32) -> (f32, f32) {
    let span = (cap1 - cap0).max(1.0);
    let w = track_w.max(1.0);
    let left = (((t0 - cap0) / span) as f32 * w).clamp(0.0, w);
    let right = (((t1 - cap0) / span) as f32 * w).clamp(0.0, w);
    let mut tw = (right - left).max(TIME_SLIDER_MIN_THUMB).min(w);
    let mut x = left.min(w - tw);
    if x + tw > w {
        x = (w - tw).max(0.0);
        tw = tw.min(w);
    }
    (x, tw)
}

/// Drag the thumb: keep the visible span, move `t0`.
fn slider_pan_to_norm(t0: f64, t1: f64, cap0: f64, cap1: f64, left_norm: f64) -> (f64, f64) {
    let vis = (t1 - t0).max(1.0);
    let span = (cap1 - cap0).max(1.0);
    let max_t0 = (cap1 - vis).max(cap0);
    let new_t0 = (cap0 + left_norm.clamp(0.0, 1.0) * span).clamp(cap0, max_t0);
    (new_t0, new_t0 + vis)
}

/// Click the track: center the window on that time (keep span).
fn slider_jump_to_norm(t0: f64, t1: f64, cap0: f64, cap1: f64, click_norm: f64) -> (f64, f64) {
    let vis = (t1 - t0).max(1.0);
    let span = (cap1 - cap0).max(1.0);
    let click_t = cap0 + click_norm.clamp(0.0, 1.0) * span;
    let max_t0 = (cap1 - vis).max(cap0);
    let new_t0 = (click_t - vis * 0.5).clamp(cap0, max_t0);
    (new_t0, new_t0 + vis)
}

pub fn apply_perfr_visuals(ctx: &Context) {
    // A light scheme starts from egui's light base so the bits we do not
    // override (scrollbars, shadows) are light too; then every colour below
    // is set from the active theme regardless.
    let mut v = if perfr_live_event::theme::active().light {
        egui::Visuals::light()
    } else {
        egui::Visuals::dark()
    };
    let r = egui::CornerRadius::same(RADIUS as u8);
    v.override_text_color = Some(theme::TEXT());
    v.panel_fill = theme::PANEL();
    v.window_fill = theme::PANEL();
    v.window_corner_radius = r;
    v.menu_corner_radius = r;
    v.extreme_bg_color = theme::INPUT();
    v.faint_bg_color = theme::PANEL();
    v.widgets.noninteractive.fg_stroke = Stroke::new(1.0, theme::TEXT());
    v.widgets.noninteractive.bg_fill = theme::PANEL();
    v.widgets.noninteractive.weak_bg_fill = theme::PANEL();
    v.widgets.noninteractive.corner_radius = r;
    v.widgets.noninteractive.bg_stroke = Stroke::NONE;
    v.widgets.inactive.bg_fill = theme::INPUT();
    v.widgets.inactive.weak_bg_fill = theme::INPUT();
    v.widgets.inactive.fg_stroke = Stroke::new(1.0, theme::TEXT());
    v.widgets.inactive.bg_stroke = Stroke::NONE;
    v.widgets.inactive.corner_radius = r;
    v.widgets.inactive.expansion = 0.0;
    let accent = theme::ACCENT();
    let accent_a = |a: u8| Color32::from_rgba_unmultiplied(accent.r(), accent.g(), accent.b(), a);
    v.widgets.hovered.bg_fill = theme::REPORT_ROW_HOVER();
    v.widgets.hovered.weak_bg_fill = theme::REPORT_ROW_HOVER();
    v.widgets.hovered.bg_stroke = Stroke::new(1.0, accent_a(50));
    v.widgets.hovered.corner_radius = r;
    v.widgets.hovered.expansion = 0.0;
    v.widgets.active.bg_fill = theme::INPUT();
    v.widgets.active.bg_stroke = Stroke::new(1.0, accent);
    v.widgets.active.corner_radius = r;
    v.widgets.open.corner_radius = r;
    v.selection.bg_fill = accent_a(60);
    v.selection.stroke = Stroke::new(1.0, accent);
    ctx.set_visuals(v);
}

#[derive(Default)]
struct ClipLabelCache {
    min_w: f32,
    fitted: HashMap<(u32, u64, u16), Arc<Galley>>,
    widths: HashMap<String, f32>,
}

impl ClipLabelCache {
    fn measure(&mut self, fonts: &egui::text::Fonts, font: &FontId, s: &str) -> f32 {
        if let Some(&w) = self.widths.get(s) {
            return w;
        }
        if self.widths.len() > 4096 {
            self.widths.clear();
        }
        let w = fonts
            .layout_no_wrap(s.to_owned(), font.clone(), Color32::WHITE)
            .size()
            .x;
        self.widths.insert(s.to_owned(), w);
        w
    }

    fn galley(
        &mut self,
        fonts: &egui::text::Fonts,
        font: &FontId,
        intern: &InternTable,
        inst: &ScopeInstance,
        max_w: f32,
    ) -> Option<Arc<Galley>> {
        let name = intern.get(inst.name_id)?;
        if name.is_empty() {
            return None;
        }
        let max_q = max_w.clamp(0.0, 65535.0).round() as u16;
        let key = (inst.name_id, inst.duration_ns, max_q);
        if let Some(g) = self.fitted.get(&key) {
            return Some(g.clone());
        }
        let elapsed = display_time_ns(inst.duration_ns);
        let label = timeslice_label_fitting(name, &elapsed, max_q as f32, &mut |s| {
            self.measure(fonts, font, s)
        });
        if label.is_empty() {
            return None;
        }
        if self.fitted.len() > 4096 {
            self.fitted.clear();
        }
        let g = fonts.layout_no_wrap(label, font.clone(), Color32::WHITE);
        self.fitted.insert(key, g.clone());
        Some(g)
    }
}

/// Where a Share click is, drawn in the dialog. Upload starts only from
/// Confirm, after the size of those bytes has been shown.
#[derive(Clone, Debug)]
enum ShareUi {
    Idle,
    /// Fetching the capture so its size can be shown. Nothing is posted.
    Reading,
    Confirm,
    /// `GET /api/me` once more, after Upload is clicked and before the bytes go.
    Authorizing,
    Uploading { loaded: u64, total: u64 },
    Ready { url: String, copied_until: f64 },
    Failed(String),
}

/// Where the bytes in a confirm dialog came from.
#[derive(Clone, Debug)]
enum ShareSource {
    /// The stream already held by the viewer (a file or `?capture=`).
    Loaded,
    /// Read from the service for this confirm. Not posted yet.
    Fetched(Vec<u8>),
}

/// A cut of the capture for the current selection. `bytes` is what
/// Share selected range would post.
#[derive(Clone, Debug)]
struct ShareRange {
    span: (u64, u64),
    bytes: Vec<u8>,
}

/// The payload the confirm dialog is offering. Kept across a failed upload
/// so the same bytes can be posted again without a second read.
#[derive(Clone, Debug)]
struct ShareDraft {
    source: ShareSource,
    range: Option<ShareRange>,
    /// `slice_stream` failed. The dialog must not offer a time range.
    range_unslicable: bool,
    /// The selection that failure was for: not cut again until it changes.
    /// With only `range` to compare against, a failed cut looked like no
    /// cut yet, and the whole stream was copied and walked every frame the
    /// dialog stayed open.
    range_failed: Option<(u64, u64)>,
    error: Option<String>,
    /// `error` is about the name the upload carried: it is taken down when
    /// the name is changed, being about one that is no longer in the field.
    name_refused: bool,
}

impl ShareDraft {
    fn loaded() -> Self {
        Self {
            source: ShareSource::Loaded,
            range: None,
            range_unslicable: false,
            range_failed: None,
            error: None,
            name_refused: false,
        }
    }

    fn fetched(bytes: Vec<u8>) -> Self {
        Self {
            source: ShareSource::Fetched(bytes),
            range: None,
            range_unslicable: false,
            range_failed: None,
            error: None,
            name_refused: false,
        }
    }

    /// The name in the field changed: what was said about the old one goes.
    fn name_changed(&mut self) {
        if std::mem::take(&mut self.name_refused) {
            self.error = None;
        }
    }
}

/// The Functions tab's rows as last filtered and sorted, and what they
/// were computed from. The list is up to 200,000 functions, and a frame
/// that filtered, sorted and copied it out for the clipboard again cost
/// tens of milliseconds for a screenful of rows.
#[derive(Default)]
struct FunctionsView {
    key: Option<FunctionsViewKey>,
    /// Indices into `functions`, in view order.
    rows: Vec<usize>,
    /// `report_view` holds these rows (and not another tab's).
    in_report_view: bool,
}

#[derive(PartialEq)]
struct FunctionsViewKey {
    /// `functions_gen`: the list itself.
    list: u64,
    filter: String,
    sort: (u8, bool),
    /// The hooked set, when the rows are sorted by it; 0 otherwise.
    hooked: u64,
}

pub struct PerfrLiveApp {
    index: TrackIndex,
    intern: InternTable,
    /// The tail of the stream that is not a whole frame yet. See
    /// `frames::drain_frames` for what may sit here and for how long.
    leftover: Vec<u8>,
    /// Frames of a type this build does not know, stepped over so far.
    frames_skipped: u64,
    /// Set when the socket was closed because the service speaks another
    /// protocol version: what to tell the reader, for as long as the page
    /// lives. Only a reload brings a viewer that matches, so the socket is
    /// not reopened.
    ws_incompatible: Option<String>,
    net: Net,
    /// What the page is built on: whether a capture service serves it, and
    /// whether it can share. The viewer's own page has neither.
    host: Host,
    processes: Vec<ProcessJson>,
    selected_pid: Option<u32>,
    /// The other processes ticked in the picker: captured with the selected
    /// one, in the order they were ticked.
    also_pids: Vec<u32>,
    /// The last capture target picked automatically (see `adopt_capture_target`).
    adopted_target_pid: Option<u32>,
    /// The target the stream file being read or on screen names in its
    /// start frame: see [`file_target`](Self::file_target).
    stream_target: Option<u32>,
    /// When the rail last re-sorted its tracks by activity.
    last_activity_sort_s: f64,
    /// The service's persisted user settings (`/api/settings`), the whole
    /// object; None until the first reply. Edited in the capture strip and
    /// PUT back whole, so keys this viewer does not know are kept.
    server_settings: Option<serde_json::Value>,
    status: StatusJson,
    error: String,
    /// Something the reader asked for failed: a dropped file that is not a
    /// trace, a stream that cannot be read, a start the service refused.
    /// Drawn over the timeline until dismissed or until the next attempt.
    /// `error` cannot carry these: every status answer clears it, four
    /// times a second, and it is drawn only in the Inspector tab.
    notice: Option<String>,
    /// The Inspector's Ring size and Spill path boxes. They show what the
    /// service reports until one is typed in; from then until Apply they
    /// are the reader's, and a status answer leaves them alone. The size is
    /// in megabytes, as [`format_ring_mb`] writes it.
    ring_mb: String,
    spill_path: String,
    config_edited: bool,
    /// Dropping what the service's ring dropped: see [`Self::tick_eviction`].
    eviction: Eviction,
    /// How wide the right end of the wide bar was a frame ago (the timer,
    /// More and the fullscreen button): the room the rest of the bar is
    /// kept out of. A guess before the first frame.
    bar_end_w: f32,
    /// The most events the page holds of the service's capture
    /// ([`page_event_cap`] of the memory it has), less in a test.
    page_event_cap: usize,
    /// The most of them in one lane: [`LANE_EVENT_CAP`], less in a test.
    lane_event_cap: usize,
    t0: f64,
    t1: f64,
    follow: bool,
    /// The window is following an edge that has stopped moving, and stops
    /// following when it gets there: the last of a replay, which ends on
    /// the capture's end and not a little short of it.
    follow_to_rest: bool,
    last_status_request: f64,
    last_process_request: f64,
    last_view_request: f64,
    view_width: u32,
    service_timeline: Option<TimelineJson>,
    service_frame: Option<ServiceFrame>,
    got_status: bool,
    /// The first process list arrived before status. Apply the idle demo
    /// default (pid 1) only once status says this is not a live capture.
    defer_default_pid: bool,
    http_ok: bool,
    ws_ok: bool,
    /// egui time at the start of this frame, for anything that needs "now"
    /// outside a place with a context.
    now_s: f64,
    /// Event-stream throughput: the inbox's cumulative byte count at the last
    /// reading, the bytes gathered in the current window, when the window
    /// began, and the smoothed rate shown next to the fps.
    ws_bytes_seen: u64,
    ws_window_bytes: u64,
    ws_window_start_s: f64,
    ws_rate_bps: f32,
    /// When the last /api/status answer arrived; the link is only "connected"
    /// while these keep coming.
    last_status_seen_s: f64,
    last_ws_retry_s: f64,
    ws_queue: std::collections::VecDeque<Vec<u8>>,
    /// When the stream's queue was last drained, on `dev::now_ns`; 0 before
    /// the first time. See [`ingest_budget_ns`].
    last_ingest_ns: u64,
    lod_label: &'static str,
    has_gpu: bool,
    /// The graphics backend wgpu actually chose: "WebGPU", "WebGL", or "none".
    /// Shown in the More menu so it is clear which path is live.
    gpu_backend: &'static str,
    tracks: TrackStrip,
    selected: Option<ScopePick>,
    hover: Option<ScopePick>,
    selected_thread: Option<(u32, u32)>,
    /// True while the self pane's timeline is drawing, so its rows stay out
    /// of the `__perfr_ui` readout.
    in_self_pane: bool,
    /// The flame graph's zoom: the path (child indices from the roots) of
    /// the bar a double-click made the root; empty when showing everything.
    flame_zoom: Vec<usize>,
    /// The report panel's function filter: rows whose name or module does
    /// not contain it are not shown, and a tree opens along the paths to
    /// the rows that do. C++ perfr's filter box over the sampling report.
    report_filter: String,
    /// A target crash blamed on a hook (from `/api/status`'s `hook_crash`),
    /// shown as a banner and a ☠ on the culprit row until dismissed.
    hook_crash: Option<HookCrash>,
    /// The raw `hook_crash` JSON last applied, so a dismissed banner does not
    /// return every status poll but a *new* crash does.
    hook_crash_seen: String,
    /// Function ids selected in a report by a left-drag, for a batch hook
    /// toggle. Keyed by id so a selection survives a re-sort or re-filter.
    report_selection: std::collections::HashSet<u64>,
    /// A left-drag selecting rows in progress: the anchor's y relative to the
    /// rows' top, and the selection to union with (the prior one under shift).
    report_drag: Option<(f32, std::collections::HashSet<u64>)>,
    /// The rows of the report tab drawn this frame, in view order, so Ctrl+C
    /// and the Copy button can lay the selection (or all of it) out as text.
    /// Written through `set_report_view`, which is how the Functions tab
    /// knows its own rows are no longer the ones held.
    report_view: crate::report_copy::ReportView,
    /// Characters the last report copy put on the clipboard, for the
    /// `report_copied` readout the harness asserts on.
    report_copied_chars: usize,
    /// Per-core busy fraction (0..1) over the visible window, for the htop-like
    /// utilization readout on each scheduler "Core N" header. Keyed by core id
    /// (`LaneKey::extra`), cached by window + throttled so it costs one pass
    /// over the scheduler lanes when the view settles, not once per frame.
    core_util: std::collections::HashMap<u8, f32>,
    core_util_key: Option<(u64, u64)>,
    core_util_at: f64,
    /// Frames still to repaint after a layout-changing event with no input
    /// behind it -- a stream file's end, which opens the report panel. The
    /// frame that uploads the instances in the new geometry must also be
    /// presented, and an idle page presents nothing more on its own.
    settle_frames: u8,
    /// The largest instance count uploaded so far, and whether the next
    /// frame must upload again. The first upload that grows the GPU buffer
    /// is not what the frame draws (a fresh buffer's first write, on the web
    /// backend, shows up one submit late): the page sat blank after a stream
    /// loaded until something else re-uploaded. Uploading once more the
    /// frame after growth is the fix, and costs a cached re-list.
    uploaded_prims_max: usize,
    reupload_next_frame: bool,
    /// The colour scheme this page draws in (`Theme::key`): the one it
    /// started with, then the last it was switched to. It is the active
    /// scheme, kept here because that one is the whole process's and the
    /// timeline's key is this page's.
    scheme: &'static str,
    /// What the last timeline payload decided, for `window.__perfr_sel`:
    /// a harness can see the LOD, the counts, the dest rect and the upload
    /// mode without reading pixels.
    draw_readout: String,
    /// When the capture began, from `CaptureStarted`; 0 until the service
    /// says. Published so a harness can check nothing precedes it.
    capture_start_ns: u64,
    /// The timer right of Record: how long the capture has been running,
    /// then how long it ran, until Clear or the next Record.
    capture_timer: CaptureTimer,
    /// The page opened a capture file (`?capture=<url>`) and has no
    /// service: nothing is polled, and the pills that need one are not
    /// shown. The static web site's mode.
    static_capture: Option<String>,
    /// Capture story: steps, camera, overlays. Empty until a `?story=`
    /// URL loads one or the reader opens Story from More.
    story: crate::story::StorySession,
    /// The `.perfr.stream` behind what is on screen, if it came from a file
    /// or URL: what Share posts, and why socket frames are not mixed in.
    held_stream: crate::share::HeldStream,
    /// A capture file that is still coming down, shown as it arrives.
    /// There is one only while `held_stream` is loading: that is where
    /// "a file is being read" is kept, and this is the file.
    stream_load: Option<StreamLoad>,
    /// The newest download whose server has answered. A failure of a later
    /// one is a file that never began to arrive.
    stream_begun: u64,
    /// How many times the backend was told to drop its capture downloads.
    dropped_capture_fetches: usize,
    /// How soon the next frame is wanted, in seconds, when nothing asks
    /// for one at once: a replay's next frame coming due.
    repaint_in_s: Option<f64>,
    /// `?replay=`: the speed a capture file is played in at. None shows it
    /// as fast as it arrives.
    replay_speed: Option<f64>,
    share_open: bool,
    /// Bumped when a share starts and when the capture is replaced, so a
    /// reply for an older click is dropped.
    share_gen: u64,
    share_ui: ShareUi,
    /// Bytes the confirm dialog is showing. Present from Confirm through a
    /// failed upload; cleared when the link arrives or the capture changes.
    share_draft: Option<ShareDraft>,
    /// What is in the dialog's name field: the name the capture will have
    /// on the site. Suggested when a share begins, and the reader's from
    /// then on. Empty leaves the naming to the website.
    share_name: String,
    /// Who `GET /api/me` says is signed in, if anyone.
    share_session: crate::share::ShareSession,
    /// Bearer from a login return's `#share_token=`, when the website sent one.
    share_token: Option<String>,
    /// A login popup is open. The dialog stays up and waits for the session.
    share_login_waiting: bool,
    /// The popup came back and the `/api/me` that follows has not answered yet.
    share_login_probe: bool,
    /// That check was still signed out (the cookie did not travel).
    share_login_returned: bool,
    /// The page origin is not the share host (the native service's viewer).
    share_cross_origin: bool,
    share_session_checked_at: f64,
    /// This load is the `next` of a same-tab sign-in. Open Share once the
    /// capture is in hand.
    share_resume: bool,
    /// Last frame's per-lane listing rows (TODO item 21); swapped with the
    /// self pane's like the rest of the timeline state.
    listing_cache: perfr_live_render::ListingCache,
    /// What `window.__perfr_ui` last said.
    ui_readout: String,
    /// What `window.__perfr_sel` last said, so it is only rewritten when the
    /// selection actually changes.
    sel_readout: String,
    last_instances: Vec<ScopeInstance>,
    last_layout: Vec<(LaneKey, f32)>,
    last_instanced_window: Option<(u64, u64, u32)>,
    /// The window the instances were listed for when it is wider than the
    /// view: `(t0, t1, width in points, the view span it was built for)`.
    /// A pan that stays inside it is a uniform change, not a re-walk.
    overscan_window: Option<(u64, u64, f32, u64)>,
    /// How far into the listing window the view's left edge sits, in
    /// points; 0 when the listing is the view.
    listing_pan_pts: f32,
    /// The pointer's x over the timeline body this frame, in body points:
    /// the cursor line and the value readouts follow it.
    hover_body_x: Option<f32>,
    /// The view span of the previous frame: overscan is only worth listing
    /// once the span holds still (a zoom changes it every frame).
    last_view_span: Option<u64>,
    last_dirty: Option<GpuDirtyKey>,
    last_lod: perfr_live_render::TimelineLod,
    /// The level of detail last decided, and what it was decided for: the
    /// window, the width, the index's revision and which timeline asked.
    lod_memo: Option<((u64, u64, usize, u64, bool), perfr_live_render::TimelineLod)>,
    /// Dest of the last painted frame; `TimelinePayload::Keep` reuses it.
    last_view: Option<ViewUniforms>,
    clip_labels: ClipLabelCache,
    skip_clip_labels: bool,
    /// Demo/capture end only. Not ring newest_end (pid 2/3).
    live_edge_ns: u64,
    slider_grab: Option<f32>,
    fps_ema: f32,
    fullscreen: bool,
    /// CSS Fullscreen API did not stick (typical iPhone). Hide chrome anyway.
    immersive: bool,
    pending_fs: u8,
    header_w: f32,
    was_narrow: bool,
    compact_user: bool,
    capture_user: bool,
    needs_repaint: bool,
    compact: bool,
    /// This page asked for a capture (Record, Demo, the benchmark) and has
    /// not stopped it. Only a request until `recording_confirmed`.
    recording: bool,
    /// A status has said the capture asked for is running. From then on a
    /// status saying nothing runs means it ended somewhere else, and
    /// `recording` goes with it; before, it only means the service is
    /// still starting (attaching can take seconds).
    recording_confirmed: bool,
    /// Whether a capture was active last frame, to catch the moment it ends
    /// (falling edge of capturing/recording) and land on the top-down tree.
    capture_was_active: bool,
    visible_count: u32,
    draw_label: String,
    visible_cache: Option<(u64, u64, u64, i32, u32)>,
    /// A widget held the keyboard focus when the last frame ended. egui
    /// takes the focus away on Escape before a frame's own code runs, so
    /// this is the only way to tell that an Escape was typed into a box.
    had_keyboard_focus: bool,
    search: String,
    search_ids: HashSet<u32>,
    /// Bumped each time `search_ids` changes: what the timeline's
    /// dirty key holds for the search. Never 0, which there means "off".
    search_gen: u64,
    search_resolved: String,
    search_intern_len: usize,
    /// The tracks box: words that a track's name must contain (any of them)
    /// to stay on the rail. Distinct from `search`, which greys scopes.
    track_filter: String,
    /// What the last `refresh_track_filter` was computed from: the words,
    /// the index's lane generation and the name tables' sizes.
    track_filter_key: Option<(String, u64, usize, usize)>,
    lane_scroll: f32,
    pending_vscroll: Option<f32>,
    vscroll: VScrollInertia,
    vscroll_max: f32,
    measure: Option<TimeMeasure>,
    /// Committed multi-select windows (shift-drag adds; a plain drag replaces).
    /// The report and trees aggregate over their union plus any in-progress drag.
    sample_sels: Vec<TimeMeasure>,
    /// The sampling report for the current selection, and the range it covers,
    /// so an unchanged selection is not refetched every frame.
    sampling: Option<crate::net::SamplingReport>,
    /// The committed selection the report reflects, as `(start, end, tid)`
    /// windows. Empty means the whole capture. Cached so an unchanged
    /// selection is not refetched each frame.
    sampling_ranges: Vec<(u64, u64, Option<u32>)>,
    /// When the report was last requested, to throttle requests mid-drag.
    last_report_request_s: f64,
    /// How often `request_reports` ran: the native `Net` sends and records
    /// nothing, so this is what a test can count.
    #[cfg(test)]
    report_requests: u32,
    /// How often the column LOD rasterized the view, for the same reason.
    #[cfg(test)]
    column_rasters: u32,
    /// Set when the selection was made on one thread's sample bar.
    /// Which of the four report views is showing.
    report_tab: ReportTab,
    /// Shared, not owned: the tree tabs and the flame graph each take a
    /// handle for the frame they draw, where they used to copy every node.
    tree: Option<Arc<crate::net::SamplingTree>>,
    /// Expanded tree nodes, keyed by their path of child indices. Kept per
    /// tab so switching top-down/bottom-up does not carry one view's
    /// expansion into the other's very different shape.
    tree_expanded: std::collections::HashSet<String>,
    /// The tree tabs' slider, as C++ perfr's CallTreeWidget has it: nodes
    /// over this share of the samples arrive expanded. 0 opens everything.
    tree_expand_threshold: f32,
    /// When a sample's callstack was last copied, for the "copied" note.
    callstack_copied_at: f64,
    modules: Option<crate::net::ModulesJson>,
    /// Previous frame's capturing flag, to catch the moment a capture stops.
    was_capturing: bool,
    /// A `?report=` deep link asks for the reports once the service answers.
    pending_report_request: bool,
    /// A `?collapse=scheduler` deep link, applied on the first status so the
    /// track strip exists to fold.
    pending_collapse_scheduler: bool,
    measure_dragging: bool,
    /// A primary-button drag that began on a sample bar: it selects samples
    /// instead of panning, for as long as the button is down.
    sample_drag: bool,
    /// A Ctrl+left-drag in progress: (start, current) in body-local points.
    /// While `Some`, that drag draws a rectangle over the scopes instead of
    /// panning; on release it copies them to the clipboard.
    rect_drag: Option<(Pos2, Pos2)>,
    /// The last committed marquee: kept drawn with its stats until cleared.
    rect_result: Option<RectResult>,
    /// When the last marquee was copied, for the "copied" flash.
    rect_copied_at: f64,
    /// Samples inside the current selection, counted from the viewer's own
    /// index, so a selection reads back immediately and without a service.
    local_sample_count: u64,
    idle_skip_chrome: bool,
    last_n_prims: u32,
    last_n_lanes_kept: u32,
    last_n_lanes_reused: u32,
    last_pool_wake_us: f32,
    last_pool_tail_us: f32,
    /// Whether the primitive listing walks lanes inline or on the pool, and
    /// the running wall time of each mode (us) that decides it. See
    /// `tune_listing_mode`.
    listing_inline: bool,
    /// This frame's period (egui's dt) and the previous frame's GPU callback
    /// CPU time, for the self profile's value lanes.
    frame_period_s: f32,
    last_gpu_prepare_us: f32,
    last_gpu_paint_us: f32,
    listing_frames: u32,
    listing_inline_ema_us: Option<f32>,
    listing_pool_ema_us: Option<f32>,
    self_profile: crate::self_pane::SelfProfile,
    self_pane_open: bool,
    /// The Benchmark window (More menu, F3): the service's fake-scope
    /// producer, with a rate knob that moves while it runs.
    bench_open: bool,
    /// About (More menu): the same version line `perfr --version` prints.
    about_open: bool,
    bench_threads: u32,
    bench_depth_min: u32,
    bench_depth_max: u32,
    /// Events per second, the slider's value; sent when it moves.
    bench_rate: f64,
    bench_rate_sent: f64,
    bench_sent_s: f64,
    bench_polled_s: f64,
    /// What `/api/bench` last said.
    bench_status: serde_json::Value,
    /// A capture bundle was posted to the service; the next CaptureFinished
    /// is its arrival, and the view fits to it.
    import_pending: bool,
    /// The opened capture's CaptureStarted has arrived; the first Status
    /// saying "not capturing" after it means its data is all here.
    import_started: bool,
    /// Hello frames seen: one per socket, plus one per server-side resync.
    hello_count: u64,
    /// The report panel is open by the user's hand, not just by a selection.
    report_open: bool,
    /// Only the automatic reveal on capture end moves the timeline.
    report_reveal_start: Option<f64>,
    /// The splitter was dragged to the right edge: the panel is hidden and
    /// a tab on the edge brings it back.
    report_collapsed: bool,
    /// A width to force on the panel next frame (restoring from an edge).
    report_w_override: Option<f32>,
    /// The panel's width last frame, for the readout.
    report_w_last: f32,
    /// The report panel's width as the user dragged it; None until then
    /// (a share of the screen). The panel is sized exactly to this and
    /// resized by the viewer's own handle, on the panel's side of the edge:
    /// egui's resize grab straddles the edge and sat over the timeline's
    /// scrollbar, and the two took turns owning the hover.
    report_w_user: Option<f32>,
    /// A splitter drag in progress: where inside the handle the press
    /// landed, so the panel edge tracks the pointer without a jump.
    report_splitter_grab: Option<f32>,
    /// egui's pointer state as JSON, for the harness: what a synthetic drag
    /// actually reached.
    pointer_readout: String,
    ui_tweaks: UiTweaks,
    /// The Live table over the whole capture, fed as events arrive.
    live_all: crate::live::LiveTable,
    /// The Live table over the current selection, rebuilt from the index
    /// when the selection or the data changes.
    live_sel: crate::live::LiveTable,
    live_sel_ranges: Vec<(u64, u64, Option<u32>)>,
    live_sel_events_seen: u64,
    live_sel_computed_s: f64,
    /// The Live row whose histogram is shown.
    live_focus: Option<crate::live::LiveKey>,
    /// A right-click on a scope: the pick and where the menu goes.
    scope_menu: Option<(ScopePick, Pos2)>,
    /// The flame bar under the pointer when it was right-clicked: function
    /// id, name, module. Latched because the pointer leaves the bar for the
    /// menu, and the menu stays up across frames.
    flame_menu: Option<(u64, String, String)>,
    /// The menu was opened this frame: the click that opened it must not
    /// count as a click outside it.
    scope_menu_fresh: bool,
    /// The report is over every instance of this scope (name id, name)
    /// rather than a time selection.
    scope_report: Option<(u32, String)>,
    /// The Compare tab: the baseline, how to compare, and the answer.
    compare: compare::CompareState,
    /// The self-profile pane's own timeline state. Drawn by the same
    /// `timeline()` as the capture: its fields are swapped into place for
    /// the duration of the pane's draw and swapped back after.
    self_tl: TimelineState,
    /// The last marquee was drawn in the Self pane, so the Selection tab
    /// reports its scopes (the viewer's own) rather than the capture's.
    rect_in_self_pane: bool,
    /// Which GPU timeline the current draw targets (0 capture, 1 self).
    gpu_slot: u8,
    /// `(canvas, rail)` colours to draw with instead of the theme's, so the
    /// self-profile pane reads as its own surface.
    canvas_override: Option<(Color32, Color32)>,
    capture_open: bool,
    process_filter: String,
    process_keyboard_pid: Option<u32>,
    opt_api: bool,
    opt_csw: bool,
    opt_thread_states: bool,
    opt_sampling: bool,
    /// The Node Health track: the machine's CPU, memory, pressure, disks,
    /// network and GPU, sampled by the service twice a second.
    opt_health: bool,
    /// Sample the processes the captured ones launch.
    opt_children: bool,
    /// Python frames, thread names and the GIL row when the target is a
    /// Python program.
    opt_python: bool,
    /// COLLECT, Output: what the program prints, as log lines.
    /// Off until asked for: the service loads an agent into the program.
    opt_output: bool,
    /// COLLECT, GPU: the kernels the program's GPU runs, under the threads
    /// that launched them. Off until asked for, as Output is.
    opt_gpu: bool,
    sample_period_ms: String,
    unwind_dwarf: bool,
    user_space_hooks: bool,
    /// The kernel-side duplicate-uprobe filter; off to see the ghosts.
    uprobe_duplicate_filter: bool,
    /// Auto-profiling: the service hooks what the samples point at, within
    /// a scopes-a-second budget. Sent with Record; switched live mid-capture.
    auto_profile: bool,
    /// Off by default: see StartBody::show_all_processes.
    show_all_processes: bool,
    symbols: SymbolsStatusJson,
    symbols_started_s: f64,
    /// Every function the service indexed for `functions_pid`, for the
    /// Functions view.
    functions: Vec<FunctionHit>,
    /// Bumped whenever `functions` changes.
    functions_gen: u64,
    functions_view: FunctionsView,
    functions_pid: Option<u32>,
    /// How many functions the service has for `functions_pid`; more than
    /// `functions.len()` when the list was capped and the rest is reached
    /// by searching the service.
    functions_total: usize,
    /// The filter text last sent to the service's search, so the same words
    /// are not asked again every frame.
    functions_server_query: String,
    functions_requested: bool,
    /// List every function, not the first 500 matches.
    functions_show_all: bool,
    /// Flat report sort: column index (hooked, self, incl, function, module) and descending.
    flat_sort: (u8, bool),
    tree_sort: (u8, bool),
    module_sort: (u8, bool),
    live_sort: (u8, bool),
    /// The Live table's row order as last sorted, by key. While a capture
    /// runs the rows are re-sorted once a second, not every frame -- a table
    /// whose rows swap places sixty times a second cannot be read -- and once
    /// more when the capture finishes. Between sorts, rows keep this order
    /// and new ones join at the bottom.
    live_order: Vec<crate::live::LiveKey>,
    live_order_sorted_s: f64,
    /// The sort the held order was computed under; a header click re-sorts
    /// at once.
    live_order_sort: (u8, bool),
    /// The capture just ended: sort one last time, whatever the clock says.
    live_resort_pending: bool,
    /// The code views' state: the source document, the disassembly, how
    /// they read, the rows built from them, and what went wrong.
    code_doc: Option<crate::code::CodeDoc>,
    code_disasm: Option<crate::code::Disassembly>,
    code_mode: crate::code::CodeMode,
    code_rows: Vec<crate::code::CodeRow>,
    /// (mode, doc identity, disassembly identity) the rows were built for.
    code_rows_key: (u8, usize, u64),
    code_error: String,
    code_loading: bool,
    /// Row to scroll into view once, after a load.
    code_scroll_to: Option<usize>,
    /// Characters last copied from the code view (the Copy button), for the
    /// `code.copied` readout the e2e harness asserts on.
    code_copied_chars: usize,
    /// Functions view sort: column index (hooked, function, size, module) and descending.
    functions_sort: (u8, bool),
    selected_hooks: Vec<FunctionHit>,
    presets: crate::presets::State,
    /// The track order file: matched processes lead the rail (see `track_order`).
    track_order: crate::track_order::State,
    /// When the file-given process priorities were last recomputed from the
    /// process names, which the service refreshes about once a second.
    track_order_applied_s: f64,
    /// The rail orders: the capture's own and the one remembered for the
    /// target (see `track_order::Arranging`).
    arranging: crate::track_order::Arranging,
    last_symbol_poll: f64,
    loaded_symbol_pid: Option<u32>,
    /// Chrome-trace file session (not Demo, not the 64 MB ring).
    trace_load: Option<TraceLoad>,
    trace_name: Option<String>,
    /// Real timed-event cluster (ignores metadata ts=0). Drives first paint,
    /// the slider, pan clamp, and Home / ruler double-click fit.
    content_t0: Option<f64>,
    content_t1: Option<f64>,
    /// User zoomed/panned during load — do not snap back to fit on EOF.
    user_set_view: bool,
    trace_args: HashMap<ArgKey, u32>,
    trace_flows: Vec<FlowEdge>,
    thread_names: HashMap<(u32, u32), String>,
    /// What the capture says of its machine's cores, and the mark each
    /// scheduler lane carries for it.
    core_marks: crate::cores::CoreMarks,
    /// The machines of the capture (`CpuTopology`), and what the lanes draw
    /// of them. Empty when the capture did not record one.
    machines: crate::machine::Machines,
    /// The diagram of those machines, opened from the scheduler header.
    cpu_diagram: bool,
    /// The lane whose detail a click last copied, and when: its tooltip
    /// says so for a moment.
    core_copied: Option<(u16, f64)>,
    /// The widths of the scheduler lanes' two label columns, the core and
    /// the thread of it, and what they were measured for: the machines,
    /// the number of lanes, the pixel ratio.
    lane_label_w: Option<((u64, usize, u32), (f32, f32))>,
    trace_processes: Vec<ProcessJson>,
    /// Log window: lines in the visible range, or the lines inside a clicked
    /// scope.
    log_ui: crate::logs::LogUi,
    /// Which series of frames the strip under the ruler and the bands behind
    /// the timeline show, for a capture of a program that marks its frames.
    /// Chosen for the user until they pick another; `None` until there is one.
    frame_series: Option<LaneKey>,
    /// That strip's bars, kept from one draw to the next.
    frame_strip: crate::frame_marks::StripMemo,
    /// The drag of the timeline's window on that strip, while one is held.
    frame_strip_grab: Option<crate::frame_marks::Grab>,
    /// A `perf.data` that waits for the service's first status; see
    /// `perf_data_waits_for_status`.
    held_perf_data: Option<egui::DroppedFile>,
    #[cfg(target_arch = "wasm32")]
    pending_file: chrome_load::PendingFile,
    /// The file `?trace=` named. Apart from `pending_file`: the reader
    /// chose that one, and whoever wrote the link chose this one.
    #[cfg(target_arch = "wasm32")]
    query_file: chrome_load::PendingFile,
    /// How many times this page asked the service to stop recording.
    #[cfg(test)]
    stop_requests: usize,
}

/// A committed rectangle ("marquee") selection: what to keep drawing, the stats
/// to show beside it, and the full breakdown for the summary pane. The scopes
/// themselves went to the clipboard on release; the same text is kept here so
/// the right-side pane can show it and re-copy it. The horizontal extent is
/// stored as a time span, so the rectangle stays locked to the capture under a
/// pan or zoom; the vertical extent is body-local, so it tracks the lanes as
/// they scroll.
#[derive(Clone, Debug, Default)]
struct RectResult {
    t0_ns: u64,
    t1_ns: u64,
    y0: f32,
    y1: f32,
    stats: crate::rect_select::RectStats,
    /// The detailed plain-text report (per-function, per-thread, per-scope),
    /// identical to what went to the clipboard.
    report_text: String,
    /// The report's rows, to write again for the pane at its width.
    report: crate::rect_select::Report,
    /// The report as the pane shows it, with the name column it was written
    /// for: long names elided so the numbers after them stay in view.
    screen_text: (usize, String),
    /// The samples inside the rectangle, which the sampling report is now
    /// over, and how many threads' tracks it crosses.
    samples: u64,
    sampled_threads: usize,
}

/// A marquee's stats for `window.__perfr_sel`, or null.
fn rect_json(rect: &Option<RectResult>) -> String {
    match rect {
        Some(r) => format!(
            "{{\"count\":{},\"functions\":{},\"threads\":{},\"total_ns\":{},\"window_ns\":{},\"samples\":{},\"sampled_threads\":{}}}",
            r.stats.count, r.stats.functions, r.stats.threads, r.stats.total_ns, r.stats.window_ns,
            r.samples, r.sampled_threads,
        ),
        None => "null".to_string(),
    }
}

/// Right-drag measure: two capture-clock timestamps (`CaptureWindow`).
#[derive(Clone, Copy, Debug)]
struct TimeMeasure {
    start_ns: u64,
    stop_ns: u64,
    label_y: f32,
    /// The thread whose sample bar the drag began on, if it began on one.
    ///
    /// perfr's `CallstackThreadBar::SelectCallstacks` selects the callstack
    /// events *of that tid* in the range; only the all-threads bar selects
    /// across the process. Dragging anywhere else keeps the process-wide
    /// meaning, which is what the ruler and the empty space below tracks do.
    sample_tid: Option<u32>,
    /// Selected by the rectangle, one for each thread it crosses, not by a
    /// drag along the time axis: it goes when the rectangle does, and is
    /// drawn on its thread's sample bar or not at all.
    from_rect: bool,
}

/// The four ways perfr lets you read a capture's samples.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReportTab {
    /// Flat: one row per function, self and inclusive. Answers "what is hot".
    Flat,
    /// Callers above callees, grouped by thread. Answers "what does this
    /// program do".
    TopDown,
    /// Callees above callers. Answers "what should I fix", which is why
    /// perfr opens on it once you know a function is hot.
    BottomUp,
    /// The modules the target mapped, and how many symbols each gave up.
    Modules,
    /// The top-down tree as a flame graph: width is inclusive samples,
    /// nesting is the call path. Linked to the timeline both ways: a bar
    /// click highlights every instance of that function, the selected
    /// scope on the timeline outlines its bars (TODO item 17).
    Flame,
    /// perfr's Live tab: every scope seen so far with count, total, average,
    /// min, max and standard deviation, plus what the samples are doing --
    /// updated as the capture runs, computed in the viewer from its own
    /// index, no request to the service.
    Live,
    /// Every function of the selected process, with a hooked column: C++
    /// perfr's Functions view, where dynamic instrumentation is chosen.
    Functions,
    /// The code views: a source file, a function's disassembly, or the
    /// two interleaved (TODO item 30).
    Code,
    Inspector,
    Selection,
    /// What changed between this capture and another (`app/compare.rs`).
    Compare,
}

impl ReportTab {
    /// The `?report=` values, matching the API's mode strings where they
    /// overlap so one vocabulary covers both.
    fn from_query(value: &str) -> Option<ReportTab> {
        match value {
            "flat" => Some(ReportTab::Flat),
            "top_down" | "topdown" => Some(ReportTab::TopDown),
            "bottom_up" | "bottomup" => Some(ReportTab::BottomUp),
            "modules" => Some(ReportTab::Modules),
            "live" => Some(ReportTab::Live),
            "flame" => Some(ReportTab::Flame),
            "functions" => Some(ReportTab::Functions),
            "code" => Some(ReportTab::Code),
            "inspector" => Some(ReportTab::Inspector),
            "selection" => Some(ReportTab::Selection),
            "compare" | "diff" => Some(ReportTab::Compare),
            _ => None,
        }
    }

    fn needs_service(self) -> bool {
        matches!(self, Self::Modules | Self::Functions | Self::Code | Self::Compare)
    }

    fn label(self) -> &'static str {
        match self {
            ReportTab::Flat => "Flat",
            ReportTab::TopDown => "Top-down",
            ReportTab::BottomUp => "Bottom-up",
            ReportTab::Modules => "Modules",
            ReportTab::Live => "Live",
            ReportTab::Flame => "Flame",
            ReportTab::Functions => "Functions",
            ReportTab::Code => "Code",
            ReportTab::Inspector => "Inspector",
            ReportTab::Selection => "Selection",
            ReportTab::Compare => "Compare",
        }
    }

    fn mode(self) -> &'static str {
        match self {
            ReportTab::BottomUp => "bottom_up",
            _ => "top_down",
        }
    }

    /// Whether the tab shows the sampling report over the selection.
    fn reads_samples(self) -> bool {
        matches!(self, ReportTab::Flat | ReportTab::Flame | ReportTab::TopDown | ReportTab::BottomUp)
    }
}

/// Everything `timeline()` reads and writes that belongs to one timeline
/// rather than to the app: the index, the window, the track strip, the GPU
/// dirty key, the selection. The capture's lives directly on the app (it
/// always did); the self-profile pane's lives in one of these and is swapped
/// into the app's fields while the pane draws, so both are drawn by one
/// `timeline()` with no second copy of the code.
pub struct TimelineState {
    index: TrackIndex,
    t0: f64,
    t1: f64,
    follow: bool,
    tracks: TrackStrip,
    selected: Option<ScopePick>,
    hover: Option<ScopePick>,
    selected_thread: Option<(u32, u32)>,
    last_instances: Vec<ScopeInstance>,
    last_layout: Vec<(LaneKey, f32)>,
    last_instanced_window: Option<(u64, u64, u32)>,
    /// The window the instances were listed for when it is wider than the
    /// view: `(t0, t1, width in points, the view span it was built for)`.
    /// A pan that stays inside it is a uniform change, not a re-walk.
    overscan_window: Option<(u64, u64, f32, u64)>,
    /// How far into the listing window the view's left edge sits, in
    /// points; 0 when the listing is the view.
    listing_pan_pts: f32,
    /// The pointer's x over the timeline body this frame, in body points:
    /// the cursor line and the value readouts follow it.
    hover_body_x: Option<f32>,
    /// The view span of the previous frame: overscan is only worth listing
    /// once the span holds still (a zoom changes it every frame).
    last_view_span: Option<u64>,
    last_dirty: Option<GpuDirtyKey>,
    last_lod: perfr_live_render::TimelineLod,
    last_view: Option<ViewUniforms>,
    clip_labels: ClipLabelCache,
    live_edge_ns: u64,
    slider_grab: Option<f32>,
    visible_count: u32,
    draw_label: String,
    visible_cache: Option<(u64, u64, u64, i32, u32)>,
    lane_scroll: f32,
    pending_vscroll: Option<f32>,
    vscroll: VScrollInertia,
    vscroll_max: f32,
    measure: Option<TimeMeasure>,
    sample_sels: Vec<TimeMeasure>,
    measure_dragging: bool,
    rect_drag: Option<(Pos2, Pos2)>,
    rect_result: Option<RectResult>,
    rect_copied_at: f64,
    content_t0: Option<f64>,
    content_t1: Option<f64>,
    user_set_view: bool,
    /// Last frame's per-lane listing rows, reused for the lanes that did
    /// not change (TODO item 21).
    listing_cache: perfr_live_render::ListingCache,
}

impl TimelineState {
    fn fresh() -> Self {
        TimelineState {
            index: TrackIndex::default(),
            t0: 0.0,
            t1: FOLLOW_NS,
            follow: true,
            tracks: TrackStrip::default(),
            selected: None,
            hover: None,
            selected_thread: None,
            last_instances: Vec::new(),
            last_layout: Vec::new(),
            last_instanced_window: None,
            overscan_window: None,
            listing_pan_pts: 0.0,
            hover_body_x: None,
            last_view_span: None,
            last_dirty: None,
            last_lod: perfr_live_render::TimelineLod::PixelColumns,
            last_view: None,
            clip_labels: ClipLabelCache::default(),
            live_edge_ns: 0,
            slider_grab: None,
            visible_count: 0,
            draw_label: String::new(),
            visible_cache: None,
            lane_scroll: 0.0,
            pending_vscroll: None,
            vscroll: VScrollInertia::default(),
            vscroll_max: 0.0,
            measure: None,
            sample_sels: Vec::new(),
            measure_dragging: false,
            rect_drag: None,
            rect_result: None,
            rect_copied_at: -10.0,
            content_t0: None,
            content_t1: None,
            user_set_view: false,
            listing_cache: perfr_live_render::ListingCache::default(),
        }
    }
}

impl PerfrLiveApp {
    /// Exchanges the app's timeline fields with `other`'s. Called twice
    /// around the self pane's draw: in, then out.
    fn swap_timeline_state(&mut self, other: &mut TimelineState) {
        std::mem::swap(&mut self.index, &mut other.index);
        std::mem::swap(&mut self.t0, &mut other.t0);
        std::mem::swap(&mut self.t1, &mut other.t1);
        std::mem::swap(&mut self.follow, &mut other.follow);
        std::mem::swap(&mut self.tracks, &mut other.tracks);
        std::mem::swap(&mut self.selected, &mut other.selected);
        std::mem::swap(&mut self.hover, &mut other.hover);
        std::mem::swap(&mut self.selected_thread, &mut other.selected_thread);
        std::mem::swap(&mut self.last_instances, &mut other.last_instances);
        std::mem::swap(&mut self.last_layout, &mut other.last_layout);
        std::mem::swap(&mut self.last_instanced_window, &mut other.last_instanced_window);
        std::mem::swap(&mut self.overscan_window, &mut other.overscan_window);
        std::mem::swap(&mut self.listing_pan_pts, &mut other.listing_pan_pts);
        std::mem::swap(&mut self.hover_body_x, &mut other.hover_body_x);
        std::mem::swap(&mut self.last_view_span, &mut other.last_view_span);
        std::mem::swap(&mut self.last_dirty, &mut other.last_dirty);
        std::mem::swap(&mut self.last_lod, &mut other.last_lod);
        std::mem::swap(&mut self.last_view, &mut other.last_view);
        std::mem::swap(&mut self.clip_labels, &mut other.clip_labels);
        std::mem::swap(&mut self.live_edge_ns, &mut other.live_edge_ns);
        std::mem::swap(&mut self.slider_grab, &mut other.slider_grab);
        std::mem::swap(&mut self.visible_count, &mut other.visible_count);
        std::mem::swap(&mut self.draw_label, &mut other.draw_label);
        std::mem::swap(&mut self.visible_cache, &mut other.visible_cache);
        std::mem::swap(&mut self.lane_scroll, &mut other.lane_scroll);
        std::mem::swap(&mut self.pending_vscroll, &mut other.pending_vscroll);
        std::mem::swap(&mut self.listing_cache, &mut other.listing_cache);
        std::mem::swap(&mut self.vscroll, &mut other.vscroll);
        std::mem::swap(&mut self.vscroll_max, &mut other.vscroll_max);
        std::mem::swap(&mut self.measure, &mut other.measure);
        std::mem::swap(&mut self.sample_sels, &mut other.sample_sels);
        std::mem::swap(&mut self.measure_dragging, &mut other.measure_dragging);
        std::mem::swap(&mut self.rect_drag, &mut other.rect_drag);
        std::mem::swap(&mut self.rect_result, &mut other.rect_result);
        std::mem::swap(&mut self.rect_copied_at, &mut other.rect_copied_at);
        std::mem::swap(&mut self.content_t0, &mut other.content_t0);
        std::mem::swap(&mut self.content_t1, &mut other.content_t1);
        std::mem::swap(&mut self.user_set_view, &mut other.user_set_view);
    }

    fn canvas_color(&self) -> Color32 {
        self.canvas_override
            .map(|(c, _)| c)
            .unwrap_or_else(|| theme::timeline_canvas(false))
    }

    /// Which threads draw in colour: the selected thread if one is
    /// selected (by its header, or through a selected scope), else the
    /// capture's target process, else everything. C++ perfr's rule.
    ///
    /// The target is the one a capture file names, and the process picked
    /// here otherwise: for the service's own capture, and for a file saved
    /// before files named their target, which on a service's page is most
    /// often the capture that was just made of that process.
    fn thread_focus(&self) -> ThreadFocus {
        let target = self
            .file_target()
            .or(self.selected_pid)
            .filter(|_| !self.status.demo && self.trace_name.is_none());
        thread_focus_from(self.selected_thread, self.selected, target)
    }

    /// The process a capture file says it is a capture of, while that file
    /// is being read or is what is on screen. A file is read with no
    /// service to ask, or with one whose own capture is another: its start
    /// frame is all that says whose threads the capture is about.
    fn file_target(&self) -> Option<u32> {
        self.stream_target
            .filter(|_| self.held_stream.is_loading() || self.held_stream.is_local())
    }

    /// Hands the selection to the page as `window.__perfr_sel`, so a harness
    /// driving the viewer headless can check what a click selected without
    /// reading pixels. Written only when it changes.
    // One line of JSON, each field formatted next to the others: hoisting
    // the nested `format!`s into locals would only move them out of order.
    #[allow(clippy::format_in_format_args)]
    fn publish_selection(&mut self) {
        let focus = self.thread_focus();
        // Same string `perfr --version` prints. A harness reads it as `build`.
        let build = perfr_build_info::version_line();
        let text = format!(
            "{{\"thread\":{},\"scope\":{},\"focus\":{},\"measure\":{},\"ranges\":[{}],\"report_open\":{},\"tweaks\":{},\"tab\":\"{}\",\"hellos\":{},\"wire\":{},\"ws_bps\":{:.0},\"report_w\":{:.0},\"report_collapsed\":{},\"scope_menu\":{},\"scope_report\":{},\"view\":[{:.0},{:.0}],\"content\":{},\"events\":{},\"hooks\":[{}],\"capture_start\":{},\"report_filter\":{},\"track_filter\":{},\"prims\":{},\"flame_zoom\":{},\"selected_pid\":{},\"also_pids\":[{}],\"recording\":{},\"capture_elapsed\":{:.3},\"pointer\":{},\"build\":{},\"draw\":{},\"code\":{},\"rect\":{},\"rect_self\":{},\"theme\":{},\"renderer\":{},\"report_copied\":{},\"report_sel\":{},\"stream_bytes\":{},\"ring_bytes\":{},\"evicted_before\":{},\"evicted_done\":{},\"wasm_mem\":{:.0}}}",
            match self.selected_thread {
                Some((p, t)) => format!("[{p},{t}]"),
                None => "null".to_string(),
            },
            match self.selected {
                Some(s) => format!("[{},{},{}]", s.pid, s.tid, s.kind),
                None => "null".to_string(),
            },
            match focus.selected {
                Some((p, t)) => format!("[{p},{t}]"),
                None => "null".to_string(),
            },
            self.measure.is_some(),
            self.sample_ranges()
                .iter()
                .map(|(a, b, tid)| match tid {
                    Some(t) => format!("[{a},{b},{t}]"),
                    None => format!("[{a},{b},null]"),
                })
                .collect::<Vec<_>>()
                .join(","),
            self.report_open,
            // `tweaks`: a window that is part of the settings now. The key
            // stays for the harnesses that read it.
            false,
            self.report_tab.label(),
            self.hello_count,
            json_str(&self.status.wire),
            self.ws_rate_bps,
            self.report_w_last,
            self.report_collapsed,
            match &self.scope_menu {
                Some((pick, _)) => format!("[{},{},{}]", pick.pid, pick.tid, pick.kind),
                None => "null".to_string(),
            },
            match &self.scope_report {
                Some((id, name)) => format!("[{id},{}]", json_str(name)),
                None => "null".to_string(),
            },
            self.t0,
            self.t1,
            match self.content_span() {
                Some((a, b)) => format!("[{a:.0},{b:.0}]"),
                None => "null".to_string(),
            },
            self.index.event_count(),
            self.selected_hooks
                .iter()
                .map(|h| h.function_id.to_string())
                .collect::<Vec<_>>()
                .join(","),
            self.capture_start_ns,
            json_str(&self.report_filter),
            json_str(&self.track_filter),
            self.last_n_prims,
            self.flame_zoom.len(),
            match self.selected_pid { Some(p) => p.to_string(), None => "null".to_string() },
            self.also_pids.iter().map(|pid| pid.to_string()).collect::<Vec<_>>().join(","),
            self.recording || self.status.capturing,
            self.capture_timer.shown_s,
            self.pointer_readout.clone(),
            json_str(&build),
            if self.draw_readout.is_empty() { "null" } else { self.draw_readout.as_str() },
            format!(
                "{{\"mode\":\"{}\",\"rows\":{},\"source\":{},\"disasm\":{},\"instructions\":{},\"error\":{},\"loading\":{},\"copied\":{}}}",
                self.code_mode.label(),
                self.code_rows.len(),
                json_str(self.code_doc.as_ref().map(|d| d.path.as_str()).unwrap_or("")),
                json_str(self.code_disasm.as_ref().map(|d| d.function.name.as_str()).unwrap_or("")),
                self.code_disasm.as_ref().map(|d| d.lines.len()).unwrap_or(0),
                json_str(&self.code_error),
                self.code_loading,
                self.code_copied_chars,
            ),
            rect_json(&self.rect_result),
            rect_json(&self.self_tl.rect_result),
            json_str(perfr_live_event::theme::active().key),
            json_str(self.gpu_backend),
            self.report_copied_chars,
            self.report_selection.len(),
            self.status.stream_bytes,
            self.status.ring_bytes,
            self.status.evicted_before_ns,
            self.eviction.done_ns,
            // The page's memory, for a harness that fills the ring. It
            // grows a page of 64 KiB at a time and never shrinks, so it
            // seldom changes the readout; a native build has no such
            // number and says 0.
            if cfg!(target_arch = "wasm32") { wasm_mem_bytes().unwrap_or(0.0) } else { 0.0 },
        );
        if text == self.sel_readout {
            return;
        }
        self.sel_readout = text;
        #[cfg(target_arch = "wasm32")]
        if let Some(win) = web_sys::window() {
            let _ = js_sys::Reflect::set(
                &win,
                &wasm_bindgen::JsValue::from_str("__perfr_sel"),
                &wasm_bindgen::JsValue::from_str(&self.sel_readout),
            );
        }
    }

    /// Hands this frame's pill and track-row rectangles to the page as
    /// `window.__perfr_ui`, a JSON list of `[label, x, y, w, h]`.
    fn publish_ui_rects(&mut self) {
        let mut text = take_ui_rects_json();
        if text == self.ui_readout {
            // Nothing moved: the next frame writes into this buffer rather
            // than growing a new one to the same size.
            text.clear();
            UI_RECTS.with(|v| *v.borrow_mut() = text);
            return;
        }
        self.ui_readout = text;
        #[cfg(target_arch = "wasm32")]
        if let Some(win) = web_sys::window() {
            let _ = js_sys::Reflect::set(
                &win,
                &wasm_bindgen::JsValue::from_str("__perfr_ui"),
                &wasm_bindgen::JsValue::from_str(&self.ui_readout),
            );
        }
    }

    /// Drops the scope pick, the selected thread and the measure: what
    /// Escape and a click on nothing do.
    fn clear_selection(&mut self) {
        self.selected = None;
        self.selected_thread = None;
        self.measure = None;
        self.scope_menu = None;
        self.log_ui.scope = None;
        if self.scope_report.take().is_some() {
            self.sampling_ranges.clear();
            self.request_reports();
        }
    }

    fn rail_color(&self) -> Color32 {
        self.canvas_override.map(|(_, r)| r).unwrap_or(theme::RAIL())
    }

    /// Picks inline vs. pool for the next primitive listing from what each
    /// actually cost. `wall_us` is this frame's walk, dispatch to join, in the
    /// mode that was used. Each mode keeps a running average; every
    /// `LISTING_PROBE_FRAMES` the other mode runs once so its average stays
    /// current, and the cheaper one wins. On a small window the pool's
    /// hand-off and join cost many times the walk they parallelise, on a big
    /// one the workers win by a lot; measuring is the only way to know which
    /// window this is.
    fn tune_listing_mode(&mut self, wall_us: f32) {
        let mix = |ema: &mut Option<f32>| {
            *ema = Some(match *ema {
                Some(e) => e * 0.8 + wall_us * 0.2,
                None => wall_us,
            })
        };
        if self.listing_inline {
            mix(&mut self.listing_inline_ema_us);
        } else {
            mix(&mut self.listing_pool_ema_us);
        }
        self.listing_frames = self.listing_frames.wrapping_add(1);
        let probe = self.listing_frames % LISTING_PROBE_FRAMES == 0;
        self.listing_inline = match (self.listing_inline_ema_us, self.listing_pool_ema_us) {
            // Each mode unmeasured until tried once.
            (None, _) => true,
            (_, None) => false,
            (Some(inline), Some(pool)) => {
                let cheaper_inline = inline < pool;
                if probe {
                    !cheaper_inline
                } else {
                    cheaper_inline
                }
            }
        };
    }
}

impl PerfrLiveApp {
    /// Low-frequency diagnostic counters for the native live-load harness.
    /// Frame timings are measured by the harness outside update().
    #[cfg(feature = "native")]
    pub fn profile_readout(&self) -> serde_json::Value {
        serde_json::json!({
            "events": self.index.event_count(),
            "bounds": self.index.time_bounds(),
            "wire_bytes": self.ws_bytes_seen,
            "queued_messages": self.ws_queue.len(),
            "queued_bytes": self.ws_queue.iter().map(Vec::len).sum::<usize>(),
            "primitives": self.last_n_prims,
            "gpu_prepare_us": self.last_gpu_prepare_us,
            "gpu_paint_us": self.last_gpu_paint_us,
            "error": self.error,
        })
    }

    /// What the timeline's GPU callback took on the frame before this one,
    /// in microseconds of CPU time: preparing (the uploads) and painting.
    /// Cheap enough to read every frame.
    #[cfg(feature = "native")]
    pub fn gpu_times_us(&self) -> (f32, f32) {
        (self.last_gpu_prepare_us, self.last_gpu_paint_us)
    }

    pub fn new(cc: &eframe::CreationContext<'_>, host: Host) -> Self {
        fonts::install(&cc.egui_ctx);
        // Pick the colour scheme before building visuals from it: `?theme=`
        // wins (a shared link or screenshot pins the look), else the reader's
        // saved choice, else Nord. A stored `perfr` is kept; only a missing
        // key gets the default. The active scheme is already Nord, so a fresh
        // load does not paint the old palette and then correct it.
        if let Some(key) = crate::dev::query_theme_from_location().or_else(read_saved_theme) {
            perfr_live_event::theme::set_active_by_key(&key);
        }
        apply_perfr_visuals(&cc.egui_ctx);
        // Half a second between the clicks of a double-click (the desktop
        // default on Windows and GNOME; egui's 0.3 s is tight over a slow frame).
        cc.egui_ctx.options_mut(|o| o.input_options.max_double_click_delay = 0.5);
        let intern = InternTable::default();
        let static_capture = crate::dev::query_capture_url_from_location();
        let share_cross_origin = host.share() && crate::share::share_is_cross_origin(
            &crate::dev::location_href(),
            &crate::share::resolve_share_base(&crate::dev::location_search()),
        );
        let net = (host.connect)(static_capture.as_deref());
        let (share_token, share_resume) = net.stored_share_auth();
        let mut story = crate::story::StorySession::from_query(
            crate::dev::query_story_url_from_location().as_deref(),
            crate::dev::query_chrome_compact_from_location(),
        );
        if let Some(url) = story.take_fetch() {
            net.fetch_story(&url);
        }
        let mut has_gpu = false;
        let mut gpu_backend = "none";
        if let Some(rs) = &cc.wgpu_render_state {
            let mut renderer = rs.renderer.write();
            renderer.callback_resources.insert(TimelineGpuSlot::new(
                TimelineGpu::init(&rs.device, rs.target_format),
                TimelineGpu::init(&rs.device, rs.target_format),
            ));
            has_gpu = true;
            gpu_backend = match rs.adapter.get_info().backend {
                eframe::wgpu::Backend::BrowserWebGpu => "WebGPU",
                eframe::wgpu::Backend::Gl => "WebGL",
                other => other.to_str(),
            };
        }
        Self {
            index: TrackIndex::default(),
            intern,
            leftover: Vec::new(),
            frames_skipped: 0,
            ws_incompatible: None,
            net,
            host: host.clone(),
            processes: Vec::new(),
            selected_pid: None,
            also_pids: Vec::new(),
            adopted_target_pid: None,
            stream_target: None,
            last_activity_sort_s: -1.0e9,
            server_settings: None,
            status: StatusJson::default(),
            error: String::new(),
            notice: None,
            ring_mb: String::new(),
            eviction: Eviction::default(),
            bar_end_w: 160.0,
            page_event_cap: page_event_cap(page_memory_limit()),
            lane_event_cap: LANE_EVENT_CAP,
            spill_path: String::new(),
            config_edited: false,
            t0: 0.0,
            t1: FOLLOW_NS,
            follow: true,
            follow_to_rest: false,
            last_status_request: -1.0,
            last_process_request: -1.0,
            last_view_request: -1.0,
            view_width: 1280,
            service_timeline: None,
            service_frame: None,
            got_status: false,
            defer_default_pid: false,
            http_ok: false,
            ws_ok: false,
            now_s: 0.0,
            ws_bytes_seen: 0,
            ws_window_bytes: 0,
            ws_window_start_s: -1.0,
            ws_rate_bps: 0.0,
            last_status_seen_s: -1.0,
            last_ws_retry_s: -1.0,
            ws_queue: std::collections::VecDeque::new(),
            last_ingest_ns: 0,
            lod_label: "",
            has_gpu,
            gpu_backend,
            tracks: TrackStrip::default(),
            selected: None,
            hover: None,
            selected_thread: None,
            sel_readout: String::new(),
            last_instances: Vec::new(),
            last_layout: Vec::new(),
            last_instanced_window: None,
            overscan_window: None,
            listing_pan_pts: 0.0,
            hover_body_x: None,
            last_view_span: None,
            last_dirty: None,
            last_lod: perfr_live_render::TimelineLod::PixelColumns,
            lod_memo: None,
            last_view: None,
            clip_labels: ClipLabelCache::default(),
            skip_clip_labels: false,
            live_edge_ns: 0,
            slider_grab: None,
            fps_ema: 0.0,
            fullscreen: false,
            immersive: false,
            pending_fs: 0,
            header_w: HEADER_W_WIDE,
            was_narrow: false,
            compact_user: false,
            capture_user: false,
            needs_repaint: false,
            compact: false,
            recording: false,
            recording_confirmed: false,
            capture_was_active: false,
            visible_count: 0,
            draw_label: String::new(),
            visible_cache: None,
            had_keyboard_focus: false,
            search: String::new(),
            search_ids: HashSet::new(),
            search_gen: 1,
            search_resolved: String::new(),
            search_intern_len: 0,
            track_filter: crate::dev::query_track_filter_from_location().unwrap_or_default(),
            track_filter_key: None,
            lane_scroll: 0.0,
            pending_vscroll: None,
            vscroll: VScrollInertia::default(),
            vscroll_max: 0.0,
            measure: None,
            sample_sels: Vec::new(),
            sampling: None,
            sampling_ranges: Vec::new(),
            last_report_request_s: 0.0,
            #[cfg(test)]
            report_requests: 0,
            #[cfg(test)]
            column_rasters: 0,
            report_tab: crate::dev::query_report_tab_from_location()
                .and_then(|v| ReportTab::from_query(&v))
                .filter(|tab| (host.service() && static_capture.is_none()) || !tab.needs_service())
                .unwrap_or(ReportTab::Flat),
            tree: None,
            tree_expanded: std::collections::HashSet::new(),
            tree_expand_threshold: 0.0,
            callstack_copied_at: -10.0,
            modules: None,
            was_capturing: false,
            pending_report_request: crate::dev::query_report_tab_from_location().is_some(),
            pending_collapse_scheduler: crate::dev::query_collapse_scheduler_from_location(),
            measure_dragging: false,
            sample_drag: false,
            rect_drag: None,
            rect_result: None,
            rect_copied_at: -10.0,
            local_sample_count: 0,
            idle_skip_chrome: false,
            last_n_prims: 0,
            last_n_lanes_kept: 0,
            last_n_lanes_reused: 0,
            last_pool_wake_us: 0.0,
            last_pool_tail_us: 0.0,
            listing_inline: false,
            frame_period_s: 0.0,
            last_gpu_prepare_us: 0.0,
            last_gpu_paint_us: 0.0,
            listing_frames: 0,
            listing_inline_ema_us: None,
            listing_pool_ema_us: None,
            self_profile: crate::self_pane::SelfProfile::default(),
            self_pane_open: false,
            bench_open: false,
            about_open: false,
            bench_threads: 16,
            bench_depth_min: 8,
            bench_depth_max: 16,
            bench_rate: 1_000_000.0,
            bench_rate_sent: 0.0,
            bench_sent_s: 0.0,
            bench_polled_s: 0.0,
            bench_status: serde_json::Value::Null,
            import_pending: false,
            import_started: false,
            hello_count: 0,
            report_open: false,
            report_reveal_start: None,
            report_collapsed: false,
            report_w_override: None,
            report_w_last: 0.0,
            report_w_user: None,
            report_splitter_grab: None,
            pointer_readout: "null".to_string(),
            ui_tweaks: UiTweaks::load(),
            live_all: crate::live::LiveTable::default(),
            live_sel: crate::live::LiveTable::default(),
            live_sel_ranges: Vec::new(),
            live_sel_events_seen: 0,
            live_sel_computed_s: 0.0,
            live_focus: None,
            scope_menu: None,
            flame_menu: None,
            scope_menu_fresh: false,
            scope_report: None,
            compare: compare::CompareState::default(),
            self_tl: TimelineState::fresh(),
            rect_in_self_pane: false,
            gpu_slot: 0,
            canvas_override: None,
            capture_open: false,
            process_filter: String::new(),
            process_keyboard_pid: None,
            opt_api: true,
            opt_csw: true,
            opt_thread_states: true,
            opt_sampling: true,
            opt_health: true,
            opt_children: true,
            opt_python: true,
            opt_output: false,
            opt_gpu: false,
            sample_period_ms: "1.0".into(),
            unwind_dwarf: true,
            user_space_hooks: true,
            uprobe_duplicate_filter: true,
            auto_profile: false,
            show_all_processes: false,
            symbols: SymbolsStatusJson::default(),
            symbols_started_s: 0.0,
            functions: Vec::new(),
            functions_gen: 0,
            functions_view: FunctionsView::default(),
            functions_pid: None,
            functions_total: 0,
            functions_server_query: String::new(),
            functions_requested: false,
            functions_show_all: false,
            flat_sort: (1, true),
            tree_sort: (1, true),
            module_sort: (0, true),
            live_sort: (2, true),
            live_order: Vec::new(),
            live_order_sorted_s: -1.0,
            live_order_sort: (2, true),
            live_resort_pending: true,
            code_doc: None,
            code_disasm: None,
            code_mode: crate::code::CodeMode::Both,
            code_rows: Vec::new(),
            code_rows_key: (255, 0, 0),
            code_copied_chars: 0,
            code_error: String::new(),
            code_loading: false,
            code_scroll_to: None,
            functions_sort: (1, false),
            selected_hooks: Vec::new(),
            presets: crate::presets::State::default(),
            track_order: crate::track_order::State::default(),
            track_order_applied_s: -1.0,
            arranging: crate::track_order::Arranging::default(),
            last_symbol_poll: -1.0,
            loaded_symbol_pid: None,
            trace_load: None,
            trace_name: None,
            content_t0: None,
            content_t1: None,
            user_set_view: false,
            in_self_pane: false,
            static_capture: static_capture.clone(),
            story,
            held_stream: crate::share::HeldStream::default(),
            stream_load: None,
            stream_begun: 0,
            dropped_capture_fetches: 0,
            repaint_in_s: None,
            replay_speed: crate::dev::query_replay_speed_from_location(),
            share_open: false,
            share_gen: 0,
            share_ui: ShareUi::Idle,
            share_draft: None,
            share_name: String::new(),
            share_session: crate::share::ShareSession::Unknown,
            share_token,
            share_login_waiting: false,
            share_login_probe: false,
            share_login_returned: false,
            share_cross_origin,
            share_session_checked_at: 0.0,
            share_resume,
            capture_start_ns: 0,
            capture_timer: CaptureTimer::default(),
            settle_frames: 0,
            uploaded_prims_max: 0,
            reupload_next_frame: false,
            scheme: perfr_live_event::theme::active().key,
            draw_readout: String::new(),
            report_filter: String::new(),
            hook_crash: None,
            hook_crash_seen: String::new(),
            report_selection: std::collections::HashSet::new(),
            report_drag: None,
            report_view: crate::report_copy::ReportView::default(),
            report_copied_chars: 0,
            core_util: std::collections::HashMap::new(),
            core_util_key: None,
            core_util_at: -10.0,
            flame_zoom: Vec::new(),
            listing_cache: perfr_live_render::ListingCache::default(),
            ui_readout: String::new(),
            trace_args: HashMap::new(),
            trace_flows: Vec::new(),
            thread_names: HashMap::new(),
            core_marks: crate::cores::CoreMarks::default(),
            machines: crate::machine::Machines::default(),
            cpu_diagram: false,
            core_copied: None,
            lane_label_w: None,
            trace_processes: Vec::new(),
            log_ui: crate::logs::LogUi::default(),
            frame_series: None,
            frame_strip: crate::frame_marks::StripMemo::default(),
            frame_strip_grab: None,
            held_perf_data: None,
            #[cfg(target_arch = "wasm32")]
            pending_file: {
                let p = chrome_load::new_pending_file();
                chrome_load::install_window_drop(p.clone());
                p
            },
            #[cfg(target_arch = "wasm32")]
            query_file: {
                let p = chrome_load::new_pending_file();
                chrome_load::install_query_trace(p.clone());
                p
            },
            #[cfg(test)]
            stop_requests: 0,
        }
    }

    fn refresh_search(&mut self) {
        let q = self.search.trim().to_string();
        let n = self.intern.len();
        if q == self.search_resolved && n == self.search_intern_len {
            return;
        }
        self.search_resolved = q.clone();
        self.search_intern_len = n;
        let ids = if q.is_empty() {
            HashSet::new()
        } else {
            self.intern.ids_matching(&q)
        };
        if ids != self.search_ids {
            self.search_ids = ids;
            self.search_gen = self.search_gen.wrapping_add(1).max(1);
        }
    }

    fn search_active(&self) -> bool {
        !self.search_resolved.is_empty()
    }

    fn track_filter_active(&self) -> bool {
        !self.track_filter.trim().is_empty()
    }

    /// Applies the tracks box to the rail. A thread stays when its own label
    /// or its process's -- tid, thread name, pid, process name -- contains
    /// any of the words, and the scheduler track is judged against
    /// "scheduler"; C++ perfr's TrackManager filtered the same way. Recomputed
    /// only when the words, the index's lanes or the name tables change, and
    /// run before the strip lays out, so a thread that appears while a filter
    /// is on never shows for a frame.
    fn refresh_track_filter(&mut self) {
        self.tracks.ensure_catalogue(&self.index);
        let key = (
            self.track_filter.trim().to_lowercase(),
            self.index.lane_gen(),
            self.thread_names.len(),
            self.processes.len() + self.trace_processes.len(),
        );
        if self.track_filter_key.as_ref() == Some(&key) {
            return;
        }
        let tokens = crate::tracks::filter_tokens(&key.0);
        if tokens.is_empty() {
            self.tracks.set_name_filter(None, false);
        } else {
            let threads = self.tracks.catalogue_threads().to_vec();
            let mut process_labels: HashMap<u32, String> = HashMap::new();
            let mut hidden = HashSet::new();
            for th in threads {
                let process = process_labels
                    .entry(th.pid)
                    .or_insert_with(|| format!("{} {}", th.pid, self.process_display_name(th.pid)).to_lowercase())
                    .clone();
                let label = format!("{} {} {process}", th.tid, self.thread_display_name(th.pid, th.tid)).to_lowercase();
                if !crate::tracks::label_matches(&label, &tokens) {
                    hidden.insert(th);
                }
            }
            let scheduler_hidden = !crate::tracks::label_matches("scheduler", &tokens);
            self.tracks.set_name_filter(Some(hidden), scheduler_hidden);
        }
        self.track_filter_key = Some(key);
    }

    fn mark_layout_changed(&mut self) {
        self.skip_clip_labels = true;
        self.needs_repaint = true;
    }

    /// Recompute packed Ys in the same frame as a collapse / hide click so
    /// the draw path does not paint last frame's lanes for one more tick.
    fn relayout_tracks(&mut self) {
        // No narrowing to the selected process: the service decides which
        // processes get rows (the target and what it spawned, itself, and
        // every instrumented process), and it only sends those. Narrowing
        // here hid all but the target until the capture stopped -- other
        // instrumented processes and perfr's own track appeared only
        // when Stop lifted the filter.
        let filter: Option<u32> = None;
        self.refresh_track_filter();
        self.tracks.tick(0.0, &self.index, filter);
        self.mark_layout_changed();
    }

    fn wants_live_repaint(&self) -> bool {
        live_repaint(
            self.recording || self.status.demo || self.trace_load.is_some(),
            self.status.capturing,
            self.tracks.any_dragging(),
            self.selected.is_some(),
        ) || self.vscroll.is_coasting()
            || self.story.needs_frames()
    }

    /// Whether what is on screen was read from a file by this page (the
    /// static site's `?capture=`, a stream or a trace opened or dropped
    /// here) rather than streamed by the service. Only this page can
    /// report on such a capture or save it: the service's reports and its
    /// export are about the service's own capture, whatever is shown here.
    fn capture_is_local(&self) -> bool {
        self.static_capture.is_some() || self.held_stream.is_local() || self.trace_name.is_some()
    }

    /// Whether there is a service to ask. The viewer's own page never has
    /// one, and a page opened on a capture file (`?capture=`) has none
    /// either: a request it sends goes nowhere.
    #[inline(always)]
    fn has_service(&self) -> bool {
        self.host.service() && self.static_capture.is_none()
    }

    /// Whether a `perf.data` goes to the service rather than being read
    /// here. The file holds addresses, not names: the service reads the
    /// names from the binaries on its machine (and unwinds the stack
    /// copies of a `--call-graph dwarf` recording), which a page cannot.
    /// Read here, the frames are `module+0xoffset`.
    fn opens_perf_data(&self) -> bool {
        self.has_service() && self.status.perf_data
    }

    /// Whether a `perf.data` is held a moment instead of being opened:
    /// there is a service, and its first `/api/status` has not said yet
    /// whether it opens them. Read now (a file named on the command line,
    /// a drop on a page that is still starting), it would be drawn with
    /// addresses a service was about to name. Not for longer than a link
    /// takes to be called lost.
    fn perf_data_waits_for_status(&self) -> bool {
        self.has_service() && !self.got_status && self.now_s < LINK_STALE_S
    }

    /// Reports a failure of something the reader asked for. See `notice`.
    fn fail(&mut self, message: String) {
        self.error = message.clone();
        self.notice = Some(message);
        self.needs_repaint = true;
    }

    /// A new attempt (Record, a file, Clear): what was said about the last
    /// one no longer applies.
    fn clear_errors(&mut self) {
        self.error.clear();
        self.notice = None;
    }

    /// The notice, over the bottom of the page, with a button to dismiss it.
    fn notice_window(&mut self, ctx: &Context) {
        let Some(message) = self.notice.clone() else {
            return;
        };
        let max_w = (ctx.screen_rect().width() - 48.0).clamp(120.0, 720.0);
        let mut dismissed = false;
        egui::Area::new(egui::Id::new("perfr_notice"))
            .order(egui::Order::Foreground)
            .anchor(Align2::CENTER_BOTTOM, Vec2::new(0.0, -28.0))
            .show(ctx, |ui| {
                Frame::new()
                    .fill(theme::PANEL())
                    .stroke(Stroke::new(1.0, LINK_RED))
                    .corner_radius(4)
                    .inner_margin(Margin::symmetric(10, 6))
                    .show(ui, |ui| {
                        ui.set_max_width(max_w);
                        ui.horizontal(|ui| {
                            let close = icon_pill(ui, "×", "Dismiss");
                            note_ui_rect("notice:dismiss", close.rect);
                            dismissed = close.clicked();
                            let text = ui.add(
                                egui::Label::new(RichText::new(&message).size(12.0).color(theme::TEXT())).wrap(),
                            );
                            note_ui_rect("notice", text.rect);
                        });
                    });
            });
        if dismissed {
            self.notice = None;
            self.needs_repaint = true;
        }
    }

    fn start_record(&mut self) {
        // With no service nothing would ever answer, or end, the capture:
        // the page would drop the file it shows (and the stream Share
        // posts), follow an edge that never moves and run its timer until
        // reloaded.
        if !self.has_service() {
            return;
        }
        self.close_file();
        self.clear_errors();
        if self.status.hooks {
            // No selection is a capture without a target: the scheduler, the
            // service, and every instrumented process.
            let pid = self.selected_pid.unwrap_or(0);
            self.begin_recording();
            // The capture clock is the target's, and nothing here knows it
            // yet -- `CaptureStarted` brings it.
            self.live_edge_ns = DEMO_ORIGIN_NS;
            self.net.start_capture(&self.capture_start(pid));
        } else {
            self.begin_recording();
            self.live_edge_ns = DEMO_ORIGIN_NS;
            self.net.start_demo();
        }
        self.capture_timer = CaptureTimer::default();
        self.follow = true;
    }

    fn start_demo_path(&mut self) {
        if !self.has_service() {
            return;
        }
        self.close_file();
        self.clear_errors();
        self.begin_recording();
        self.live_edge_ns = DEMO_ORIGIN_NS;
        self.capture_timer = CaptureTimer::default();
        self.net.start_demo();
        self.follow = true;
    }

    /// The Clear pill: a view with nothing in it, here and on the service.
    fn clear_everything(&mut self) {
        if self.recording {
            self.stop_record();
        }
        self.close_file();
        self.notice = None;
        self.index.clear();
        self.reset_eviction();
        self.log_ui.reset_capture();
        self.live_all.clear();
        self.live_sel.clear();
        self.intern = InternTable::default();
        self.clear_selection();
        self.sample_sels.clear();
        self.sampling_ranges.clear();
        self.sampling = None;
        self.tree = None;
        self.live_edge_ns = 0;
        self.capture_timer = CaptureTimer::default();
        self.t0 = 0.0;
        self.t1 = FOLLOW_NS;
        self.user_set_view = false;
        self.net.clear_capture();
        self.needs_repaint = true;
    }

    fn begin_recording(&mut self) {
        self.recording = true;
        self.recording_confirmed = false;
    }

    /// Settles `recording` against what the service says is running.
    /// Nothing else ended it but Stop on this page: a capture stopped by
    /// another viewer, the HTTP API or an agent left the button on Stop,
    /// the page repainting at display rate, and the finished capture's
    /// report unopened, because the end was never seen.
    fn resolve_recording(&mut self, running: bool) {
        if !self.recording {
            return;
        }
        if running {
            self.recording_confirmed = true;
        } else if self.recording_confirmed {
            self.recording = false;
            self.recording_confirmed = false;
        }
    }

    /// The service refused the start this page asked for: there is no
    /// capture, and none ended either, so the report is not opened and the
    /// timer goes back to nothing.
    fn recording_refused(&mut self) {
        self.recording = false;
        self.recording_confirmed = false;
        self.capture_was_active = false;
        self.capture_timer = CaptureTimer::default();
        self.needs_repaint = true;
    }

    fn stop_record(&mut self) {
        #[cfg(test)]
        {
            self.stop_requests += 1;
        }
        self.recording = false;
        self.recording_confirmed = false;
        self.net.stop_capture();
        self.net.stop_demo();
        self.net.stop_bench();
    }

    /// Start the benchmark producer. With nothing recording it starts a
    /// capture of its own, like the demo; during a capture it joins it.
    fn start_bench(&mut self) {
        if !self.has_service() {
            return;
        }
        self.clear_errors();
        if !self.recording && !self.status.capturing && !self.status.demo {
            self.close_file();
            self.begin_recording();
            self.live_edge_ns = DEMO_ORIGIN_NS;
            self.capture_timer = CaptureTimer::default();
            self.follow = true;
        }
        if self.bench_depth_max < self.bench_depth_min {
            self.bench_depth_max = self.bench_depth_min;
        }
        let rate = self.bench_rate.round().max(1.0) as u64;
        self.bench_rate_sent = self.bench_rate;
        self.bench_sent_s = self.now_s;
        self.net.start_bench(self.bench_threads, self.bench_depth_min, self.bench_depth_max, rate);
        self.bench_polled_s = 0.0;
    }

    /// The Benchmark window: threads, depth, the rate slider (logarithmic,
    /// one event a second to a million) that is sent to the service as it
    /// moves, Start / Stop, and what the service achieved.
    fn bench_window(&mut self, ctx: &Context) {
        if !self.bench_open { return; }
        if self.now_s - self.bench_polled_s > 0.5 {
            self.bench_polled_s = self.now_s;
            self.net.get_bench();
        }
        let running = self.bench_status.get("running").and_then(|v| v.as_bool()).unwrap_or(false);
        let achieved = self.bench_status.get("achieved").and_then(|v| v.as_u64()).unwrap_or(0);
        let emitted = self.bench_status.get("emitted").and_then(|v| v.as_u64()).unwrap_or(0);
        let mut open = true;
        egui::Window::new("Benchmark").open(&mut open)
            .resizable(false).default_width(360.0)
            .default_pos(ctx.screen_rect().center() - Vec2::new(180.0, 120.0))
            .show(ctx, |ui| {
                ui.label(RichText::new("Fake scopes from the service, as fast as asked: a known, steady load for the ring, the wire and the viewer.").size(11.0).color(theme::MUTED()));
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    ui.label(RichText::new("threads").size(11.0).color(theme::MUTED()));
                    ui.add_enabled(!running, egui::DragValue::new(&mut self.bench_threads).range(1..=64));
                    ui.add_space(10.0);
                    ui.label(RichText::new("depth").size(11.0).color(theme::MUTED()));
                    ui.add_enabled(!running, egui::DragValue::new(&mut self.bench_depth_min).range(1..=32));
                    ui.label(RichText::new("to").size(11.0).color(theme::MUTED()));
                    ui.add_enabled(!running, egui::DragValue::new(&mut self.bench_depth_max).range(1..=32));
                });
                if self.bench_depth_max < self.bench_depth_min {
                    self.bench_depth_max = self.bench_depth_min;
                }
                ui.add_space(8.0);
                let slider = ui.add(
                    egui::Slider::new(&mut self.bench_rate, 1.0..=1_000_000.0)
                        .logarithmic(true)
                        .custom_formatter(|v, _| fmt_int(v.round() as u64))
                        .text(RichText::new("events / s").size(11.0).color(theme::MUTED())),
                );
                note_ui_rect("bench:rate", slider.rect);
                // Sent as it moves, at most ten times a second, so the
                // service follows the drag rather than the release.
                if running
                    && (self.bench_rate - self.bench_rate_sent).abs() >= 0.5
                    && self.now_s - self.bench_sent_s >= 0.1
                {
                    self.bench_rate_sent = self.bench_rate;
                    self.bench_sent_s = self.now_s;
                    self.net.set_bench_rate(self.bench_rate.round().max(1.0) as u64);
                }
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    let toggle = pill(ui, if running { "Stop" } else { "Start" }, running);
                    note_ui_rect("bench:toggle", toggle.rect);
                    if toggle.clicked() {
                        if running {
                            self.net.stop_bench();
                        } else {
                            self.start_bench();
                        }
                    }
                    ui.add_space(10.0);
                    ui.label(
                        RichText::new(format!("{:>9} / s   {:>13} total", fmt_int(achieved), fmt_int(emitted)))
                            .font(FontId::monospace(11.0))
                            .color(if running { theme::TEXT() } else { theme::MUTED() }),
                    );
                });
            });
        self.bench_open = open;
    }

    /// What the machine rail is headed: the hub's own rail by the
    /// service's machine name, a linked machine's by the `@host` its
    /// process names carry, since the hub files them that way.
    fn machine_label(&self, m: MachineId) -> String {
        match m {
            MachineId::Peer(machine) => self
                .processes
                .iter()
                .chain(self.trace_processes.iter())
                .filter(|p| MachineId::from_pid(p.pid) == MachineId::Peer(machine))
                .find_map(|p| p.name.rsplit_once(" @").map(|(_, host)| host.to_string()))
                .unwrap_or_else(|| format!("{machine}")),
            MachineId::Local if !self.status.machine.is_empty() && self.status.machine != "local" => self.status.machine.clone(),
            other => other.label().to_string(),
        }
    }

    fn process_display_name(&self, pid: u32) -> String {
        // The viewer's and the server's own rows, which no process list
        // names: their pids are synthetic.
        if pid == VIEWER_PID {
            return perfr_live_event::dev::VIEWER_NAME.to_string();
        }
        // The health track is the viewer's to name too: a capture made
        // before it was renamed carries the name it had then.
        if perfr_live_event::health::is_health_pid(pid) {
            return perfr_live_event::health::PROCESS_NAME.to_string();
        }
        self.processes
            .iter()
            .find(|p| p.pid == pid)
            .map(|p| p.name.as_str())
            .filter(|s| !s.is_empty())
            .or_else(|| {
                self.trace_processes
                    .iter()
                    .find(|p| p.pid == pid)
                    .map(|p| p.name.as_str())
                    .filter(|s| !s.is_empty())
            })
            .unwrap_or("process")
            .to_string()
    }

    /// The names a story or a track order file can ask for a process by:
    /// the one on the rail and, for the health track, the one it had
    /// before, so what was written against that name still finds it.
    fn process_asked_names(&self, pid: u32) -> String {
        let name = self.process_display_name(pid);
        if perfr_live_event::health::is_health_pid(pid) {
            format!("{name}\n{}", perfr_live_event::health::FORMER_PROCESS_NAME)
        } else {
            name
        }
    }

    fn thread_display_name(&self, pid: u32, tid: u32) -> String {
        self.thread_names
            .get(&(pid, tid))
            .cloned()
            .or_else(|| self.intern.get(tid).map(str::to_string))
            .unwrap_or_else(|| format!("{tid}"))
    }

    fn file_trace_active(&self) -> bool {
        self.trace_name.is_some() && !self.recording && !self.status.demo && !self.status.capturing
    }

    /// What is held is another capture: nothing of the last one's ring
    /// says what to drop from it, the last status included.
    fn reset_eviction(&mut self) {
        self.eviction = Eviction::default();
        self.status.evicted_before_ns = 0;
    }

    /// Drops what the service's ring has dropped, once a frame.
    ///
    /// A capture that outlasts the ring keeps its newest events there and
    /// loses its oldest, and the page was sent every one of them: without
    /// this it holds them all, so its memory grows for as long as the
    /// capture runs and the timeline shows what a save no longer has. The
    /// service says what it dropped as a time (`evicted_before_ns`); the
    /// page drops what ended before it. That is a pass over what is held,
    /// so it is not done for every status: a pass starts when what would go
    /// is a share of what is held ([`eviction_due`]), and takes a few lanes
    /// a frame until it is through.
    ///
    /// The page also has limits of its own ([`page_event_cap`],
    /// [`LANE_EVENT_CAP`]): a ring can hold more events than a page has
    /// memory for, and past them the page keeps the newest it can and
    /// drops the rest, though the ring still has them ([`page_cut`]).
    fn tick_eviction(&mut self) {
        if !self.has_service() || self.capture_is_local() {
            return;
        }
        if self.eviction.pass.is_none() {
            let Some((held_from, held_to)) = self.index.time_bounds() else { return };
            let capturing = self.status.capturing || self.status.demo;
            let done = self.eviction.done_ns;
            // The page's own limit comes first: past it the page is not
            // waiting for a share of the capture to go, it is out of room.
            let held = self.index.event_count();
            let own = page_cut(held, self.page_event_cap, done, held_from, held_to);
            // One lane over its limit, which takes more held than the limit
            // to be worth looking for. Its events are spread over its own
            // span, not the capture's.
            let lane = (held > self.lane_event_cap)
                .then(|| self.index.largest_lane())
                .flatten()
                .and_then(|(len, from, to)| page_cut(len, self.lane_event_cap, done, from, to));
            let own = own.max(lane);
            let ring = self.status.evicted_before_ns;
            let target = match own {
                Some(own) => own.max(ring),
                None if eviction_due(done, ring, held_from, held_to, capturing) => ring,
                None => return,
            };
            self.eviction.pass = Some((target, None));
        }
        let Some((cut, after)) = self.eviction.pass else { return };
        match self.index.drop_ended_before(cut, after, EVICTION_EVENTS_PER_FRAME) {
            Some(lane) => self.eviction.pass = Some((cut, Some(lane))),
            None => {
                self.eviction = Eviction { done_ns: cut, pass: None };
                self.refresh_content_bounds();
            }
        }
        self.needs_repaint = true;
    }

    fn refresh_content_bounds(&mut self) {
        if let Some(load) = self.trace_load.as_ref() {
            if let Some((a, b)) = load.ingestor.content_time_bounds() {
                self.content_t0 = Some(a as f64);
                self.content_t1 = Some(b as f64);
                return;
            }
        }
        if let Some((a, b)) = self.index.time_bounds() {
            if b > a {
                self.content_t0 = Some(a as f64);
                self.content_t1 = Some(b as f64);
            }
        }
    }

    fn content_span(&self) -> Option<(f64, f64)> {
        match (self.content_t0, self.content_t1) {
            (Some(a), Some(b)) if b > a => Some((a, b)),
            _ => None,
        }
    }

    fn zoom_max_ns(&self) -> f64 {
        match self.content_span() {
            Some((a, b)) => zoom_max_for_capture(b - a),
            None => ZOOM_MAX_NS,
        }
    }

    fn capture_slider_span(&self) -> (f64, f64) {
        if let Some((a, b)) = self.content_span() {
            // File / capture cluster only. Do not widen the track to the
            // current view — that let the thumb walk into empty time.
            return (a, b);
        }
        slider_capture_span(
            self.status.oldest_start_ns,
            self.live_edge_ns,
            self.t0,
            self.t1,
        )
    }

    /// Zero of the ruler: the start of what is on screen, so labels read as
    /// capture time. Falls back to the ring's oldest event when there is no
    /// content cluster yet.
    fn timeline_origin_ns(&self) -> f64 {
        match self.content_span() {
            Some((a, _)) => a,
            None => self.status.oldest_start_ns as f64,
        }
    }

    fn fit_to_content(&mut self) {
        // The whole capture is what is shown now: a replay that was being
        // followed has no window of its own to keep.
        if let Some(load) = &mut self.stream_load {
            load.followed = false;
        }
        if let Some((a, b)) = self.content_span() {
            let (t0, t1) = fit_content_window(a, b);
            let (t0, t1) = clamp_window_contain(t0, t1, a, b);
            self.t0 = t0;
            self.t1 = t1;
            self.follow = false;
            return;
        }
        if let Some((a, b)) = self.index.time_bounds() {
            let (t0, t1) = fit_content_window(a as f64, b as f64);
            self.t0 = t0;
            self.t1 = t1;
            self.follow = false;
        }
    }

    fn apply_zoom_window(&mut self, t0: f64, t1: f64) {
        self.story.release_camera();
        let (t0, t1) = match self.content_span() {
            Some((c0, c1)) => clamp_window_contain(t0, t1, c0, c1),
            None => (t0, t1),
        };
        self.t0 = t0;
        self.t1 = t1;
        self.user_set_view = true;
        self.follow = false;
    }

    /// The lanes scrolled because the reader asked: the wheel and its
    /// coast, a touch drag, the scrollbar, the arrow and page keys. Like
    /// the two windows above it takes the camera from a story, which
    /// otherwise poses the lanes again on the next frame and the scroll
    /// lasts one. Every scroll but the story's own goes through here.
    fn apply_lane_scroll(&mut self, y: f32) {
        self.story.release_camera();
        let y = clamp_offset(y, self.vscroll_max);
        self.lane_scroll = y;
        self.pending_vscroll = Some(y);
        self.needs_repaint = true;
    }

    /// Fit the capture because the reader asked: the Fit button, Home, a
    /// double click on the ruler, the menu. A story gives up the camera
    /// for it as for any other move of theirs.
    fn fit_for_reader(&mut self) {
        self.story.release_camera();
        self.fit_to_content();
        self.needs_repaint = true;
    }

    fn apply_pan_window(&mut self, t0: f64, t1: f64) {
        self.story.release_camera();
        let (t0, t1) = match self.content_span() {
            Some((c0, c1)) => clamp_window_contain(t0, t1, c0, c1),
            None => (t0.max(0.0), t0.max(0.0) + (t1 - t0).max(1.0)),
        };
        self.t0 = t0;
        self.t1 = t1;
        self.user_set_view = true;
        self.follow = false;
    }

    /// What is on screen stops being a file: the reader records, or clears.
    /// A file that was coming down is not wanted any more, and what the
    /// last file left goes.
    fn close_file(&mut self) {
        self.drop_stream_load();
        self.clear_file_trace();
    }

    /// Forgets what a file or a trace left behind. A frame of a file that
    /// is being read can ask for this (its `CaptureStarted`), so it leaves
    /// a load that is under way alone: see [`close_file`](Self::close_file)
    /// for the reader putting something else on screen.
    fn clear_file_trace(&mut self) {
        self.trace_load = None;
        self.trace_name = None;
        self.content_t0 = None;
        self.content_t1 = None;
        self.user_set_view = false;
        self.trace_args.clear();
        self.trace_flows.clear();
        self.thread_names.clear();
        self.core_marks.clear();
        self.machines.clear();
        self.cpu_diagram = false;
        self.trace_processes.clear();
        self.held_stream.forget();
        self.forget_share();
        self.arranging.forget_capture();
        self.stream_target = None;
    }

    /// A share link names one capture: anything that replaces the capture
    /// (Clear, Record, opening a file, a capture started elsewhere) drops it,
    /// and a reply still in flight for the old capture is ignored.
    fn forget_share(&mut self) {
        self.share_gen = self.share_gen.wrapping_add(1);
        self.share_ui = ShareUi::Idle;
        self.share_draft = None;
        self.share_name.clear();
        self.share_session = crate::share::ShareSession::Unknown;
        self.share_login_waiting = false;
        self.share_login_probe = false;
        self.share_login_returned = false;
        self.share_open = false;
    }

    /// Ingest a `.perfr.stream` and keep the bytes so Share can post them.
    /// The reader opened it, so whatever was recording stops for it.
    fn accept_stream(&mut self, bytes: Vec<u8>) {
        self.stop_record();
        self.show_stream(bytes);
    }

    /// A stream the page's address named (`?capture=`, the `capture` of a
    /// `?story=`), not the reader. The address is written by whoever links
    /// here, so opening it changes nothing on the service: it is shown
    /// when nothing is recording and left alone when something is, and
    /// either way no stop is sent. A link used to be enough to end
    /// someone's capture.
    fn accept_stream_by_address(&mut self, bytes: Vec<u8>) {
        if self.busy_recording() {
            self.fail("A capture is running: the one named in the address was not opened.".into());
            return;
        }
        self.show_stream(bytes);
    }

    /// Whether this page or its service is recording, as far as is known.
    fn busy_recording(&self) -> bool {
        self.recording || self.status.capturing || self.status.demo
    }

    /// A stream file the page has all of: shown in one go.
    fn show_stream(&mut self, bytes: Vec<u8>) {
        // This file is the capture: one the address named that is still on
        // its way must not arrive over it.
        self.drop_stream_load();
        self.begin_stream();
        let read = self
            .ingest(&bytes)
            .and_then(|()| crate::frames::end_of_stream(&mut self.leftover));
        if let Err(fault) = read {
            self.fail_stream(fault);
        }
        self.finish_stream(Some(bytes), false);
        self.story.note_capture_replaced();
    }

    /// A stream file is about to be read, whole or as it arrives: what is
    /// on screen makes way for it.
    fn begin_stream(&mut self) {
        // Whatever was arriving is not the file that is shown from here on,
        // and neither is the one that was held.
        self.stream_load = None;
        self.clear_file_trace();
        self.held_stream.begin_load();
        self.index.clear();
        self.reset_eviction();
        self.live_all.clear();
        self.intern = InternTable::default();
        self.thread_names.clear();
        self.core_marks.clear();
        self.machines.clear();
        self.cpu_diagram = false;
        self.trace_processes.clear();
        self.selected = None;
        self.hover = None;
        self.measure = None;
        self.sample_sels.clear();
        // A file is a stream from its first byte to its last. What an
        // earlier stream left half-read is not the head of this one, and a
        // frame this one ends in is not completed by the socket's next bytes.
        self.leftover.clear();
        self.notice = None;
    }

    /// A stream file cannot be read past this point.
    fn fail_stream(&mut self, fault: crate::frames::StreamFault) {
        let message = fault.file_message();
        log::warn!(target: "perfr_viewer::net", "{message}");
        self.fail(message);
    }

    /// The stream file has been read to its end, or as far as it went.
    /// `bytes` is the file when all of it arrived: what Share posts. With
    /// `keep_view` the window stays where it is: where the reader put it
    /// while the file was coming in, or where a replay was following the
    /// capture. Otherwise the whole capture is shown.
    fn finish_stream(&mut self, bytes: Option<Vec<u8>>, keep_view: bool) {
        // A stream saved while its capture ran carries the status of that
        // moment, and a file has no later status to correct it: the static
        // page then "captured" for as long as it stayed open (display-rate
        // repaints, a timer counting on), and a page with a service took
        // the service's next answer for a capture that had just stopped.
        // A file is a finished capture, whatever it says.
        self.status.capturing = false;
        self.status.demo = false;
        self.was_capturing = false;
        match bytes {
            Some(bytes) => self.held_stream.loaded(bytes),
            None => self.held_stream.loaded_in_part(),
        }
        self.follow = false;
        if !keep_view {
            self.user_set_view = false;
            if self.index.event_count() > 0 {
                self.fit_to_content();
            }
        }
        // The static page computes its report at the file's last frame.
        // With a service the file is only known to be the capture now, and
        // the report in the panel is still the one of the service's.
        if self.has_service() {
            self.show_whole_capture_report();
        }
        self.needs_repaint = true;
        self.settle_frames = 6;
    }

    /// What the backend has of a capture file that is coming down (see
    /// [`crate::net::StreamPiece`]), each piece with its download's number.
    /// The address named the file, not the reader, so as with a file handed
    /// over whole it opens when nothing is recording and is left alone when
    /// something is.
    fn accept_stream_pieces(&mut self, pieces: Vec<(u64, crate::net::StreamPiece)>) {
        use crate::net::StreamPiece;
        for (id, piece) in pieces {
            // The file being read, when this piece is of it. The rest of a
            // file that was refused, or that something took the place of,
            // has none.
            let load = self.stream_load.as_mut().filter(|load| load.id == id);
            match piece {
                StreamPiece::Begin { total } => {
                    self.stream_begun = self.stream_begun.max(id);
                    if self.busy_recording() {
                        self.fail("A capture is running: the one named in the address was not opened.".into());
                        // Nobody is going to read it.
                        self.drop_stream_load();
                        continue;
                    }
                    self.begin_stream();
                    // The view is the reader's from the first time they
                    // move it, and not before.
                    self.user_set_view = false;
                    self.live_edge_ns = 0;
                    self.stream_load = Some(StreamLoad::new(id, total, self.replay_speed));
                    // The capture is replaced here, where the old one goes,
                    // and not at the file's last byte: a window the reader
                    // chooses while it arrives is theirs to keep.
                    self.story.note_capture_replaced();
                    self.needs_repaint = true;
                }
                StreamPiece::Bytes(bytes) => {
                    if let Some(load) = load {
                        load.bytes.extend_from_slice(&bytes);
                        load.arrived = true;
                    }
                }
                StreamPiece::End => {
                    if let Some(load) = load {
                        load.complete = true;
                        load.arrived = true;
                    }
                }
                StreamPiece::Failed(why) => match load {
                    Some(load) => {
                        load.complete = true;
                        load.failed = Some(why);
                        load.arrived = true;
                    }
                    // A file that never began to arrive: the fetch's error,
                    // and what is on screen, another file that is still
                    // coming down included, is none the worse for it.
                    None if id > self.stream_begun => self.apply_net_error(why),
                    // The last of a file the page had already left.
                    None => {}
                },
            }
        }
    }

    /// No capture file that is on its way is wanted any more: something
    /// else is on screen, or is about to be. The download stops, whether it
    /// was arriving or had not been answered yet.
    fn drop_stream_load(&mut self) {
        self.drop_capture_fetch();
        if self.stream_load.take().is_some() {
            self.held_stream.load_dropped();
        }
    }

    /// Tells the backend that no capture file it is fetching is wanted.
    fn drop_capture_fetch(&mut self) {
        self.net.drop_capture_fetch();
        self.dropped_capture_fetches += 1;
    }

    /// The window follows the capture's last events to where they end and
    /// stops there. For a replay that has just shown its last frame: the
    /// follow eases towards the newest events, so it is always a little
    /// behind them, and stopping it at the last frame would leave the end
    /// of the capture off the window's edge.
    fn follow_to_rest(&mut self) {
        let Some((_, edge)) = self.content_span() else { return };
        self.live_edge_ns = self.live_edge_ns.max(edge as u64);
        self.follow = true;
        self.follow_to_rest = true;
        self.needs_repaint = true;
    }

    /// The reader did something: a replay is a way of showing a capture
    /// arrive, not a wait before it can be used, so the rest is read now,
    /// under the window that was showing.
    fn end_replay(&mut self) {
        if let Some(load) = &mut self.stream_load {
            if load.replay.take().is_some() {
                self.follow = false;
            }
        }
    }

    /// Hands on what has arrived of a capture file, a frame at a time, for
    /// as long as this frame can spare, and shows it: the page does not
    /// wait for the file's last byte to draw its first events.
    ///
    /// Without a replay the window is the capture so far, so the file is
    /// seen filling in and the last frame leaves the view where a file
    /// read in one go puts it. With one (`?replay=`), frames are held back
    /// until the replay's clock reaches them and the window follows the
    /// newest, the way a capture is watched while it records.
    fn pump_stream_load(&mut self) {
        // The load steps out while its frames are applied: `ingest` needs
        // all of `self`.
        let Some(mut load) = self.stream_load.take() else { return };
        if !self.held_stream.is_loading() {
            // Something took the capture's place without saying so here.
            // Its frames are not this file's to add to.
            self.drop_capture_fetch();
            return;
        }
        let now = perfr_live_event::dev::now_ns;
        let started = now();
        let budget = ingest_budget_ns(match self.last_ingest_ns {
            0 => 0,
            last => started.saturating_sub(last),
        });
        let arrived = std::mem::take(&mut load.arrived);
        let events_before = self.index.event_count();
        let mut held_back = false;
        let mut unreadable = false;
        loop {
            if let Some(replay) = &mut load.replay {
                if replay.holds_back(self.content_span(), self.now_s) {
                    held_back = true;
                    break;
                }
            }
            let Some(len) = crate::frames::whole_frame_len(&load.bytes[load.fed..]) else { break };
            let frame = load.fed..load.fed + len;
            load.fed = frame.end;
            if let Err(fault) = self.ingest(&load.bytes[frame]) {
                self.fail_stream(fault);
                unreadable = true;
                break;
            }
            if now().saturating_sub(started) >= budget {
                break;
            }
        }
        self.last_ingest_ns = now();
        let grew = self.index.event_count() != events_before;
        // The window is left where it is for a reader who moved it, and
        // for a story that places it.
        let view_is_taken = self.user_set_view || self.story.drives_camera();
        // And where a replay has been following the capture with it, for
        // the rest of the file and at its end. See `StreamLoad::followed`.
        let keep_view = view_is_taken || load.followed;
        if unreadable {
            // Nothing after an unreadable frame starts on a frame, so the
            // rest of the file is not waited for, nor downloaded.
            self.drop_capture_fetch();
            self.finish_stream(None, keep_view);
            self.story.note_capture_complete();
            return;
        }
        let more_to_hand_on = crate::frames::whole_frame_len(&load.bytes[load.fed..]).is_some();
        if load.complete && !more_to_hand_on {
            // Every whole frame is in. Bytes after the last of them are a
            // frame the file ends inside.
            let rest = &load.bytes[load.fed..];
            if !rest.is_empty() {
                let read = self
                    .ingest(rest)
                    .and_then(|()| crate::frames::end_of_stream(&mut self.leftover));
                if let Err(fault) = read {
                    self.fail_stream(fault);
                }
            }
            // A replay that ran to its end, with the window still its
            // own: the window goes the last of the way to the capture's
            // end, as it was going, and rests there.
            let to_rest = load.followed && load.replay.is_some() && !view_is_taken;
            match load.failed {
                None => {
                    self.finish_stream(Some(load.bytes), keep_view);
                    if to_rest {
                        self.follow_to_rest();
                    }
                }
                Some(why) => {
                    // Part of a file is not the capture: nothing to share.
                    self.finish_stream(None, keep_view);
                    self.fail(format!("The capture stopped arriving ({why}). Only what was read before that is shown."));
                }
            }
            self.story.note_capture_complete();
            return;
        }
        if !view_is_taken {
            if let Some((_, edge)) = self.content_span() {
                if load.replay.is_some() {
                    self.live_edge_ns = self.live_edge_ns.max(edge as u64);
                    self.follow = true;
                    load.followed = true;
                } else if grew && !load.followed {
                    // Not after a replay the reader cut short: the rest of
                    // the file comes in under the window that was showing.
                    self.fit_to_content();
                }
            }
        }
        // Another frame at once when there is something for it to do:
        // frames this one had no time for, or pieces that have just come
        // and may have more behind them. A file that is being waited for
        // asks for nothing, and the page looks in again within a tenth of
        // a second as it always does; a replay asks for the frame its
        // clock next comes due in. Drawing at the display's rate for as
        // long as a slow server takes would be work for nothing.
        if arrived || (more_to_hand_on && !held_back) {
            self.needs_repaint = true;
        } else if held_back {
            self.repaint_in_s = load.replay.as_ref().and_then(|replay| replay.due_in_s(self.content_span(), self.now_s));
        }
        self.stream_load = Some(load);
    }

    fn can_share(&self) -> bool {
        self.host.share()
            && self.held_stream.can_share(
            self.static_capture.is_some(),
            self.trace_name.is_some(),
            self.index.event_count(),
        )
    }

    /// Open the confirm dialog. A file the page already holds can show its
    /// size immediately. A live session reads the stream first and still
    /// does not post until Upload.
    fn open_share(&mut self) {
        if !self.can_share() {
            return;
        }
        self.share_open = true;
        match self.share_ui {
            ShareUi::Reading | ShareUi::Uploading { .. } | ShareUi::Authorizing => return,
            // The dialog was only hidden. Show it again and re-check the session
            // so a sign-in that finished while it was closed is picked up.
            ShareUi::Confirm => {
                self.request_share_session(true);
                return;
            }
            // A share that failed is tried again under the name it had.
            ShareUi::Failed(_) => {}
            ShareUi::Idle | ShareUi::Ready { .. } => self.share_name = self.suggested_share_name(),
        }
        self.share_gen = self.share_gen.wrapping_add(1);
        self.share_login_waiting = false;
        self.share_login_probe = false;
        self.share_login_returned = false;
        if self.held_stream.has_bytes() {
            self.share_draft = Some(ShareDraft::loaded());
            self.share_ui = ShareUi::Confirm;
        } else {
            self.share_draft = None;
            self.share_ui = ShareUi::Reading;
            self.net.prepare_share(
                self.share_gen,
                crate::share::STREAM_EXPORT_PATH.to_string(),
            );
        }
        self.request_share_session(false);
    }

    fn share_base(&self) -> String {
        crate::share::resolve_share_base(&crate::dev::location_search())
    }

    /// The name the dialog opens with: the program the capture is of and
    /// the time of the share. The program is the first process down the
    /// rail that has a name and is not perfr's own, which is the target
    /// when there is one and the busiest process of a file, which names no
    /// target. Before the rail is laid out it is the first one the capture
    /// names.
    fn suggested_share_name(&self) -> String {
        let service = self.status.service_pid;
        let subject = self
            .tracks
            .order_hints
            .target
            .into_iter()
            .chain(self.tracks.rail().into_iter().map(|(pid, _)| pid))
            .chain(self.trace_processes.iter().map(|p| p.pid))
            .filter(|pid| !(perfr_live_event::health::is_health_pid(*pid) || (service > 0 && *pid == service)))
            .map(|pid| self.remembered_name(pid))
            .find(|name| !name.is_empty());
        crate::share::suggested_share_name(
            subject.as_deref().unwrap_or(""),
            crate::share::local_stamp().as_deref(),
        )
    }

    /// `quiet` keeps the dialog as it is until the answer arrives, so a
    /// poll does not flash "Checking…" over the sign-in buttons.
    fn request_share_session(&mut self, quiet: bool) {
        if !quiet {
            self.share_session = crate::share::ShareSession::Checking;
        }
        self.share_session_checked_at = self.now_s;
        let url = crate::share::me_url(&self.share_base());
        self.net.check_share_session(self.share_gen, url, self.share_token.clone());
    }

    fn begin_share_login(&mut self, provider: &str) {
        let server = match &self.share_session {
            crate::share::ShareSession::SignedOut { login_url } => login_url.clone(),
            _ => String::new(),
        };
        let next = crate::share::login_next_url(&crate::dev::location_href());
        let url = crate::share::login_url(&self.share_base(), &server, provider, &next);
        if self.net.open_share_login(&url) {
            self.share_login_waiting = true;
            self.share_login_probe = false;
            self.share_login_returned = false;
            self.needs_repaint = true;
        }
    }

    /// Same-tab sign-in lands back on this page. Open the dialog once the
    /// capture is loaded so the reader is not left at the timeline.
    fn maybe_resume_share(&mut self) {
        if !self.share_resume || self.share_open {
            return;
        }
        if !self.can_share() {
            return;
        }
        self.share_resume = false;
        self.net.clear_share_resume_flag();
        self.open_share();
    }

    /// A copy of the bytes the Upload button would post: the whole capture.
    fn share_whole_owned(&self) -> Option<Vec<u8>> {
        let loaded = matches!(
            self.share_draft.as_ref().map(|d| matches!(&d.source, ShareSource::Loaded)),
            Some(true)
        );
        if loaded {
            return self.held_stream.bytes().cloned();
        }
        match &self.share_draft {
            Some(ShareDraft { source: ShareSource::Fetched(bytes), .. }) => Some(bytes.clone()),
            _ => None,
        }
    }

    /// Cut the current selection once per span. A drag in progress is left
    /// alone so the dialog does not re-encode the capture every frame.
    fn refresh_share_range(&mut self) {
        if self.measure_dragging || !matches!(self.share_ui, ShareUi::Confirm) {
            return;
        }
        let span = self.selection_span();
        let cached = self.share_draft.as_ref().and_then(|d| d.range.as_ref().map(|r| r.span));
        if cached == span {
            return;
        }
        if span.is_none() {
            if let Some(draft) = &mut self.share_draft {
                draft.range = None;
            }
            return;
        }
        let span = span.unwrap();
        if self.share_draft.as_ref().is_some_and(|d| d.range_failed == Some(span)) {
            return;
        }
        // Cut from where the bytes are: the stream is the whole capture,
        // and a copy of it only to read it is a second capture in memory.
        let cut = {
            let whole: Option<&[u8]> = match self.share_draft.as_ref().map(|d| &d.source) {
                Some(ShareSource::Loaded) => self.held_stream.bytes().map(Vec::as_slice),
                Some(ShareSource::Fetched(bytes)) => Some(bytes.as_slice()),
                None => None,
            };
            whole.and_then(|whole| crate::share::slice_stream(whole, span.0, span.1).ok())
        };
        if let Some(draft) = &mut self.share_draft {
            match cut {
                Some(bytes) => {
                    draft.range_unslicable = false;
                    draft.range_failed = None;
                    draft.range = Some(ShareRange { span, bytes });
                }
                None => {
                    draft.range = None;
                    draft.range_unslicable = true;
                    draft.range_failed = Some(span);
                }
            }
        }
    }

    /// Post the bytes the dialog already measured. `range` posts the cut.
    fn start_share_upload(&mut self, range: bool) {
        if !matches!(self.share_ui, ShareUi::Confirm) {
            return;
        }
        // Whatever this click finds wrong is said in place of what the
        // last one did.
        if let Some(draft) = &mut self.share_draft {
            draft.name_refused = false;
        }
        let bytes = if range {
            let span = self.selection_span();
            self.share_draft.as_ref().and_then(|draft| {
                draft.range.as_ref().filter(|r| Some(r.span) == span).map(|r| r.bytes.clone())
            })
        } else {
            self.share_whole_owned()
        };
        let Some(mut bytes) = bytes.filter(|b| !b.is_empty()) else {
            if let Some(draft) = &mut self.share_draft {
                draft.error = Some("Nothing to share.".into());
            }
            return;
        };
        // The link opens the way the capture looks here: the tracks in
        // the order they are in now, whatever order the bytes came with.
        // A stream this cannot read is posted as it is.
        let _ = crate::share::set_stream_track_order(&mut bytes, &self.exact_track_order());
        let what = if range { "The selected range" } else { "This capture" };
        let block = match &self.share_session {
            crate::share::ShareSession::SignedIn(account) => {
                crate::share::fit_block(bytes.len() as u64, &account.quota, what)
            }
            _ => return,
        };
        if let Some(message) = block {
            if let Some(draft) = &mut self.share_draft {
                draft.error = Some(message);
            }
            return;
        }
        // The dialog offers no upload under a name the website would
        // refuse; this is for a click that got here some other way.
        let name = match crate::share::check_share_name(&self.share_name) {
            Ok(name) => name,
            Err(why) => {
                if let Some(draft) = &mut self.share_draft {
                    draft.error = Some(why);
                    draft.name_refused = true;
                }
                return;
            }
        };
        if let Some(draft) = &mut self.share_draft {
            draft.error = None;
        }
        self.share_ui = ShareUi::Authorizing;
        let endpoint = crate::share::share_post_url(&self.share_base());
        let me = crate::share::me_url(&self.share_base());
        self.net.share_capture(self.share_gen, endpoint, me, self.share_token.clone(), name, bytes);
    }

    fn apply_share_note(&mut self, kind: crate::share::ShareNoteKind) {
        if matches!(self.share_ui, ShareUi::Ready { .. }) {
            return;
        }
        match kind {
            crate::share::ShareNoteKind::Reading => {
                if !matches!(self.share_ui, ShareUi::Confirm | ShareUi::Uploading { .. } | ShareUi::Authorizing) {
                    self.share_ui = ShareUi::Reading;
                }
            }
            crate::share::ShareNoteKind::Prepared(bytes) => {
                if !matches!(self.share_ui, ShareUi::Uploading { .. } | ShareUi::Authorizing) {
                    self.share_draft = Some(ShareDraft::fetched(bytes));
                    self.share_ui = ShareUi::Confirm;
                }
            }
            crate::share::ShareNoteKind::Progress { loaded, total } => {
                let total = if total > 0 {
                    total
                } else if let ShareUi::Uploading { total, .. } = self.share_ui {
                    total
                } else {
                    0
                };
                self.share_ui = ShareUi::Uploading { loaded, total };
            }
            crate::share::ShareNoteKind::Done(link) => {
                self.share_draft = None;
                self.share_ui = ShareUi::Ready { url: link.url, copied_until: 0.0 };
            }
            crate::share::ShareNoteKind::Session(check) => {
                let signed_in = matches!(check, crate::share::SessionCheck::SignedIn(_));
                self.share_session = crate::share::ShareSession::from_check(check);
                self.share_session_checked_at = self.now_s;
                if signed_in {
                    self.share_login_waiting = false;
                    self.share_login_probe = false;
                    self.share_login_returned = false;
                } else if self.share_login_probe {
                    self.share_login_probe = false;
                    self.share_login_returned = true;
                }
            }
            crate::share::ShareNoteKind::Failed(failure) => {
                if failure.needs_login {
                    self.share_session = crate::share::ShareSession::SignedOut { login_url: String::new() };
                    self.share_login_waiting = false;
                    self.share_login_probe = false;
                }
                let about_name = failure.about_name;
                let message = failure.message;
                let keep = self.share_draft.is_some()
                    && matches!(self.share_ui, ShareUi::Uploading { .. } | ShareUi::Confirm | ShareUi::Authorizing | ShareUi::Reading);
                if keep {
                    if let Some(draft) = &mut self.share_draft {
                        draft.error = Some(message);
                        draft.name_refused = about_name;
                    }
                    self.share_ui = ShareUi::Confirm;
                } else {
                    self.share_draft = None;
                    self.share_ui = ShareUi::Failed(message);
                }
            }
        }
        self.needs_repaint = true;
    }

    fn begin_trace_load(&mut self, load: TraceLoad) {
        self.stop_record();
        self.show_trace_load(load);
    }

    /// A trace the page's address named (`?trace=`). As
    /// [`Self::accept_stream_by_address`]: drawn when nothing is recording,
    /// and no stop is sent on its behalf.
    #[cfg_attr(not(any(target_arch = "wasm32", test)), allow(dead_code))]
    fn begin_trace_load_by_address(&mut self, load: TraceLoad) {
        if self.busy_recording() {
            self.fail("A capture is running: the trace named in the address was not opened.".into());
            return;
        }
        self.show_trace_load(load);
    }

    fn show_trace_load(&mut self, load: TraceLoad) {
        self.drop_stream_load();
        self.index.clear();
        self.reset_eviction();
        self.log_ui.reset_capture();
        self.live_all.clear();
        self.intern = InternTable::default();
        self.tracks = TrackStrip::default();
        self.selected = None;
        self.hover = None;
        self.measure = None;
        self.sample_sels.clear();
        self.follow = false;
        self.trace_args.clear();
        self.trace_flows.clear();
        self.thread_names.clear();
        self.core_marks.clear();
        self.machines.clear();
        self.cpu_diagram = false;
        self.trace_processes.clear();
        self.held_stream.trace_opened();
        self.forget_share();
        self.trace_name = Some(load.name.clone());
        self.live_edge_ns = 0;
        self.t0 = 0.0;
        self.t1 = FOLLOW_NS;
        self.content_t0 = None;
        self.content_t1 = None;
        self.user_set_view = false;
        self.clear_errors();
        self.trace_load = Some(load);
        self.needs_repaint = true;
    }

    fn merge_trace_metadata(&mut self) {
        let Some(load) = self.trace_load.as_ref() else {
            return;
        };
        for (id, text) in load.ingestor.intern.iter() {
            self.intern.insert_id(id, text);
        }
        for (pid, name) in &load.ingestor.process_names {
            if !self.trace_processes.iter().any(|p| p.pid == *pid) {
                self.trace_processes.push(ProcessJson {
                    pid: *pid,
                    name: name.clone(),
                    cpu: 0.0,
                    path: load.source_label().into(),
                });
            }
        }
        for ((pid, tid), name) in &load.ingestor.thread_names {
            self.thread_names.insert((*pid, *tid), name.clone());
        }
        self.tracks.process_sort = load.ingestor.process_sort.clone();
        self.tracks.thread_sort = load.ingestor.thread_sort.clone();
    }

    fn pump_trace_load(&mut self) {
        if self.held_perf_data.is_some() {
            if self.perf_data_waits_for_status() {
                self.needs_repaint = true;
            } else if let Some(file) = self.held_perf_data.take() {
                self.open_dropped_file(&file);
            }
        }
        #[cfg(target_arch = "wasm32")]
        {
            // What `?trace=` named: a trace to draw, never a capture to
            // hand to the service (see `same_origin_trace_path`).
            let linked = self.query_file.lock().ok().and_then(|mut g| g.take());
            if let Some(file) = linked {
                if !crate::share::is_stream_file(&file.name()) && !is_bundle_name(&file.name()) {
                    self.begin_trace_load_by_address(chrome_load::start_wasm_file(file));
                }
            }
            let file = self.pending_file.lock().ok().and_then(|mut g| g.take());
            if let Some(file) = file {
                if crate::share::is_stream_file(&file.name()) {
                    self.net.import_stream_file(file);
                } else if is_bundle_name(&file.name()) {
                    // A perfr capture: the service opens it and streams it
                    // back like a capture, names and samples included.
                    if self.has_service() {
                        self.import_pending = true;
                        self.net.import_capture_file(file);
                    } else {
                        self.fail(bundle_needs_service(&file.name()));
                    }
                } else if chrome_load::is_perf_data_name(&file.name()) && self.perf_data_waits_for_status() {
                    // Asked again at the next frame.
                    if let Ok(mut slot) = self.pending_file.lock() {
                        *slot = Some(file);
                    }
                    self.needs_repaint = true;
                } else if chrome_load::is_perf_data_name(&file.name()) && self.opens_perf_data() {
                    // The service names the frames; see `opens_perf_data`.
                    self.import_pending = true;
                    self.net.import_capture_file(file);
                } else {
                    self.begin_trace_load(chrome_load::start_wasm_file(file));
                }
            }
        }
        let evs = {
            let Some(load) = self.trace_load.as_mut() else {
                return;
            };
            match load.pump() {
                Ok(evs) => evs,
                Err(e) => {
                    self.fail(e);
                    self.trace_load = None;
                    return;
                }
            }
        };
        let n = evs.len();
        for ev in evs {
            self.live_edge_ns = self.live_edge_ns.max(ev.end_ns());
            self.live_all.push(&ev);
            self.index.insert(ev);
        }
        self.merge_trace_metadata();
        self.refresh_content_bounds();
        let first = self
            .trace_load
            .as_ref()
            .map(|l| !l.first_paint)
            .unwrap_or(false);
        let done = self
            .trace_load
            .as_ref()
            .map(|l| l.finished)
            .unwrap_or(false);
        if ((n > 0 && first) || done) && !self.user_set_view {
            self.fit_to_content();
            if let Some(l) = self.trace_load.as_mut() {
                l.first_paint = true;
            }
            self.needs_repaint = true;
        } else if n > 0 {
            self.needs_repaint = true;
        }
        if done {
            if let Some(load) = self.trace_load.take() {
                let source = load.source_label();
                self.trace_args = load.ingestor.args;
                self.trace_flows = load.ingestor.flows;
                self.intern = load.ingestor.intern;
                self.thread_names = load.ingestor.thread_names;
                self.tracks.process_sort = load.ingestor.process_sort;
                self.tracks.thread_sort = load.ingestor.thread_sort;
                self.trace_processes = load
                    .ingestor
                    .process_names
                    .into_iter()
                    .map(|(pid, name)| ProcessJson {
                        pid,
                        name,
                        cpu: 0.0,
                        path: source.into(),
                    })
                    .collect();
                self.trace_name = Some(load.name);
            }
        }
    }

    fn take_dropped_traces(&mut self, ctx: &Context) {
        let dropped = ctx.input(|i| i.raw.dropped_files.clone());
        if dropped.is_empty() {
            return;
        }
        self.open_dropped_file(&dropped[0]);
    }

    /// Open a local capture, trace, or story through the same loader as a drop.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn open_path(&mut self, path: &std::path::Path) {
        self.open_dropped_file(&egui::DroppedFile {
            path: Some(path.to_path_buf()),
            ..Default::default()
        });
    }

    fn open_dropped_file(&mut self, f: &egui::DroppedFile) {
        let name = if f.name.is_empty() {
            f.path.as_deref()
                .and_then(std::path::Path::file_name)
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| "trace.json".into())
        } else {
            f.name.clone()
        };
        if perfr_story::is_story_filename(&name) {
            if let Some(bytes) = &f.bytes {
                match String::from_utf8(bytes.to_vec()) {
                    Ok(text) => {
                        if let Err(message) = self.story.load_text(&text) {
                            self.story.error = message;
                            self.story.open = true;
                        }
                    }
                    Err(_) => self.fail(format!("{name}: a story is UTF-8 JSON")),
                }
                return;
            }
            #[cfg(not(target_arch = "wasm32"))]
            if let Some(path) = &f.path {
                match std::fs::read_to_string(path) {
                    Ok(text) => {
                        if let Err(message) = self.story.load_text(&text) {
                            self.story.error = message;
                            self.story.open = true;
                        }
                    }
                    Err(e) => self.fail(format!("{name}: {e}")),
                }
                return;
            }
        }
        if crate::share::is_stream_file(&name) {
            if let Some(bytes) = &f.bytes {
                self.accept_stream(bytes.to_vec());
                return;
            }
            #[cfg(not(target_arch = "wasm32"))]
            if let Some(path) = &f.path {
                match std::fs::read(path) {
                    Ok(bytes) => self.accept_stream(bytes),
                    Err(e) => self.fail(format!("{name}: {e}")),
                }
                return;
            }
            self.fail(format!("{name}: could not read the capture"));
            return;
        }
        if is_bundle_name(&name) {
            if !self.has_service() {
                self.fail(bundle_needs_service(&name));
                return;
            }
            #[cfg(not(target_arch = "wasm32"))]
            if let Some(path) = &f.path {
                match std::fs::read(path) {
                    Ok(bytes) => {
                        self.import_pending = true;
                        self.net.import_capture(bytes);
                    }
                    Err(e) => self.fail(format!("{name}: {e}")),
                }
                return;
            }
            match &f.bytes {
                Some(bytes) => {
                    self.import_pending = true;
                    self.net.import_capture(bytes.to_vec());
                }
                None => self.fail(format!("{name}: open captures from the web viewer")),
            }
            return;
        }
        if !chrome_load::is_trace_name(&name) {
            self.fail(format!("Not a Chrome or Perfetto trace, or a perf.data: {name}"));
            return;
        }
        if chrome_load::is_perf_data_name(&name) && self.perf_data_waits_for_status() {
            self.held_perf_data = Some(f.clone());
            self.needs_repaint = true;
            return;
        }
        if chrome_load::is_perf_data_name(&name) && self.opens_perf_data() {
            // The service names the frames; see `opens_perf_data`.
            #[cfg(not(target_arch = "wasm32"))]
            if let Some(path) = &f.path {
                match std::fs::read(path) {
                    Ok(bytes) => {
                        self.import_pending = true;
                        self.net.import_capture(bytes);
                    }
                    Err(e) => self.fail(format!("{name}: {e}")),
                }
                return;
            }
            if let Some(bytes) = &f.bytes {
                self.import_pending = true;
                self.net.import_capture(bytes.to_vec());
                return;
            }
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            if let Some(path) = &f.path {
                let size = std::fs::metadata(path).ok().map(|m| m.len());
                self.begin_trace_load(chrome_load::spawn_path_read(name, path.clone(), size));
                return;
            }
        }
        if let Some(bytes) = &f.bytes {
            self.begin_trace_load(TraceLoad::from_bytes(name, bytes.to_vec()));
        }
    }

    fn samples_per_second(&self) -> f64 {
        let period = self
            .sample_period_ms
            .trim()
            .parse::<f64>()
            .unwrap_or(1.0)
            .max(0.01);
        1000.0 / period
    }

    fn capture_start(&self, pid: u32) -> CaptureStart {
        CaptureStart {
            pid,
            // Of a capture without a target there are no others either.
            also_pids: if pid > 0 { self.also_pids.clone() } else { Vec::new() },
            sample_children: self.opt_children,
            enable_api: self.opt_api,
            context_switches: self.opt_csw,
            thread_states: self.opt_thread_states,
            sampling: self.opt_sampling,
            samples_per_second: if self.opt_sampling {
                self.samples_per_second()
            } else {
                0.0
            },
            unwinding: if self.unwind_dwarf {
                "dwarf".into()
            } else {
                "frame_pointers".into()
            },
            dynamic_instrumentation_method: if self.user_space_hooks {
                "frida".into()
            } else {
                "kernel_uprobes".into()
            },
            instrumented_function_ids: self.selected_hooks.iter().map(|f| f.function_id).collect(),
            show_all_processes: self.show_all_processes,
            uprobe_duplicate_filter: self.uprobe_duplicate_filter,
            auto_profile: self.auto_profile,
            machine_health: self.opt_health,
            python_stacks: self.opt_python,
            program_output: self.opt_output,
            gpu_kernels: self.opt_gpu,
        }
    }

    fn note_fps(&mut self, dt: f32) {
        if dt <= 0.0 {
            return;
        }
        let inst = 1.0 / dt;
        if self.fps_ema <= 0.0 {
            self.fps_ema = inst;
        } else {
            self.fps_ema = self.fps_ema * 0.85 + inst * 0.15;
        }
    }

    fn apply_layout(&mut self, ctx: &Context) {
        let points_w = ctx.screen_rect().width().max(1.0);
        let css_w = css_viewport_width(ctx).max(1.0);
        let scale = points_w / css_w;
        self.header_w = header_w_for(css_w) * scale;
        let narrow = is_narrow_width(css_w);
        if narrow == self.was_narrow {
            return;
        }
        if narrow {
            if !self.capture_user {
                self.capture_open = false;
            }
            if !self.compact_user {
                self.compact = true;
            }
        } else if !self.compact_user {
            self.compact = false;
        }
        self.was_narrow = narrow;
    }

    fn chrome_collapsed(&self) -> bool {
        chrome_collapsed(self.immersive, self.fullscreen, self.was_narrow)
    }

    fn sync_fullscreen(&mut self, ctx: &Context) {
        let os = page_is_fullscreen(ctx);
        if os {
            self.fullscreen = true;
            self.immersive = false;
            self.pending_fs = 0;
            return;
        }
        if self.pending_fs > 0 {
            self.pending_fs -= 1;
            if self.pending_fs == 0 {
                self.immersive = true;
                self.fullscreen = true;
            }
            return;
        }
        self.fullscreen = self.immersive;
    }

    fn set_fullscreen(&mut self, ctx: &Context, on: bool) {
        if on {
            let api = fullscreen_api_enabled();
            // An iframe without `allow="fullscreen"` cannot take the screen,
            // and hiding the chrome inside its frame makes nothing bigger.
            // The page in a tab of its own is what the reader asked for.
            if !api && page_is_framed() {
                open_page_in_new_tab();
                return;
            }
            set_page_fullscreen(ctx, true);
            if api {
                self.pending_fs = 8;
                self.immersive = false;
            } else {
                self.immersive = true;
                self.pending_fs = 0;
            }
            self.fullscreen = true;
        } else {
            set_page_fullscreen(ctx, false);
            self.immersive = false;
            self.pending_fs = 0;
            self.fullscreen = false;
        }
    }

    fn refresh_scope_stats(&mut self, t0: u64, t1: u64, y_cull: Option<YCull>) {
        let gen = self.tracks.layout_gen();
        let scroll_q = y_cull.map(|c| (c.y0 * 4.0) as i32).unwrap_or(0);
        let vis = match self.visible_cache {
            Some((ct0, ct1, cgen, cscroll, n))
                if ct0 == t0 && ct1 == t1 && cgen == gen && cscroll == scroll_q =>
            {
                n
            }
            _ => {
                let n = count_visible_scopes(&self.index, self.tracks.layout(), t0, t1, y_cull);
                self.visible_cache = Some((t0, t1, gen, scroll_q, n));
                n
            }
        };
        self.visible_count = vis;
        self.draw_label = match self.last_lod {
            perfr_live_render::TimelineLod::Instanced => {
                let n = self
                    .last_instances
                    .iter()
                    .filter(|i| i.kind == kind::API_SCOPE || i.kind == kind::API_TRACK)
                    .count() as u64;
                format!("{} draw", fmt_int(n))
            }
            perfr_live_render::TimelineLod::PixelColumns => "columns".into(),
        };
    }

    fn merge_trace_processes(&mut self) {
        for p in &self.trace_processes {
            if let Some(exist) = self.processes.iter_mut().find(|x| x.pid == p.pid) {
                if exist.name.is_empty() || exist.name.starts_with("pid ") {
                    exist.name = p.name.clone();
                }
            } else {
                self.processes.push(p.clone());
            }
        }
    }

    fn apply_status(&mut self, s: StatusJson) {
        if !self.got_status {
            // First word from the service: read the settings it keeps.
            self.net.get_settings();
        }
        self.got_status = true;
        self.last_status_seen_s = self.now_s;
        // A hook crash the service reported: show it once. A dismissed banner
        // stays dismissed until the JSON changes (a different crash).
        if s.hook_crash != self.hook_crash_seen {
            self.hook_crash_seen = s.hook_crash.clone();
            self.hook_crash = HookCrash::parse(&s.hook_crash);
        }
        // A capture started from the API (not this viewer) still names its
        // target: the Functions view and the hook menu need a process.
        if self.has_service() {
            let (selected, adopted) =
                adopt_capture_target(self.selected_pid, self.adopted_target_pid, s.target_pid);
            // A capture of several processes brings the others with it.
            if selected != self.selected_pid && selected == Some(s.target_pid) {
                self.also_pids = s.target_pids.iter().copied().filter(|pid| *pid != s.target_pid).collect();
            }
            self.selected_pid = selected;
            self.adopted_target_pid = adopted;
        }
        if self.defer_default_pid {
            self.defer_default_pid = false;
            if self.selected_pid.is_none() && self.has_service() {
                let has_one = self.processes.iter().any(|p| p.pid == 1);
                self.selected_pid = default_pid_for_first_list(true, s.hooks, s.capturing, s.target_pid, has_one);
            }
        }
        // Every answer rewrote the two boxes, four times a second: what
        // was typed in them was gone before Apply could be reached.
        if !self.config_edited {
            self.ring_mb = format_ring_mb(s.ring_bytes);
            if let Some(p) = &s.spill_path {
                self.spill_path = p.clone();
            }
        }
        if s.live_end_ns > 0 {
            self.live_edge_ns = self.live_edge_ns.max(s.live_end_ns);
        }
        // The capture's origin, for a viewer that joined after the
        // `CaptureStarted` frame went by: the timer and the "nothing before
        // the start" readout count from it.
        if s.capture_start_ns > 0 {
            self.capture_start_ns = s.capture_start_ns;
            // And the floor of its bounds, when what is held is the
            // service's capture and not a file or the demo, whose times are
            // on another clock altogether.
            if !s.demo && self.has_service() && !self.held_stream.is_local() && self.trace_name.is_none() {
                self.index.set_extent_floor(s.capture_start_ns);
                self.refresh_content_bounds();
            }
        }
        let capturing = s.capturing;
        // While a capture runs the service is the truth (another viewer, or
        // the HTTP API, may have switched it).
        if capturing {
            self.auto_profile = s.auto_profile;
        }
        self.resolve_recording(capturing || s.demo);
        self.status = s;
        // A deep-linked report has no capture-stop transition to ride on, so
        // it asks once, as soon as the service is talking -- and opens the
        // panel: `?report=code` (or any `?report=`) means the operator asked
        // to see it, but `show_whole_capture_report` only requests the data,
        // and nothing else opens the panel until a live capture stops. Without
        // this a deep-linked report tab stays behind a closed panel.
        if self.pending_report_request {
            self.pending_report_request = false;
            self.open_right_tab(self.report_tab);
            self.show_whole_capture_report();
            self.net.get_modules(self.selected_pid.unwrap_or(0));
        }
        if self.pending_collapse_scheduler {
            self.pending_collapse_scheduler = false;
            if !self.tracks.collapsed(crate::tracks::RowId::Scheduler) {
                self.tracks.toggle(crate::tracks::RowId::Scheduler);
                self.relayout_tracks();
            }
        }
        self.error.clear();
        // The capture just stopped. The report over everything recorded is
        // asked for by the capture-ended edge in `update`, which also opens
        // the panel; asking here as well had the service scan the capture
        // twice for every stop.
        if self.was_capturing && !capturing {
            // The final order of the Live table: once, on the finished counts.
            self.live_resort_pending = true;
        }
        self.was_capturing = capturing;
    }

    fn apply_process_list(&mut self, incoming: Vec<ProcessJson>) {
        let was_empty = self.processes.is_empty();
        (self.selected_pid, self.also_pids) =
            selection_after_process_refresh(self.selected_pid, &self.also_pids, &incoming);
        self.processes = incoming;
        self.merge_trace_processes();
        sort_processes_by_cpu(&mut self.processes);
        // Demo convenience on the first list only. A pid that exited stays unset.
        // If status has not arrived yet, wait: `hooks` defaults to false and
        // would otherwise select pid 1 (systemd) during a live capture.
        if was_empty && self.selected_pid.is_none() {
            let has_one = self.processes.iter().any(|p| p.pid == 1);
            match default_pid_for_first_list(
                self.got_status,
                self.status.hooks,
                self.status.capturing,
                self.status.target_pid,
                has_one,
            ) {
                Some(pid) => self.selected_pid = Some(pid),
                None if !self.got_status && has_one => self.defer_default_pid = true,
                None => {}
            }
        }
    }

    fn drain_net(&mut self) {
        crate::logging::flush();
        let inbox = self.net.take();
        // A loaded stream replaces the capture, which drops any share still
        // in flight, before notes from that old attempt are applied.
        if let Some(bytes) = inbox.loaded_stream {
            if inbox.loaded_stream_by_address {
                self.accept_stream_by_address(bytes);
            } else {
                self.accept_stream(bytes);
            }
        }
        self.accept_stream_pieces(inbox.stream_pieces);
        self.pump_stream_load();
        if let Some(text) = inbox.loaded_story {
            if let Err(message) = self.story.load_text(&text) {
                self.story.error = message;
                self.story.open = true;
            }
        }
        self.story_maybe_fetch_capture();
        if self.host.share() {
            if let Some(token) = inbox.share_token {
                self.share_token = Some(token);
            }
            let login_signalled = inbox.share_login_signalled;
            for note in inbox.share_notes {
                if note.gen != self.share_gen {
                    continue;
                }
                self.apply_share_note(note.kind);
            }
            if login_signalled
                && self.share_open
                && !matches!(self.share_ui, ShareUi::Uploading { .. } | ShareUi::Authorizing)
            {
                self.share_login_waiting = false;
                self.share_login_probe = true;
                self.request_share_session(true);
            }
        }
        self.http_ok = inbox.http_ok;
        self.ws_ok = inbox.ws_ok;
        // Throughput over half-second windows, smoothed, so the chip reads
        // as a rate rather than a flicker of per-frame batch sizes.
        self.ws_window_bytes += inbox.bytes_in.saturating_sub(self.ws_bytes_seen);
        self.ws_bytes_seen = inbox.bytes_in;
        if self.ws_window_start_s < 0.0 {
            self.ws_window_start_s = self.now_s;
        }
        let elapsed = self.now_s - self.ws_window_start_s;
        if elapsed >= 0.5 {
            let rate = self.ws_window_bytes as f64 / elapsed;
            self.ws_rate_bps = self.ws_rate_bps * 0.5 + rate as f32 * 0.5;
            self.ws_window_bytes = 0;
            self.ws_window_start_s = self.now_s;
        }
        // What only a capture service sends: its status and settings, the
        // process list, reports, symbols, code.
        if self.host.service() {
            if let Some(s) = inbox.status {
                self.apply_status(s);
            }
            if let Some(s) = inbox.settings {
                let text = s.get("track_order").and_then(|v| v.as_str()).unwrap_or("").to_string();
                self.track_order.adopt_settings(&text);
                self.track_order_applied_s = -1.0;
                self.server_settings = Some(s);
            }
            if let Some(reply) = inbox.track_order {
                self.arranging.adopt_remembered(&reply.process, reply.text, reply.path);
                self.needs_repaint = true;
            }
            if let Some(b) = inbox.bench {
                self.bench_status = b;
                self.needs_repaint = true;
            }
            if let Some(p) = inbox.processes {
                self.apply_process_list(p);
            }
            self.apply_service_reports(inbox.sampling, inbox.tree);
            if let Some(m) = inbox.modules {
                self.modules = Some(m);
            }
            if let Some(answer) = inbox.diff {
                self.apply_compare(answer);
            }
            if let Some(result) = inbox.disassembly {
                self.code_loading = false;
                match result {
                    Ok(d) => {
                        // The function's own file, when the line table names one
                        // and it is not what is open already, for the two to be
                        // read together.
                        let want = if !d.function.file.is_empty() { d.function.file.clone() } else { d.files.first().cloned().unwrap_or_default() };
                        let have = self.code_doc.as_ref().map(|doc| doc.path.clone()).unwrap_or_default();
                        if !want.is_empty() && want != have {
                            self.net.get_source(&want);
                        }
                        let has_lines = d.lines.iter().any(|l| l.line > 0);
                        self.code_mode = if has_lines { crate::code::CodeMode::Both } else { crate::code::CodeMode::Disassembly };
                        self.code_disasm = Some(d);
                        self.code_error.clear();
                        self.code_scroll_to = Some(0);
                        self.report_tab = ReportTab::Code;
                        self.report_open = true;
                        if self.report_collapsed {
                            self.report_collapsed = false;
                            self.report_w_override = Some(SAMPLING_PANEL_DEFAULT_W);
                        }
                    }
                    Err(e) => self.code_error = e,
                }
                self.needs_repaint = true;
            }
            if let Some(result) = inbox.source {
                match result {
                    Ok(f) => {
                        self.code_doc = Some(crate::code::CodeDoc::new(&f.path, &f.text));
                        self.code_error.clear();
                    }
                    Err(e) => self.code_error = e,
                }
                self.needs_repaint = true;
            }
            if let Some(mut s) = inbox.symbols {
                if self.selected_pid == Some(s.pid) {
                    if s.status == "ready" && s.elapsed_ms.is_none() {
                        s.elapsed_ms = Some(((self.now_s - self.symbols_started_s).max(0.0) * 1000.0) as u64);
                    }
                    self.symbols = s;
                }
            }
            if let Some(list) = inbox.function_list {
                if self.selected_pid == Some(list.pid) {
                    self.functions_pid = Some(list.pid);
                    let total = list.total.max(list.functions.len());
                    self.set_functions(list.functions, total);
                    self.functions_requested = false;
                    self.functions_server_query.clear();
                }
            }
            // Hits from the service's search over the whole index: the ones the
            // capped list does not have join it, so they can be hooked like any
            // other row.
            if let Some(hits) = inbox.function_hits {
                if Some(hits.pid) == self.functions_pid {
                    self.add_functions(hits.functions);
                }
            }
            for (generation, result) in inbox.preset_functions {
                if generation == self.presets.generation {
                    self.presets.resolving = false;
                    self.presets.pending = false;
                    match result {
                        Ok(list) if self.selected_pid == Some(list.pid) && list.status == "ready" => {
                            self.presets.reports = crate::presets::apply(&self.presets.loaded, &list.functions, &mut self.selected_hooks);
                            self.presets.message.clear();
                        }
                        Ok(_) => self.presets.message = "Process changed while resolving presets. Apply again when symbols are ready.".into(),
                        Err(error) => self.presets.message = error,
                    }
                }
            }
            if self.status.demo && self.processes.iter().all(|p| p.pid != 1) {
                let seeded_into_empty = self.processes.is_empty();
                for (pid, name) in [
                    (1u32, "perfr-demo"),
                    (10, "perfr-render"),
                    (11, "perfr-audio"),
                ] {
                    if !self.processes.iter().any(|p| p.pid == pid) {
                        self.processes.push(ProcessJson {
                            pid,
                            name: name.into(),
                            cpu: 0.0,
                            path: String::new(),
                        });
                    }
                }
                if seeded_into_empty && self.selected_pid.is_none() {
                    match default_pid_for_first_list(
                        self.got_status,
                        self.status.hooks,
                        self.status.capturing,
                        self.status.target_pid,
                        true,
                    ) {
                        Some(pid) => self.selected_pid = Some(pid),
                        None if !self.got_status => self.defer_default_pid = true,
                        None => {}
                    }
                }
            }
        }
        self.merge_trace_processes();
        if self.host.service() {
            if let Some(tl) = inbox.timeline {
                self.service_timeline = Some(tl);
                self.service_frame = None;
            }
            if let Some(fr) = inbox.frame {
                self.service_frame = Some(fr);
            }
        }
        if let Some(e) = inbox.error {
            self.apply_net_error(e);
        }
        if self.held_stream.is_local() || self.held_stream.is_loading() {
            // The file is the capture, or is becoming it. Frames still
            // arriving from a service would draw on top of it.
            self.ws_queue.clear();
        } else {
            // The queue steps out while its messages are applied: `ingest`
            // needs all of `self`.
            let mut queue = std::mem::take(&mut self.ws_queue);
            queue.extend(inbox.frames);
            let now = perfr_live_event::dev::now_ns;
            let since_last = match self.last_ingest_ns {
                0 => 0,
                last => now().saturating_sub(last),
            };
            let mut fault = None;
            drain_for(&mut queue, ingest_budget_ns(since_last), now, |bytes| match self.ingest(bytes) {
                Ok(()) => true,
                Err(f) => {
                    fault = Some(f);
                    false
                }
            });
            self.last_ingest_ns = now();
            match fault {
                // What is queued continues the stream that just failed.
                Some(fault) => self.socket_fault(fault),
                None => {
                    // What is left is taken next frame, and there has to be
                    // one: nothing else may be asking for it.
                    self.needs_repaint |= !queue.is_empty();
                    self.ws_queue = queue;
                }
            }
        }
        // Every status answer clears `error`, four times a second. This one
        // does not stop being true, and with the socket left closed it is the
        // only sign of why the timeline stands still.
        if self.error.is_empty() {
            if let Some(message) = &self.ws_incompatible {
                self.error = message.clone();
            }
        }
    }

    /// The function list of `functions_pid`, as the service sent it.
    fn set_functions(&mut self, functions: Vec<FunctionHit>, total: usize) {
        self.functions_total = total;
        self.functions = functions;
        self.functions_gen += 1;
    }

    /// Another report tab's rows are what Copy takes now.
    fn set_report_view(&mut self, view: crate::report_copy::ReportView) {
        self.report_view = view;
        self.functions_view.in_report_view = false;
    }

    /// Functions the service's search found: the ones the list does not
    /// have join it.
    fn add_functions(&mut self, hits: Vec<FunctionHit>) {
        let known: HashSet<u64> = self.functions.iter().map(|f| f.function_id).collect();
        self.functions.extend(hits.into_iter().filter(|h| !known.contains(&h.function_id)));
        self.functions_gen += 1;
    }

    /// The service's answers to `request_reports`.
    fn apply_service_reports(
        &mut self,
        sampling: Option<crate::net::SamplingReport>,
        tree: Option<crate::net::SamplingTree>,
    ) {
        // Asked before a file took the screen: about another capture than
        // the one the panel now reports on.
        if self.capture_is_local() {
            return;
        }
        if let Some(r) = sampling {
            self.sampling = Some(r);
        }
        if let Some(t) = tree {
            // Open along the hot path, the way C++ perfr's tree arrives:
            // every node over the slider's share of the samples.
            self.tree_expanded = expandable_paths_over(&t.roots, self.tree_expand_threshold);
            self.tree = Some(Arc::new(t));
            self.flame_zoom.clear();
        }
    }

    /// A request failed, or the service answered it with an error.
    fn apply_net_error(&mut self, e: String) {
        // Once per distinct error: a status poll failing every second
        // while the service is down would otherwise fill the log with
        // the same line.
        if e != self.error {
            log::warn!(target: "perfr_viewer::net", "{e}");
        }
        if self.recording && !self.recording_confirmed {
            if let Some(reason) = refused_start(&e) {
                self.recording_refused();
                self.notice = Some(if reason.is_empty() {
                    "The capture did not start.".to_string()
                } else {
                    format!("The capture did not start: {reason}")
                });
            }
        }
        self.error = e;
    }

    /// Feeds stream bytes through the frame buffer. A fault is the caller's
    /// to report: what it means depends on where the bytes came from.
    fn ingest(&mut self, bytes: &[u8]) -> Result<(), crate::frames::StreamFault> {
        // `apply_frame` needs all of `self`, so the buffer steps out while
        // the frames are applied. Nothing in there reads it.
        let mut leftover = std::mem::take(&mut self.leftover);
        let drained = crate::frames::drain_frames(&mut leftover, bytes, |frame| self.apply_frame(frame));
        self.leftover = leftover;
        let skipped = drained? as u64;
        if skipped > 0 {
            // Said once: a newer service may send its new frame type many
            // times a second.
            if self.frames_skipped == 0 {
                log::warn!(
                    target: "perfr_viewer::net",
                    "the stream has frames of a type this viewer does not know; they are skipped"
                );
            }
            self.frames_skipped += skipped;
        }
        Ok(())
    }

    /// The socket's stream cannot be read past this point. Nothing was
    /// shown for that before: the bad frame stayed at the head of the
    /// buffer, every later message queued up behind it, and the timeline
    /// stood still while memory grew.
    fn socket_fault(&mut self, fault: crate::frames::StreamFault) {
        let message = fault.socket_message();
        log::warn!(target: "perfr_viewer::net", "{message}");
        // What is queued continues the stream that just failed.
        self.ws_queue.clear();
        if !fault.reconnect_helps() {
            self.ws_incompatible = Some(message.clone());
        }
        self.error = message;
        // Closing is how the stream is found again: the retry in `update`
        // opens a new socket, which starts with a Hello and the whole ring,
        // and that replaces what is held here.
        self.net.close_ws();
    }

    fn apply_frame(&mut self, frame: LiveFrame) {
        match frame {
            LiveFrame::EventBatch { events } => {
                if self.file_trace_active() {
                    return;
                }
                for ev in &events {
                    // An event that was already running when the capture
                    // began comes only from a stored capture cut to a
                    // window, and may end long after the window does: it is
                    // drawn, and does not move the edge (nor the bounds, see
                    // `set_extent_floor`).
                    if !is_self_pid(ev.pid) && ev.start_ns >= self.capture_start_ns {
                        self.live_edge_ns = self.live_edge_ns.max(ev.end_ns());
                    }
                    self.live_all.push(ev);
                }
                // As a batch: neighbours of one lane share its lookup.
                self.index.extend(events);
                self.refresh_content_bounds();
            }
            LiveFrame::InternedString { id, text } => {
                self.intern.insert_id(id, &text);
            }
            LiveFrame::CaptureStarted { pid, start_ns } => {
                if self.import_pending {
                    self.import_started = true;
                }
                // The start of a file being read names the file's target,
                // a process of the machine and the day it was saved on.
                let of_file = self.held_stream.is_loading();
                // A capture started elsewhere (the API, an agent) names its
                // target: with nothing picked here, that is the process the
                // symbols, the hooks and the Functions view are about. The
                // target of a file is not: the service is asked about the
                // processes of its own machine, and a pid of another's
                // would be a different program here, or none.
                if pid > 0 && self.selected_pid.is_none() && self.has_service() && !of_file {
                    self.selected_pid = Some(pid);
                }
                // A fresh capture is a fresh adoption, even of a recycled pid.
                self.adopted_target_pid = (pid > 0).then_some(pid);
                self.user_set_view = false;
                self.clear_file_trace();
                self.stream_target = (of_file && pid > 0).then_some(pid);
                self.index.clear();
                self.reset_eviction();
                self.live_all.clear();
                self.log_ui.reset_capture();
                self.selected = None;
                self.hover = None;
                self.measure = None;
                self.sample_sels.clear();
                // `start_ns == 0` means "a capture is starting, its clock is
                // not known yet": the real CLOCK_MONOTONIC origin comes with
                // the service's own `CaptureStarted`.
                self.capture_start_ns = start_ns;
                self.index.set_extent_floor(start_ns);
                self.live_edge_ns = if start_ns > 0 { start_ns } else { DEMO_ORIGIN_NS };
                // A new capture, a new timer: it restarts on the next frame
                // from the capture's own clock.
                self.capture_timer = CaptureTimer::default();
            }
            LiveFrame::Status {
                capturing,
                demo,
                events_live,
                events_capacity,
                dropped,
                spilled,
                produced,
                oldest_start_ns,
                newest_end_ns,
                ring_bytes,
            } => {
                // A file's status is of the moment it was saved, and a file
                // is a finished capture (see `finish_stream`). One that
                // takes a while to arrive must not have the page record
                // for as long as it does.
                let in_file = self.held_stream.is_loading();
                let (capturing, demo) = (capturing && !in_file, demo && !in_file);
                self.apply_status(StatusJson {
                    log_path: None,
                    capturing,
                    demo,
                    events_live,
                    events_capacity,
                    dropped,
                    spilled,
                    produced,
                    oldest_start_ns,
                    newest_end_ns,
                    live_end_ns: 0,
                    capture_start_ns: 0,
                    ring_bytes,
                    // Not in this frame: what /api/status last said.
                    stream_bytes: self.status.stream_bytes,
                    evicted_before_ns: self.status.evicted_before_ns,
                    spill_path: self.status.spill_path.clone(),
                    machine: self.status.machine.clone(),
                    target_pid: self.status.target_pid,
                    target_pids: self.status.target_pids.clone(),
                    service_pid: self.status.service_pid,
                    hooks: self.status.hooks,
                    perf_data: self.status.perf_data,
                    // This frame is the WebSocket's stats push, which carries
                    // no control state; keep what /api/status last said.
                    instrumentation: self.status.instrumentation.clone(),
                    hook_crash: self.status.hook_crash.clone(),
                    // The viewer's own choice, so a stats push between a
                    // click and the next /api/status does not undo it.
                    auto_profile: self.auto_profile,
                    auto_profile_status: self.status.auto_profile_status.clone(),
                    wire: self.status.wire.clone(),
                });
                // An opened capture is all here once the service reports it
                // finished: show the whole of it.
                if self.import_started && !capturing {
                    self.import_started = false;
                    self.import_pending = false;
                    self.follow = false;
                    self.fit_to_content();
                    self.needs_repaint = true;
                }
            }
            // The viewer's own tracks use pids 2 and 3 as sentinels; on a
            // real machine those are kthreadd and pool_workqueue_release,
            // whose names must not land on the viewer's rows.
            LiveFrame::ThreadName { pid, .. } | LiveFrame::ProcessName { pid, .. } if is_self_pid(pid) => {}
            LiveFrame::ThreadName { pid, tid, name } => {
                self.thread_names.insert((pid, tid), name);
            }
            LiveFrame::ProcessName { pid, name } => {
                match self.trace_processes.iter_mut().find(|p| p.pid == pid) {
                    Some(p) => p.name = name,
                    None => self.trace_processes.push(ProcessJson {
                        pid,
                        name,
                        cpu: 0.0,
                        path: "capture".into(),
                    }),
                }
            }
            LiveFrame::TrackOrder { text } => {
                self.arranging.adopt_capture(&text);
                self.needs_repaint = true;
            }
            LiveFrame::CpuCores { cores } => {
                self.core_marks.adopt(&cores);
                self.needs_repaint = true;
            }
            LiveFrame::CpuTopology { topology } => {
                let topology = *topology;
                let cores = topology.core_infos();
                if !cores.is_empty() {
                    self.core_marks.adopt(&cores);
                }
                self.machines.adopt(topology);
                self.needs_repaint = true;
            }
            LiveFrame::CaptureFinished => {
                self.live_resort_pending = true;
                // A live capture that just stopped stays where it was -- the
                // last Follow window (~2s) -- instead of zooming out to the
                // whole capture. Fitting there was a jarring jump and dropped
                // straight into the pathological "every scope at once" view;
                // keeping the window is continuous and stays zoomed in. Follow
                // just stops, freezing the current window. A saved stream file
                // arrives all at once with this frame and has no live window to
                // keep, so it still fits to show the whole of it.
                self.follow = false;
                self.needs_repaint = true;
                // A file that is being read is fitted when it is all in, by
                // `finish_stream`, which knows whether its window is to be
                // kept: this frame is a file's last, and fitting here undid
                // the window a replay had been following.
                if self.static_capture.is_some()
                    && !self.held_stream.is_loading()
                    && !self.user_set_view
                    && self.index.event_count() > 0
                {
                    self.fit_to_content();
                }
                // A stream file ends with this frame and no status ever
                // comes: this is where its report is computed, and where a
                // `?report=` deep link is honoured.
                if self.static_capture.is_some() {
                    self.pending_report_request = false;
                    self.show_whole_capture_report();
                    self.settle_frames = 6;
                }
                // A live capture's default-to-top-down on stop is handled by the
                // falling-edge check in update(), the reliable signal.
            }
            LiveFrame::Hello { .. } => {
                self.hello_count += 1;
                // A Hello is the start of a full snapshot -- a fresh socket,
                // or the server starting a lagging viewer over -- and every
                // event that follows is the ring entire. Drop what is held so
                // nothing is counted twice; a loaded file is not the ring's
                // and stays.
                if !self.file_trace_active() {
                    self.index.clear();
                    self.reset_eviction();
                    self.live_all.clear();
                    self.log_ui.reset_capture();
                    self.thread_names.clear();
                    self.core_marks.clear();
                    self.machines.clear();
                    self.cpu_diagram = false;
                    self.trace_processes.clear();
                    self.hover = None;
                    self.refresh_content_bounds();
                    self.needs_repaint = true;
                    // The snapshot says what order the capture is in, and
                    // the rail is rebuilt from it.
                    self.arranging.forget_capture();
                }
            }
        }
    }

    fn paint_search(&mut self, ui: &mut Ui) {
        let resp = ui.add(
            egui::TextEdit::singleline(&mut self.search)
                .id_salt("perfr_scope_search")
                .desired_width(132.0)
                .hint_text("Find scopes")
                .font(FontId::monospace(11.5))
                .background_color(theme::INPUT()),
        );
        resp.clone().on_hover_text("Grey scopes that do not match");
        if self.search_active() {
            ui.label(
                RichText::new(format!("{}", self.search_ids.len()))
                    .font(FontId::monospace(10.5))
                    .color(theme::MUTED()),
            );
            if icon_pill(ui, "×", "Clear search").clicked() {
                self.search.clear();
            }
        }
        // As in the tracks box below: the key arrives on a box that has
        // just lost its focus to it.
        if (resp.has_focus() || resp.lost_focus()) && ui.input(|i| i.key_pressed(Key::Escape)) {
            self.search.clear();
        }
    }

    fn paint_track_filter(&mut self, ui: &mut Ui) {
        let resp = ui.add(
            egui::TextEdit::singleline(&mut self.track_filter)
                .id_salt("perfr_track_filter")
                .desired_width(110.0)
                .hint_text("Filter tracks")
                .font(FontId::monospace(11.5))
                .background_color(theme::INPUT()),
        );
        note_ui_rect("filter:tracks", resp.rect);
        resp.clone().on_hover_text("Show only the tracks whose name contains any of these words");
        if self.track_filter_active() {
            let total = self.tracks.catalogue_threads().len();
            let shown = total.saturating_sub(self.tracks.filtered_count());
            ui.label(
                RichText::new(format!("{shown}/{total}"))
                    .font(FontId::monospace(10.5))
                    .color(theme::MUTED()),
            );
            if icon_pill(ui, "×", "Clear the tracks filter").clicked() {
                self.track_filter.clear();
            }
        }
        // egui's TextEdit gives up focus on Escape before this runs, so the
        // key shows up on a box that has just lost focus (as the report's
        // filter box also handles it).
        if (resp.has_focus() || resp.lost_focus()) && ui.input(|i| i.key_pressed(Key::Escape)) {
            self.track_filter.clear();
        }
    }

    fn transport_record(&mut self, ui: &mut Ui) {
        let recording = self.recording || self.status.demo || self.status.capturing;
        // "Rec" and "Stop" in one width, so pressing it moves nothing after it.
        if recording {
            if pill_min_w(ui, "Stop", true, RECORD_PILL_W)
                .on_hover_text(if self.status.hooks && !self.status.demo {
                    "Stop capture"
                } else {
                    "Stop demo"
                })
                .clicked()
            {
                self.stop_record();
            }
        } else {
            let record_ok = true;
            let resp = pill_min_w(ui, "Rec", false, RECORD_PILL_W).on_hover_text(if self.status.hooks {
                if self.selected_pid.is_some() {
                    "Start a real PerfrService capture of the selected process"
                } else {
                    "Capture with no target: the scheduler, perfr, and every instrumented process"
                }
            } else {
                "No PerfrService hooks — Record starts the demo producer"
            });
            if resp.clicked() && record_ok {
                self.start_record();
            }
        }
    }

    /// The file picker behind Open, More's "Open…" and Ctrl+O. The browser's
    /// hands the file over later, through `pending_file`; the native one
    /// blocks until a file is picked and loads it here.
    fn open_file_dialog(&mut self) {
        #[cfg(target_arch = "wasm32")]
        chrome_load::start_open_dialog(&self.pending_file);
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(path) = chrome_load::start_open_dialog() {
            self.open_path(&path);
        }
    }

    fn transport_open(&mut self, ui: &mut Ui) {
        if pill(ui, "Open", false)
            .on_hover_text("Open a saved capture (.perfr.zip, .perfr.stream), a Chrome trace (.json / .json.gz), a Perfetto trace (.pftrace / .pb) or a Linux perf.data — or drop the file on the page")
            .clicked()
        {
            self.open_file_dialog();
        }
    }

    fn transport_overflow_items(&mut self, ui: &mut Ui) {
        // The wide bar has Save and Share of its own; the narrow bar keeps
        // them here.
        if self.chrome_collapsed() || self.was_narrow {
            if self.has_service() {
                self.transport_save(ui);
            }
            self.transport_share(ui);
        }
        // Hooks are set up for a capture the service will take.
        if self.has_service() {
            let presets = ui.button("Instrumentation presets…");
            note_ui_rect("Presets", presets.rect);
            if presets.clicked() { self.presets.open = true; ui.close(); }
        }
        ui.set_min_width(220.0);
        if self.has_service()
            && (!self.status.hooks || !self.status.capturing)
            && ui
                .selectable_label(self.status.demo, "Demo")
                .on_hover_text("Dummy scopes (no PerfrService attach)")
                .clicked()
        {
            if self.status.demo || self.recording {
                self.stop_record();
            } else {
                self.start_demo_path();
            }
            ui.close();
        }
        if ui
            .button("Open…")
            .on_hover_text("Open a saved capture (.perfr.zip, .perfr.stream), a Chrome trace (.json / .json.gz), a Perfetto trace (.pftrace / .pb) or a Linux perf.data — or drop the file on the page")
            .clicked()
        {
            self.open_file_dialog();
            ui.close();
        }
        if ui
            .selectable_label(self.capture_open, "Settings")
            .on_hover_text("The process, what to collect, unwinding, hooks, the interface")
            .clicked()
        {
            self.capture_open = !self.capture_open;
            self.capture_user = true;
            ui.close();
        }
        let report = ui.selectable_label(self.report_open, "Report   R");
        note_ui_rect("Report", report.rect);
        if report.clicked() { self.toggle_report(); ui.close(); }
        let own = ui.selectable_label(self.self_pane_open, "Self   F2");
        note_ui_rect("Self", own.rect);
        if own.clicked() { self.self_pane_open = !self.self_pane_open; ui.close(); }
        // The benchmark producer lives in the service.
        if self.has_service() {
            let bench = ui.selectable_label(self.bench_open, "Benchmark   F3")
                .on_hover_text("Fake scopes from the service at a rate you set while it runs");
            note_ui_rect("Benchmark", bench.rect);
            if bench.clicked() { self.bench_open = !self.bench_open; ui.close(); }
        }
        ui.separator();
        if ui
            .selectable_label(self.capture_open, "UI knobs")
            .on_hover_text("Row spacing, track density and the like: in the settings")
            .clicked()
        {
            self.capture_open = true;
            self.capture_user = true;
            ui.close();
        }
        ui.separator();
        // The website: landing page, manual and dev blog.
        if ui
            .button("Website & docs")
            .on_hover_text("perfr.dev: the manual and the dev blog")
            .clicked()
        {
            ui.ctx().open_url(egui::OpenUrl::new_tab("https://perfr.dev/"));
            ui.close();
        }
        let about = ui.button("About").on_hover_text(perfr_build_info::version_line());
        note_ui_rect("About", about.rect);
        if about.clicked() {
            self.about_open = true;
            ui.close();
        }
        ui.separator();
        if let Some(path) = &self.status.log_path {
            ui.label(
                RichText::new(format!("service log {path}"))
                    .font(FontId::monospace(10.5))
                    .color(theme::MUTED()),
            )
            .on_hover_text("The service's log file. This page's own log lines are relayed into it too.");
        }
        ui.label(
            RichText::new(format!("renderer {}", self.gpu_backend))
                .font(FontId::monospace(10.5))
                .color(theme::MUTED()),
        )
        .on_hover_text(
            "The graphics backend in use. WebGL2 by default; add ?webgpu to the \
             URL to try WebGPU where the driver supports it.",
        );
        ui.menu_button("Color scheme", |ui| {
            let current = perfr_live_event::theme::active().key;
            for theme in perfr_live_event::theme::THEMES {
                if ui.selectable_label(current == theme.key, theme.name).clicked() {
                    self.set_color_scheme(theme.key, ui.ctx());
                    ui.close();
                }
            }
        })
        .response
        .on_hover_text("Recolour the whole viewer — chrome, scopes and thread states");
        let inspector = ui.selectable_label(self.report_open && self.report_tab == ReportTab::Inspector, "Inspector   I");
        note_ui_rect("Inspector", inspector.rect);
        if inspector.clicked() { self.open_right_tab(ReportTab::Inspector); ui.close(); }
        if ui.button("Rectangle selection report").clicked() { self.open_right_tab(ReportTab::Selection); ui.close(); }
        if ui.button("Story").on_hover_text("Steps over this capture. Edit adds a step from the current view.").clicked() {
            self.story.open = true;
            if self.story.doc.is_none() {
                self.story.ensure_blank();
            }
            self.story.begin_edit();
            ui.close();
        }
        if ui.button("Demo story").on_hover_text("The story for captures/box3d.perfr.stream").clicked() {
            self.story.load_demo();
            ui.close();
        }
        if ui
            .selectable_label(self.compact, "Compact tracks")
            .on_hover_text("Track density")
            .clicked()
        {
            self.compact = !self.compact;
            self.compact_user = true;
        }
        ui.separator();
    }

    /// Switch the colour scheme: set it active, rebuild egui's visuals from
    /// it, remember the choice, and repaint. Each timeline drops what it
    /// holds in the old colours when it is next drawn: the scheme is part
    /// of the key it compares (`GpuDirtyKey::scheme`).
    fn set_color_scheme(&mut self, key: &str, ctx: &Context) {
        if !perfr_live_event::theme::set_active_by_key(key) {
            return;
        }
        self.scheme = perfr_live_event::theme::active().key;
        apply_perfr_visuals(ctx);
        save_theme(key);
        self.needs_repaint = true;
    }

    fn paint_verbose_stats(&self, ui: &mut Ui) {
        if let Some(load) = &self.trace_load {
            ui.label(
                RichText::new(load.progress_line())
                    .font(FontId::monospace(11.0))
                    .color(theme::ACCENT()),
            );
        } else if let Some(name) = &self.trace_name {
            ui.label(
                RichText::new(format!(
                    "trace {name}  {} ev",
                    fmt_int(self.index.event_count() as u64)
                ))
                .font(FontId::monospace(11.0))
                .color(theme::TEXT()),
            );
        }
        ui.label(
            RichText::new(format!("{} live", fmt_int(self.status.events_live)))
                .font(FontId::monospace(11.0))
                .color(theme::TEXT()),
        );
        if self.visible_count > 0 || !self.draw_label.is_empty() {
            ui.label(
                RichText::new(format!(
                    "{} vis   {}",
                    fmt_int(self.visible_count as u64),
                    self.draw_label
                ))
                .font(FontId::monospace(11.0))
                .color(theme::MUTED()),
            );
        }
        if !self.lod_label.is_empty() {
            ui.label(
                RichText::new(self.lod_label)
                    .font(FontId::monospace(11.0))
                    .color(theme::MUTED()),
            );
        }
        let link = format!(
            "{}  {}{}",
            if self.http_ok { "http" } else { "http…" },
            if self.ws_ok { "ws" } else { "ws…" },
            if self.status.wire.is_empty() { String::new() } else { format!(" {}", self.status.wire) }
        );
        ui.label(
            RichText::new(link)
                .font(FontId::monospace(11.0))
                .color(theme::MUTED()),
        );
    }

    fn transport_more(&mut self, ui: &mut Ui) {
        let more = pill(ui, "More", false).on_hover_text("More");
        egui::Popup::menu(&more).show(|ui| {
            self.transport_navigation_items(ui);
            ui.separator();
            self.transport_overflow_items(ui);
        });
    }

    fn transport_narrow_bar(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            ui.add_space(6.0);
            self.paint_link_dot(ui);
            if self.has_service() {
                self.transport_record(ui);
            }
            self.transport_more(ui);
            if let Some(load) = &self.trace_load {
                ui.label(
                    RichText::new(load.progress_line())
                        .font(FontId::monospace(10.5))
                        .color(theme::ACCENT()),
                );
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.add_space(6.0);
                if fullscreen_pill(ui, self.fullscreen || self.immersive).clicked() {
                    self.set_fullscreen(ui.ctx(), !(self.fullscreen || self.immersive));
                }
                self.paint_capture_timer(ui);
            });
        });
    }

    /// Green while the service answers; red once it stops -- the WebSocket
    /// closed, an HTTP poll failed, or no status has arrived for a while.
    /// Amber only before the first answer, so a page that is still opening
    /// does not start out red.
    fn link_state(&self) -> LinkState {
        let fresh = self.last_status_seen_s >= 0.0
            && self.now_s - self.last_status_seen_s < LINK_STALE_S;
        if self.ws_ok && self.http_ok && fresh {
            LinkState::Connected
        } else if !self.got_status && self.now_s < LINK_STALE_S {
            LinkState::Connecting
        } else {
            LinkState::Lost
        }
    }

    fn paint_link_dot(&self, ui: &mut Ui) {
        if !self.host.service() && self.static_capture.is_none() {
            // The viewer with no capture named in its address: there is no
            // service to be connected to and no file to name.
            return;
        }
        if let Some(url) = &self.static_capture {
            let (rect, resp) = ui.allocate_exact_size(Vec2::splat(14.0), Sense::hover());
            ui.painter().circle_filled(rect.center(), 4.0, LINK_GREEN);
            resp.on_hover_text(format!("Capture file {url} — no service"));
            return;
        }
        let state = self.link_state();
        let (color, what) = match state {
            LinkState::Connected => (LINK_GREEN, "Connected to the service"),
            LinkState::Connecting => (LINK_AMBER, "Connecting to the service…"),
            LinkState::Lost => (LINK_RED, "Lost the service"),
        };
        let (rect, resp) = ui.allocate_exact_size(Vec2::splat(14.0), Sense::hover());
        ui.painter().circle_filled(rect.center(), 4.0, color);
        if state == LinkState::Lost {
            // A ring so the red reads as "broken", not just a colour change.
            ui.painter().circle_stroke(rect.center(), 6.0, Stroke::new(1.0, color));
        }
        let mut detail = String::new();
        if self.last_status_seen_s >= 0.0 {
            detail.push_str(&format!(
                "last status {:.1} s ago",
                (self.now_s - self.last_status_seen_s).max(0.0)
            ));
        } else {
            detail.push_str("no status yet");
        }
        detail.push_str(if self.ws_ok {
            "; event stream open"
        } else if self.ws_incompatible.is_some() {
            "; event stream closed: the service speaks another protocol version, reload the page"
        } else {
            "; event stream closed, retrying"
        });
        resp.on_hover_text(format!("{what} — {detail}"));
    }

    fn open_right_tab(&mut self, tab: ReportTab) {
        self.report_tab = tab;
        self.report_open = true;
        self.report_collapsed = false;
        if self.report_w_last < REPORT_COLLAPSE_W {
            self.report_w_override = Some(SAMPLING_PANEL_DEFAULT_W);
        }
    }

    fn toggle_report(&mut self) {
        if self.report_open && !self.report_collapsed { self.report_open = false; }
        else {
            let tab = if self.report_tab == ReportTab::Flat && self.sampling.is_none() && self.sampling_ranges.is_empty() {
                ReportTab::Live
            } else { self.report_tab };
            self.open_right_tab(tab);
        }
    }

    fn transport_navigation_items(&mut self, ui: &mut Ui) {
        let follow = ui.selectable_label(self.follow, "Follow latest   Space");
        note_ui_rect(if self.follow { "Follow:on" } else { "Follow:off" }, follow.rect);
        if follow.clicked() {
            self.follow = !self.follow;
            ui.close();
        }
        if ui.button("Fit capture   Home").clicked() { self.fit_for_reader(); ui.close(); }
        ui.separator();
        ui.label("Pan time: A / D");
        ui.label("Zoom: W / S");
        ui.label("Scroll tracks: ↑ / ↓, Page Up / Down");
    }

    fn transport(&mut self, ui: &mut Ui) {
        if self.chrome_collapsed() || self.was_narrow {
            self.transport_narrow_bar(ui);
            return;
        }
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 5.0;
            // The right end is laid out from the edge: the timer, More and
            // the fullscreen button. What is left of them gets the room that
            // remains, and is cut where it would run under them. Laid out
            // after everything else in the one run, they were what left the
            // page whenever the rest outgrew the room kept for them.
            let row = ui.available_rect_before_wrap();
            let gap = ui.spacing().item_spacing.x;
            let rest = Rect::from_min_max(row.min, Pos2::new((row.right() - self.bar_end_w - gap).max(row.left()), row.bottom()));
            ui.scope_builder(egui::UiBuilder::new().max_rect(rest).layout(Layout::left_to_right(Align::Center)), |ui| {
                let mut clip = ui.clip_rect();
                clip.max.x = clip.max.x.min(rest.right());
                ui.set_clip_rect(clip);
                self.transport_rest(ui);
            });
            // In the row as the rest left it, so both are centred on one line.
            let line = Rect::from_x_y_ranges(row.x_range(), ui.min_rect().y_range());
            let mut end = ui.new_child(
                egui::UiBuilder::new().id_salt("bar_end").max_rect(line).layout(Layout::right_to_left(Align::Center)),
            );
            end.add_space(6.0);
            if fullscreen_pill(&mut end, self.fullscreen).clicked() {
                self.set_fullscreen(end.ctx(), !self.fullscreen);
            }
            self.transport_more(&mut end);
            if row.width() >= 1024.0 {
                let report = pill(&mut end, "Report", self.report_open && !self.report_collapsed)
                    .on_hover_text("Toggle report (R)");
                if report.clicked() { self.toggle_report(); }
            }
            self.paint_capture_timer(&mut end);
            let end_rect = end.min_rect();
            ui.advance_cursor_after_rect(end_rect);
            // The rest was given its room from the width this had a frame
            // ago. It changes when the page gains or loses its service.
            if (end_rect.width() - self.bar_end_w).abs() > 0.5 {
                self.bar_end_w = end_rect.width();
                ui.ctx().request_repaint();
            }
        });
    }

    /// The wide bar left of its right end: the controls, the search boxes
    /// and the status line, which takes the room that is left.
    fn transport_rest(&mut self, ui: &mut Ui) {
        {
            self.paint_link_dot(ui);
            if self.has_service() {
                let recording = self.recording || self.status.demo || self.status.capturing;
                if record_button(ui, recording).on_hover_text("Start/stop capture (X)").clicked() {
                    if recording { self.stop_record(); } else { self.start_record(); }
                }
                self.transport_open(ui);
                self.transport_save(ui);
                self.transport_share(ui);
                if icon_button(ui, "Clear", "Empty the capture", paint_clear_icon).clicked() { self.clear_everything(); }
                if icon_button(ui, "Settings", "Capture settings", paint_gear_icon).clicked() {
                    self.capture_open = !self.capture_open;
                    self.capture_user = true;
                }
                self.paint_process_picker(ui, "perfr_processes_strip");
            } else {
                // A page with no service has nothing to record or save. It
                // opens files, unless its address already named the one it
                // shows.
                if self.static_capture.is_none() {
                    self.transport_open(ui);
                }
                self.transport_share(ui);
            }
            self.paint_search(ui);
            if ui
                .selectable_label(self.log_ui.open, "Logs")
                .on_hover_text("Log lines for the visible time range")
                .clicked()
            {
                self.log_ui.open = !self.log_ui.open;
            }
            self.paint_track_filter(ui);
            self.paint_symbols_status(ui);
        }
    }

    /// The capture timer, at the right end of the bar left of More: how long
    /// the capture has been running, on its own clock; after Stop, how long
    /// it ran, until Clear or the next Record. Its slot is there, empty,
    /// before the first capture, so starting one moves nothing: right of
    /// Record, where it was, its appearing pushed every control after it.
    ///
    /// Beside it, on a page with a service, what the capture would weigh
    /// saved as a stream now: the service's own count, a few times a
    /// second. It stops growing at the ring's size, where the oldest events
    /// start to go; from then it is drawn in the accent colour.
    fn paint_capture_timer(&self, ui: &mut Ui) {
        // The size reads after the timer whichever way it is laid out: the
        // bar's right end runs from the right, where the slot allocated
        // first is the rightmost.
        if ui.layout().main_dir() == egui::Direction::RightToLeft {
            self.paint_capture_size(ui);
            self.paint_capture_elapsed(ui);
        } else {
            self.paint_capture_elapsed(ui);
            self.paint_capture_size(ui);
        }
    }

    fn paint_capture_elapsed(&self, ui: &mut Ui) {
        let font = FontId::monospace(11.5);
        let (rect, resp) = ui.allocate_exact_size(Vec2::new(capture_timer_slot_w(ui, &font), 22.0), Sense::hover());
        let t = self.capture_timer;
        if !t.running && t.shown_s <= 0.0 {
            return;
        }
        let color = if t.running { theme::TEXT() } else { theme::MUTED() };
        let text = ui.painter().text(rect.right_center(), Align2::RIGHT_CENTER, format_elapsed(t.shown_s), font, color);
        resp.on_hover_text(if t.running {
            "How long this capture has been running"
        } else {
            "How long the last capture ran"
        });
        note_ui_rect("Timer", text);
    }

    fn paint_capture_size(&self, ui: &mut Ui) {
        // No slot on a page that has no service to ask (the viewer's own,
        // one opened on a capture's address): it never has a size to show.
        if !self.has_service() {
            return;
        }
        let font = FontId::monospace(11.5);
        let (rect, resp) = ui.allocate_exact_size(Vec2::new(capture_size_slot_w(ui, &font), 22.0), Sense::hover());
        let Some(size) = self.capture_size() else { return };
        let color = if size.full {
            theme::ACCENT()
        } else if self.capture_timer.running {
            theme::TEXT()
        } else {
            theme::MUTED()
        };
        let text = ui.painter().text(rect.right_center(), Align2::RIGHT_CENTER, crate::util::fmt_bytes(size.bytes), font, color);
        let mut tip = if size.full {
            format!(
                "What this capture weighs saved as a stream. The ring is full ({}): the oldest events are dropped as new \
                 ones arrive. Its size is in the settings.",
                crate::util::fmt_bytes(size.ring_bytes)
            )
        } else {
            format!(
                "What this capture weighs saved as a stream. The ring holds {}; past that the oldest events are dropped.",
                crate::util::fmt_bytes(size.ring_bytes)
            )
        };
        tip.push_str("\nShare uploads it compressed further, at a little over half of this.");
        if self.eviction.done_ns > self.status.evicted_before_ns {
            tip.push_str(&format!(
                "\nThis page shows the newest {} events of it, which is what it has memory for. A save holds all of it.",
                fmt_int(self.index.event_count() as u64)
            ));
        }
        resp.on_hover_text(tip);
        note_ui_rect("Size", text);
    }

    /// The size shown beside the timer: the service's capture as a stream,
    /// when there is one and it is what is on screen.
    fn capture_size(&self) -> Option<CaptureSize> {
        if !self.has_service() || self.capture_is_local() || self.status.events_live == 0 || self.status.stream_bytes == 0 {
            return None;
        }
        Some(CaptureSize {
            bytes: self.status.stream_bytes,
            ring_bytes: self.status.ring_bytes,
            full: self.status.evicted_before_ns > 0 || self.status.dropped > 0,
        })
    }

    /// Save as a small menu: the whole capture, the selected slice when
    /// there is one, or the stream a web page embeds.
    fn transport_save(&mut self, ui: &mut Ui) {
        // The downloads are the service's exports of its own capture.
        let save = ui
            .add_enabled_ui(!self.capture_is_local(), |ui| {
                icon_button(ui, "Save", "Download the capture", paint_save_icon)
            })
            .inner
            .on_disabled_hover_text("Save downloads the service's capture, and a file is on screen");
        let slice = self.selection_span();
        egui::Popup::menu(&save).show(|ui| {
            ui.set_min_width(240.0);
            if ui
                .button("Capture (.perfr.zip)")
                .on_hover_text("Events, samples and names in one file; drop it back on the viewer to open it")
                .clicked()
            {
                let order = self.send_capture_order();
                ui.ctx().open_url(egui::OpenUrl::new_tab(
                    self.net.resolve_url(&format!("/api/capture/export?format=bundle&order={order:x}")),
                ));
                ui.close();
            }
            let slice_item = ui.add_enabled(slice.is_some(), egui::Button::new("Selected slice (.perfr.zip)"));
            if slice_item.on_hover_text("The selected time range as a capture of its own").clicked() {
                if let Some((a, b)) = slice {
                    let order = self.send_capture_order();
                    ui.ctx().open_url(egui::OpenUrl::new_tab(self.net.resolve_url(&format!(
                        "/api/capture/export?format=bundle&t0={a}&t1={b}&order={order:x}"
                    ))));
                }
                ui.close();
            }
            if ui
                .button("Stream for a web page (.perfr.stream)")
                .on_hover_text("What a connecting viewer receives, as a file; the viewer opens it with ?capture=<url> and no service")
                .clicked()
            {
                let order = self.send_capture_order();
                ui.ctx().open_url(egui::OpenUrl::new_tab(
                    self.net.resolve_url(&format!("/api/capture/export?format=stream&order={order:x}")),
                ));
                ui.close();
            }
        });
    }

    /// Whether Share can be used and what its hover text says. `None` on
    /// the native build: the upload uses the browser, and there is nothing
    /// to post to without one.
    fn share_state(&self) -> Option<(bool, &'static str)> {
        // No Share on a page that cannot share (the viewer's own), which is
        // every place the button is drawn: this is where they all ask.
        if !cfg!(target_arch = "wasm32") || !self.host.share() {
            return None;
        }
        let enabled = self.can_share();
        Some((enabled, self.share_tip(enabled)))
    }

    /// What the Share button says of itself when pointed at.
    fn share_tip(&self, enabled: bool) -> &'static str {
        if enabled {
            "Upload this capture and get a link. Sign-in is required; the size is shown before anything is sent."
        } else if self.trace_name.is_some() {
            "An imported Chrome or Perfetto trace, or a perf.data, cannot be shared yet."
        } else if self.held_stream.is_in_part() {
            "Only part of the capture arrived, so there is nothing to share. Reload the page to fetch it again."
        } else if self.held_stream.is_loading() || (self.static_capture.is_some() && self.held_stream.bytes().is_none()) {
            "The capture is still loading."
        } else {
            "Nothing to share yet."
        }
    }

    fn transport_share(&mut self, ui: &mut Ui) {
        let Some((enabled, tip)) = self.share_state() else {
            return;
        };
        let button = ui.add_enabled(
            enabled,
            egui::Button::new(RichText::new("Share").size(12.0).color(if enabled { theme::TEXT() } else { theme::MUTED() }))
                .fill(theme::TRACK())
                .stroke(Stroke::new(1.0, theme::HAIR()))
                .min_size(Vec2::new(0.0, 22.0))
                .corner_radius(4),
        ).on_hover_text(tip);
        note_ui_rect("Share", button.rect);
        if button.clicked() {
            self.open_share();
            ui.close();
        }
    }

    fn share_window(&mut self, ctx: &Context) {
        if !self.share_open {
            return;
        }
        self.refresh_share_range();
        if matches!(
            self.share_session,
            crate::share::ShareSession::SignedOut { .. }
        ) && !matches!(
            self.share_ui,
            ShareUi::Uploading { .. } | ShareUi::Authorizing
        ) && self.now_s - self.share_session_checked_at >= 2.0
        {
            self.request_share_session(true);
        }
        let mut open = true;
        let mut retry = false;
        let mut copied = false;
        let mut upload_entire = false;
        let mut upload_range = false;
        let mut cancel = false;
        let mut retry_session = false;
        let mut sign_in: Option<&'static str> = None;
        egui::Window::new("Share")
            .open(&mut open)
            .collapsible(false)
            .resizable(true)
            .default_width(520.0)
            .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
            .frame(Frame::window(&ctx.style()).fill(theme::RAIL()))
            .show(ctx, |ui| {
                ui.set_min_width(440.0);
                ui.label("Anyone with this link can view the capture.");
                ui.add_space(6.0);
                match &self.share_ui {
                    ShareUi::Uploading { loaded, total } => {
                        ui.label("Uploading…");
                        let frac = if *total > 0 {
                            (*loaded as f32 / *total as f32).clamp(0.0, 1.0)
                        } else {
                            0.0
                        };
                        let bar = ui.add(egui::ProgressBar::new(frac).show_percentage());
                        note_ui_rect("share-progress", bar.rect);
                    }
                    ShareUi::Ready { url, copied_until } => {
                        let now = ui.input(|i| i.time);
                        let show_check = *copied_until > now;
                        ui.horizontal(|ui| {
                            let width = (ui.available_width() - 36.0).max(80.0);
                            let text = ui.add_sized(
                                Vec2::new(width, 22.0),
                                egui::Label::new(
                                    RichText::new(url)
                                        .font(FontId::monospace(12.0))
                                        .color(theme::TEXT()),
                                )
                                .truncate(),
                            );
                            note_ui_rect(&format!("share-url:{url}"), text.rect);
                            text.on_hover_text(url);
                            let (label, tip, paint): (
                                &str,
                                &str,
                                fn(&egui::Painter, Rect, Color32),
                            ) = if show_check {
                                ("Copied", "Copied", paint_check_icon)
                            } else {
                                ("Copy", "Copy the link", paint_copy_icon)
                            };
                            if icon_button(ui, label, tip, paint).clicked() {
                                ui.ctx().copy_text(url.clone());
                                copied = true;
                            }
                        });
                        if show_check {
                            ui.ctx()
                                .request_repaint_after(std::time::Duration::from_millis(200));
                        }
                    }
                    ShareUi::Failed(message) => {
                        let label = ui.label(RichText::new(message).color(RECORD_RED));
                        note_ui_rect(&format!("share-error:{message}"), label.rect);
                        if ui.button("Try again").clicked() {
                            retry = true;
                        }
                    }
                    ShareUi::Confirm | ShareUi::Idle | ShareUi::Reading | ShareUi::Authorizing => {
                        self.share_confirm_body(
                            ui,
                            &mut upload_entire,
                            &mut upload_range,
                            &mut cancel,
                            &mut retry_session,
                            &mut sign_in,
                        );
                    }
                }
            });
        if copied {
            let now = ctx.input(|i| i.time);
            if let ShareUi::Ready { copied_until, .. } = &mut self.share_ui {
                *copied_until = now + 2.0;
            }
        }
        if let Some(provider) = sign_in {
            self.begin_share_login(provider);
        } else if upload_entire {
            self.start_share_upload(false);
        } else if upload_range {
            self.start_share_upload(true);
        }
        if retry_session {
            self.request_share_session(false);
        }
        if retry {
            // Still `Failed`, which is how `open_share` knows to keep the
            // name the reader gave it.
            self.share_draft = None;
            self.open_share();
        }
        if cancel {
            open = false;
        }
        self.share_open = open;
        if self.share_open
            && (matches!(
                self.share_ui,
                ShareUi::Reading | ShareUi::Uploading { .. } | ShareUi::Authorizing
            ) || matches!(
                self.share_session,
                crate::share::ShareSession::Checking | crate::share::ShareSession::SignedOut { .. }
            ))
        {
            ctx.request_repaint_after(std::time::Duration::from_millis(200));
        }
    }

    fn share_confirm_view(&self) -> crate::share::ShareConfirmView {
        let (error, whole_bytes, unslicable, range_bytes, has_range) = {
            let span = if self.measure_dragging {
                None
            } else {
                self.selection_span()
            };
            match self.share_draft.as_ref() {
                None => (None, None, false, None, false),
                Some(draft) => {
                    let fetched_len = match &draft.source {
                        ShareSource::Fetched(bytes) => Some(bytes.len()),
                        ShareSource::Loaded => None,
                    };
                    let whole_len = fetched_len.unwrap_or_else(|| {
                        self.held_stream.bytes().map(|b| b.len()).unwrap_or(0)
                    });
                    let range = draft.range.as_ref().filter(|r| Some(r.span) == span);
                    (
                        draft.error.clone(),
                        Some(whole_len as u64),
                        draft.range_unslicable,
                        range.map(|r| r.bytes.len() as u64),
                        range.is_some(),
                    )
                }
            }
        };
        crate::share::confirm_view(&crate::share::ConfirmInput {
            session: &self.share_session,
            whole_bytes,
            range_bytes,
            can_slice: !unslicable,
            has_range,
            error: error.as_deref(),
            login_waiting: self.share_login_waiting || self.share_login_probe,
            login_returned: self.share_login_returned,
            cross_origin: self.share_cross_origin,
            busy: matches!(self.share_ui, ShareUi::Authorizing),
            name: &self.share_name,
            base: &self.share_base(),
        })
    }

    /// The confirm step: sign-in, or the account, the quota, and the size
    /// of the bytes Upload will post.
    fn share_confirm_body(
        &mut self,
        ui: &mut Ui,
        upload_entire: &mut bool,
        upload_range: &mut bool,
        cancel: &mut bool,
        retry_session: &mut bool,
        sign_in: &mut Option<&'static str>,
    ) {
        let view = self.share_confirm_view();
        let signed_in = matches!(view.kind, crate::share::ShareConfirmKind::SignedIn);
        for line in &view.lines {
            match line.role {
                crate::share::ShareLineRole::Title if signed_in => {
                    ui.horizontal(|ui| {
                        let who = line.text.trim_start_matches("Sharing as ").trim();
                        let initial = who
                            .chars()
                            .next()
                            .map(|c| c.to_uppercase().to_string())
                            .unwrap_or_else(|| "?".into());
                        let (rect, _) =
                            ui.allocate_exact_size(Vec2::splat(28.0), egui::Sense::hover());
                        ui.painter()
                            .circle_filled(rect.center(), 14.0, theme::ACCENT());
                        ui.painter().text(
                            rect.center(),
                            Align2::CENTER_CENTER,
                            initial,
                            FontId::new(13.0, fonts::medium()),
                            theme::CANVAS(),
                        );
                        let label =
                            ui.label(RichText::new(&line.text).size(16.0).color(theme::TEXT()));
                        note_ui_rect(&format!("share-account:{who}"), label.rect);
                    });
                }
                crate::share::ShareLineRole::Title => {
                    let label = ui.label(RichText::new(&line.text).size(18.0).color(theme::TEXT()));
                    note_ui_rect("share-signin", label.rect);
                }
                crate::share::ShareLineRole::Quota => {
                    let label =
                        ui.label(RichText::new(&line.text).size(12.0).color(theme::MUTED()));
                    note_ui_rect(&format!("share-quota:{}", line.text), label.rect);
                    if let crate::share::ShareSession::SignedIn(account) = &self.share_session {
                        ui.add(egui::ProgressBar::new(crate::share::quota_fraction(
                            &account.quota,
                        )));
                    }
                }
                crate::share::ShareLineRole::Size => {
                    let sentence = format!("The entire capture is {}.", line.text);
                    let label = ui.label(RichText::new(sentence).size(16.0).color(theme::TEXT()));
                    note_ui_rect(&format!("share-size:{}", line.text), label.rect);
                    if let Some(n) = view.whole_bytes {
                        note_ui_rect(&format!("share-bytes:{n}"), label.rect);
                    }
                }
                crate::share::ShareLineRole::Name => {
                    ui.add_space(2.0);
                    ui.horizontal(|ui| {
                        ui.label(RichText::new("Name").size(12.0).color(theme::MUTED()));
                        // Not while the upload is being cleared to go: the
                        // name it carries is already decided.
                        let busy = matches!(self.share_ui, ShareUi::Authorizing);
                        let field = ui.add_enabled(
                            !busy,
                            egui::TextEdit::singleline(&mut self.share_name)
                                .id(egui::Id::new("perfr_share_name"))
                                .desired_width(ui.available_width())
                                .hint_text(crate::share::NAME_HINT)
                                .font(FontId::monospace(12.0))
                                .background_color(theme::INPUT()),
                        );
                        note_ui_rect("share-name", field.rect);
                        note_ui_rect(&format!("share-name-text:{}", self.share_name), field.rect);
                        if field.changed() {
                            if let Some(draft) = &mut self.share_draft {
                                draft.name_changed();
                            }
                        }
                        field.on_hover_text(
                            "The capture's name on perfr.dev, after your handle in its link. Letters, digits, '.', '_' and '-'; a '/' puts it in a folder.",
                        );
                    });
                    if !line.text.is_empty() {
                        let label =
                            ui.label(RichText::new(&line.text).size(12.0).color(theme::MUTED()));
                        note_ui_rect(&format!("share-name-note:{}", line.text), label.rect);
                    }
                }
                crate::share::ShareLineRole::Hint => {
                    let label =
                        ui.label(RichText::new(&line.text).size(12.0).color(theme::MUTED()));
                    note_ui_rect(&format!("share-hint:{}", line.text), label.rect);
                }
                crate::share::ShareLineRole::Error => {
                    let label = ui.label(RichText::new(&line.text).color(RECORD_RED));
                    note_ui_rect(&format!("share-error:{}", line.text), label.rect);
                    note_ui_rect(&format!("share-block:{}", line.text), label.rect);
                }
                crate::share::ShareLineRole::Body => {
                    ui.label(RichText::new(&line.text).size(12.0).color(theme::MUTED()));
                }
                crate::share::ShareLineRole::Progress => {
                    let label = ui.label(&line.text);
                    note_ui_rect("share-progress", label.rect);
                }
            }
            ui.add_space(4.0);
        }
        ui.add_space(4.0);
        let mut providers = false;
        ui.horizontal(|ui| {
            for action in &view.actions {
                if let crate::share::ShareAction::Provider { id, label } = action {
                    providers = true;
                    let button = ui.button(*label);
                    note_ui_rect(&format!("share-provider:{id}"), button.rect);
                    if button.clicked() {
                        *sign_in = Some(*id);
                    }
                }
            }
        });
        if providers {
            ui.add_space(6.0);
        }
        for action in &view.actions {
            match action {
                crate::share::ShareAction::Provider { .. } => {}
                crate::share::ShareAction::Upload => {
                    let button = ui.button("Upload");
                    note_ui_rect("share-upload", button.rect);
                    if button.clicked() {
                        *upload_entire = true;
                    }
                    ui.add_space(4.0);
                }
                crate::share::ShareAction::Range { bytes } => {
                    let label = format!(
                        "Share selected range ({})",
                        crate::share::format_share_bytes(*bytes)
                    );
                    let button = ui.button(label).on_hover_text(
                        "Events that overlap the selected time range, on every thread.",
                    );
                    note_ui_rect("share-range", button.rect);
                    note_ui_rect(&format!("share-range-bytes:{bytes}"), button.rect);
                    if button.clicked() {
                        *upload_range = true;
                    }
                    ui.add_space(4.0);
                }
                crate::share::ShareAction::Retry => {
                    if ui.button("Try again").clicked() {
                        *retry_session = true;
                    }
                    ui.add_space(4.0);
                }
                crate::share::ShareAction::Cancel => {
                    if ui.button("Cancel").clicked() {
                        *cancel = true;
                    }
                }
            }
        }
    }

    fn paint_symbols_status(&mut self, ui: &mut Ui) {
        let text = self.symbol_status_line();
        // The last thing left of the bar's right end: it takes what is left.
        let width = ui.available_width().max(0.0);
        let label = ui.add_sized(Vec2::new(width, 22.0),
            egui::Label::new(RichText::new(&text).size(10.5).color(theme::MUTED())).truncate());
        note_ui_rect("Symbols", label.rect);
        note_ui_rect(&format!("symbols-status:{text}"), label.rect);
        label.on_hover_text(if self.symbols.error.is_empty() { text } else { self.symbols.error.clone() });
        if self.symbols.status == "loading" { ui.ctx().request_repaint(); }
    }

    fn symbol_status_line(&self) -> String {
        if let Some(load) = &self.trace_load { return load.progress_line(); }
        if let Some(load) = &self.stream_load { return load.progress_line(); }
        if self.static_capture.is_some() { return "Saved capture".into(); }
        if !self.host.service() {
            // No service, so no process and no symbols to load: the line
            // names what the reader opened, or says nothing.
            return match &self.trace_name {
                Some(name) => name.clone(),
                None if self.index.event_count() > 0 => "Saved capture".into(),
                None => String::new(),
            };
        }
        if self.selected_pid.is_none() {
            return self.trace_name.clone().unwrap_or_else(|| "Select a process to load symbols".into());
        }
        let n = self.symbols.function_count;
        match self.symbols.status.as_str() {
            "loading" => format!("Loading {n} symbols · {:.0} ms", (self.now_s - self.symbols_started_s).max(0.0) * 1000.0),
            "ready" => format!("Loaded {n} symbols in {} ms", self.symbols.elapsed_ms.unwrap_or(0)),
            "error" => "Symbol loading failed · see Inspector".into(),
            _ => "Waiting for symbols…".into(),
        }
    }

    fn paint_process_picker(&mut self, ui: &mut Ui, id: &str) {
        let selected_text = match self.selected_pid {
            Some(pid) => {
                let p = self.processes.iter().find(|p| p.pid == pid);
                // The others are a count: the button is two hundred pixels.
                let others = self.also_pids.len();
                match p {
                    Some(p) if others > 0 => format!("{}  {}  +{others}", p.pid, p.name),
                    Some(p) => {
                        if p.path.is_empty() {
                            format!("{}  {}", p.pid, p.name)
                        } else {
                            format!("{}  {}  {:.0}%", p.pid, p.name, p.cpu)
                        }
                    }
                    None if others > 0 => format!("{pid}  +{others}"),
                    None => format!("{pid}"),
                }
            }
            None => "Select a process".into(),
        };
        // Stable ids so a 1 Hz list refresh does not tear down the popup or
        // the Filter TextEdit (ComboBox default CloseOnClick closed on type).
        let popup_id = egui::Id::new(("perfr_process_popup", id));
        let filter_id = egui::Id::new(("perfr_process_filter", id));
        let list_id = egui::Id::new(("perfr_process_scroll", id));
        let width = if id == "perfr_processes_strip" { 210.0 } else { ui.available_width().min(360.0) };
        let start = id == "start_process";
        let primary = start && self.selected_pid.is_none();
        let text = RichText::new(selected_text).size(if start { 13.0 } else { 12.0 })
            .color(if primary { theme::CANVAS() } else { theme::TEXT() });
        let button = ui.add_sized(
            Vec2::new(width, if start { 34.0 } else { 22.0 }),
            egui::Button::new(text)
                .wrap_mode(egui::TextWrapMode::Truncate)
                .fill(if primary { theme::ACCENT() } else { theme::INPUT() }),
        );
        if primary {
            paint_sort_arrow(ui, button.rect.right_center() - Vec2::new(16.0, 0.0), true);
        }
        note_ui_rect(if start { "start:process" } else { "Process" }, button.rect);
        let shortcut = ui.input_mut(|i| i.consume_key(
            egui::Modifiers::COMMAND | egui::Modifiers::SHIFT, Key::P));
        let mut hint = String::from(
            "Select process (Ctrl+Shift+P / ⌘⇧P). Tick the box of another, or Ctrl+click it, \
             to capture it as well: its samples and its rows, and those of what it launches",
        );
        for pid in &self.also_pids {
            let name = self.processes.iter().find(|p| p.pid == *pid).map_or("", |p| p.name.as_str());
            hint.push_str(&format!("\nwith {pid}  {name}"));
        }
        button.clone().on_hover_text(hint);
        let opening = shortcut || (button.clicked() && !egui::Popup::is_id_open(ui.ctx(), popup_id));
        if opening { self.process_keyboard_pid = None; }
        let popup = egui::Popup::from_response(&button)
            .id(popup_id)
            .close_behavior(PopupCloseBehavior::CloseOnClickOutside)
            .width(500.0_f32.min(ui.ctx().screen_rect().width() - 24.0))
            .open_memory(if shortcut { Some(SetOpenCommand::Bool(true)) } else { button.clicked().then_some(SetOpenCommand::Toggle) });
        popup.show(|ui| {
            // Consume navigation before TextEdit sees it, so focus stays in
            // the filter while the highlighted process moves.
            let (up, down, tick_key, enter) = ui.input_mut(|i| (
                i.consume_key(egui::Modifiers::NONE, Key::ArrowUp),
                i.consume_key(egui::Modifiers::NONE, Key::ArrowDown),
                i.consume_key(egui::Modifiers::COMMAND, Key::Enter),
                i.consume_key(egui::Modifiers::NONE, Key::Enter),
            ));
            let ctrl = ui.input(|i| i.modifiers.ctrl || i.modifiers.command);
            let filter = ui.add(
                egui::TextEdit::singleline(&mut self.process_filter)
                    .id(filter_id)
                    .desired_width(ui.available_width())
                    .hint_text("Filter")
                    .font(FontId::monospace(11.0))
                    .background_color(theme::INPUT()),
            );
            if opening {
                filter.request_focus();
            }
            note_ui_rect("process-filter", filter.rect);
            let q = self.process_filter.clone();
            let order = picker_order(&self.processes, self.selected_pid, &self.also_pids);
            let matching: Vec<u32> = order.iter().map(|i| &self.processes[*i])
                .filter(|p| process_matches_filter(p.pid, &p.name, &p.path, &q))
                .map(|p| p.pid).collect();
            if filter.changed() { self.process_keyboard_pid = None; }
            let index = self.process_keyboard_pid
                .and_then(|pid| matching.iter().position(|&p| p == pid)).unwrap_or(0);
            let index = if down { (index + 1).min(matching.len().saturating_sub(1)) }
                else if up { index.saturating_sub(1) } else { index };
            let active_pid = matching.get(index).copied();
            if up || down { self.process_keyboard_pid = active_pid; }
            let mut pick = match active_pid {
                Some(pid) if tick_key => Some(ProcessPick::Tick(pid)),
                Some(pid) if enter => Some(ProcessPick::Row(pid)),
                _ => None,
            };
            // Reserve room for twenty rows instead of inheriting a short
            // viewport from the popup's previous size or its toolbar anchor.
            let row_pitch = ui.spacing().interact_size.y + ui.spacing().item_spacing.y;
            let screen = ui.ctx().screen_rect();
            let room = (screen.bottom() - button.rect.bottom())
                .max(button.rect.top() - screen.top());
            let list_height = (20.0 * row_pitch - ui.spacing().item_spacing.y)
                .min((room - filter.rect.height() - 24.0).max(0.0));
            egui::ScrollArea::vertical()
                .id_salt(list_id)
                .min_scrolled_height(list_height)
                .max_height(list_height)
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    for p in order.iter().map(|i| &self.processes[*i]) {
                        if !process_matches_filter(p.pid, &p.name, &p.path, &q) {
                            continue;
                        }
                        let selected = active_pid == Some(p.pid);
                        let is_selected = self.selected_pid == Some(p.pid);
                        // Among several ticked, which one the hooks and
                        // the Functions tab are of has to be said.
                        let label = if is_selected && !self.also_pids.is_empty() {
                            format!("{:.1}%  {}  {}  · selected", p.cpu, p.pid, p.name)
                        } else {
                            format!("{:.1}%  {}  {}", p.cpu, p.pid, p.name)
                        };
                        let mut ticked = is_selected || self.also_pids.contains(&p.pid);
                        ui.push_id(p.pid, |ui| ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 2.0;
                            let tick = ui.checkbox(&mut ticked, "").on_hover_text(if is_selected {
                                "The selected process: its functions are the ones listed and hooked"
                            } else {
                                "Capture this process as well"
                            });
                            note_ui_rect(&format!("process-tick:{}", p.pid), tick.rect);
                            if ticked {
                                note_ui_rect(&format!("ticked-process:{}", p.pid), tick.rect);
                            }
                            if tick.changed() { pick = Some(ProcessPick::Tick(p.pid)); }
                            let text = if is_selected { RichText::new(label).strong() } else { RichText::new(label) };
                            let row = ui.selectable_label(selected, text).on_hover_text(&p.path);
                            note_ui_rect(&format!("process:{}", p.pid), row.rect);
                            if selected {
                                note_ui_rect(&format!("active-process:{}", p.pid), row.rect);
                                if up || down || filter.changed() || opening {
                                    row.scroll_to_me(Some(egui::Align::Center));
                                }
                            }
                            if ui.is_rect_visible(row.rect) {
                                note_ui_rect(&format!("visible-process:{}", p.pid), row.rect);
                            }
                            if row.clicked() {
                                pick = Some(if ctrl { ProcessPick::Tick(p.pid) } else { ProcessPick::Row(p.pid) });
                            }
                        }));
                    }
                });
            if let Some(pick) = pick {
                (self.selected_pid, self.also_pids) = pick_process(self.selected_pid, &self.also_pids, pick);
                // A row is the answer; a box is one of several, and the
                // list stays for the next.
                if matches!(pick, ProcessPick::Row(_)) {
                    egui::Popup::close_id(ui.ctx(), popup_id);
                }
            }
        });
    }

    /// The capture settings: what to collect, how to unwind, hooks and
    /// what is hooked. Inside the Settings window.
    fn capture_strip(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            ui.add_space(8.0);
            section_label(ui, "COLLECT");
            if pill(ui, "CSW", self.opt_csw)
                .on_hover_text("Context switches / Scheduler track")
                .clicked()
            {
                self.opt_csw = !self.opt_csw;
            }
            if pill(ui, "States", self.opt_thread_states)
                .on_hover_text("Thread state slices")
                .clicked()
            {
                self.opt_thread_states = !self.opt_thread_states;
            }
            if pill(ui, "API", self.opt_api)
                .on_hover_text("Manual perfr.h API scopes")
                .clicked()
            {
                self.opt_api = !self.opt_api;
            }
            if pill(ui, "Sample", self.opt_sampling)
                .on_hover_text("Callstack sampling")
                .clicked()
            {
                self.opt_sampling = !self.opt_sampling;
            }
            if pill(ui, "Health", self.opt_health)
                .on_hover_text(
                    "Node Health: the whole machine's CPU, memory, pressure, disks, network and GPU, \
                     sampled twice a second into a track under the target (Linux services)",
                )
                .clicked()
            {
                self.opt_health = !self.opt_health;
            }
            if pill(ui, "Children", self.opt_children)
                .on_hover_text(
                    "Sample the processes the captured ones launch as well, the ones already running \
                     included. Their rows are shown either way (Linux services)",
                )
                .clicked()
            {
                self.opt_children = !self.opt_children;
            }
            if pill(ui, "Python", self.opt_python)
                .on_hover_text(
                    "When the target is a Python program: its Python functions in the callstack samples, \
                     the names Python gives its threads, and a row for who holds the GIL. \
                     Read from outside, without pausing or suspending it (Linux and Windows services)",
                )
                .clicked()
            {
                self.opt_python = !self.opt_python;
            }
            if pill(ui, "Output", self.opt_output)
                .on_hover_text(
                    "What the program prints to its standard output and error, as log lines on the \
                     threads that wrote them. An agent is loaded into the program to read it, as \
                     for a hook (Linux and macOS services)",
                )
                .clicked()
            {
                self.opt_output = !self.opt_output;
            }
            if pill(ui, "GPU", self.opt_gpu)
                .on_hover_text(
                    "Every kernel and memory copy the program's GPU runs, as spans on a GPU lane under the \
                     thread that launched it, at the time the GPU ran it (CUDA: needs an NVIDIA GPU and CUPTI beside \
                     the program's CUDA runtime, which PyTorch ships). Record once the program has \
                     initialised CUDA. An agent is loaded into the program to read it (Linux services)",
                )
                .clicked()
            {
                self.opt_gpu = !self.opt_gpu;
            }
            ui.add(
                egui::TextEdit::singleline(&mut self.sample_period_ms)
                    .id_salt("perfr_sample_ms")
                    .desired_width(40.0)
                    .hint_text("ms")
                    .font(FontId::monospace(11.0))
                    .background_color(theme::INPUT()),
            );
            ui.label(
                RichText::new("ms")
                    .font(FontId::monospace(10.5))
                    .color(theme::MUTED()),
            );
            vsep(ui);
            section_label(ui, "UNWIND");
            if let Some(i) = segmented(ui, &["DWARF", "FP"], usize::from(!self.unwind_dwarf)) {
                self.unwind_dwarf = i == 0;
            }
            vsep(ui);
            section_label(ui, "HOOKS");
            if let Some(i) = segmented(ui, &["Frida", "Uprobes"], usize::from(!self.user_space_hooks)) {
                self.user_space_hooks = i == 0;
            }
            if !self.user_space_hooks && pill(ui, "Dedupe", self.uprobe_duplicate_filter)
                .on_hover_text(
                    "Drop the duplicate entry the kernel reports when a thread migrates inside a uprobe \
                     (same stack and instruction pointer, another CPU), and an entry above the last one's \
                     stack. Off shows the ghost scopes it removes; the count is on the status line either way.",
                )
                .clicked()
            {
                self.uprobe_duplicate_filter = !self.uprobe_duplicate_filter;
            }
            self.auto_unhook_control(ui);
            self.auto_profile_control(ui);
            ui.label(
                RichText::new(if self.user_space_hooks {
                    "requires permission to attach to the target"
                } else {
                    "requires Linux uprobe permissions"
                })
                .font(FontId::monospace(10.0))
                .color(theme::MUTED()),
            );
        });
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            ui.add_space(8.0);
            section_label(ui, "HOOKED");
            if ui.button("Presets…").clicked() { self.presets.open = true; }
            // Which functions are hooked lives in the Functions view (every
            // symbol of the process, a hooked column), as in C++ perfr, and
            // in the sampling report's right-click. This line only counts.
            let manual = self.selected_hooks.len();
            let auto = auto_hooked_count(&self.status.auto_profile_status);
            let text = format_hooked_count(manual, auto);
            ui.label(RichText::new(text).font(FontId::monospace(10.5)).color(theme::MUTED()));
            if pill(ui, "Functions", self.report_open && self.report_tab == ReportTab::Functions)
                .on_hover_text("Every function of the selected process, with a hooked column")
                .clicked()
            {
                // Through the one opener that also undoes a collapse: a
                // panel dragged shut keeps a width of next to nothing, and
                // opened without a new one it collapsed again a frame later.
                self.open_right_tab(ReportTab::Functions);
            }
            if manual > 0 && pill(ui, "Unhook all", false).clicked() {
                self.selected_hooks.clear();
            }
            // What actually happened to the hooked functions. Uprobes need
            // CAP_PERFMON, so "nothing was armed" is a normal outcome that has
            // to read as a fixable permissions problem, not an empty track.
            if !self.status.instrumentation.is_empty() {
                let armed = self.status.instrumentation.starts_with("instrumenting")
                    || self.status.instrumentation.starts_with("auto-profiling:");
                // Records the kernel dropped mean an incomplete capture -- the
                // ring overflowed -- so it reads amber even when hooks armed,
                // not the muted grey of a clean run.
                let lossy = self.status.instrumentation.contains("records lost");
                // A hook switched off for firing past the call-rate limit is
                // something the operator must see: it changes what the
                // timeline shows from that moment on.
                let unhooked = self.status.instrumentation.contains("auto-unhooked");
                let text = if unhooked {
                    format!("\u{26A0} {}", self.status.instrumentation)
                } else {
                    self.status.instrumentation.clone()
                };
                ui.label(
                    RichText::new(text).size(11.0).color(if armed && !lossy && !unhooked {
                        theme::MUTED()
                    } else {
                        Color32::from_rgb(0xFF, 0xB3, 0x00)
                    }),
                )
                .on_hover_text(if unhooked {
                    "A hooked function fired past the auto-unhook rate and was switched off mid-capture; an instant marks the moment on its track. The limit is in Settings.".to_string()
                } else {
                    auto_profile_summary(&self.status.auto_profile_status)
                });
            }
        });
    }

    /// The Functions view: every function the service indexed for the
    /// selected process, with a hooked column, the report filter box
    /// narrowing it. Ticking a row hooks it for the next Record, exactly as
    /// the sampling report's right-click does.
    fn function_rows(&mut self, ui: &mut Ui) {
        let presets = ui.button("Presets…");
        note_ui_rect("Presets", presets.rect);
        if presets.clicked() { self.presets.open = true; }
        let font = self.ui_tweaks.report_font;
        let Some(pid) = self.selected_pid else {
            ui.label(RichText::new("Select a process to list its functions.").color(theme::MUTED()).size(font));
            return;
        };
        if self.symbols.status != "ready" {
            ui.label(
                RichText::new(format!("Symbols for pid {pid}: {}", self.symbol_status_line()))
                    .color(theme::MUTED())
                    .size(font),
            );
            return;
        }
        if self.functions_pid != Some(pid) {
            ui.label(RichText::new("Listing functions…").color(theme::MUTED()).size(font));
            return;
        }
        self.hooked_hint(ui);
        self.hook_crash_banner(ui);
        let filter = self.report_filter.trim().to_lowercase();
        // The list holds the first 200k; a big binary (Unreal: 600k+) has
        // more. Words in the box also search the service's whole index, and
        // whatever comes back joins the list (see drain_net).
        if self.functions_total > self.functions.len() && filter.len() >= 3 && filter != self.functions_server_query {
            self.functions_server_query = filter.clone();
            self.net.search_functions(pid, &filter, 500);
        }
        let key = FunctionsViewKey {
            list: self.functions_gen,
            filter,
            sort: self.functions_sort,
            hooked: if self.functions_sort.0 == 0 { hooked_fingerprint(&self.selected_hooks) } else { 0 },
        };
        if self.functions_view.key.as_ref() != Some(&key) {
            let filter = &key.filter;
            let mut rows: Vec<usize> = self
                .functions
                .iter()
                .enumerate()
                .filter(|(_, f)| filter.is_empty() || contains_ci(&f.name, filter) || contains_ci(&f.module, filter))
                .map(|(i, _)| i)
                .collect();
            let (sort_col, sort_desc) = self.functions_sort;
            let hooked_ids: HashSet<u64> = self.selected_hooks.iter().map(|h| h.function_id).collect();
            let functions = &self.functions;
            // The list arrives alphabetical; only another column costs a sort.
            if sort_col != 1 || sort_desc {
                rows.sort_by(|&a, &b| {
                    let (fa, fb) = (&functions[a], &functions[b]);
                    let ord = match sort_col {
                        0 => hooked_ids
                            .contains(&fa.function_id)
                            .cmp(&hooked_ids.contains(&fb.function_id))
                            .then(fb.name.cmp(&fa.name)),
                        1 => cmp_ci(&fa.name, &fb.name),
                        2 => fa.size.cmp(&fb.size).then(fb.name.cmp(&fa.name)),
                        _ => cmp_ci(&fa.module, &fb.module).then(fb.name.cmp(&fa.name)),
                    };
                    if sort_desc { ord.reverse() } else { ord }
                });
            }
            self.functions_view = FunctionsView { key: Some(key), rows, in_report_view: false };
        }
        // Record the rows for Ctrl+C / Copy, in this on-screen order.
        if !self.functions_view.in_report_view {
            let mut view = crate::report_copy::ReportView::new(
                &["function", "size", "module"], &[false, true, false]);
            for &i in &self.functions_view.rows {
                let f = &self.functions[i];
                view.push(f.function_id, vec![f.name.clone(), f.size.to_string(), f.module.clone()]);
            }
            self.report_view = view;
            self.functions_view.in_report_view = true;
        }
        // Out of `self` while the rows are drawn (they need `&mut self`),
        // and back at the end.
        let rows = std::mem::take(&mut self.functions_view.rows);
        self.function_rows_table(ui, font, &rows);
        self.functions_view.rows = rows;
    }

    fn function_rows_table(&mut self, ui: &mut Ui, font: f32, rows: &[usize]) {
        const MAX_ROWS: usize = 500;
        let capped = !self.functions_show_all && rows.len() > MAX_ROWS;
        ui.horizontal(|ui| {
            ui.label(
                RichText::new({
                    let loaded = if self.functions_total > self.functions.len() {
                        format!("{} of {} functions loaded (type 3+ letters to search the rest)", self.functions.len(), self.functions_total)
                    } else {
                        format!("{} functions", self.functions.len())
                    };
                    if capped {
                        format!("{} match; the first {MAX_ROWS} are listed · {loaded}", rows.len())
                    } else {
                        format!("{} match · {loaded}", rows.len())
                    }
                })
                .color(theme::MUTED())
                .size(font - 0.5),
            );
            if rows.len() > MAX_ROWS
                && pill(ui, "Show all", self.functions_show_all)
                    .on_hover_text("Every matching row; only the rows in view are laid out")
                    .clicked()
            {
                self.functions_show_all = !self.functions_show_all;
            }
            self.selection_hook_controls(ui);
        });
        let shown = if capped { &rows[..MAX_ROWS] } else { rows };
        // Laid out by hand: only the rows inside the clip rect become
        // widgets, the rest are one allocation above and one below, so a
        // 50,000-row list costs what a screenful does.
        let row_h = font + self.ui_tweaks.report_row_gap + 6.0;
        let col_gap = self.ui_tweaks.report_col_gap;
        let widths = [22.0f32, 0.0, 64.0, 170.0]; // hooked, function (rest), size, module
        let avail_w = ui.available_width().max(300.0);
        // A leading, non-sortable index gutter, so the ordinal of the last
        // row on screen is the count of what the filter currently shows.
        const INDEX_W: f32 = 48.0;
        let name_w = (avail_w - INDEX_W - widths[0] - widths[2] - widths[3] - 4.0 * col_gap).max(120.0);
        // Header: each column sorts on click.
        let functions_sort = self.functions_sort;
        let mut sort_click: Option<u8> = None;
        ui.horizontal(|ui| {
            // Match the manually positioned row columns: add_space supplies the gap.
            ui.spacing_mut().item_spacing.x = 0.0;
            let (r, _) = ui.allocate_exact_size(Vec2::new(INDEX_W, row_h), Sense::hover());
            ui.painter().text(
                Pos2::new(r.right() - 4.0, r.center().y),
                Align2::RIGHT_CENTER,
                "#",
                FontId::new(font - 0.5, FontFamily::Proportional),
                theme::MUTED(),
            );
            ui.add_space(col_gap);
            for (i, (h, w)) in [("hooked", widths[0]), ("function", name_w), ("size", widths[2]), ("module", widths[3])]
                .iter()
                .enumerate()
            {
                let (r, resp) = ui.allocate_exact_size(Vec2::new(*w, row_h), Sense::click());
                let active = functions_sort.0 == i as u8;
                let text_w = ui.painter()
                    .text(
                        r.left_center(),
                        Align2::LEFT_CENTER,
                        *h,
                        FontId::new(font - 0.5, FontFamily::Proportional),
                        if active { theme::ACCENT() } else { theme::TEXT() },
                    )
                    .width();
                if active {
                    paint_sort_arrow(ui, Pos2::new(r.left() + text_w + 8.0, r.center().y), functions_sort.1);
                }
                note_ui_rect(&format!("sort:{h}"), r);
                if resp.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
                    sort_click = Some(i as u8);
                }
                ui.add_space(col_gap);
            }
        });
        if let Some(col) = sort_click {
            toggle_sort(&mut self.functions_sort, col, col == 0 || col == 2);
            self.needs_repaint = true;
        }
        let clip = ui.clip_rect();
        let top = ui.cursor().top();
        let rows = RowPitch::new(ui, row_h);
        let (first, last) = rows.in_view(clip, top, shown.len());
        // Left-drag anywhere over the rows selects a range; registered before
        // the rows so a click still reaches each row's hook checkbox.
        let ordered_ids: Vec<u64> = shown.iter().map(|&i| self.functions[i].function_id).collect();
        let rows_rect = Rect::from_min_size(
            Pos2::new(ui.cursor().left(), top),
            Vec2::new(avail_w, shown.len() as f32 * rows.pitch),
        );
        self.handle_row_drag_select(ui, rows_rect, top, rows.pitch, &ordered_ids);
        rows.skip(ui, avail_w, first);
        let all_selected_hooked = self.selection_all_hooked();
        let mut actions: Vec<(HookAction, u64, String, String)> = Vec::new();
        for (n, &i) in shown[first..last].iter().enumerate() {
            let f = &self.functions[i];
            let hooked = self.is_hooked(f.function_id);
            let selected = self.report_selection.contains(&f.function_id);
            let (row_rect, _) = ui.allocate_exact_size(Vec2::new(avail_w, row_h), Sense::hover());
            if (first + n) % 2 == 1 {
                ui.painter().rect_filled(row_rect, 0.0, theme::REPORT_ROW_ALT());
            }
            if selected {
                ui.painter().rect_filled(row_rect, 0.0, Color32::from_rgba_unmultiplied(0x7A, 0xA4, 0xC2, 48));
            }
            let mut x = row_rect.left();
            // index: the row's 1-based position in the current (filtered) list
            let idx_rect = Rect::from_min_size(Pos2::new(x, row_rect.top()), Vec2::new(INDEX_W, row_h));
            ui.painter().text(
                Pos2::new(idx_rect.right() - 4.0, idx_rect.center().y),
                Align2::RIGHT_CENTER,
                format!("{}", first + n + 1),
                FontId::new(font - 0.5, FontFamily::Proportional),
                theme::MUTED(),
            );
            x += INDEX_W + col_gap;
            // hooked
            let check_rect = Rect::from_min_size(Pos2::new(x, row_rect.top()), Vec2::new(widths[0], row_h));
            let check = ui.interact(check_rect, ui.id().with(("fnhook", i)), Sense::click());
            let box_r = Rect::from_center_size(check_rect.center(), Vec2::splat(12.0));
            ui.painter().rect(
                box_r,
                2.0,
                if hooked { theme::ACCENT() } else { theme::INPUT() },
                Stroke::new(1.0, if hooked { theme::ACCENT() } else { theme::MUTED() }),
                StrokeKind::Inside,
            );
            if hooked {
                ui.painter().line_segment(
                    [Pos2::new(box_r.left() + 3.0, box_r.center().y), Pos2::new(box_r.center().x, box_r.bottom() - 3.0)],
                    Stroke::new(1.5, theme::CANVAS()),
                );
                ui.painter().line_segment(
                    [Pos2::new(box_r.center().x, box_r.bottom() - 3.0), Pos2::new(box_r.right() - 2.0, box_r.top() + 3.0)],
                    Stroke::new(1.5, theme::CANVAS()),
                );
            }
            note_ui_rect(&format!("hook:{}", f.name), check_rect);
            if check.clicked() {
                actions.push((
                    if hooked { HookAction::Unhook } else { HookAction::Hook },
                    f.function_id,
                    f.name.clone(),
                    f.module.clone(),
                ));
            }
            x += widths[0] + col_gap;
            // function
            let name_rect = Rect::from_min_size(Pos2::new(x, row_rect.top()), Vec2::new(name_w, row_h));
            let mut label = ui.interact(name_rect, ui.id().with(("fnname", i)), Sense::click());
            // The danger cue: a warning sign before the name when the entry is
            // risky or unsafe to hook, a skull for one a crash report has
            // blamed. The glyph takes a fixed lead so the names still line up.
            let crashed = self.hook_crash.as_ref().is_some_and(|c| c.suspect_id == f.function_id);
            let (cue, cue_color, cue_reason) = if crashed {
                ("\u{2620}", Color32::from_rgb(0xE5, 0x73, 0x73), self.hook_crash.as_ref().map(|c| c.summary.clone()).unwrap_or_default())
            } else {
                match f.safety.as_str() {
                    "unsafe" => ("\u{26A0}", Color32::from_rgb(0xE5, 0x73, 0x73), f.safety_reason.clone()),
                    "risky" => ("\u{26A0}", Color32::from_rgb(0xD8, 0xA6, 0x57), f.safety_reason.clone()),
                    _ => ("", theme::TEXT(), String::new()),
                }
            };
            let name_x = if cue.is_empty() {
                name_rect.left()
            } else {
                ui.painter().text(
                    Pos2::new(name_rect.left(), name_rect.center().y),
                    Align2::LEFT_CENTER,
                    cue,
                    FontId::new(font, FontFamily::Proportional),
                    cue_color,
                );
                name_rect.left() + 16.0
            };
            ui.painter().text(
                Pos2::new(name_x, name_rect.center().y),
                Align2::LEFT_CENTER,
                truncate_to_width(&f.name, name_w - 4.0 - (name_x - name_rect.left()), font),
                FontId::new(font, FontFamily::Proportional),
                if hooked { theme::ACCENT() } else { theme::TEXT() },
            );
            if !cue_reason.is_empty() {
                label = label.on_hover_text(cue_reason);
            }
            note_ui_rect(&format!("fn:{}", f.name), name_rect);
            if !cue.is_empty() {
                note_ui_rect(&format!("danger:{}", f.name), name_rect);
            }
            if let Some(action) = hook_menu(
                self.host.service(),
                &label, f.function_id,
                if selected { all_selected_hooked } else { hooked },
                if selected { self.report_selection.len() } else { 1 },
            ) {
                actions.push((action, f.function_id, f.name.clone(), f.module.clone()));
            }
            x += name_w + col_gap;
            // size
            let size_rect = Rect::from_min_size(Pos2::new(x, row_rect.top()), Vec2::new(widths[2], row_h));
            ui.painter().text(
                size_rect.left_center(),
                Align2::LEFT_CENTER,
                f.size.to_string(),
                FontId::monospace(font),
                theme::MUTED(),
            );
            x += widths[2] + col_gap;
            // module
            let module_rect = Rect::from_min_size(Pos2::new(x, row_rect.top()), Vec2::new(widths[3], row_h));
            ui.painter().text(
                module_rect.left_center(),
                Align2::LEFT_CENTER,
                truncate_to_width(&f.module, widths[3] - 4.0, font - 0.5),
                FontId::new(font - 0.5, FontFamily::Proportional),
                theme::MUTED(),
            );
        }
        rows.skip(ui, avail_w, shown.len() - last);
        for (action, id, name, module) in actions {
            self.apply_row_hook_action(action, id, &name, &module);
        }
    }

    fn tick_capture_net(&mut self, now: f64) {
        if let Some(pid) = self.selected_pid {
            let blocked = capture_blocks_symbol_load(self.status.capturing, self.status.target_pid, pid);
            if self.status.hooks && self.loaded_symbol_pid != Some(pid) && !blocked {
                if self.loaded_symbol_pid.is_some() {
                    self.selected_hooks.clear();
                    self.report_selection.clear();
                    self.report_drag = None;
                }
                self.presets.queue();
                self.functions_requested = false;
                self.loaded_symbol_pid = Some(pid);
                self.symbols_started_s = now;
                self.symbols = SymbolsStatusJson {
                    pid,
                    status: "loading".into(),
                    ..Default::default()
                };
                self.functions.clear();
                self.functions_gen += 1;
                self.functions_pid = None;
                self.net.load_symbols(pid);
            }
            if self.status.hooks
                && !blocked
                && now - self.last_symbol_poll > 0.4
                && matches!(self.symbols.status.as_str(), "loading" | "idle" | "")
            {
                self.last_symbol_poll = now;
                // A poll can beat the load request, or the service may have
                // restarted / indexed another process. Idle is recoverable,
                // not a terminal state. Loading is idempotent on the service.
                if self.symbols.status == "idle" {
                    self.net.load_symbols(pid);
                }
                self.net.get_symbols_status(pid);
            }
            if self.presets.pending && !self.presets.resolving && self.symbols.status == "ready" {
                let keys: std::collections::BTreeSet<_> = self.presets.loaded.iter()
                    .flat_map(|p| p.functions.iter()).collect();
                match serde_json::to_string(&keys) {
                    Ok(keys) => {
                        self.presets.resolving = true;
                        self.net.resolve_preset_functions(pid, self.presets.generation, keys);
                    }
                    Err(error) => {
                        self.presets.pending = false;
                        self.presets.message = error.to_string();
                    }
                }
            }
            // Live rows and scope menus also need symbols to resolve hook targets.
            if self.symbols.status == "ready"
                && (self.report_open || self.scope_menu.is_some())
                && self.functions_pid != Some(pid)
                && !self.functions_requested
            {
                self.functions_requested = true;
                self.net.list_functions(pid);
            }
        }
    }

    fn chrome(&mut self, ui: &mut Ui) {
        // The viewer's own page has no process to pick, no ring to size and
        // no service to wait for: those parts are the client's.
        let service = self.has_service();
        if service {
            section(ui, "PROCESS");
            self.paint_process_picker(ui, "perfr_processes_side");
            ui.add_space(4.0);
            ui.label(
                RichText::new(self.symbol_status_line())
                    .font(FontId::monospace(11.0))
                    .color(theme::MUTED()),
            );
        }
        section(ui, "VIEWER");
        self.paint_verbose_stats(ui);
        status_row(ui, "Frame rate", &format!("{:.0} fps", self.fps_ema));
        status_row(ui, "Stream", &format_rate(self.ws_rate_bps));
        status_row(ui, "Renderer", self.gpu_backend);
        if service {
            if ui.button("Retry symbol loading").clicked() {
                self.loaded_symbol_pid = None;
            }

            section(ui, "RING / SPILL");
            ui.label(RichText::new("Ring size (MB)").size(11.0).color(muted()));
            let ring = ui
                .add(
                    egui::TextEdit::singleline(&mut self.ring_mb)
                        .desired_width(ui.available_width())
                        .font(FontId::monospace(12.0))
                        .background_color(theme::INPUT()),
                )
                .on_hover_text(
                    "The most a saved capture weighs. A capture can run past it for as long as you like: the ring \
                     keeps the newest events that fit and drops the oldest.",
                );
            ui.add_space(4.0);
            ui.label(RichText::new("Spill path").size(11.0).color(muted()));
            let spill = ui.add(
                egui::TextEdit::singleline(&mut self.spill_path)
                    .desired_width(ui.available_width())
                    .hint_text("/tmp/perfr-spill")
                    .font(FontId::proportional(12.5))
                    .background_color(theme::INPUT()),
            );
            if ring.changed() || spill.changed() {
                self.config_edited = true;
            }
            ui.add_space(6.0);
            if pill(ui, "Apply", false).clicked() {
                match parse_ring_mb(&self.ring_mb) {
                    Some(bytes) => {
                        self.clear_errors();
                        self.net.apply_config(bytes, self.spill_path.trim());
                        // And for the next start of the service, with the
                        // other choices it keeps.
                        if let Some(settings) = self.server_settings.as_mut() {
                            if settings.get("ring_buffer_bytes").and_then(|v| v.as_u64()) != Some(bytes) {
                                settings["ring_buffer_bytes"] = serde_json::Value::from(bytes);
                                let body = settings.clone();
                                self.net.put_settings(&body);
                            }
                        }
                        // Sent: the boxes go back to showing what the service has.
                        self.config_edited = false;
                    }
                    None => self.fail("Ring size: expected a number of megabytes, for example 500.".into()),
                }
            }
        }

        section(ui, "STATUS");
        let mode = if self.trace_load.is_some() {
            "LOADING TRACE"
        } else if self.trace_name.is_some() {
            "TRACE"
        } else if self.status.demo {
            "DEMO"
        } else if self.status.capturing {
            "CAPTURING"
        } else {
            "Idle"
        };
        if service && !self.got_status {
            ui.label(
                RichText::new("Waiting for /api/status…")
                    .size(12.0)
                    .color(Color32::from_rgb(0xFF, 0xC1, 0x07)),
            );
        }
        ui.label(
            RichText::new(mode)
                .family(fonts::medium())
                .size(12.0)
                .extra_letter_spacing(0.6)
                .color(if self.status.demo || self.status.capturing {
                    theme::ACCENT()
                } else {
                    muted()
                }),
        );
        if service {
            status_row(
                ui,
                "Live",
                &format!(
                    "{} / {}",
                    fmt_int(self.status.events_live),
                    fmt_int(self.status.events_capacity)
                ),
            );
            status_row(ui, "Dropped", &fmt_int(self.status.dropped));
            status_row(ui, "Spilled", &fmt_int(self.status.spilled));
            status_row(ui, "Produced", &fmt_int(self.status.produced));
            status_row(
                ui,
                "Ring",
                &format!("{} / {}", crate::util::fmt_bytes(self.status.stream_bytes), crate::util::fmt_bytes(self.status.ring_bytes)),
            );
        }
        status_row(ui, "LOD", self.lod_label);
        if service {
            status_row(
                ui,
                "Link",
                &format!(
                    "http {}   ws {}",
                    if self.http_ok { "ok" } else { "…" },
                    if self.ws_ok { "ok" } else { "…" }
                ),
            );
        }
        if !self.error.is_empty() {
            ui.add_space(6.0);
            ui.label(
                RichText::new(&self.error)
                    .size(12.0)
                    .color(Color32::from_rgb(0xF4, 0x43, 0x36)),
            );
        }

        ui.add_space(16.0);
        ui.label(
            RichText::new(
                "Ruler wheel zoom · Ctrl+wheel zoom · WASD pan/zoom · Ctrl+drag: select scopes · Home / double-click ruler: fit · space follow",
            )
            .size(10.0)
            .color(theme::MUTED()),
        );
    }

    fn capture_start_view(&mut self, ui: &mut Ui) {
        let bounds = ui.available_rect_before_wrap();
        if bounds.width() < 220.0 || bounds.height() < 170.0 { return; }
        let service = self.has_service();
        let dropping = ui.input(|i| !i.raw.hovered_files.is_empty());
        let width = (bounds.width() - 32.0).min(340.0);
        let size = Vec2::new(width, if service { 202.0 } else { 104.0 });
        let area = Rect::from_center_size(bounds.center(), size);
        ui.scope_builder(egui::UiBuilder::new().max_rect(area), |ui| {
            ui.vertical_centered(|ui| {
                let title = if dropping { "Drop to open" }
                    else if service { "Start a capture" } else { "No capture" };
                ui.label(RichText::new(title).size(21.0).family(fonts::medium()).color(theme::TEXT()));
                ui.add_space(12.0);
                if service {
                    self.paint_process_picker(ui, "start_process");
                    ui.add_space(5.0);
                    let (label, text, fill) = if self.selected_pid.is_some() {
                        ("Start recording", theme::CANVAS(), theme::ACCENT())
                    } else {
                        ("Record without a target", theme::TEXT(), theme::TRACK())
                    };
                    let record = ui.add_sized([width, 32.0], egui::Button::new(
                        RichText::new(label).family(fonts::medium()).color(text)
                    ).fill(fill));
                    note_ui_rect("start:record", record.rect);
                    if record.clicked() { self.start_record(); }
                    ui.add_space(10.0);
                    ui.separator();
                    ui.add_space(8.0);
                }
                let open = ui.add_sized([width, 30.0], egui::Button::new("Open capture or trace…").fill(theme::TRACK()));
                note_ui_rect("start:open", open.rect);
                if open.clicked() { self.open_file_dialog(); }
                ui.add_space(4.0);
                ui.label(RichText::new("Or drop a perfr, Chrome or Perfetto file here").size(12.0).color(theme::TEXT()));
            });
        });
    }

    fn timeline(&mut self, ui: &mut Ui, dt: f32, dev: &DevFrame) {
        self.tracks.scale = if self.compact { 0.72 } else { 1.0 };
        self.refresh_search();
        // No narrowing to the selected process: the service decides which
        // processes get rows (the target and what it spawned, itself, and
        // every instrumented process), and it only sends those. Narrowing
        // here hid all but the target until the capture stopped -- other
        // instrumented processes and perfr's own track appeared only
        // when Stop lifted the filter.
        let filter: Option<u32> = None;
        {
            let _tracks = dev.scope(TID_UI, NAME_TRACKS);
            // Who goes where: the target first, then the instrumented
            // processes by how much they said, then the service and the
            // viewer's own rows last and folded.
            self.tracks.order_hints = if self.in_self_pane {
                // The Self pane's timeline is about the viewer: its rows lead
                // and arrive open.
                crate::tracks::OrderHints { target: Some(VIEWER_PID), service: None }
            } else {
                // The target is the one a capture file names, else the
                // process picked here, else the one the service says the
                // capture is of, else the one the capture's start frame
                // names. One with nothing on the rail gives way to the
                // next: the process picked may not be the one the capture
                // on screen is of.
                self.tracks.ensure_catalogue(&self.index);
                let named = [
                    self.file_target(),
                    self.selected_pid.filter(|p| *p > 0),
                    (self.status.target_pid > 0).then_some(self.status.target_pid),
                    self.adopted_target_pid,
                ];
                let target = rail_target(named, |pid| self.tracks.has_lanes(pid));
                crate::tracks::OrderHints {
                    target,
                    service: (self.status.service_pid > 0).then_some(self.status.service_pid),
                }
            };
            {
                let _sched = dev.scope(TID_UI, NAME_SCHEDULER);
                self.refresh_track_filter();
                self.apply_track_order();
                if !self.in_self_pane {
                    self.arrange_tracks();
                }
                self.tracks.sync(&self.index, filter);
                // The default order follows the work: every so often (a
                // tweak; once a second by default) the busiest tracks move
                // to the top of their section.
                let every = self.ui_tweaks.track_sort_every_s as f64;
                if !self.story.locks_layout() && every > 0.0 && self.now_s - self.last_activity_sort_s >= every {
                    self.last_activity_sort_s = self.now_s;
                    self.tracks.sort_by_activity(&self.index);
                }
            }
            self.tracks.tick(dt, &self.index, filter);
        }
        // A story is about the capture. Driven from the Self pane's draw
        // too, which comes first in a frame, its camera went into the
        // pane's window and its track folds into the pane's strip, and
        // the capture's timeline got neither.
        if !self.in_self_pane {
            self.story_drive();
        }

        if !self.in_self_pane && self.index.event_count() == 0
            && self.service_timeline.as_ref().is_none_or(|t| t.instances.is_empty())
            && self.service_frame.as_ref().is_none_or(|f| f.lanes == 0)
            && self.trace_load.is_none() && !self.held_stream.is_loading()
            && !self.recording && !self.status.capturing && !self.status.demo
            && self.static_capture.is_none() && !self.story.visible()
        {
            self.capture_start_view(ui);
            let bounds = ui.max_rect();
            self.handle_keys(ui.ctx(), bounds, bounds, bounds.height(), dt);
            return;
        }

        let timebar_h = 26.0;
        let (time_rect, _) =
            ui.allocate_exact_size(Vec2::new(ui.available_width(), timebar_h), Sense::hover());
        let header_w = self.header_w;
        let header_cut = time_rect.with_max_x(time_rect.left() + header_w);
        let ruler = time_rect.with_min_x(time_rect.left() + header_w);
        ui.painter().rect_filled(header_cut, 0.0, self.rail_color());
        if header_w >= 160.0 && self.tracks.hidden_count() == 0 {
            let fit = Rect::from_center_size(header_cut.right_center() - Vec2::new(25.0, 0.0), Vec2::new(38.0, 19.0));
            let hit = ui.interact(fit, ui.id().with("fit_capture"), Sense::click());
            ui.painter().rect_filled(fit, 4.0, if hit.hovered() { theme::REPORT_ROW_HOVER() } else { theme::TRACK() });
            ui.painter().text(fit.center(), Align2::CENTER_CENTER, "Fit", FontId::new(11.5, fonts::medium()), theme::TEXT());
            let span = format_ns(self.t1 - self.t0);
            ui.painter_at(header_cut.with_max_x(fit.left() - 2.0)).text(
                header_cut.left_center() + Vec2::new(10.0, 0.0), Align2::LEFT_CENTER,
                format!("View  {span}"), FontId::monospace(11.0), theme::ACCENT(),
            );
            if !self.in_self_pane { note_ui_rect("Fit", fit); }
            if hit.on_hover_text("Fit the entire capture (Home)").clicked() {
                self.fit_for_reader();
            }
        }
        if self.tracks.hidden_count() > 0 {
            let all = Rect::from_center_size(
                Pos2::new(header_cut.right() - 28.0, header_cut.center().y),
                Vec2::new(40.0, 18.0),
            );
            let hit = ui.interact(all, ui.id().with("perfr_show_all"), Sense::click());
            ui.painter().text(
                all.center(),
                Align2::CENTER_CENTER,
                "all",
                FontId::new(10.0, fonts::medium()),
                if hit.hovered() {
                    theme::TEXT()
                } else {
                    theme::MUTED()
                },
            );
            if hit.clicked() {
                self.tracks.show_all_threads();
                self.relayout_tracks();
            }
            hit.on_hover_text("Show all threads");
        }
        paint_timebar(ui, ruler, self.t0, self.t1, self.timeline_origin_ns());
        let ruler_resp = ui.interact(ruler, ui.id().with("perfr_ruler"), Sense::click_and_drag());
        self.handle_time_nav(&ruler_resp, ruler, WheelMode::AlwaysZoom, false, dt);
        self.handle_measure(&ruler_resp, ruler, false, PointerButton::Secondary, false);
        if !self.in_self_pane { note_ui_rect("ruler", ruler); }
        if ruler_resp.double_clicked() {
            self.fit_for_reader();
        }
        ruler_resp.on_hover_text("Double-click or Home: fit to capture");
        // The ruler's measure overlay is painted *after* the lane area below,
        // not here -- see the deferred call at the end of this function.
        ui.painter().line_segment(
            [time_rect.left_bottom(), time_rect.right_bottom()],
            hairline(),
        );

        // A program that marks its frames gets a strip of them under the
        // ruler, and bands behind the lanes below. Not in the Self pane:
        // that timeline is the viewer's own, and its frames are its rows.
        let frame_series = if self.in_self_pane { None } else { self.pick_frame_series() };
        let frame_strip = frame_series.map(|series| self.paint_frame_strip(ui, series, header_w));

        egui::TopBottomPanel::bottom(egui::Id::new("perfr_time_slider").with(self.gpu_slot))
            .exact_height(TIME_SLIDER_H)
            .resizable(false)
            .show_separator_line(false)
            .frame(Frame::new().fill(self.rail_color()).inner_margin(0))
            .show_inside(ui, |ui| {
                let bar = ui.max_rect();
                ui.painter().rect_filled(bar, 0.0, self.rail_color());
                let track = bar.with_min_x(bar.left() + header_w);
                self.handle_time_slider(ui, track);
            });

        let avail = ui.available_size();
        let height = self.tracks.total_height().max(avail.y).max(72.0);
        self.vscroll_max = max_offset(height, avail.y);
        self.lane_scroll = clamp_offset(self.lane_scroll, self.vscroll_max);
        let lanes_rect = ui.available_rect_before_wrap();
        self.handle_vscroll_gestures(ui.ctx(), lanes_rect, ruler, dt);
        // We own wheel Y (inertia). Leave drag so the header column can still
        // scroll; the body claims primary drag for time + touch Y.
        let mut scroll_source = ScrollSource::ALL;
        scroll_source.mouse_wheel = false;
        // egui's own bar is hidden and the viewer draws its own below: a
        // bar whose look follows the pointer's position, not the hit test,
        // so the report splitter next to it can never take turns with it.
        let mut scroll = egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .id_salt("perfr_lanes")
            .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysHidden)
            .scroll_source(scroll_source);
        if let Some(y) = self.pending_vscroll.take() {
            scroll = scroll.vertical_scroll_offset(y);
        }
        let out = scroll.show(ui, |ui| {
            let (rect, _) =
                ui.allocate_exact_size(Vec2::new(avail.x.max(1.0), height), Sense::hover());
            let head = Rect::from_min_max(rect.min, Pos2::new(rect.min.x + header_w, rect.max.y));
            let body = Rect::from_min_max(Pos2::new(rect.min.x + header_w, rect.min.y), rect.max);

            ui.painter().rect_filled(head, 0.0, self.rail_color());
            // Registered before the header rows, so every header widget sits
            // on top of it: a click that reaches this hit no header, and a
            // click on nothing cancels the selection.
            if ui.interact(head, ui.id().with("perfr_rail_empty"), Sense::click()).clicked() {
                self.clear_selection();
            }
            ui.painter()
                .rect_filled(body, 0.0, self.canvas_color());
            paint_quiet_grid(ui, body, self.t0, self.t1, false);
            ui.painter()
                .line_segment([head.right_top(), head.right_bottom()], hairline());
            if self.tracks.any_dragging() {
                if let Some(p) = ui.input(|i| i.pointer.interact_pos().or(i.pointer.hover_pos())) {
                    let ry = p.y - head.top();
                    self.tracks.update_drag(ry);
                    self.tracks.update_header_drag(ry);
                    self.refresh_track_filter();
        self.tracks.tick(0.0, &self.index, filter);
                }
            }

            let hover_row = ui.input(|i| i.pointer.hover_pos()).and_then(|pos| {
                if head.contains(pos) || body.contains(pos) {
                    self.tracks.hit_at_y(pos.y - head.top())
                } else {
                    None
                }
            });
            let lifting = self.tracks.dragging();
            {
                let _headers = dev.scope(TID_UI, NAME_PAINT_HEADERS);
                self.paint_headers(
                    ui,
                    head,
                    body,
                    hover_row,
                    if lifting {
                        HeaderPass::Rest
                    } else {
                        HeaderPass::All
                    },
                );
            }

            let t0 = self.t0.max(0.0) as u64;
            let t1 = (self.t1 as u64).max(t0 + 1);
            let width = body.width().max(1.0);
            let ppp = ui.ctx().pixels_per_point();
            self.view_width = (width * ppp).round().clamp(16.0, 4096.0) as u32;
            let clip = ui.clip_rect();
            let y_cull = YCull::from_clip(rect.min.y, clip.min.y, clip.height(), Y_CULL_PAD);
            let lod = {
                let _lod = dev.scope(TID_RENDER, NAME_LOD);
                // The answer is a walk over every lane when nothing in view
                // is wide enough to draw as a box, which is the zoomed-out
                // view exactly, and it depends on the events and the window
                // alone (the hovered lane only decides where the walk looks
                // first). Asked again every frame of a still view it was
                // two thirds of that frame.
                let key = (t0, t1, width as usize, self.index.revision(), self.in_self_pane);
                match self.lod_memo {
                    Some((k, lod)) if k == key => lod,
                    _ => {
                        let lod = choose_lod_hint(
                            &self.index,
                            t0,
                            t1,
                            width as usize,
                            INSTANCE_MIN_PX,
                            self.hover.map(|h| h.lane_key()),
                        );
                        self.lod_memo = Some((key, lod));
                        lod
                    }
                }
            };
            self.lod_label = lod.as_str();
            self.last_lod = lod;

            let body_resp = ui.interact(body, ui.id().with("perfr_body"), Sense::click_and_drag());
            if self.in_self_pane {
                note_ui_rect("self:body", body);
            }
            if !lifting {
                let _input = dev.scope(TID_UI, NAME_HANDLE_INPUT);
                // What a left drag does is decided when it starts. Ctrl held:
                // draw a rectangle over the scopes (marquee). On a thread's
                // sample bar: select those samples -- the white ticks are the
                // thing you drag across. Anywhere else: pan.
                if self.story.captures_pointer() {
                    let hit = ui.input(|i| i.pointer.interact_pos()).and_then(|p| self.story_hit_at(p, body));
                    let (down, released) = ui.input(|i| (i.pointer.primary_pressed(), i.pointer.primary_released()));
                    if let Some(crate::story::StoryCmd::AddStep) = self.story.pointer(hit, down, released) {
                        self.story_add_step();
                    }
                } else if body_resp.drag_started_by(PointerButton::Primary)
                    && self.report_splitter_grab.is_none()
                {
                    let ctrl = body_resp.ctx.input(|i| i.modifiers.ctrl || i.modifiers.command);
                    if ctrl {
                        self.begin_rect_select(&body_resp, body);
                    } else {
                        self.sample_drag = body_resp
                            .interact_pointer_pos()
                            .and_then(|p| self.sample_lane_at_y(p.y - body.top()))
                            .is_some();
                    }
                }
                let marquee = self.rect_drag.is_some();
                if !self.sample_drag && !marquee {
                    self.handle_time_nav(&body_resp, body, WheelMode::CtrlZoom, true, dt);
                }
                self.handle_keys(&body_resp.ctx, body, ruler, avail.y, dt);
                self.handle_pick(&body_resp, body, t0, t1, width);
                if marquee {
                    self.handle_rect_select(&body_resp, body);
                } else if self.sample_drag {
                    self.handle_measure(&body_resp, body, true, PointerButton::Primary, true);
                } else {
                    self.handle_measure(&body_resp, body, true, PointerButton::Secondary, false);
                }
                if body_resp.drag_stopped() {
                    self.sample_drag = false;
                }
            }

            let dropping = ui.input(|i| !i.raw.hovered_files.is_empty());
            if dropping {
                ui.painter().rect_filled(
                    body,
                    0.0,
                    Color32::from_rgba_unmultiplied(0x64, 0xB5, 0xF6, 28),
                );
                ui.painter().text(
                    body.center(),
                    Align2::CENTER_CENTER,
                    "Drop a Chrome (.json / .json.gz) or Perfetto (.pftrace) trace, or a perf.data",
                    FontId::new(15.0, fonts::medium()),
                    theme::TEXT(),
                );
            }
            let empty = self.index.event_count() == 0
                && self.service_timeline.is_none()
                && self.service_frame.is_none()
                && self.trace_load.is_none();
            if empty {
                paint_empty(ui, body, dropping, self.host.service());
                paint_selection_overlay(ui, body, self.t0, self.t1, &self.sample_sels, self.measure, true, &|_| None);
                self.paint_story_overlays(ui, body);
                self.refresh_scope_stats(t0, t1, Some(y_cull));
                return;
            }

            if self.has_gpu {
                let screen = ui.ctx().screen_rect();
                let screen_px = [screen.width() * ppp, screen.height() * ppp];
                let now = shader_time(ui.ctx().input(|i| i.time));
                let mut view_body = ViewUniforms::from_rect(body, ppp, screen_px);
                view_body.time = now;
                let (payload, overlay) = {
                    let _payload = dev.scope(TID_RENDER, NAME_PAYLOAD);
                    self.timeline_payload(t0, t1, width, lod, ppp, Some(y_cull), body, dev)
                };
                // The blit dest must come from the raster that produced the rows.
                // Recomputing it from the layout disagrees whenever the
                // rasterizer dropped lanes, which stretches the whole timeline.
                let view = match &payload {
                    TimelinePayload::Pixel {
                        place: Some((top, rows)),
                        ..
                    } => {
                        let dest = Rect::from_min_size(
                            egui::pos2(body.left(), body.top() + *top),
                            egui::vec2(body.width(), rows.max(1.0)),
                        );
                        let mut v = ViewUniforms::from_rect(dest, ppp, screen_px);
                        v.time = now;
                        v
                    }
                    // Keep redraws last frame's texture, so it must keep last
                    // frame's dest or the blit jumps between LOD rects.
                    TimelinePayload::Keep | TimelinePayload::Overlay { .. }
                        if self.last_lod != perfr_live_render::TimelineLod::Instanced =>
                    {
                        let mut v = self.last_view.unwrap_or(view_body);
                        v.time = now;
                        v
                    }
                    _ => view_body,
                };
                let mut view = view;
                if self.last_lod == perfr_live_render::TimelineLod::Instanced {
                    // The instances are in listing-window points; the view
                    // starts `listing_pan_pts` into that window.
                    view.origin[0] -= self.listing_pan_pts * ppp;
                }
                self.last_view = Some(view);
                // What lies on the rows' ground and under what is drawn on
                // it: the frame bands and the sample bars. The headers
                // painted that ground above, for every track but a lifted
                // one, whose turn comes below.
                let at_rest = if lifting { HeaderPass::Rest } else { HeaderPass::All };
                self.paint_frame_bands(ui, body, frame_series, at_rest);
                self.paint_sample_bars(ui, body, Some(y_cull), at_rest);
                {
                    let _cb = dev.scope(TID_RENDER, NAME_PAINT_CALLBACK);
                    ui.painter().add(paint_callback(body, payload, view, self.gpu_slot));
                }
                if self.last_lod == perfr_live_render::TimelineLod::Instanced
                    && !self.skip_clip_labels
                {
                    let _labels = dev.scope(TID_UI, NAME_CLIP_LABELS);
                    paint_clip_labels(
                        ui,
                        body,
                        &self.intern,
                        &self.last_instances,
                        -self.listing_pan_pts,
                        if lifting {
                            ClipLabelSet::Rest
                        } else {
                            ClipLabelSet::All
                        },
                        self.tracks.dragging_track(),
                        &mut self.clip_labels,
                    );
                }
                // What a track draws over its scopes: a graph's curve, a
                // thread's log ticks, a selection made on a sample bar. For
                // the tracks at rest that is now, before the lifted track:
                // painted after it, as they once were, they showed through
                // the track being moved over them.
                if lifting {
                    let at_rest = self.tracks.rest_layout();
                    self.paint_lane_marks(ui, body, t0, t1, &at_rest, y_cull);
                    paint_selection_bands(
                        ui,
                        body,
                        self.t0,
                        self.t1,
                        &self.sample_sels,
                        self.measure,
                        false,
                        &|tid| self.sample_bar_screen_band(body, tid),
                        &|m| self.on_a_bar_at_rest(m),
                    );
                } else {
                    self.paint_lane_marks(ui, body, t0, t1, self.tracks.layout(), y_cull);
                }
                if lifting {
                    {
                        let _headers = dev.scope(TID_UI, NAME_PAINT_HEADERS);
                        self.paint_headers(ui, head, body, hover_row, HeaderPass::Dragged);
                    }
                    // The lifted track's ground went over the tracks at rest
                    // and over their bands. It is still a track of a process
                    // that marks frames, so it gets its own bands, and its
                    // sample bar, before its scopes.
                    self.paint_frame_bands(ui, body, frame_series, HeaderPass::Dragged);
                    self.paint_sample_bars(ui, body, Some(y_cull), HeaderPass::Dragged);
                    if let Some(fg) = overlay {
                        let _cb = dev.scope(TID_RENDER, NAME_PAINT_CALLBACK);
                        ui.painter()
                            .add(paint_overlay_callback(body, fg, view_body, self.gpu_slot));
                    }
                    if self.last_lod == perfr_live_render::TimelineLod::Instanced
                        && !self.skip_clip_labels
                    {
                        let _labels = dev.scope(TID_UI, NAME_CLIP_LABELS);
                        paint_clip_labels(
                            ui,
                            body,
                            &self.intern,
                            &self.last_instances,
                            -self.listing_pan_pts,
                            ClipLabelSet::Dragged,
                            self.tracks.dragging_track(),
                            &mut self.clip_labels,
                        );
                    }
                    // And its own curve or ticks, last of what is its own.
                    let lifted = self.tracks.drag_layout();
                    self.paint_lane_marks(ui, body, t0, t1, &lifted, y_cull);
                }
                self.refresh_scope_stats(t0, t1, Some(y_cull));
                // From here on, what crosses every track, the lifted one
                // among them.
                if let Some(x) = self.hover_body_x {
                    paint_cursor_line(ui, body, x);
                }
                if let Some(ns) = self.log_ui.highlight_ns {
                    crate::logs::paint_highlight(ui, body, self.t0, self.t1, ns);
                }
                paint_playhead(
                    ui,
                    body,
                    self.t0,
                    self.t1,
                    self.live_edge_ns as f64,
                    false,
                );
                paint_selection_bands(
                    ui,
                    body,
                    self.t0,
                    self.t1,
                    &self.sample_sels,
                    self.measure,
                    true,
                    &|tid| self.sample_bar_screen_band(body, tid),
                    // The bars at rest have theirs already, under the
                    // lifted track.
                    &|m| !(lifting && self.on_a_bar_at_rest(m)),
                );
                paint_flow_arrows(
                    ui,
                    body,
                    self.t0,
                    self.t1,
                    self.tracks.layout(),
                    &self.trace_flows,
                    self.tracks.scale,
                );
                self.paint_story_overlays(ui, body);
                if self.rect_drag.is_some() || self.rect_result.is_some() {
                    self.paint_rect_select(ui, body, self.t0, self.t1);
                }
                // A graph lane already writes its value at the cursor line;
                // the tooltip on top of that said the same thing twice.
                if let Some(h) = self.hover.filter(|h| h.kind != kind::VALUE && self.scope_menu.is_none()) {
                    let stack = if h.kind == kind::SAMPLE {
                        sample_callstack(&self.index, &self.intern, h)
                    } else {
                        Vec::new()
                    };
                    let copied = self.now_s - self.callstack_copied_at < 1.5;
                    // One line of what the core is, with the name its lane
                    // has. The rest is on the lane.
                    let core = (h.kind == kind::SCHEDULING_SLICE).then(|| self.core_line(u16::from(h.extra))).flatten();
                    show_scope_tooltip(ui, &self.intern, &self.processes, &self.trace_args, h, &stack, copied, core.as_deref());
                }
            } else {
                ui.painter().text(
                    body.center(),
                    Align2::CENTER_CENTER,
                    "Timeline GPU is not available",
                    FontId::proportional(13.0),
                    Color32::WHITE,
                );
            }
        });
        // A touch pan inside the closure above queues its target in
        // `pending_vscroll` and applies it next frame, so re-syncing from the
        // offset egui used *this* frame would throw that target away and the
        // drag would never accumulate.
        if self.pending_vscroll.is_none() {
            self.lane_scroll = out.state.offset.y;
        }
        // A track drag ends when the button comes up, wherever the pointer
        // is then. Only the lifted row's own widget used to say so, and a
        // row has no widget on a frame it is outside the lanes' clip
        // (released over the ruler or the toolbar, or below the lanes),
        // filtered out, gone with its capture, or drawn without a GPU.
        // The row then followed the pointer for good, with pan, zoom, keys
        // and picking off, until another drag was made and finished. A
        // release the widget saw has already ended the drag by here.
        if self.tracks.any_dragging() && !ui.input(|i| i.pointer.primary_down()) {
            self.tracks.end_drag();
            self.tracks.end_header_drag();
            self.relayout_tracks();
        }
        self.paint_lane_scrollbar(ui, lanes_rect, height, avail.y);
        self.skip_clip_labels = false;

        // Deferred on purpose. A right-drag inside the lane area updates
        // `self.measure` from `body_resp`, which only exists inside the
        // ScrollArea closure above. Painting the ruler's overlay at the top of
        // this function -- before that update -- drew last frame's value, so
        // the ruler's white line trailed the lane area's by one frame for the
        // whole drag. Painting it here reads the same `self.measure` the lane
        // overlay just used, whichever region the drag started in.
        paint_selection_overlay(ui, ruler, self.t0, self.t1, &self.sample_sels, self.measure, false, &|_| None);
        // The frame strip sits between the ruler and the lanes, and a
        // selection is one column from the ruler down: it crosses the strip
        // too, at the timeline's scale like the rest of it.
        if let Some(strip) = frame_strip {
            paint_selection_overlay(ui, strip, self.t0, self.t1, &self.sample_sels, self.measure, false, &|_| None);
        }
        // The dimension arrows are pinned under the ruler (fixed layer), so a
        // measured span stays visible however far the lanes are scrolled:
        // under the frame strip when there is one, clear of its bars.
        let pinned = frame_strip.map_or(ruler, |strip| ruler.with_max_y(strip.bottom()));
        self.paint_measure_arrows(ui, pinned, self.t0, self.t1);
        let fps_area = Rect::from_min_max(
            Pos2::new(ui.max_rect().left() + header_w, time_rect.bottom()),
            ui.max_rect().max,
        );
        // What is narrowing the view, and how to undo it:
        // the grey of a thread selection and the dim of a name filter look
        // alike, and neither shows anywhere else.
        let mut right = fps_area.right() - 12.0;
        if self.search_active() || !self.search.is_empty() {
            let text = format!("filter \u{201c}{}\u{201d}", self.search);
            let (w, clicked) = paint_focus_chip(ui, fps_area, right, &text, "perfr_filter_chip");
            if clicked {
                self.search.clear();
                self.live_focus = None;
            }
            right -= w + 6.0;
        }
        if self.track_filter_active() {
            let text = format!("tracks \u{201c}{}\u{201d}", self.track_filter.trim());
            let (w, clicked) = paint_focus_chip(ui, fps_area, right, &text, "perfr_tracks_chip");
            if clicked {
                self.track_filter.clear();
            }
            right -= w + 6.0;
        }
        if let Some((pid, tid)) = self.thread_focus().selected {
            let name = self.thread_display_name(pid, tid);
            let text = format!("thread {tid} {name}");
            let (_, clicked) = paint_focus_chip(ui, fps_area, right, &text, "perfr_thread_chip");
            if clicked {
                self.clear_selection();
            }
        }
    }

    /// Per-core busy fraction over `[t0, t1]`, keyed by core id, cached by
    /// window and throttled to ~10 Hz so a pan does not re-sum the scheduler
    /// slices every frame. Empty in the Self pane (it has no scheduler).
    fn core_utilization(&mut self, t0: u64, t1: u64) -> std::collections::HashMap<u8, f32> {
        if self.in_self_pane {
            return std::collections::HashMap::new();
        }
        let stale = self.core_util_key != Some((t0, t1));
        if stale && self.now_s - self.core_util_at >= 0.1 {
            self.core_util_at = self.now_s;
            self.core_util_key = Some((t0, t1));
            let span = t1.saturating_sub(t0).max(1) as f64;
            let mut map = std::collections::HashMap::new();
            for (key, lane) in self.index.lanes() {
                if !key.is_scheduler() {
                    continue;
                }
                // Slices on a core do not overlap and are sorted by start, so
                // their ends are monotonic: skip past the window, then sum the
                // clamped overlap until the first slice that starts after it.
                let ev = lane.events();
                let start = ev.partition_point(|e| e.end_ns() <= t0);
                let mut busy = 0u64;
                for e in &ev[start..] {
                    if e.start_ns >= t1 {
                        break;
                    }
                    busy += e.end_ns().min(t1).saturating_sub(e.start_ns.max(t0));
                }
                map.insert(key.extra, (busy as f64 / span).clamp(0.0, 1.0) as f32);
            }
            self.core_util = map;
        }
        self.core_util.clone()
    }

    fn paint_headers(
        &mut self,
        ui: &mut Ui,
        head: Rect,
        body: Rect,
        hover_row: Option<RowId>,
        pass: HeaderPass,
    ) {
        let dragged = self.tracks.dragging_track();
        let rows: Vec<TrackRow> = self.tracks.rows().to_vec();
        let core_util = self.core_utilization(self.t0.max(0.0) as u64, self.t1.max(0.0) as u64);
        let clip = ui.clip_rect();
        // The node of the scheduler lane above the row being drawn, to
        // mark where the node changes.
        let mut node_above: Option<u16> = None;
        // What the row above the one being drawn is, lifted or not.
        let mut above: Option<RowId> = None;
        for row in &rows {
            let under_process_header = matches!(above, Some(RowId::Process(_)));
            above = Some(row.id);
            let lane_node = match row.id {
                RowId::Lane(key) if key.is_scheduler() => Some(self.machines.tinted_node(u16::from(key.extra))),
                _ => None,
            };
            let node_change = lane_node.flatten().filter(|node| node_above != Some(*node));
            if let Some(node) = lane_node {
                node_above = node;
            }
            let on_drag = dragged
                .map(|k| TrackStrip::row_on_track(row.id, k))
                .unwrap_or(false);
            if !pass.draws(on_drag) {
                continue;
            }
            let r = Rect::from_min_size(
                Pos2::new(head.left(), head.top() + row.y),
                Vec2::new(head.width(), row.height.max(1.0)),
            );
            // Every row goes in the readout, on screen or not, so a harness
            // sees the whole layout; a row below the fold has a y past the
            // canvas, which is its cue to scroll or collapse something.
            if !self.in_self_pane {
                match row.id {
                    RowId::Scheduler => note_ui_rect("row:scheduler", r),
                    RowId::Machine(_) => note_ui_rect("row:machine", r),
                    RowId::Process(p) => note_ui_rect_fmt(format_args!("row:process:{p}"), r),
                    RowId::Thread(t) => note_ui_rect_fmt(format_args!("row:thread:{}:{}", t.pid, t.tid), r),
                    RowId::Async(t) => note_ui_rect_fmt(format_args!("row:async:{}:{}", t.pid, t.tid), r),
                    RowId::Lane(l) => note_ui_rect_fmt(format_args!("row:lane:{}:{}:{}", l.pid, l.tid, l.kind), r),
                }
                // A guest row says so too, on screen or not: whose it is and
                // where it was put.
                let track = match row.id {
                    RowId::Thread(t) => Some(TrackKey::Thread(t)),
                    RowId::Async(t) => Some(TrackKey::Async(t)),
                    RowId::Lane(l) if l.kind == kind::VALUE => Some(TrackKey::Value(l)),
                    _ => None,
                };
                if let Some(key) = track.filter(|k| self.tracks.is_guest(*k)) {
                    let owner = key.owner();
                    note_ui_rect_fmt(format_args!("guest:{}:{}:{}", owner.pid, owner.tid, self.tracks.host_pid(key)), r);
                }
            }
            if !header_row_intersects_clip(r.min.y, r.height(), clip.min.y, clip.max.y) {
                continue;
            }
            let dragging = on_drag && pass != HeaderPass::Rest;
            let wash = row_process_wash(row.id, dragging);
            {
                let painter = ui.painter();
                let band = Rect::from_min_max(
                    Pos2::new(head.left(), r.top()),
                    Pos2::new(
                        if matches!(row.id, RowId::Machine(_)) {
                            r.right()
                        } else {
                            body.right()
                        },
                        r.bottom(),
                    ),
                );
                if dragging {
                    painter.rect_filled(
                        band.translate(Vec2::new(0.0, 3.0)),
                        0.0,
                        Color32::from_black_alpha(90),
                    );
                    painter.rect_filled(band.translate(LIFT_NUDGE), 0.0, wash);
                } else {
                    painter.rect_filled(band, 0.0, wash);
                }
                if matches!(row.id, RowId::Process(_) | RowId::Scheduler) {
                    painter.line_segment(
                        [band.left_top(), band.right_top()],
                        Stroke::new(1.0, Color32::from_rgba_unmultiplied(255, 255, 255, 12)),
                    );
                }
                // Where one thread's track ends and the next begins. Its
                // lanes start at the top of its row, so without a line the
                // last lane of one thread and the state bar of the next are
                // a few pixels apart and read as one track. A lifted track
                // has its shadow for an edge, and the first thread of a
                // process has the process's header.
                if matches!(row.id, RowId::Thread(_)) && !dragging && !under_process_header {
                    painter.line_segment([band.left_top(), band.right_top()], Stroke::new(1.0, track_divider()));
                    if !self.in_self_pane {
                        if let RowId::Thread(t) = row.id {
                            note_ui_rect_fmt(
                                format_args!("divider:thread:{}:{}", t.pid, t.tid),
                                Rect::from_min_size(band.left_top(), Vec2::new(band.width(), 1.0)),
                            );
                        }
                    }
                }
                // Each track highlights on its own: a thread's block, an
                // async block, a graph. They are separate rows now, so a
                // hover on one says which one a drag would lift.
                let highlight = hover_row == Some(row.id);
                if highlight && !dragging {
                    let band_hl = if let RowId::Thread(t) = row.id {
                        self.tracks
                            .thread_band(t)
                            .map(|(y, h)| {
                                Rect::from_min_size(
                                    Pos2::new(head.left(), head.top() + y),
                                    Vec2::new(body.right() - head.left(), h.max(1.0)),
                                )
                            })
                            .unwrap_or(r)
                    } else {
                        r
                    };
                    painter.rect_filled(
                        band_hl,
                        0.0,
                        Color32::from_rgba_unmultiplied(0x7A, 0xA4, 0xC2, 28),
                    );
                    painter.rect_stroke(
                        band_hl,
                        0.0,
                        Stroke::new(1.0, Color32::from_rgba_unmultiplied(0x7A, 0xA4, 0xC2, 70)),
                        StrokeKind::Inside,
                    );
                }
            }
            if let Some(node) = lane_node.flatten() {
                let tint = crate::machine::numa_tint(node);
                let painter = ui.painter();
                painter.rect_filled(r, 0.0, tint);
                painter.rect_filled(Rect::from_min_max(Pos2::new(body.left(), r.top()), Pos2::new(body.right(), r.bottom())), 0.0, tint);
                if node_change == Some(node) {
                    painter.line_segment([r.left_top(), Pos2::new(body.right(), r.top())], Stroke::new(1.0, crate::machine::divider()));
                    // In the rail, not on the timeline: a slice that fills the
                    // lane would cover a label drawn there. Clear of the
                    // bracket of the core's threads at the rail's edge.
                    painter.text(
                        Pos2::new(r.left() + 9.5, r.center().y),
                        Align2::LEFT_CENTER,
                        format!("N{node}"),
                        FontId::new(8.0, fonts::medium()),
                        theme::TEXT(),
                    );
                    if !self.in_self_pane {
                        note_ui_rect_fmt(format_args!("numa:{node}"), r);
                    }
                }
            }
            self.paint_tree_row(ui, head, *row, r, &core_util);
            // The rail is too narrow for the power line to sit beside
            // "Scheduler". It goes on the row, over the timeline, where
            // there is room.
            if matches!(row.id, RowId::Scheduler) {
                let summary = self.machines.header_line();
                if !summary.is_empty() {
                    let font = FontId::new(11.0, fonts::medium());
                    let galley = ui.painter().layout_no_wrap(summary.to_string(), font, theme::TEXT());
                    let at = Pos2::new(body.left() + 8.0, r.center().y - galley.size().y / 2.0);
                    ui.painter().galley(at, galley, theme::TEXT());
                    if !self.in_self_pane {
                        note_ui_rect("cpu-summary", Rect::from_min_size(at, Vec2::new(8.0, r.height())));
                    }
                }
            }
        }
    }

    fn paint_tree_row(
        &mut self,
        ui: &mut Ui,
        head: Rect,
        row: TrackRow,
        r: Rect,
        core_util: &std::collections::HashMap<u8, f32>,
    ) {
        let tight = self.header_w < 140.0;
        match row.id {
            RowId::Scheduler => {
                let n = TrackStrip::scheduler_core_count_in(&self.index);
                let label = format!("Scheduler ({n} cores)");
                // Indented like a Process: the scheduler is a child of its
                // machine, not a peer of one.
                let open = !self.tracks.collapsed(row.id);
                if chevron(ui, r, 16.0, open, ("s", 0u32, 0u32)) {
                    self.tracks.toggle(row.id);
                    self.relayout_tracks();
                }
                ui.painter().text(
                    Pos2::new(r.left() + 30.0, r.center().y),
                    Align2::LEFT_CENTER,
                    label,
                    FontId::new(11.0, fonts::medium()),
                    theme::TEXT(),
                );
                // The row past the triangle, which keeps its own clicks: a
                // click sense over the whole row is put on top of the
                // triangle's and takes them, and the track cannot be folded.
                let past_fold = Rect::from_min_max(Pos2::new(r.left() + 26.0, r.top()), r.max);
                let hit = ui.interact(past_fold, ui.id().with(("sched", 0u32, 0u32)), Sense::click());
                hit.context_menu(|ui| self.cpu_menu(ui));
                if hit.clicked() {
                    self.cpu_diagram = true;
                }
                if !self.in_self_pane {
                    note_ui_rect("sched-fold", Rect::from_center_size(Pos2::new(r.left() + 16.0, r.center().y), Vec2::splat(14.0)));
                }
                let (machines, marks) = (&self.machines, self.core_marks.cores());
                hit.on_hover_ui(|ui| {
                    ui.set_max_width(640.0);
                    ui.label(egui::RichText::new("CPU").color(theme::TEXT()).size(12.0));
                    ui.label(
                        egui::RichText::new("Click the header to keep this open. Right-click to copy or search.")
                            .color(theme::MUTED())
                            .size(10.5),
                    );
                    crate::machine::paint_cpu_panel(ui, machines, marks, 320.0);
                });
            }
            RowId::Machine(m) => {
                let machine_label = self.machine_label(m);
                let open = !self.tracks.collapsed(row.id);
                let (toggled, m_resp, m_reorder) =
                    draggable_header(ui, r, 8.0, open, ("m", m.sort_key() as u32, 0u32));
                if toggled {
                    self.tracks.toggle(row.id);
                    self.relayout_tracks();
                }
                let m_drag = self.tracks.is_dragging_machine(m);
                paint_handle_dots(
                    ui.painter(),
                    Rect::from_min_size(Pos2::new(r.left() + 2.0, r.top()), Vec2::new(10.0, r.height())),
                    m_drag,
                );
                if let Some(p) = m_reorder {
                    self.tracks.begin_machine_drag(m, p.y - head.top());
                }
                if m_resp.dragged() {
                    if let Some(p) = m_resp.interact_pointer_pos() {
                        self.tracks.update_header_drag(p.y - head.top());
                    }
                }
                if m_resp.drag_stopped() {
                    self.tracks.end_header_drag();
                }
                ui.painter().text(
                    Pos2::new(r.left() + 22.0, r.center().y),
                    Align2::LEFT_CENTER,
                    format!("MACHINE  {}", machine_label.to_uppercase()),
                    FontId::new(9.5, fonts::medium()),
                    theme::MUTED(),
                );
            }
            RowId::Process(pid) => {
                let open = !self.tracks.collapsed(row.id);
                let (toggled, p_resp, p_reorder) = draggable_header(ui, r, 16.0, open, ("p", pid, 0u32));
                if toggled {
                    self.tracks.toggle(row.id);
                    self.relayout_tracks();
                }
                let p_drag = self.tracks.is_dragging_process(pid);
                if !tight {
                    paint_handle_dots(
                        ui.painter(),
                        Rect::from_min_size(Pos2::new(r.left() + 2.0, r.top()), Vec2::new(12.0, r.height())),
                        p_drag,
                    );
                }
                if let Some(p) = p_reorder {
                    self.tracks.begin_process_drag(pid, p.y - head.top());
                }
                if p_resp.dragged() {
                    if let Some(p) = p_resp.interact_pointer_pos() {
                        self.tracks.update_header_drag(p.y - head.top());
                    }
                }
                if p_resp.drag_stopped() {
                    self.tracks.end_header_drag();
                }
                let name = self.process_display_name(pid);
                let proc_label = if perfr_live_event::health::is_health_pid(pid) {
                    // Not a process: its pid is a reserved number that
                    // would only read as noise.
                    name
                } else {
                    format!("{name}  ·  {pid}")
                };
                if self.tracks.order_hints.target == Some(pid) {
                    ui.painter().rect_filled(r.with_max_x(r.left() + 3.0), 0.0, theme::ACCENT());
                }
                let hidden_n = self.tracks.hidden_in_process(pid);
                let hidden_chip = (hidden_n > 0 && !tight).then(|| {
                    Rect::from_center_size(
                        Pos2::new(r.right() - 36.0, r.center().y),
                        Vec2::new(64.0, 16.0),
                    )
                });
                // Reserve the restore control's space before laying out the
                // process label, including when the header is resized.
                let label_left = r.left() + if tight { 22.0 } else { 30.0 };
                let label_right = hidden_chip.map_or(r.right() - 4.0, |chip| chip.left() - 6.0);
                let label_rect = Rect::from_min_max(
                    Pos2::new(label_left, r.top()),
                    Pos2::new(label_right.max(label_left), r.bottom()),
                );
                let mut job = egui::text::LayoutJob::simple_singleline(
                    proc_label,
                    FontId::new(12.0, fonts::medium()),
                    theme::TEXT(),
                );
                job.wrap.max_width = label_rect.width();
                job.wrap.max_rows = 1;
                job.wrap.break_anywhere = true;
                let galley = ui.fonts(|f| f.layout_job(job));
                if galley.elided {
                    p_resp.on_hover_text(galley.text());
                }
                let label_pos = Pos2::new(label_left, r.center().y - galley.size().y * 0.5);
                ui.painter_at(label_rect).galley(label_pos, galley, theme::TEXT());
                // The order of the rail is remembered for the target, and
                // its header is where to say so: a menu under the right
                // button, on the name. It takes clicks only, so the header
                // under it is still dragged by its name.
                if self.tracks.order_hints.target == Some(pid) && self.has_service() && !self.arranging.process.is_empty() {
                    let menu = ui.interact(label_rect, ui.id().with(("p-menu", pid, 0u32)), Sense::click());
                    menu.context_menu(|ui| self.remember_track_order_item(ui));
                }
                if let Some(chip) = hidden_chip {
                    let hit = ui.interact(chip, ui.id().with(("phide", pid, 0u32)), Sense::click());
                    ui.painter().text(
                        chip.center(),
                        Align2::CENTER_CENTER,
                        format!("{hidden_n} hidden"),
                        FontId::new(9.5, fonts::medium()),
                        if hit.hovered() {
                            theme::TEXT()
                        } else {
                            theme::MUTED()
                        },
                    );
                    if hit.clicked() {
                        self.tracks.show_process_threads(pid);
                        self.relayout_tracks();
                    }
                    hit.on_hover_text("Show hidden threads");
                }
            }
            RowId::Thread(th) => {
                let open = !self.tracks.collapsed(row.id);
                let dragging = self.tracks.is_dragging_thread(th);
                let title = Rect::from_min_size(
                    r.min,
                    Vec2::new(
                        r.width(),
                        (THREAD_H * self.tracks.scale.max(0.01)).min(r.height()),
                    ),
                );
                let chevron_x = if tight { 14.0 } else { 36.0 };
                let chip_x = if tight { 28.0 } else { 54.0 };
                let text_x = if tight { 38.0 } else { 64.0 };
                if !tight {
                    let handle = Rect::from_min_size(
                        Pos2::new(title.left() + 20.0, title.top()),
                        Vec2::new(14.0, title.height()),
                    );
                    paint_handle_dots(ui.painter(), handle, dragging);
                }
                let chevron_hit = Rect::from_center_size(
                    Pos2::new(title.left() + chevron_x, title.center().y),
                    Vec2::splat(14.0),
                );
                let hide = Rect::from_center_size(
                    Pos2::new(title.right() - 12.0, title.center().y),
                    Vec2::splat(14.0),
                );
                let resp = ui.interact(r, ui.id().with(("th", th.pid, th.tid)), Sense::click_and_drag());
                if resp.clicked() {
                    if let Some(p) = resp.interact_pointer_pos() {
                        if !chevron_hit.contains(p) && !hide.contains(p) {
                            // Click the header to select the thread (again to
                            // release), as clicking a thread track does in
                            // C++ perfr.
                            let me = (th.pid, th.tid);
                            self.selected_thread =
                                if self.selected_thread == Some(me) { None } else { Some(me) };
                            self.selected = None;
                        }
                    }
                }
                if resp.drag_started() {
                    // The grab point is where the button went down, not
                    // where the pointer is when egui calls it a drag (a
                    // frame or two later): the row must not jump under it.
                    if let Some(p) = press_origin(ui).or(resp.interact_pointer_pos()) {
                        if !chevron_hit.contains(p) && !hide.contains(p) {
                            self.tracks.begin_drag(th, row.y, p.y - head.top());
                        }
                    }
                }
                if resp.dragged() {
                    if let Some(p) = resp.interact_pointer_pos() {
                        self.tracks.update_drag(p.y - head.top());
                    }
                }
                if resp.drag_stopped() {
                    self.tracks.end_drag();
                }
                note_ui_rect_fmt(format_args!("fold:thread:{}:{}", th.pid, th.tid), chevron_hit);
                if chevron(ui, title, chevron_x, open, ("t", th.pid, th.tid)) {
                    // With Ctrl (Cmd on a Mac) every thread of the process
                    // goes the way this one does, whichever way each was.
                    if ui.input(|i| i.modifiers.ctrl || i.modifiers.command) {
                        self.tracks.set_process_threads_collapsed(th.pid, open);
                    } else {
                        self.tracks.toggle(row.id);
                    }
                    self.relayout_tracks();
                }
                let chip =
                    theme::display_argb(perfr_live_event::thread_scope_color(th.tid, 1));
                let chip_r = Rect::from_center_size(
                    Pos2::new(title.left() + chip_x, title.center().y),
                    Vec2::splat(6.0),
                );
                ui.painter()
                    .rect_filled(chip_r, theme::TRACK_RADIUS, c32(chip));
                let tname = self.thread_display_name(th.pid, th.tid);
                // A group of the Node Health track is not a thread:
                // its name alone, without a number that means nothing.
                let health_group = perfr_live_event::health::is_health_pid(th.pid)
                    .then(|| perfr_live_event::health::group_name(th.tid))
                    .flatten();
                // Keep both lines inside the space before the hide button.
                let text_left = title.left() + text_x;
                let text_right = (hide.left() - 6.0).max(text_left);
                let text_rect = Rect::from_min_max(
                    Pos2::new(text_left, title.top()),
                    Pos2::new(text_right, title.bottom()),
                );
                let painter = ui.painter_at(text_rect);
                let name = health_group.unwrap_or(&tname);
                let mut job = egui::text::LayoutJob::simple_singleline(
                    name.to_owned(),
                    FontId::new(11.0, FontFamily::Proportional),
                    theme::TEXT(),
                );
                job.wrap.max_width = text_rect.width();
                job.wrap.max_rows = 1;
                job.wrap.break_anywhere = true;
                let galley = ui.fonts(|f| f.layout_job(job));
                let name_y = if health_group.is_some() {
                    title.center().y - galley.size().y * 0.5
                } else {
                    title.center().y - 13.0
                };
                let name_pos = Pos2::new(text_left, name_y);
                let label_r = Rect::from_min_size(name_pos, galley.size());
                painter.galley(name_pos, galley, theme::TEXT());
                if health_group.is_none() {
                    // The GIL row is not a thread: where a thread says its
                    // id, it says what its scopes are named after.
                    let caption = if perfr_live_event::python::is_gil_tid(th.tid) {
                        perfr_live_event::python::GIL_ROW_CAPTION.to_string()
                    } else {
                        th.tid.to_string()
                    };
                    painter.text(
                        Pos2::new(text_left, title.center().y + 1.0),
                        Align2::LEFT_TOP,
                        caption,
                        FontId::monospace(9.0),
                        theme::MUTED(),
                    );
                }
                self.paint_guest_badge(ui, title, label_r.right(), hide.left() - 4.0, TrackKey::Thread(th));
                let hide_r =
                    ui.interact(hide, ui.id().with(("hide", th.pid, th.tid)), Sense::click());
                ui.painter().text(
                    hide.center(),
                    Align2::CENTER_CENTER,
                    "–",
                    FontId::new(12.0, fonts::medium()),
                    if hide_r.hovered() {
                        theme::TEXT()
                    } else {
                        theme::MUTED()
                    },
                );
                if hide_r.clicked() {
                    self.tracks.toggle_hidden(th);
                    self.relayout_tracks();
                }
                hide_r.on_hover_text(
                    "Hide thread. To bring it back, click “all” above the thread headers or “N hidden” on its process header.",
                );
            }
            RowId::Async(th) => {
                // A thread's async spans, as a track of their own: the head
                // row is the first lane, so the label sits on it and the
                // whole block drags together.
                let tname = self.thread_display_name(th.pid, th.tid);
                // `GPU` when what is under the thread is the kernels it
                // launched, and not async spans of its own.
                let what = self.tracks.async_block_label(th);
                let label = if tight {
                    format!("{what}  {}", th.tid)
                } else {
                    format!("{what}  {}  {tname}", th.tid)
                };
                let text_x = if tight { 38.0 } else { 64.0 };
                let key = TrackKey::Async(th);
                let dragging = self.tracks.is_dragging(key);
                let title = Rect::from_min_size(r.min, Vec2::new(r.width(), 20.0_f32.min(r.height())));
                if !tight {
                    let handle = Rect::from_min_size(
                        Pos2::new(title.left() + 20.0, title.top()),
                        Vec2::new(14.0, title.height()),
                    );
                    paint_handle_dots(ui.painter(), handle, dragging);
                }
                let resp = ui.interact(r, ui.id().with(("as", th.pid, th.tid)), Sense::click_and_drag());
                if resp.drag_started() {
                    if let Some(p) = press_origin(ui).or(resp.interact_pointer_pos()) {
                        self.tracks.begin_drag(key, row.y, p.y - head.top());
                    }
                }
                if resp.dragged() {
                    if let Some(p) = resp.interact_pointer_pos() {
                        self.tracks.update_drag(p.y - head.top());
                    }
                }
                if resp.drag_stopped() {
                    self.tracks.end_drag();
                }
                let chip = theme::display_argb(perfr_live_event::thread_scope_color(th.tid, 1));
                let chip_r = Rect::from_center_size(
                    Pos2::new(title.left() + if tight { 28.0 } else { 54.0 }, title.center().y),
                    Vec2::splat(6.0),
                );
                ui.painter().rect_filled(chip_r, theme::TRACK_RADIUS, c32(chip));
                let label_r = ui.painter().text(
                    Pos2::new(title.left() + text_x, title.center().y),
                    Align2::LEFT_CENTER,
                    label,
                    FontId::new(10.5, FontFamily::Proportional),
                    theme::MUTED(),
                );
                self.paint_guest_badge(ui, title, label_r.right(), title.right() - 8.0, key);
                resp.on_hover_text("Async spans of this thread. Drag to move the track, into another process too.");
            }
            RowId::Lane(key) => {
                if key.is_scheduler() {
                    let font = FontId::new(10.5, FontFamily::Proportional);
                    let cpu = u16::from(key.extra);
                    let (core_w, label_w) = self.lane_label_widths(ui);
                    let lane = self.machines.lane(cpu);
                    let core = lane.and_then(|lane| lane.core.clone()).unwrap_or_else(|| leaf_label(key));
                    let thread = lane.and_then(|lane| lane.thread.clone());
                    // The threads of one physical core, where their lanes
                    // are next to each other, are joined by a bracket.
                    let bracket = lane.map(|lane| lane.bracket).unwrap_or_default();
                    if bracket != crate::machine::Bracket::None {
                        use crate::machine::Bracket;
                        let stroke = Stroke::new(1.0, theme::MUTED());
                        let x = r.left() + 4.5;
                        let top = if bracket == Bracket::First { r.top() + 3.5 } else { r.top() };
                        // Past the hairline between two rows, into the lane below.
                        let bottom = if bracket == Bracket::Last { r.bottom() - 3.5 } else { r.bottom() + 1.0 };
                        let painter = ui.painter();
                        painter.line_segment([Pos2::new(x, top), Pos2::new(x, bottom)], stroke);
                        if bracket == Bracket::First {
                            painter.line_segment([Pos2::new(x, top), Pos2::new(x + 2.5, top)], stroke);
                        }
                        if bracket == Bracket::Last {
                            painter.line_segment([Pos2::new(x, bottom), Pos2::new(x + 2.5, bottom)], stroke);
                        }
                        if !self.in_self_pane {
                            note_ui_rect_fmt(format_args!("corepair:{cpu}:{bracket:?}"), Rect::from_min_max(Pos2::new(x, top), Pos2::new(x + 2.5, bottom)));
                        }
                    }
                    // The core and the thread of it each in a column of their
                    // own, so the threads line up under each other whatever
                    // the width of the core's number.
                    ui.painter().text(Pos2::new(r.left() + 22.0, r.center().y), Align2::LEFT_CENTER, core, font.clone(), theme::MUTED());
                    if let Some(thread) = thread {
                        let at = Pos2::new(r.left() + 22.0 + core_w + LANE_THREAD_GAP, r.center().y);
                        let drawn = ui.painter().text(at, Align2::LEFT_CENTER, thread, font.clone(), theme::MUTED());
                        if !self.in_self_pane {
                            note_ui_rect_fmt(format_args!("corethread:{cpu}"), drawn);
                        }
                    }
                    // What the core is, after the label: in one column for
                    // every core, so past the longest label of them. The
                    // frequency is shown even when every core has the same one.
                    let mut clear_left = r.left() + 66.0;
                    let mut mark = self.core_marks.mark(cpu).unwrap_or_default();
                    if let Some(freq) = lane.and_then(|lane| lane.freq.as_ref()) {
                        if freq.contains('–') || mark.freq.is_empty() {
                            mark.freq = freq.clone();
                        }
                    }
                    let known = lane.is_some();
                    if !mark.chip.is_empty() || !mark.freq.is_empty() {
                        let left = r.left() + 22.0 + label_w + 6.0;
                        // The percentage is always there; the mark has what
                        // is left of it.
                        let right = r.right() - 36.0;
                        clear_left = clear_left.max(paint_core_mark(ui.painter(), r, left, right, &mark));
                        if !self.in_self_pane {
                            note_ui_rect_fmt(
                                format_args!("coremark:{cpu}:{}:{}", mark.chip, mark.freq),
                                Rect::from_min_max(Pos2::new(left, r.top()), Pos2::new(clear_left.max(left), r.bottom())),
                            );
                        }
                    }
                    // htop-like per-core utilization over the visible window,
                    // right-aligned so the cores line up; a bar when there is
                    // room, always the percentage.
                    let util = core_util.get(&key.extra).copied().unwrap_or(0.0);
                    paint_core_util(ui.painter(), r, clear_left, util);
                    if known {
                        // All of what the capture recorded of the core, at
                        // the pointer while it is on the lane. A click
                        // copies it, and so does the lane's menu.
                        let resp = ui.interact(r, ui.id().with(("core", cpu)), Sense::click());
                        let mut copy = resp.clicked();
                        resp.context_menu(|ui| {
                            if ui.button("Copy core info").clicked() {
                                copy = true;
                                ui.close();
                            }
                        });
                        if copy {
                            if let Some(detail) = self.machines.detail(cpu) {
                                ui.ctx().copy_text(detail.text());
                                self.core_copied = Some((cpu, self.now_s));
                            }
                        }
                        if resp.hovered() && !resp.context_menu_opened() {
                            if let Some(detail) = self.machines.detail(cpu) {
                                let copied = self.core_copied.is_some_and(|(which, at)| which == cpu && self.now_s - at < 1.5);
                                crate::machine::show_core_tooltip(ui, &detail, copied);
                                if !self.in_self_pane {
                                    note_ui_rect_fmt(format_args!("coretip:{cpu}:{}", if copied { "copied" } else { "shown" }), r);
                                }
                            }
                        }
                    } else if let Some(what) = self.core_marks.describe(cpu) {
                        ui.interact(r, ui.id().with(("core", cpu)), Sense::hover()).on_hover_text(what);
                    }
                    return;
                }
                // A graph is a track of its own: its handle lifts it alone,
                // not the thread it came from.
                let track = TrackKey::Value(key);
                if key.kind == kind::VALUE {
                    let dragging = self.tracks.is_dragging(track);
                    if !tight {
                        let handle = Rect::from_center_size(
                            Pos2::new(r.left() + 27.0, r.center().y),
                            Vec2::new(14.0, 20.0),
                        );
                        paint_handle_dots(ui.painter(), handle, dragging);
                    }
                    let resp = ui.interact(
                        r,
                        ui.id().with(("vdrag", key.pid, key.tid, key.depth, key.extra)),
                        Sense::click_and_drag(),
                    );
                    if resp.drag_started() {
                        if let Some(p) = press_origin(ui).or(resp.interact_pointer_pos()) {
                            self.tracks.begin_drag(track, row.y, p.y - head.top());
                        }
                    }
                    if resp.dragged() {
                        if let Some(p) = resp.interact_pointer_pos() {
                            self.tracks.update_drag(p.y - head.top());
                        }
                    }
                    if resp.drag_stopped() {
                        self.tracks.end_drag();
                    }
                    if perfr_live_event::health::is_health_pid(key.pid) {
                        let name = value_lane_name(&self.index, &self.intern, key);
                        if let Some(tip) = perfr_live_event::health::metric_tooltip(&name) {
                            resp.on_hover_text(format!(
                                "{tip}\n\nMachine-wide readings from the captured machine, sampled about twice per second. Rates use the elapsed time between samples."
                            ));
                        }
                    }
                }
                let name = value_lane_name(&self.index, &self.intern, key);
                let latest = latest_value_label(&self.index, key, &self.intern);
                let guest = key.kind == kind::VALUE && self.tracks.is_guest(track);
                // A guest graph's label moves up to make its lower half the
                // badge's: the row is tall enough for two lines.
                let label_y = if guest { r.center().y - 9.0 } else { r.center().y };
                ui.painter().text(
                    Pos2::new(r.left() + 40.0, label_y),
                    Align2::LEFT_CENTER,
                    if latest.is_empty() {
                        name
                    } else {
                        format!("{name}  {latest}")
                    },
                    FontId::new(10.5, FontFamily::Proportional),
                    theme::MUTED(),
                );
                if guest {
                    let lower = Rect::from_min_max(Pos2::new(r.left(), r.center().y), r.right_bottom());
                    self.paint_guest_badge(ui, lower, r.left() + 40.0, r.right() - 8.0, track);
                }
            }
        }
    }

    /// The mark a moved track carries: "from <pid> <process>", right-aligned
    /// to `right` on the head row, in the owner's words rather than the
    /// host's. Clicking it sends the track home. Nothing for a track under
    /// its own process.
    fn paint_guest_badge(&mut self, ui: &mut Ui, row: Rect, label_right: f32, right: f32, key: TrackKey) {
        if !self.tracks.is_guest(key) {
            return;
        }
        let owner = key.owner();
        let name = self.process_display_name(owner.pid);
        let font = FontId::new(9.5, fonts::medium());
        // With the process name when the header column has room after the
        // row's own label, the bare pid when it does not.
        let long = if name.is_empty() {
            format!("from {}", owner.pid)
        } else {
            format!("from {}  {name}", owner.pid)
        };
        let mut galley = ui.painter().layout_no_wrap(long, font.clone(), theme::TEXT());
        if right - (galley.size().x + 12.0) < label_right + 6.0 {
            galley = ui.painter().layout_no_wrap(format!("from {}", owner.pid), font.clone(), theme::TEXT());
        }
        let w = galley.size().x + 12.0;
        let chip = Rect::from_min_max(
            Pos2::new((right - w).max(label_right + 6.0), row.center().y - 8.0),
            Pos2::new(right, row.center().y + 8.0),
        );
        let salt = match key {
            TrackKey::Thread(_) => 0u8,
            TrackKey::Async(_) => 1,
            TrackKey::Value(_) => 2,
        };
        let hit = ui.interact(chip, ui.id().with(("guest", owner.pid, owner.tid, salt)), Sense::click());
        let accent = theme::display_argb(perfr_live_event::thread_scope_color(owner.tid, 1));
        let painter = ui.painter();
        painter.rect_filled(chip, 3.0, theme::process_track_wash_role(owner.pid, theme::WashRole::Process));
        painter.rect_stroke(
            chip,
            3.0,
            Stroke::new(1.0, if hit.hovered() { theme::TEXT() } else { c32(accent) }),
            StrokeKind::Inside,
        );
        painter.text(
            chip.center(),
            Align2::CENTER_CENTER,
            galley.text(),
            font,
            if hit.hovered() { theme::TEXT() } else { theme::MUTED() },
        );
        if !self.in_self_pane {
            note_ui_rect(&format!("badge:{}:{}:{salt}", owner.pid, owner.tid), chip);
        }
        if hit.clicked() {
            self.tracks.send_home(key);
            self.relayout_tracks();
        }
        hit.on_hover_text(format!(
            "This track belongs to process {}  {name}; it was moved here.\nClick to send it back.",
            owner.pid
        ));
    }

    /// The selected and the hovered scope as instances to draw over the
    /// column texture, in body points. The hovered one is left out when it
    /// is the selected one.
    fn pick_overlay(&self, layout: &[(LaneKey, f32)], t0: u64, t1: u64, width: f32) -> Vec<ScopeInstance> {
        let mut overlay = Vec::new();
        let mut mark = |pick: ScopePick, flags: f32| {
            if let Some(mut inst) =
                overlay_instance(&self.index, layout, t0, t1, width, pick, self.tracks.scale, Some(&self.intern))
            {
                inst.flags = flags;
                overlay.push(inst);
            }
        };
        if let Some(selected) = self.selected {
            mark(selected, FLAG_SELECTED);
        }
        if let Some(hovered) = self.hover {
            if self.selected != Some(hovered) {
                mark(hovered, FLAG_HOVER);
            }
        }
        overlay
    }

    fn timeline_payload(
        &mut self,
        t0: u64,
        t1: u64,
        width: f32,
        lod: perfr_live_render::TimelineLod,
        ppp: f32,
        y_cull: Option<YCull>,
        body: Rect,
        dev: &DevFrame,
    ) -> (TimelinePayload, Option<TimelinePayload>) {
        let layout = self.tracks.layout().to_vec();
        let rest_layout = self.tracks.rest_layout();
        let drag_layout = self.tracks.drag_layout();
        let dragged = self.tracks.dragging_track();
        // The listing window. Zoomed in, and once the span holds still, the
        // instances are listed for a window half a view wider on each side;
        // a pan that stays inside it changes one uniform (the origin) and
        // walks nothing. A zoom, a drag or the pixel LOD list the view.
        // t0 and t1 are f64 in the view and the span drifts by a nanosecond
        // between frames; a few ns of play is not a zoom.
        let view_span = t1.saturating_sub(t0).max(1);
        let span_held = self.last_view_span.is_some_and(|s| s.abs_diff(view_span) <= 4);
        self.last_view_span = Some(view_span);
        let (lt0, lt1, lwidth) = if lod == perfr_live_render::TimelineLod::Instanced && dragged.is_none() && span_held {
            match self.overscan_window {
                // Reuse the listed window only while the view still sits inside
                // it AND the timeline is still the width it was listed for. The
                // instances are packed into `w` listing points but the view maps
                // them across the live body width; resizing the report pane
                // changes the body width with the span held, so a reused `w`
                // would leave the capture drawn at the old scale until the next
                // pan or zoom. `w` was built as `width * (b-a)/view_span`, so
                // `w * view_span / (b-a)` recovers that build width to compare.
                Some((a, b, w, span))
                    if span.abs_diff(view_span) <= 4
                        && t0 >= a
                        && t1 <= b
                        && (w as f64 * view_span as f64 / (b - a) as f64 - width as f64).abs()
                            < 0.5 =>
                {
                    (a, b, w)
                }
                previous => {
                    // How far past the view the window reaches. A view that
                    // follows a live capture only ever moves on: nearly all
                    // of its margin is ahead of it, and what is behind is
                    // not listed, where half a view each way listed, and
                    // uploaded every frame, most of a view nobody saw.
                    let following = self.follow && (self.recording || self.status.capturing);
                    let (before, after) =
                        if following { (view_span / 16, view_span / 4) } else { (view_span / 2, view_span / 2) };
                    let mut a = t0.saturating_sub(before);
                    let mut len = view_span + before + after;
                    let mut w = width * (len as f64 / view_span as f64) as f32;
                    // The view left a window of this size by its far end:
                    // the next one is that window moved along by a whole
                    // number of its pixel columns, so the rows listed for
                    // it are moved, not listed again (`window_slide`).
                    if let Some((pa, pb, pw, span)) = previous {
                        let same = span.abs_diff(view_span) <= 4 && (pb - pa).abs_diff(len) <= 64 && (pw - w).abs() < 0.5;
                        if same && a > pa && a < pb && pw > 0.0 {
                            let ns_per_px = (pb - pa) as f64 / pw as f64;
                            let columns = ((a - pa) as f64 / ns_per_px).floor();
                            a = pa + (columns * ns_per_px).round() as u64;
                            len = pb - pa;
                            w = pw;
                        }
                    }
                    let b = a.saturating_add(len);
                    self.overscan_window = Some((a, b, w, view_span));
                    (a, b, w)
                }
            }
        } else {
            self.overscan_window = None;
            (t0, t1, width)
        };
        self.listing_pan_pts = if lt1 > lt0 { (t0 - lt0) as f64 as f32 / (lt1 - lt0) as f32 * lwidth } else { 0.0 };
        let next_key = GpuDirtyKey {
            t0: lt0,
            t1: lt1,
            width_bits: lwidth.to_bits(),
            scroll_q: y_cull.map(|c| quant_px(c.y0)).unwrap_or(0),
            view_h_q: y_cull.map(|c| quant_px(c.y1 - c.y0)).unwrap_or(0),
            dest_x_q: quant_px(body.min.x),
            dest_y_q: quant_px(body.min.y),
            dest_w_q: quant_px(body.width()),
            dest_h_q: quant_px(body.height()),
            cull_y0_q: y_cull.map(|c| quant_px(c.y0)).unwrap_or(0),
            cull_y1_q: y_cull.map(|c| quant_px(c.y1)).unwrap_or(0),
            scale_q: quant_px(self.tracks.scale),
            layout_gen: self.tracks.layout_gen(),
            lod: match lod {
                perfr_live_render::TimelineLod::Instanced => 1,
                perfr_live_render::TimelineLod::PixelColumns => 0,
            },
            events: self.index.event_count() as u64,
            selected: pick_key(self.selected),
            hover: pick_key(self.hover),
            // The generation of the match set, not its size: two searches
            // with as many matches (one Live row, then another) are not
            // the same highlight, and the size said they were.
            search: if self.search_active() { self.search_gen } else { 0 },
            thread_sel: self.thread_focus().selected,
            target: self.thread_focus().target_pid,
            scheme: self.scheme,
        };
        // The colour scheme changed since this timeline was last drawn. The
        // key makes it a full upload; but a full upload of an unmoved view
        // takes last frame's instances and the lanes' cached rows as they
        // are, and those carry the colours they were collected with.
        if self.last_dirty.is_some_and(|prev| prev.scheme != next_key.scheme) {
            self.last_instances.clear();
            self.last_instanced_window = None;
            self.listing_cache.clear();
        }
        if std::mem::take(&mut self.reupload_next_frame) {
            self.last_dirty = None;
        }
        let mode = upload_mode(self.last_dirty.as_ref(), &next_key);
        // Hover or selection moved and nothing else did, the search and the
        // thread focus included: those two dim the raster itself.
        let pick_only = self
            .last_dirty
            .is_some_and(|prev| GpuDirtyKey { selected: next_key.selected, hover: next_key.hover, ..prev } == next_key);
        self.draw_readout = format!(
            "{{\"lod\":{},\"mode\":\"{:?}\",\"t0\":{},\"t1\":{},\"width\":{:.0},\"dest\":[{},{},{},{}],\"cull\":[{},{}],\"scroll\":{},\"events\":{},\"layout_gen\":{}}}",
            next_key.lod,
            mode,
            next_key.t0,
            next_key.t1,
            width,
            next_key.dest_x_q,
            next_key.dest_y_q,
            next_key.dest_w_q,
            next_key.dest_h_q,
            next_key.cull_y0_q,
            next_key.cull_y1_q,
            next_key.scroll_q,
            next_key.events,
            next_key.layout_gen
        );
        self.last_dirty = Some(next_key);
        if mode == UploadMode::Skip && dragged.is_none() {
            let _up = dev.scope(TID_RENDER, NAME_UPLOAD);
            return (TimelinePayload::Keep, None);
        }
        if mode == UploadMode::Flags
            && lod == perfr_live_render::TimelineLod::Instanced
            && !self.last_instances.is_empty()
            && dragged.is_none()
            // A selection that has no instance of its own yet gets one in
            // the listing below; flags alone would light nothing.
            && self.selected.is_none_or(|s| self.last_instances.iter().any(|i| s.matches_instance(i)))
        {
            let _up = dev.scope(TID_RENDER, NAME_UPLOAD);
            let mut instances = self.last_instances.clone();
            let search = self.search_active().then_some(&self.search_ids);
            apply_highlight_flags(&mut instances, self.selected, self.hover, search, self.thread_focus());
            // Only the flag words that moved go to the GPU: a hover touches
            // two instances, not the whole buffer. A thread focus or a
            // search can touch most of them, and then one write is cheaper.
            let changes: Vec<(u32, f32)> = instances
                .iter()
                .zip(self.last_instances.iter())
                .enumerate()
                .filter(|(_, (new, old))| new.flags.to_bits() != old.flags.to_bits())
                .map(|(i, (new, _))| (i as u32, new.flags))
                .collect();
            self.last_instances = instances.clone();
            if changes.len() * 8 <= instances.len() {
                return (TimelinePayload::Flags { changes }, None);
            }
            scale_instances_ppp(&mut instances, ppp);
            return (TimelinePayload::Instanced { instances }, None);
        }
        if mode == UploadMode::Flags
            && pick_only
            && lod == perfr_live_render::TimelineLod::PixelColumns
            && dragged.is_none()
            && self.index.event_count() > 0
        {
            // The column texture on the GPU is this view's: the key says
            // nothing it was drawn from has changed. Only the marks move.
            let _up = dev.scope(TID_RENDER, NAME_UPLOAD);
            let mut overlay = self.pick_overlay(&layout, t0, t1, width);
            scale_instances_ppp(&mut overlay, ppp);
            return (TimelinePayload::Overlay { overlay }, None);
        }
        if self.index.event_count() > 0 {
            let mut overlay = Vec::new();
            if lod == perfr_live_render::TimelineLod::Instanced {
                let d = self.tracks.scale;
                let window = (lt0, lt1, lwidth.to_bits());
                let mut instances = std::mem::take(&mut self.last_instances);
                let can_shift = y_cull.is_none()
                    && self.last_instanced_window == Some(window)
                    && !instances.is_empty();
                let shifted = if can_shift {
                    let _shift = dev.scope(TID_RENDER, NAME_SHIFT_INST);
                    shift_instances_to_layout(&mut instances, &self.last_layout, &rest_layout)
                } else {
                    false
                };
                if !shifted {
                    // One scope, not four: stacked guards in the same block all
                    // start and drop together, so the four names reported one
                    // duration each -- a fake 4-deep stack of identical bars.
                    // Per-lane collect still reports itself as a worker span
                    // (absorb_worker_spans below). Y-cull and early-out have no
                    // measurement of their own; splitting them needs scopes
                    // inside collect_instances_layout_opts, not out here.
                    let _listing = dev.scope(TID_RENDER, NAME_PRIMITIVE_LISTING);
                    let mut frame = collect_instances_cached(
                        &self.index,
                        lt0,
                        lt1,
                        lwidth,
                        &rest_layout,
                        Some(&self.intern),
                        CollectOpts {
                            y_cull,
                            early_out: true,
                            inline: self.listing_inline,
                            per_lane_spans: dev.is_active(),
                            ..CollectOpts::default()
                        },
                        Some(&mut self.listing_cache),
                    );
                    dev.absorb_worker_spans(&frame.worker_spans);
                    // The parts of the listing the worker lanes do not show.
                    let tm = frame.timing;
                    dev.record_span(TID_RENDER, NAME_LISTING_DISPATCH, tm.dispatch_t0_ns, tm.dispatch_t1_ns);
                    dev.record_span(TID_RENDER, NAME_LISTING_FLATTEN, tm.flatten_t0_ns, tm.flatten_t1_ns);
                    dev.record_span(TID_RENDER, NAME_LISTING_SORT, tm.sort_t0_ns, tm.sort_t1_ns);
                    // Pool latency: dispatch to first worker start, last
                    // worker end to join. Zero when the walk ran inline.
                    let first = frame.worker_spans.iter().map(|w| w.t0_ns).min();
                    let last = frame.worker_spans.iter().map(|w| w.t1_ns).max();
                    self.last_pool_wake_us = first
                        .map(|f| f.saturating_sub(tm.dispatch_t0_ns) as f32 / 1e3)
                        .unwrap_or(0.0);
                    self.last_pool_tail_us = last
                        .map(|l| tm.dispatch_t1_ns.saturating_sub(l) as f32 / 1e3)
                        .unwrap_or(0.0);
                    self.tune_listing_mode(tm.dispatch_t1_ns.saturating_sub(tm.dispatch_t0_ns) as f32 / 1e3);
                    self.last_n_prims = frame.instances.len() as u32;
                    if frame.instances.len() > self.uploaded_prims_max {
                        self.uploaded_prims_max = frame.instances.len();
                        self.reupload_next_frame = true;
                        self.needs_repaint = true;
                    }
                    self.last_n_lanes_kept = frame.lanes_kept;
                    // Rows the cache kept: whole, or all but their end.
                    self.last_n_lanes_reused = frame.lanes_reused + frame.lanes_extended;
                    for inst in &mut frame.instances {
                        inst.h *= d;
                    }
                    instances = frame.instances;
                }
                if shifted {
                    // Moved rows are pinned to where the layout has them. A
                    // fresh listing was made at the layout's heights; asking
                    // it again, a lookup for every instance, was a fifth of
                    // a live frame.
                    snap_instances_to_layout(&mut instances, &rest_layout);
                }
                let search = self.search_active().then_some(&self.search_ids);
                {
                    let _hl = dev.scope(TID_RENDER, NAME_APPLY_HL);
                    apply_highlight_flags(&mut instances, self.selected, self.hover, search, self.thread_focus());
                    // The selected scope may be one of several that share a
                    // pixel column and its one instance, drawn as the
                    // longest of them. Then it has none to light up, and
                    // gets its own, on top.
                    if let Some(selected) = self.selected.filter(|s| !instances.iter().any(|i| s.matches_instance(i))) {
                        let own = overlay_instance(&self.index, &rest_layout, lt0, lt1, lwidth, selected, d, Some(&self.intern));
                        instances.extend(own.map(|inst| ScopeInstance { flags: FLAG_SELECTED, ..inst }));
                    }
                }
                let (mut bg, mut fg) = if dragged.is_some() {
                    let _split = dev.scope(TID_RENDER, NAME_SPLIT_DRAG);
                    split_drag_instances(instances, dragged)
                } else {
                    (instances, Vec::new())
                };
                if dragged.is_some() && !drag_layout.is_empty() {
                    let _drag = dev.scope(TID_RENDER, NAME_COLLECT_DRAG);
                    let mut frame = collect_instances_layout_opts(
                        &self.index,
                        t0,
                        t1,
                        width,
                        &drag_layout,
                        Some(&self.intern),
                        CollectOpts {
                            y_cull,
                            early_out: true,
                            inline: false,
                            per_lane_spans: false,
                            ..CollectOpts::default()
                        },
                    );
                    for inst in &mut frame.instances {
                        inst.h *= d;
                    }
                    apply_highlight_flags(&mut frame.instances, self.selected, self.hover, search, self.thread_focus());
                    fg = frame.instances;
                }
                // Keeps its allocation from frame to frame; collecting anew
                // faulted in a fresh buffer the size of the frame every time.
                self.last_instances.clear();
                self.last_instances.extend_from_slice(&bg);
                self.last_instances.extend_from_slice(&fg);
                self.last_layout = rest_layout;
                self.last_instanced_window = Some(window);
                {
                    let _scale = dev.scope(TID_RENDER, NAME_SCALE_PPP);
                    scale_instances_ppp(&mut bg, ppp);
                    scale_instances_ppp(&mut fg, ppp);
                }
                let lift = (!fg.is_empty()).then_some(TimelinePayload::Instanced { instances: fg });
                return (TimelinePayload::Instanced { instances: bg }, lift);
            }
            self.last_instances.clear();
            self.last_instanced_window = None;
            overlay.extend(self.pick_overlay(&layout, t0, t1, width));
            #[cfg(test)]
            {
                self.column_rasters += 1;
            }
            let (bg, raster_spans) = {
                // One scope, not three — see the note in the instanced arm.
                let _raster = dev.scope(TID_RENDER, NAME_RASTERIZE);
                TimelinePayload::from_index(
                    &self.index,
                    t0,
                    t1,
                    width,
                    lod,
                    ppp,
                    &rest_layout,
                    &overlay,
                    self.search_active().then_some(&self.search_ids),
                    None,
                    self.thread_focus(),
                    Some(&self.intern),
                    self.tracks.scale,
                    y_cull,
                    dev,
                )
            };
            // Per-lane raster spans are the render-w* lanes in the self profile;
            // without this the pixel-column LOD reports no worker activity at
            // all, even with the pool running.
            dev.absorb_worker_spans(&raster_spans);
            let lift = dragged.and_then(|key| {
                let mut frame = collect_instances_layout_opts(
                    &self.index,
                    t0,
                    t1,
                    width,
                    &drag_layout,
                    Some(&self.intern),
                    CollectOpts {
                        y_cull,
                        early_out: true,
                        inline: false,
                        per_lane_spans: false,
                        ..CollectOpts::default()
                    },
                );
                let d = self.tracks.scale;
                frame.instances.retain(|i| key.owns(i.pid, i.tid, i.kind));
                if frame.instances.is_empty() {
                    return None;
                }
                for inst in &mut frame.instances {
                    inst.h *= d;
                }
                scale_instances_ppp(&mut frame.instances, ppp);
                Some(TimelinePayload::Instanced {
                    instances: frame.instances,
                })
            });
            return (bg, lift);
        }
        self.last_instances.clear();
        self.last_instanced_window = None;
        self.last_dirty = None;
        if let Some(tl) = &self.service_timeline {
            if tl.lod == "instanced" && !tl.instances.is_empty() {
                let mut instances = instances_from_timeline(tl);
                let s = ppp.max(0.01);
                let scale_x = if tl.width > 0 {
                    width * s / tl.width as f32
                } else {
                    s
                };
                for inst in &mut instances {
                    inst.x *= scale_x;
                    inst.y *= s;
                    inst.w *= scale_x;
                    inst.h *= s;
                    inst.radius *= s;
                }
                return (TimelinePayload::Instanced { instances }, None);
            }
        }
        if let Some(fr) = &self.service_frame {
            let row_h = ((16.0 * ppp).round() as u32).max(1);
            let (mut rgba, height) = scale_frame_rgba(fr, row_h);
            theme::remap_rgba8(&mut rgba);
            return (
                TimelinePayload::Pixel {
                    rgba,
                    width: fr.width.max(1),
                    height,
                    overlay: Vec::new(),
                    place: None,
                },
                None,
            );
        }
        (TimelinePayload::Empty, None)
    }

    fn handle_time_nav(
        &mut self,
        response: &egui::Response,
        rect: Rect,
        mode: WheelMode,
        touch_vpan: bool,
        frame_dt: f32,
    ) {
        let ctx = response.ctx.clone();
        if response.hovered() {
            let (scroll, zoom, ctrl_like, pinch) = ctx.input(|i| {
                (
                    i.raw_scroll_delta,
                    i.zoom_delta(),
                    i.modifiers.ctrl || i.modifiers.command,
                    i.multi_touch().is_some(),
                )
            });
            let zoom_step = time_zoom_step(scroll.y, zoom);
            let want_zoom = match mode {
                WheelMode::AlwaysZoom => zoom_step != 0,
                // A tablet has no ctrl key, so a two-finger pinch stands in for
                // it. Wheel-without-ctrl still scrolls the lanes.
                WheelMode::CtrlZoom => (ctrl_like || pinch) && zoom_step != 0,
            };
            if want_zoom {
                if let Some(pos) = response.hover_pos() {
                    let frac =
                        ((pos.x - rect.left()) / rect.width().max(1.0)).clamp(0.0, 1.0) as f64;
                    let scale = if zoom_step > 0 {
                        1.0 + ZOOM_TIME_RATIO
                    } else {
                        1.0 / (1.0 + ZOOM_TIME_RATIO)
                    };
                    let (t0, t1) = zoom_time_by_scale_limited(
                        self.t0,
                        self.t1,
                        scale,
                        frac,
                        self.zoom_max_ns(),
                    );
                    self.apply_zoom_window(t0, t1);
                }
                consume_scroll(&ctx);
            } else if scroll.x != 0.0 {
                // CaptureWindow::MouseWheelMovedHorizontally → Pan(±0.1).
                // Not while zooming: a trackpad often emits a tiny X with the
                // Ctrl+wheel Y, and that 10% pan walked the cursor lock.
                let ratio = if scroll.x > 0.0 {
                    PAN_RATIO
                } else {
                    -PAN_RATIO
                };
                let (t0, t1) = pan_time(self.t0, self.t1, ratio);
                self.apply_pan_window(t0, t1);
            }
        }
        if response.drag_started_by(PointerButton::Primary) && self.report_splitter_grab.is_none() {
            // Click or a new drag grabs the list immediately (kills a coast).
            self.vscroll.cancel();
            let y_drag = vscroll_from_primary_drag(ctx.input(|i| i.any_touches()), self.was_narrow);
            if touch_vpan && y_drag {
                self.vscroll.begin_drag();
            }
        }
        // The splitter's handle reaches a few points over the timeline, and
        // a press there is also this widget's drag: the pan stands down for
        // it like the other drags do, or the view slid under the panel
        // edge while it was being moved.
        if response.dragged_by(PointerButton::Primary)
            && self.rect_drag.is_none()
            && self.report_splitter_grab.is_none()
        {
            let drag = response.drag_delta();
            let span = (self.t1 - self.t0).max(1.0);
            let dt = -(drag.x as f64) / rect.width().max(1.0) as f64 * span;
            self.apply_pan_window(self.t0 + dt, self.t0 + dt + span);
            // A tablet has no wheel, and this drag never reaches the lane
            // ScrollArea's own drag-to-scroll because the timeline body claims
            // it first -- so one finger pans both axes. Touch, or a phone-width
            // window (DevTools device mode often reports the pointer as a
            // mouse), also moves Y. A mouse on a wide desktop pans time only.
            let pinch = ctx.input(|i| i.multi_touch().is_some());
            let y_drag = vscroll_from_primary_drag(ctx.input(|i| i.any_touches()), self.was_narrow);
            if touch_vpan && !pinch && y_drag {
                if !self.vscroll.is_dragging() {
                    self.vscroll.begin_drag();
                }
                if drag.y != 0.0 {
                    let next =
                        self.vscroll
                            .drag(self.lane_scroll, drag.y, frame_dt, self.vscroll_max);
                    self.apply_lane_scroll(next);
                }
            }
        }
        if touch_vpan && self.vscroll.is_dragging() && response.drag_stopped() {
            self.vscroll.end_drag();
            if self.vscroll.is_coasting() {
                self.needs_repaint = true;
            }
        }
    }

    /// The track list's vertical scrollbar, drawn by the viewer. Its
    /// colour follows the pointer's position and its own drag, never
    /// egui's hover state: egui's bar and the report splitter beside it
    /// each claimed the hover on alternate frames, and the bar flickered.
    fn paint_lane_scrollbar(&mut self, ui: &mut Ui, lanes: Rect, content_h: f32, view_h: f32) {
        const BAR_W: f32 = 6.0;
        if content_h <= view_h + 0.5 || view_h <= 0.0 {
            return;
        }
        let track = Rect::from_min_max(
            Pos2::new(lanes.right() - BAR_W, lanes.top()),
            Pos2::new(lanes.right(), lanes.bottom()),
        );
        // A viewport shorter than the minimum handle has nothing to scrub, and
        // clamping a min above the track height would panic (min > max).
        if track.height() < 20.0 {
            return;
        }
        let handle_h = (track.height() * (view_h / content_h)).clamp(20.0, track.height());
        let travel = (track.height() - handle_h).max(0.0);
        let max_off = (content_h - view_h).max(1.0);
        let top = track.top() + travel * (self.lane_scroll / max_off).clamp(0.0, 1.0);
        let handle = Rect::from_min_size(
            Pos2::new(track.left() + 1.0, top),
            Vec2::new(BAR_W - 2.0, handle_h),
        );
        let resp = ui.interact(track, ui.id().with("perfr_lane_scrollbar"), Sense::click_and_drag());
        if !self.in_self_pane { note_ui_rect("lanes:scrollbar", handle); }
        if resp.dragged() && travel > 0.0 && self.report_splitter_grab.is_none() {
            let delta = resp.drag_delta().y;
            if delta != 0.0 {
                self.apply_lane_scroll(self.lane_scroll + delta * max_off / travel);
            }
        } else if resp.clicked() {
            if let Some(p) = resp.interact_pointer_pos() {
                if !handle.contains(p) {
                    let page = if p.y < handle.top() { -view_h } else { view_h };
                    self.apply_lane_scroll(self.lane_scroll + page);
                }
            }
        }
        let over = ui
            .input(|i| i.pointer.latest_pos())
            .is_some_and(|p| track.contains(p));
        let painter = ui.painter();
        painter.rect_filled(track, 0.0, theme::RAIL());
        let color = if resp.dragged() {
            theme::ACCENT()
        } else if over {
            theme::TEXT()
        } else {
            theme::MUTED()
        };
        painter.rect_filled(handle, 2.0, color);
    }

    /// Wheel Y + leftover flick coast. Time zoom / time pan stay in
    /// `handle_time_nav`; this only moves the track list.
    fn handle_vscroll_gestures(&mut self, ctx: &Context, lanes: Rect, ruler: Rect, dt: f32) {
        let (pressed, press_pos, scroll, zoom, ctrl_like, pinch, steal_keys) = ctx.input(|i| {
            (
                i.pointer.any_pressed(),
                i.pointer.press_origin().or(i.pointer.interact_pos()),
                i.raw_scroll_delta,
                i.zoom_delta(),
                i.modifiers.ctrl || i.modifiers.command,
                i.multi_touch().is_some(),
                i.key_down(Key::W)
                    || i.key_down(Key::A)
                    || i.key_down(Key::S)
                    || i.key_down(Key::D)
                    || i.key_down(Key::ArrowUp)
                    || i.key_down(Key::ArrowDown)
                    || i.key_down(Key::ArrowLeft)
                    || i.key_down(Key::ArrowRight)
                    || i.key_pressed(Key::PageUp)
                    || i.key_pressed(Key::PageDown),
            )
        });
        if steal_keys {
            self.vscroll.cancel();
        }
        if pressed {
            if let Some(p) = press_pos {
                if lanes.contains(p) || ruler.contains(p) {
                    self.vscroll.cancel();
                }
            }
        }
        // Over the lanes, and not over a window or a menu floating above
        // them: the rectangle alone also took the wheel that was scrolling
        // the process list, the presets or the settings.
        let hover = ctx.pointer_hover_pos().filter(|p| nothing_floats_over(ctx, *p));
        let over_lanes = hover.map(|p| lanes.contains(p)).unwrap_or(false);
        let over_ruler = hover.map(|p| ruler.contains(p)).unwrap_or(false);
        let zoom_step = time_zoom_step(scroll.y, zoom);
        let want_zoom = (over_ruler && zoom_step != 0)
            || (over_lanes && (ctrl_like || pinch) && zoom_step != 0);
        if over_lanes && !want_zoom && scroll.y != 0.0 {
            let next = self
                .vscroll
                .wheel(self.lane_scroll, scroll.y, dt, self.vscroll_max);
            self.apply_lane_scroll(next);
            consume_scroll_y(ctx);
        } else {
            self.vscroll.end_wheel_burst();
            if self.vscroll.is_coasting() && !self.vscroll.is_dragging() {
                let next = self.vscroll.tick(self.lane_scroll, dt, self.vscroll_max);
                self.apply_lane_scroll(next);
            }
        }
    }

    fn handle_time_slider(&mut self, ui: &mut Ui, track: Rect) {
        if !track.is_positive() {
            return;
        }
        let (cap0, cap1) = self.capture_slider_span();
        let w = track.width().max(1.0);
        let (tx, tw) = slider_thumb_x(self.t0, self.t1, cap0, cap1, w);
        let thumb = Rect::from_min_size(
            Pos2::new(track.left() + tx, track.top() + 2.0),
            Vec2::new(tw, (track.height() - 4.0).max(4.0)),
        );
        let resp = ui.interact(
            track,
            ui.id().with("perfr_time_slider"),
            Sense::click_and_drag(),
        );
        let hover = resp.hovered();
        // The capture track is the only place to zoom from when the lanes are
        // scrolled away, and on a tablet a pinch is the only way to ask.
        if hover {
            let (scroll_y, zoom, pinch) = ui.ctx().input(|i| {
                (
                    i.raw_scroll_delta.y,
                    i.zoom_delta(),
                    i.multi_touch().is_some(),
                )
            });
            let step = time_zoom_step(scroll_y, zoom);
            if step != 0 {
                let anchor = resp
                    .hover_pos()
                    .map(|p| (p.x - track.left()) / w)
                    .map(|f| capture_anchor_ratio(f, cap0, cap1, self.t0, self.t1))
                    .unwrap_or(0.5);
                let scale = if step > 0 {
                    1.0 + ZOOM_TIME_RATIO
                } else {
                    1.0 / (1.0 + ZOOM_TIME_RATIO)
                };
                let (t0, t1) =
                    zoom_time_by_scale_limited(self.t0, self.t1, scale, anchor, self.zoom_max_ns());
                self.apply_zoom_window(t0, t1);
                if pinch || scroll_y != 0.0 {
                    consume_scroll(&resp.ctx);
                }
            }
        }
        ui.painter().rect_filled(track, 0.0, theme::INPUT());
        ui.painter().rect_filled(
            thumb,
            2.0,
            if hover || self.slider_grab.is_some() {
                Color32::from_rgb(0x3A, 0x40, 0x4A)
            } else {
                Color32::from_rgb(0x2A, 0x2E, 0x36)
            },
        );
        ui.painter()
            .line_segment([track.left_top(), track.right_top()], hairline());
        let pos = resp.interact_pointer_pos();
        // Not for a press that grabbed the report splitter over the
        // slider's last few points: it jumped the view to the end.
        if resp.drag_started() && self.report_splitter_grab.is_none() {
            self.follow = false;
            if let Some(p) = pos {
                if thumb.contains(p) {
                    self.slider_grab = Some(p.x - thumb.left());
                } else {
                    let norm = ((p.x - track.left()) / w) as f64;
                    let (t0, t1) = slider_jump_to_norm(self.t0, self.t1, cap0, cap1, norm);
                    self.apply_pan_window(t0, t1);
                    let (nx, _) = slider_thumb_x(self.t0, self.t1, cap0, cap1, w);
                    self.slider_grab = Some((p.x - (track.left() + nx)).clamp(0.0, tw));
                }
            }
        }
        if resp.dragged() {
            self.follow = false;
            if let (Some(p), Some(grab)) = (pos, self.slider_grab) {
                let left_norm = ((p.x - grab - track.left()) / w) as f64;
                let (t0, t1) = slider_pan_to_norm(self.t0, self.t1, cap0, cap1, left_norm);
                self.apply_pan_window(t0, t1);
            }
        }
        if resp.drag_stopped() {
            self.slider_grab = None;
        }
        if resp.clicked() && self.slider_grab.is_none() {
            if let Some(p) = pos.or(resp.interact_pointer_pos()) {
                if !thumb.contains(p) {
                    self.follow = false;
                    let norm = ((p.x - track.left()) / w) as f64;
                    let (t0, t1) = slider_jump_to_norm(self.t0, self.t1, cap0, cap1, norm);
                    self.apply_pan_window(t0, t1);
                }
            }
        }
    }

    fn handle_keys(&mut self, ctx: &Context, body: Rect, ruler: Rect, view_h: f32, dt: f32) {
        // An Escape typed into a text box belongs to the box, like every
        // other key typed there. It does not look like typing by now (the
        // focus is already gone), and it used to run the timeline's Escape
        // as well: leaving the tracks filter or a report filter also threw
        // away the scope search, the selection, the measure and the marquee.
        let escape_in_a_box = self.had_keyboard_focus && ctx.input(|i| i.key_pressed(Key::Escape));
        if ctx.wants_keyboard_input() || escape_in_a_box {
            return;
        }
        // With the Self pane open this runs twice a frame, once per
        // timeline, on the same key presses. What is about the app and
        // not about one timeline is the capture's timeline's to handle:
        // taken by both, X started a capture and stopped it again, a story
        // key moved two steps and Ctrl+O opened two dialogs.
        if !self.in_self_pane {
            if ctx.input(|i| i.modifiers.is_none() && i.key_pressed(Key::R)) { self.toggle_report(); }
            if ctx.input(|i| i.modifiers.is_none() && i.key_pressed(Key::I)) { self.open_right_tab(ReportTab::Inspector); }
            if ctx.input(|i| i.modifiers.is_none() && i.key_pressed(Key::F2)) { self.self_pane_open = !self.self_pane_open; }
            if self.has_service() && ctx.input(|i| i.modifiers.is_none() && i.key_pressed(Key::F3)) { self.bench_open = !self.bench_open; }
        }
        let story_key = !self.in_self_pane && self.story.on_key(ctx);
        if !story_key && ctx.input(|i| i.key_pressed(Key::Space) && !i.modifiers.alt) {
            self.follow = !self.follow;
        }
        // X starts and stops a capture, as the Record button does.
        if !self.in_self_pane && self.has_service() && ctx.input(|i| i.key_pressed(Key::X) && i.modifiers.is_none()) {
            if self.recording || self.status.demo || self.status.capturing {
                self.stop_record();
            } else {
                self.start_record();
            }
        }
        if ctx.input(|i| i.key_pressed(Key::Home)) {
            self.fit_for_reader();
        }
        if !self.in_self_pane && ctx.input(|i| (i.modifiers.ctrl || i.modifiers.command) && i.key_pressed(Key::O)) {
            self.open_file_dialog();
        }
        if ctx.input(|i| i.key_pressed(Key::Escape)) {
            // Everything that narrows the view goes at once: the name
            // filter (a Live row, a flame bar, "Highlight every instance"
            // all set it) and the thread or scope selection. Two presses
            // for the two was a puzzle when the grey looked like one thing.
            self.search.clear();
            self.live_focus = None;
            self.clear_selection();
            self.rect_drag = None;
            self.clear_rect_result();
        }
        let (a, d, left, right, up, down, w, s) = ctx.input(|i| {
            // Ctrl+S, Ctrl+A, Cmd+W and the like are the browser's.
            let plain = !(i.modifiers.ctrl || i.modifiers.command);
            (
                plain && i.key_down(Key::A),
                plain && i.key_down(Key::D),
                i.key_down(Key::ArrowLeft),
                i.key_down(Key::ArrowRight),
                i.key_down(Key::ArrowUp),
                i.key_down(Key::ArrowDown),
                plain && i.key_down(Key::W),
                plain && i.key_down(Key::S),
            )
        });
        // Hold-to-pan from key-down state + dt, not OS key-repeat (~30 Hz).
        // A/D always pan time; arrows do too only with no selection (Qt).
        let arrows_pan = self.selected.is_none();
        if any_time_pan_held(a, d, left, right, arrows_pan) {
            self.follow = false;
            self.needs_repaint = true;
            let dir = held_time_pan_dir(a, d, left, right, arrows_pan);
            if dir != 0.0 {
                let (t0, t1) = pan_time(self.t0, self.t1, dir * pan_ratio_for_dt(dt));
                self.apply_pan_window(t0, t1);
            }
        }
        if self.selected.is_some()
            && ctx.input(|i| i.key_pressed(Key::ArrowLeft) || i.key_pressed(Key::ArrowRight))
        {
            let dir = if ctx.input(|i| i.key_pressed(Key::ArrowRight)) {
                1isize
            } else {
                -1
            };
            self.nudge_selection(dir);
        }
        // W / S: hold-to-zoom from key-down + dt, cursor-locked (ZoomTime).
        // +/- are not on this path (native Ctrl++ is vertical zoom).
        if w || s {
            self.follow = false;
            self.needs_repaint = true;
            let dir = held_time_zoom_dir(w, s);
            if dir != 0.0 {
                self.zoom_horizontally_by_scale(ctx, body, ruler, zoom_scale_for_dt(dt, dir));
            }
        }
        if arrows_pan {
            let mut vdir = 0.0;
            if up {
                vdir += 1.0;
            }
            if down {
                vdir -= 1.0;
            }
            if vdir != 0.0 {
                self.nudge_vscroll(vdir * vscroll_ratio_for_dt(dt), view_h);
                self.needs_repaint = true;
            }
        }
        if ctx.input(|i| i.key_pressed(Key::PageUp)) {
            self.nudge_vscroll(VSCROLL_PAGE, view_h);
        }
        if ctx.input(|i| i.key_pressed(Key::PageDown)) {
            self.nudge_vscroll(-VSCROLL_PAGE, view_h);
        }
    }

    fn zoom_horizontally_by_scale(&mut self, ctx: &Context, body: Rect, ruler: Rect, scale: f64) {
        let pos = ctx.pointer_latest_pos();
        let rect = if pos.map(|p| ruler.contains(p)).unwrap_or(false) {
            ruler
        } else {
            body
        };
        let pos = pos.unwrap_or(rect.center());
        let frac = ((pos.x - rect.left()) / rect.width().max(1.0)).clamp(0.0, 1.0) as f64;
        let (t0, t1) =
            zoom_time_by_scale_limited(self.t0, self.t1, scale, frac, self.zoom_max_ns());
        self.apply_zoom_window(t0, t1);
    }

    fn nudge_vscroll(&mut self, ratio: f32, view_h: f32) {
        self.vscroll.cancel();
        self.apply_lane_scroll(self.lane_scroll - ratio * view_h.max(1.0));
    }

    fn focus_log_time(&mut self, ns: u64) {
        // A click on a log line is the reader's move: a story that still
        // had the camera put the window back on the next frame.
        self.story.release_camera();
        let span = (self.t1 - self.t0).max(1.0);
        let mid = ns as f64;
        self.t0 = mid - span * 0.5;
        self.t1 = self.t0 + span;
        self.follow = false;
        self.user_set_view = true;
        self.log_ui.highlight_ns = Some(ns);
        self.needs_repaint = true;
    }

    /// The series of frames to show: the one already showing while the
    /// capture still has it, else the capture's main one.
    fn pick_frame_series(&mut self) -> Option<LaneKey> {
        let all = crate::frame_marks::series(&self.index, &self.intern, self.selected_pid);
        self.frame_series = self.frame_series.filter(|series| all.contains(series)).or_else(|| all.first().copied());
        self.frame_series
    }

    /// The strip of frame times under the ruler. It stands for the whole
    /// capture, as the slider at the bottom does, and does not follow the
    /// timeline's zoom. A click on a bar shows that frame in the timeline;
    /// the timeline's window is drawn on it, and is dragged, or resized by
    /// its handles, from there, and grown or shrunk by the wheel. A
    /// right-drag on it measures, as on the ruler above and the lanes below.
    /// Returns the strip's rectangle.
    fn paint_frame_strip(&mut self, ui: &mut Ui, series: LaneKey, header_w: f32) -> Rect {
        let (rect, _) =
            ui.allocate_exact_size(Vec2::new(ui.available_width(), crate::frame_marks::STRIP_H), Sense::hover());
        let head = rect.with_max_x(rect.left() + header_w);
        let strip = rect.with_min_x(rect.left() + header_w);
        ui.painter().rect_filled(head, 0.0, self.rail_color());
        ui.painter().line_segment([head.left_bottom(), head.right_bottom()], hairline());
        let Some(lane) = self.index.lane(series) else { return strip };
        note_ui_rect("frames", strip);
        note_ui_rect("frames:series", head);
        let cap = self.capture_slider_span();
        let name = crate::frame_marks::series_name(lane, &self.intern).to_string();
        let (bars, scale) = self.frame_strip.get(series, lane, cap.0, cap.1, strip.width());
        let strip_resp =
            ui.interact(strip, ui.id().with("perfr_frame_strip").with(self.gpu_slot), Sense::click_and_drag());
        let action = crate::frame_marks::paint_strip(
            ui,
            strip,
            &strip_resp,
            lane.events(),
            bars,
            scale,
            cap,
            (self.t0, self.t1),
            ZOOM_MIN_NS,
            &name,
            &mut self.frame_strip_grab,
        );

        // The rail's share of the strip says which series this is and what
        // a typical frame of it takes. With more than one series in the
        // capture, a click moves on to the next.
        let others = crate::frame_marks::series(&self.index, &self.intern, self.selected_pid);
        let title = if name == "frame" { "frames".to_string() } else { format!("frames: {name}") };
        let typical = format!(
            "{}  {}",
            crate::rect_select::fmt_dur(scale.median_ns),
            crate::frame_marks::fmt_fps(scale.median_ns)
        );
        let label = ui.interact(head, ui.id().with("perfr_frame_series").with(self.gpu_slot), Sense::click());
        let ink = if others.len() > 1 && label.hovered() { theme::TEXT() } else { theme::MUTED() };
        let right = head.right() - 10.0;
        let room = (head.width() - 20.0).max(0.0);
        let painter = ui.painter_at(head);
        let title = truncate_to_width(&title, room, 10.5);
        painter.text(
            Pos2::new(right, head.top() + 5.0),
            Align2::RIGHT_TOP,
            title,
            FontId::new(10.5, fonts::medium()),
            ink,
        );
        painter.text(
            Pos2::new(right, head.bottom() - 5.0),
            Align2::RIGHT_BOTTOM,
            typical,
            FontId::monospace(10.0),
            theme::MUTED(),
        );
        if others.len() > 1 {
            if label.clicked() {
                let at = others.iter().position(|other| *other == series).unwrap_or(0);
                self.frame_series = Some(others[(at + 1) % others.len()]);
                self.needs_repaint = true;
            }
            label.on_hover_text(format!("{} series of frames. Click: show the next", others.len()));
        } else {
            label.on_hover_text("Frame times over the whole capture; the median frame");
        }

        use crate::frame_marks::StripAction;
        match action {
            Some(StripAction::ShowFrame(frame)) => {
                let (t0, t1) = crate::frame_marks::frame_window(&frame);
                self.apply_zoom_window(t0, t1);
            }
            Some(StripAction::Pan(t0, t1)) => self.apply_pan_window(t0, t1),
            Some(StripAction::Resize(t0, t1)) => self.apply_zoom_window(t0, t1),
            None => {}
        }
        if action.is_some() || self.frame_strip_grab.is_some() {
            self.needs_repaint = true;
        }
        // The wheel over the strip grows and shrinks the timeline's window,
        // a step a notch as it does over the ruler, and a pinch does the
        // same. The time under the pointer stays where it is while the
        // pointer is on the window; off it, the window's nearer edge does.
        // That is the capture slider's rule, for the same reason: the strip
        // stands for the whole capture, and the pointer need not be on the
        // part of it the timeline is showing. Not during a drag of the
        // window, which is already saying where its edges go.
        if strip_resp.hovered() && self.frame_strip_grab.is_none() {
            let (scroll_y, zoom, pinch) =
                ui.ctx().input(|i| (i.raw_scroll_delta.y, i.zoom_delta(), i.multi_touch().is_some()));
            let step = time_zoom_step(scroll_y, zoom);
            if step != 0 {
                let anchor = strip_resp
                    .hover_pos()
                    .map(|p| (p.x - strip.left()) / strip.width().max(1.0))
                    .map(|at| capture_anchor_ratio(at, cap.0, cap.1, self.t0, self.t1))
                    .unwrap_or(0.5);
                let scale = if step > 0 { 1.0 + ZOOM_TIME_RATIO } else { 1.0 / (1.0 + ZOOM_TIME_RATIO) };
                let (t0, t1) = zoom_time_by_scale_limited(self.t0, self.t1, scale, anchor, self.zoom_max_ns());
                self.apply_zoom_window(t0, t1);
                self.needs_repaint = true;
                if pinch || scroll_y != 0.0 {
                    consume_scroll(&strip_resp.ctx);
                }
            }
        }
        // The timeline's own right-drag: measure, add to the selection with
        // Shift, zoom with Ctrl. In the timeline's scale, not the strip's.
        self.handle_measure(&strip_resp, strip, false, PointerButton::Secondary, false);
        strip
    }

    fn zoom_to_scope(&mut self, pick: ScopePick) {
        if pick.kind == kind::VALUE {
            return;
        }
        let start = pick.start_ns as f64;
        let end = start + pick.duration_ns.max(1) as f64;
        let (t0, t1) = zoom_scope_window(start, end);
        self.apply_zoom_window(t0, t1);
    }

    fn handle_pick(&mut self, response: &egui::Response, rect: Rect, t0: u64, t1: u64, width: f32) {
        if response.clicked_by(PointerButton::Secondary) {
            // A right click on a scope opens its menu; on anything else it
            // drops the measure and the sample selection, as it always has.
            // Picked at the pointer, not from `self.hover`: the button was
            // down between press and release, and egui hides the hover then.
            let pick = response
                .interact_pointer_pos()
                .and_then(|p| self.pick_at(p.x - rect.left(), p.y - rect.top(), t0, t1, width))
                .filter(|p| pick_selects_thread(*p));
            match (pick, response.interact_pointer_pos()) {
                (Some(pick), Some(pos)) => {
                    self.scope_menu = Some((pick, pos));
                    self.scope_menu_fresh = true;
                }
                _ => {
                    self.measure = None;
                    self.sample_sels.clear();
                    self.measure_dragging = false;
                }
            }
        }
        let Some(pos) = response.hover_pos() else {
            self.hover = None;
            self.hover_body_x = None;
            return;
        };
        let x = pos.x - rect.left();
        let y = pos.y - rect.top();
        self.hover_body_x = Some(x);
        self.hover = self.pick_at(x, y, t0, t1, width);
        if response.double_clicked() {
            // CaptureWindow::SelectTimer + TimeGraph::Zoom (1.1 × duration).
            if let Some(pick) = self.hover {
                self.selected = Some(pick);
                self.zoom_to_scope(pick);
            }
        } else if response.clicked() {
            match self.hover {
                // A click on nothing releases everything.
                None => self.clear_selection(),
                Some(pick) => {
                    self.selected = Some(pick);
                    // A thread scope selects its thread (through
                    // `selected`), so a header-selected thread steps aside.
                    // Anything else -- a scheduler slice, a thread state, a
                    // sample tick -- is inspected without moving the focus.
                    if pick_selects_thread(pick) {
                        self.selected_thread = None;
                    }
                    // A click on a sample tick puts its callstack on the
                    // clipboard, leaf first, one frame a line.
                    // A click on a scope points the log window at it. The
                    // window is not opened for it: whether it is on screen is
                    // the user's choice, and most captures have no log lines.
                    if pick.kind == kind::API_SCOPE || pick.kind == kind::API_TRACK {
                        self.log_ui.scope = Some(crate::logs::ScopeFocus {
                            pid: pick.pid,
                            tid: pick.tid,
                            name_id: pick.name_id,
                        });
                    }
                    if pick.kind == kind::SAMPLE {
                        let stack = sample_callstack(&self.index, &self.intern, pick);
                        if !stack.is_empty() {
                            response.ctx.copy_text(stack.join("\n"));
                            self.callstack_copied_at = self.now_s;
                        }
                    }
                }
            }
        }
    }

    /// Begin a Ctrl+left-drag marquee at the pointer. Called from the body
    /// dispatch the frame the drag starts, so it can pre-empt panning.
    fn begin_rect_select(&mut self, response: &egui::Response, body: Rect) {
        if let Some(p) = response.interact_pointer_pos() {
            let local = Pos2::new(p.x - body.left(), p.y - body.top());
            self.rect_drag = Some((local, local));
            self.clear_rect_result();
            self.follow = false;
        }
    }

    /// Continue the marquee and, on release, gather the scopes it covers and
    /// copy them -- with their stats -- to the clipboard. Begun in
    /// [`Self::begin_rect_select`]; this only runs while a marquee is live.
    fn handle_rect_select(&mut self, response: &egui::Response, body: Rect) {
        if response.dragged_by(PointerButton::Primary) {
            if let Some(p) = response.interact_pointer_pos() {
                if let Some((_, cur)) = self.rect_drag.as_mut() {
                    *cur = Pos2::new(p.x - body.left(), p.y - body.top());
                }
            }
        }
        if response.drag_stopped() {
            if let Some((a, b)) = self.rect_drag.take() {
                self.commit_rect_selection(a, b, body, &response.ctx.clone());
            }
        }
    }

    /// Forgets the committed rectangle, and with it the samples it selected.
    fn clear_rect_result(&mut self) {
        self.rect_result = None;
        self.sample_sels.retain(|m| !m.from_rect);
    }

    /// Makes the samples inside a rectangle the sampling report's selection:
    /// its time span on every thread whose track it crosses, the way a drag
    /// along one thread's sample bar selects that thread's. Returns how many
    /// samples and threads that is. A rectangle over no thread selects
    /// nothing, and the report stays over what it was.
    fn select_samples_in_rect(&mut self, t0_ns: u64, t1_ns: u64, y0: f32, y1: f32) -> (u64, usize) {
        let sels: Vec<TimeMeasure> = self
            .tracks
            .threads_in_band(y0, y1)
            .into_iter()
            .filter(|t| !is_self_pid(t.pid))
            .map(|t| TimeMeasure { start_ns: t0_ns, stop_ns: t1_ns, label_y: y0, sample_tid: Some(t.tid), from_rect: true })
            .collect();
        if sels.is_empty() || t0_ns == t1_ns {
            return (0, 0);
        }
        let ranges: Vec<(u64, u64, Option<u32>)> = sels.iter().map(|m| (m.start_ns, m.stop_ns, m.sample_tid)).collect();
        let samples = count_samples_in(&self.index, &ranges);
        self.measure = None;
        self.sample_sels = sels;
        (samples, ranges.len())
    }

    /// Gather the scopes the marquee covers from this frame's on-screen
    /// instances, summarise them, copy the text to the clipboard, and keep the
    /// rectangle drawn with its stats. `a`/`b` are body-local points; the
    /// horizontal extent is stored as a time span so the rectangle stays locked
    /// to the capture under a later pan or zoom. The samples inside it become
    /// the sampling report's selection.
    fn commit_rect_selection(&mut self, a: Pos2, b: Pos2, body: Rect, ctx: &egui::Context) {
        // Too small to be a drag: treat it as a click that clears the marquee.
        if (a.x - b.x).abs() < 3.0 && (a.y - b.y).abs() < 3.0 {
            self.clear_rect_result();
            return;
        }
        let t0 = self.t0.max(0.0) as u64;
        let picked = crate::rect_select::scopes_in_rect(
            &self.index,
            self.tracks.layout(),
            t0,
            (self.t1 as u64).max(t0 + 1),
            body.width().max(1.0),
            (a.x, a.y),
            (b.x, b.y),
            self.tracks.scale,
        );
        let report =
            crate::rect_select::report(&picked, &self.intern, |p, t| self.thread_display_name(p, t));
        let (stats, text) = (report.stats.clone(), report.text());
        if !text.is_empty() {
            ctx.copy_text(text.clone());
            self.rect_copied_at = self.now_s;
        }
        // Body-local x -> absolute -> capture time, so the band re-projects.
        let t0_ns = time_at_x(body.left() + a.x.min(b.x), body, self.t0, self.t1);
        let t1_ns = time_at_x(body.left() + a.x.max(b.x), body, self.t0, self.t1);
        // The Self pane's timeline is the viewer's own frames: no samples.
        let (samples, sampled_threads) = if self.in_self_pane {
            (0, 0)
        } else {
            self.select_samples_in_rect(t0_ns, t1_ns, a.y.min(b.y), a.y.max(b.y))
        };
        if stats.count > 0 {
            self.open_right_tab(ReportTab::Selection);
        } else if samples > 0 && !(self.report_open && self.report_tab.reads_samples()) {
            // Nothing for the Selection tab to list: show what was sampled.
            self.open_right_tab(ReportTab::Flat);
        }
        // Both timelines keep their own marquee (the Self pane draws on
        // swapped-in state); the Selection tab follows the newest one.
        self.rect_in_self_pane = self.in_self_pane;
        self.rect_result = Some(RectResult {
            t0_ns,
            t1_ns,
            y0: a.y.min(b.y),
            y1: a.y.max(b.y),
            stats,
            report_text: text,
            report,
            screen_text: (0, String::new()),
            samples,
            sampled_threads,
        });
    }

    /// Draw the in-progress or committed marquee and, once committed, its stats.
    /// `view_t0`/`view_t1` are the current view span, used to re-project a
    /// committed selection's time back onto the screen.
    fn paint_rect_select(&self, ui: &Ui, body: Rect, view_t0: f64, view_t1: f64) {
        let outline = |r: [f32; 4], fill_a: u8| -> Rect {
            let rect = Rect::from_min_max(
                Pos2::new(r[0], r[1]),
                Pos2::new(r[2], r[3]),
            )
            .intersect(body);
            ui.painter().rect(
                rect,
                2.0,
                Color32::from_rgba_unmultiplied(0x7A, 0xA4, 0xC2, fill_a),
                Stroke::new(1.0, theme::ACCENT()),
                StrokeKind::Inside,
            );
            rect
        };
        if let Some((a, b)) = self.rect_drag {
            // In progress: live screen coordinates.
            outline(
                [
                    body.left() + a.x.min(b.x),
                    body.top() + a.y.min(b.y),
                    body.left() + a.x.max(b.x),
                    body.top() + a.y.max(b.y),
                ],
                40,
            );
        } else if let Some(res) = &self.rect_result {
            // Committed: re-project the time span onto the current view; the
            // vertical extent tracks the lanes as they scroll.
            let x0 = x_at_time(res.t0_ns, body, view_t0, view_t1);
            let x1 = x_at_time(res.t1_ns, body, view_t0, view_t1);
            let rect = outline([x0, body.top() + res.y0, x1, body.top() + res.y1], 26);
            let mut line = crate::rect_select::badge(&res.stats, res.samples, res.sampled_threads, res.t1_ns.saturating_sub(res.t0_ns));
            if res.stats.count > 0 && self.now_s - self.rect_copied_at < 1.5 {
                line.push_str("  ·  copied ✓");
            }
            // A small badge at the rectangle's top-left, kept inside the body.
            let font = FontId::new(11.0, fonts::medium());
            let galley = ui.painter().layout_no_wrap(line, font, theme::TEXT());
            let pad = Vec2::new(6.0, 3.0);
            let size = galley.size() + pad * 2.0;
            let top_left = Pos2::new(
                rect.left().clamp(body.left(), (body.right() - size.x).max(body.left())),
                (rect.top() - size.y - 2.0).max(body.top() + 2.0),
            );
            let badge = Rect::from_min_size(top_left, size);
            ui.painter().rect(
                badge,
                3.0,
                theme::PANEL(),
                Stroke::new(1.0, theme::ACCENT()),
                StrokeKind::Inside,
            );
            ui.painter().galley(top_left + pad, galley, theme::TEXT());
        }
    }

    /// The time-measure dimension arrows, pinned just under the ruler so they
    /// stay visible however far the lanes are scrolled. `ruler` gives the
    /// x mapping and the fixed anchor; one arrow per process-wide selection
    /// (committed or in progress), the duration in the middle.
    fn paint_measure_arrows(&self, ui: &Ui, ruler: Rect, t0: f64, t1: f64) {
        if t1 <= t0 || !ruler.is_positive() {
            return;
        }
        let arrow_y = ruler.bottom() + 12.0;
        let painter = ui.painter();
        let stroke = Stroke::new(1.5, Color32::WHITE);
        let bands = self
            .sample_sels
            .iter()
            .copied()
            .chain(self.measure)
            .filter(|m| m.sample_tid.is_none() && m.start_ns != m.stop_ns);
        for m in bands {
            let lo = m.start_ns.min(m.stop_ns);
            let hi = m.start_ns.max(m.stop_ns);
            let x0 = x_at_time(lo, ruler, t0, t1);
            let x1 = x_at_time(hi, ruler, t0, t1);
            let text = display_time_ns(hi.saturating_sub(lo));
            let galley = painter.layout_no_wrap(text, FontId::new(12.0, fonts::medium()), Color32::WHITE);
            let sz = galley.size();
            let Some(line) = measure_line(x0, x1, sz.x, ruler.left(), ruler.right()) else {
                continue; // off-screen
            };
            let head = MEASURE_HEAD;
            let at = |x: f32| Pos2::new(x, arrow_y);
            // An arrowhead with its tip on the edge at `x`, opening towards `dir`.
            let arrowhead = |x: f32, dir: f32| {
                painter.line_segment([at(x), Pos2::new(x + dir * head, arrow_y - head)], stroke);
                painter.line_segment([at(x), Pos2::new(x + dir * head, arrow_y + head)], stroke);
            };
            // End caps at each edge, whichever way the arrows stand.
            for x in [x0, x1] {
                painter.line_segment(
                    [Pos2::new(x, arrow_y - head), Pos2::new(x, arrow_y + head)],
                    Stroke::new(1.0, Color32::WHITE),
                );
            }
            let text_left = match line {
                MeasureLine::Inside { text_left } => {
                    // The line, broken around the label, with the arrows
                    // inside the span pointing out at its edges.
                    painter.line_segment([at(x0), at((text_left - MEASURE_PAD).max(x0))], stroke);
                    painter.line_segment([at((text_left + sz.x + MEASURE_PAD).min(x1)), at(x1)], stroke);
                    arrowhead(x0, 1.0);
                    arrowhead(x1, -1.0);
                    text_left
                }
                MeasureLine::Outside { text_left } => {
                    // The span is narrower than its own label: the arrows
                    // stand outside it and point in at its edges, and the
                    // label goes beside them, as on a drawing.
                    painter.line_segment([at(x0 - MEASURE_TAIL), at(x1 + MEASURE_TAIL)], stroke);
                    arrowhead(x0, -1.0);
                    arrowhead(x1, 1.0);
                    text_left
                }
            };
            painter.galley(Pos2::new(text_left, arrow_y - sz.y * 0.5), galley, Color32::WHITE);
        }
    }

    /// Selection by drag. `button` is Secondary for the classic right-drag
    /// measure anywhere, Primary when a left drag began on a sample bar.
    /// `per_thread` scopes the selection to the track under the pointer: a
    /// left drag on one thread's sample bar does, a right drag (all threads)
    /// does not.
    fn handle_measure(
        &mut self,
        response: &egui::Response,
        rect: Rect,
        label_here: bool,
        button: PointerButton,
        per_thread: bool,
    ) {
        if !rect.is_positive() {
            return;
        }
        if response.drag_started_by(button) && self.report_splitter_grab.is_none() {
            if let Some(p) = response.interact_pointer_pos() {
                let mods = response.ctx.input(|i| i.modifiers);
                // Shift adds to the selection; Ctrl is the zoom gesture and
                // leaves the selection be. A plain drag starts a fresh one.
                if !(mods.shift || mods.ctrl || mods.command) {
                    self.sample_sels.clear();
                }
                let t = time_at_x(p.x, rect, self.t0, self.t1);
                // The button, not the location, decides the scope. A left
                // drag on a sample bar (`per_thread`) selects that one
                // thread's samples, drawn on its bar; a right drag anywhere
                // -- ruler, bar or empty space -- selects every thread's, the
                // process-wide measure. C++ perfr's per-thread SelectCallstacks
                // is the left-on-bar gesture; the ruler is process-wide.
                let sample_tid = if per_thread && label_here {
                    let y = p.y - rect.top();
                    self.sample_lane_at_y(y).or_else(|| self.thread_at_y(y))
                } else {
                    None
                };
                self.measure = Some(TimeMeasure {
                    start_ns: t,
                    stop_ns: t,
                    label_y: p.y,
                    sample_tid,
                    from_rect: false,
                });
                self.measure_dragging = true;
                self.follow = false;
            }
        }
        if self.measure_dragging && response.dragged_by(button) {
            if let Some(p) = response.interact_pointer_pos() {
                if let Some(m) = &mut self.measure {
                    m.stop_ns = time_at_x(p.x, rect, self.t0, self.t1);
                    if label_here {
                        m.label_y = p.y;
                    }
                }
                self.follow = false;
            }
        }
        if self.measure_dragging && response.drag_stopped() {
            self.measure_dragging = false;
            let ctrl = response
                .ctx
                .input(|i| i.modifiers.ctrl || i.modifiers.command);
            if let Some(m) = self.measure {
                if m.start_ns == m.stop_ns {
                    self.measure = None;
                } else if ctrl {
                    let a = m.start_ns.min(m.stop_ns) as f64;
                    let b = m.start_ns.max(m.stop_ns) as f64;
                    self.apply_zoom_window(a, b.max(a + 1.0));
                    self.measure = None;
                } else {
                    // Commit the drag into the selection set. A plain drag
                    // already cleared the set at drag-start, so it replaces;
                    // a shift drag left it, so it adds.
                    self.sample_sels.push(m);
                    self.measure = None;
                }
            }
        }
        // The right click itself is handled in `handle_pick`, which can pick
        // at the pointer: while a button is down egui reports no hover, so
        // the pick under the release is not `self.hover`.
    }

    /// A shade for the sample bar's background, a touch off the canvas so
    /// the bar reads as its own strip (C++ perfr gives it a lighter row).
    /// Nudged toward mid-grey, which lifts a dark canvas and settles a light
    /// one, so it works in both themes.
    fn sample_bar_color(&self) -> Color32 {
        let c = self.canvas_color();
        let light = perfr_live_event::theme::active().light;
        let mix = |v: u8| -> u8 {
            let target = if light { 0u8 } else { 255u8 };
            ((v as f32) * 0.88 + (target as f32) * 0.12) as u8
        };
        Color32::from_rgb(mix(c.r()), mix(c.g()), mix(c.b()))
    }

    /// Fills each thread's sample lane with `sample_bar_color`, a strip behind
    /// the white sample ticks. Drawn before the timeline callback so the ticks
    /// sit on top.
    /// The frame bands behind the tracks `pass` draws: each process that
    /// marks frames has its own, behind its rows and no others, over the
    /// rows' own ground, which the headers of the same pass painted, and
    /// under what is drawn on it.
    ///
    /// A lifted track is a pass of its own. Its ground is painted last, over
    /// the tracks at rest and over their bands, so bands painted once for
    /// every row left the track that was being moved without any.
    fn paint_frame_bands(&self, ui: &Ui, body: Rect, showing: Option<LaneKey>, pass: HeaderPass) {
        if showing.is_none() {
            return;
        }
        let lifted = self.tracks.dragging_track();
        let all = crate::frame_marks::series(&self.index, &self.intern, self.selected_pid);
        for series in crate::frame_marks::band_series(&all, showing) {
            let Some(lane) = self.index.lane(series) else { continue };
            let rows = self
                .tracks
                .rows()
                .iter()
                .filter(|row| pass.draws(lifted.is_some_and(|key| TrackStrip::row_on_track(row.id, key))));
            let mut spans = crate::frame_marks::process_spans(rows, series.pid);
            let label = if pass == HeaderPass::Dragged {
                // The lifted ground is drawn a little off the row.
                for span in &mut spans {
                    span.0 += LIFT_NUDGE.y;
                    span.1 += LIFT_NUDGE.y;
                }
                "frames:bands:lifted"
            } else {
                "frames:bands"
            };
            if let (Some(first), Some(last)) = (spans.first(), spans.last()) {
                note_ui_rect_fmt(
                    format_args!("{label}:{}", series.pid),
                    Rect::from_min_max(
                        Pos2::new(body.left(), body.top() + first.0),
                        Pos2::new(body.right(), body.top() + last.1),
                    ),
                );
            }
            crate::frame_marks::paint_bands(
                ui,
                body,
                self.t0,
                self.t1,
                lane,
                &spans,
                perfr_live_event::theme::active().light,
            );
        }
    }

    /// The sample bars of the tracks `pass` draws, for the reason the frame
    /// bands go by pass: a lifted track's ground would cover its bar.
    fn paint_sample_bars(&self, ui: &Ui, body: Rect, y_cull: Option<YCull>, pass: HeaderPass) {
        let scale = self.tracks.scale.max(0.01);
        let color = self.sample_bar_color();
        let painter = ui.painter_at(body);
        let lifted = self.tracks.dragging_track();
        for (k, y) in self.tracks.layout() {
            if k.kind != kind::SAMPLE || !pass.draws(lifted.is_some_and(|key| key.owns_lane(*k))) {
                continue;
            }
            let h = lane_height(*k) * scale;
            if y_cull.is_some_and(|c| !c.hits(*y, h)) {
                continue;
            }
            let top = body.top() + *y;
            let bar = Rect::from_min_max(Pos2::new(body.left(), top), Pos2::new(body.right(), top + h));
            painter.rect_filled(bar, 0.0, color);
            note_ui_rect(&format!("sample_bar:{}:{}", k.pid, k.tid), bar);
        }
    }

    /// The on-screen top and bottom of `tid`'s sample lane, for confining a
    /// per-thread selection to the bar it was dragged on (C++ perfr draws the
    /// selection right on the thread's sample bar).
    fn sample_bar_screen_band(&self, body: Rect, tid: u32) -> Option<(f32, f32)> {
        let scale = self.tracks.scale.max(0.01);
        self.tracks.layout().iter().find_map(|(k, y)| {
            (k.kind == kind::SAMPLE && k.tid == tid).then(|| {
                let top = body.top() + *y;
                (top, top + lane_height(*k) * scale)
            })
        })
    }

    /// Whether a selection is drawn on the sample bar of a track that is
    /// not being moved: the bar `sample_bar_screen_band` finds for it.
    fn on_a_bar_at_rest(&self, m: &TimeMeasure) -> bool {
        let Some(tid) = m.sample_tid else {
            return false;
        };
        let lifted = self.tracks.dragging_track();
        self.tracks
            .layout()
            .iter()
            .find(|(k, _)| k.kind == kind::SAMPLE && k.tid == tid)
            .is_some_and(|(k, _)| !lifted.is_some_and(|key| key.owns_lane(*k)))
    }

    /// What the lanes of `layout` draw over their scopes: the curve of a
    /// graph and the ticks of a thread's log lines.
    fn paint_lane_marks(&self, ui: &Ui, body: Rect, t0: u64, t1: u64, layout: &[(LaneKey, f32)], y_cull: YCull) {
        paint_value_graphs(
            ui,
            body,
            t0,
            t1,
            layout,
            &self.index,
            &self.intern,
            self.tracks.scale,
            Some(y_cull),
            self.hover_body_x,
            self.live_edge_ns,
        );
        crate::logs::paint_ticks(ui, body, t0, t1, &self.index, layout, self.tracks.scale, Some(y_cull));
    }

    /// The tid of the sample bar at body-local `y`, if that is what is there.
    ///
    /// Deliberately only SAMPLE lanes: dragging over a thread's flame graph or
    /// its state bar is not the same gesture as dragging over its sample bar,
    /// and quietly scoping the report from either would make the selection
    /// mean different things in places that look alike.
    fn sample_lane_at_y(&self, y: f32) -> Option<u32> {
        let scale = self.tracks.scale.max(0.01);
        self.tracks.layout().iter().find_map(|(key, lane_y)| {
            if key.kind != kind::SAMPLE {
                return None;
            }
            let h = lane_height(*key) * scale;
            (y >= *lane_y && y < *lane_y + h).then_some(key.tid)
        })
    }

    fn pick_at(&self, x: f32, y: f32, t0: u64, t1: u64, width: f32) -> Option<ScopePick> {
        if let Some(v) = pick_value_at(
            &self.index,
            self.tracks.layout(),
            t0,
            t1,
            width,
            x,
            y,
            self.tracks.scale,
        ) {
            return Some(v);
        }
        if self.last_lod == perfr_live_render::TimelineLod::Instanced
            && !self.last_instances.is_empty()
        {
            return pick_instance_at(&self.last_instances, x + self.listing_pan_pts, y)
                .map(|i| ScopePick::from_instance(&self.last_instances[i]));
        }
        // The live layout, not `last_layout`: that one is only refreshed by
        // the instanced path, so at the column level it still described the
        // rows as they were the last time the view was zoomed in. After a
        // collapse or a scroll the thread rows had moved and every click on
        // a scope band picked nothing; the scheduler, at the top and
        // unmoved, still worked, which hid it.
        pick_column_event(
            &self.index,
            self.tracks.layout(),
            t0,
            t1,
            width,
            x,
            y,
            self.tracks.scale,
        )
        .map(ScopePick::from_event)
        .filter(|p| p.kind != kind::VALUE)
    }

    /// The committed selections plus any in-progress drag, as report windows.
    /// Empty means the whole capture.
    fn sample_ranges(&self) -> Vec<(u64, u64, Option<u32>)> {
        self.sample_sels
            .iter()
            .copied()
            .chain(self.measure)
            .filter(|m| m.start_ns != m.stop_ns)
            .map(|m| {
                (
                    m.start_ns.min(m.stop_ns),
                    m.start_ns.max(m.stop_ns),
                    m.sample_tid,
                )
            })
            .collect()
    }

    /// Asks the service for a report whenever the selection changes. An
    /// unchanged selection is not refetched, so dragging the view around does
    /// not hammer the endpoint.
    fn refresh_sampling_report(&mut self, now: f64) {
        let ranges = self.sample_ranges();
        if ranges == self.sampling_ranges {
            return;
        }
        // Mid-drag the selection changes every frame, and each change was a
        // full report and tree round trip -- the service scanned the capture
        // and the viewer parsed megabytes of JSON, per frame. Hold requests
        // to a few a second while the button is down; the release always
        // sends the final selection at once.
        if self.measure_dragging && now - self.last_report_request_s < REPORT_DRAG_THROTTLE_S {
            return;
        }
        if !ranges.is_empty() {
            self.scope_report = None;
            if !self.report_open { self.open_right_tab(ReportTab::Flat); }
        }
        self.sampling_ranges = ranges;
        self.local_sample_count = count_samples_in(&self.index, &self.sampling_ranges);
        self.request_reports();
    }

    /// Asks for the flat report and the tree over the current scope.
    ///
    /// The ranges are the timeline selection; an empty set means the whole
    /// capture, the aggregate view perfr shows the moment recording stops --
    /// before you have selected anything, the answer you want is about
    /// everything you just recorded.
    fn request_reports(&mut self) {
        self.last_report_request_s = self.now_s;
        #[cfg(test)]
        {
            self.report_requests += 1;
        }
        if self.capture_is_local() {
            self.compute_local_reports();
            return;
        }
        if let Some((name_id, _)) = &self.scope_report {
            let id = *name_id;
            self.net.get_sampling_report_scope(id);
            self.net.get_sampling_tree_scope(id, self.report_tab.mode());
            return;
        }
        self.net.get_sampling_report(&self.sampling_ranges);
        self.net
            .get_sampling_tree(&self.sampling_ranges, self.report_tab.mode());
    }

    /// With no service, the report the service would have sent, from the
    /// sampled frames the index holds.
    fn compute_local_reports(&mut self) {
        let (ranges, scope): (Vec<(u64, u64, Option<u32>)>, String) = match &self.scope_report {
            Some((id, name)) => (crate::local_report::scope_ranges(&self.index, *id), name.clone()),
            None => (self.sampling_ranges.clone(), String::new()),
        };
        self.sampling = Some(crate::local_report::flat_report(&self.index, &self.intern, &ranges, &scope));
        let tree = crate::local_report::call_tree(&self.index, &self.intern, &ranges, self.report_tab.mode());
        self.tree_expanded = expandable_paths_over(&tree.roots, self.tree_expand_threshold);
        self.tree = Some(Arc::new(tree));
        self.needs_repaint = true;
        self.settle_frames = self.settle_frames.max(3);
    }

    /// The whole-capture aggregate, shown when a capture stops.
    fn show_whole_capture_report(&mut self) {
        self.sample_sels.clear();
        self.measure = None;
        self.sampling_ranges.clear();
        self.tree_expanded.clear();
        self.request_reports();
    }

    /// The viewer's own frame timing, in a pane of its own. Independent of the
    /// capture: it draws whatever the last instrumented frame produced, whether
    /// or not a capture is loaded.
    fn self_pane(&mut self, ctx: &Context, dt: f32, dev: &DevFrame) {
        if !self.self_pane_open {
            return;
        }
        egui::TopBottomPanel::bottom("perfr_self_profile")
            .resizable(true)
            .default_height(460.0)
            .min_height(220.0)
            .frame(
                Frame::new()
                    .fill(SELF_PANE_RAIL)
                    .inner_margin(Margin::symmetric(12, 6))
                    .stroke(Stroke::NONE),
            )
            .show(ctx, |ui| {
                self.self_profile.draw_header(ui, &mut self.self_tl.follow);
                if self.self_tl.index.event_count() == 0 {
                    ui.label(
                        RichText::new("waiting for the first instrumented frame…")
                            .color(theme::MUTED())
                            .size(11.0),
                    );
                    return;
                }
                // The same timeline as the capture, on the pane's own state
                // and GPU slot, with its own canvas so it reads as another
                // surface. Swap in, draw, swap out.
                let mut tl = std::mem::replace(&mut self.self_tl, TimelineState::fresh());
                self.swap_timeline_state(&mut tl);
                self.in_self_pane = true;
                self.gpu_slot = 1;
                self.canvas_override = Some((SELF_PANE_CANVAS, SELF_PANE_RAIL));
                // The main follow tick ran on the capture's state; the pane
                // follows its own live edge.
                self.tick_follow(dt, false);
                {
                    let _self_tl = dev.scope(TID_UI, NAME_SELF_TIMELINE);
                    self.timeline(ui, dt, dev);
                }
                self.canvas_override = None;
                self.gpu_slot = 0;
                self.swap_timeline_state(&mut tl);
                self.in_self_pane = false;
                self.self_tl = tl;
            });
    }

    /// The committed marquee's report, in the shared right pane.
    fn rect_summary_rows(&mut self, ui: &mut Ui) {
        // Drawn outside the Self pane's swap, so its marquee is in `self_tl`.
        let from_self = self.rect_in_self_pane && self.self_pane_open && self.self_tl.rect_result.is_some();
        let slot = if from_self { &mut self.self_tl.rect_result } else { &mut self.rect_result };
        let listed = |r: &RectResult| r.stats.count > 0 && !r.report_text.is_empty();
        let Some(res) = slot.as_mut().filter(|r| listed(r) || r.samples > 0) else {
            ui.label("Ctrl-drag over scopes to select a rectangle, in the capture or the Self pane.");
            return;
        };
        let has_scopes = listed(res);
        if has_scopes {
            // Written again only when the pane's width in characters changes.
            let char_w = ui.fonts(|f| f.glyph_width(&FontId::monospace(11.0), '0')).max(1.0);
            let name_cols = res.report.name_cols((ui.available_width() / char_w).floor() as usize);
            if res.screen_text.0 != name_cols || res.screen_text.1.is_empty() {
                res.screen_text = (name_cols, res.report.screen_text(name_cols));
            }
        }
        let (report_text, screen_text, one_line) =
            (res.report_text.clone(), res.screen_text.1.clone(), res.stats.one_line());
        let sampled = (res.samples > 0).then(|| crate::rect_select::samples_line(res.samples, res.sampled_threads));
        let copied_at = if from_self { self.self_tl.rect_copied_at } else { self.rect_copied_at };
        ui.horizontal(|ui| {
            let clear = ui.small_button("Clear").on_hover_text("Clear the selection");
            note_ui_rect("selection:clear", clear.rect);
            if clear.clicked() {
                if from_self { self.self_tl.rect_result = None } else { self.clear_rect_result() }
            }
            if !has_scopes {
                return;
            }
            let flashing = self.now_s - copied_at < 1.5;
            let copy = ui.small_button(if flashing { "Copied" } else { "Copy" })
                .on_hover_text("Copy this report to the clipboard");
            note_ui_rect("selection:copy", copy.rect);
            if copy.clicked() {
                ui.ctx().copy_text(report_text.clone());
                if from_self { self.self_tl.rect_copied_at = self.now_s } else { self.rect_copied_at = self.now_s }
            }
        });
        if from_self {
            ui.label(RichText::new("In the Self pane: the viewer's own frames").color(theme::ACCENT()).size(11.0));
        }
        // The sampling tabs are over the rectangle too: say so, one click away.
        if let Some(line) = sampled {
            ui.horizontal(|ui| {
                ui.label(RichText::new(line).color(theme::MUTED()).size(11.0));
                let open = ui.small_button("Sampling report").on_hover_text("What was sampled inside the rectangle");
                note_ui_rect("selection:sampling", open.rect);
                if open.clicked() {
                    self.open_right_tab(ReportTab::Flat);
                }
            });
        }
        if !has_scopes {
            ui.label(RichText::new("No scopes in the rectangle.").color(theme::MUTED()).size(11.0));
            return;
        }
        ui.label(RichText::new(one_line).color(theme::MUTED()).size(11.0));
        ui.add_space(6.0);
        // The parent scrolls both ways to preserve the report's columns.
        ui.add(egui::Label::new(RichText::new(screen_text)
            .font(FontId::monospace(11.0)).color(theme::TEXT()))
            .wrap_mode(egui::TextWrapMode::Extend));
    }

    /// The sampling report for the current selection: self and inclusive
    /// percentages per function, hottest first, the pair perfr shows.
    fn sampling_panel(&mut self, ctx: &Context) {
        if !self.report_open || self.report_collapsed {
            self.report_reveal_start = None;
        }
        if !self.report_open { return; }
        let report = self.sampling.clone();
        // A vertical panel to the right of the capture, where C++ perfr docks
        // its sampling report: the timeline keeps its full height, and the
        // report reads top to bottom beside it instead of eating rows off
        // the bottom of the track list.
        if self.report_collapsed {
            self.paint_report_edge_tab(ctx, EdgeTab::PanelHidden);
            return;
        }
        // No minimum: the splitter goes all the way to the right and the
        // panel collapses (a tab on the edge brings it back), the way it
        // already went all the way to the left and hid the timeline.
        // A share of the screen, so a laptop keeps most of its width for the
        // timeline and a wide monitor gets the report's columns in view.
        let screen_w = ctx.screen_rect().width();
        let default_w = (screen_w * SAMPLING_PANEL_SHARE).clamp(320.0, SAMPLING_PANEL_DEFAULT_W);
        if let Some(w) = self.report_w_override.take() {
            self.report_w_user = Some(w);
        }
        let width = self.report_w_user.unwrap_or(default_w).clamp(0.0, screen_w);
        // Not egui's resizable panel: its grab zone straddles the edge and
        // fought the timeline's scrollbar for the hover. The handle below is
        // the viewer's own, inside the panel's margin.
        // `exact_width` pins the panel to `width`; a `min_width(0.0)` after
        // it used to widen the allowed range back down to zero, and the
        // panel then kept whatever width egui remembered whenever the
        // splitter asked for a wider one -- narrowing worked, widening
        // never did.
        // Lay out the report once at its target width. Reveal a clipped
        // portion so tabs and columns never wrap through intermediate sizes.
        let mut visible = width;
        if let Some(start) = self.report_reveal_start {
            let t = ((self.now_s - start) / 0.18).clamp(0.0, 1.0) as f32;
            if t < 1.0 && !ctx.input(|i| i.pointer.any_pressed()) {
                visible = width * (1.0 - (1.0 - t).powi(3));
                ctx.request_repaint();
                if visible < 25.0 { return; }
            } else {
                self.report_reveal_start = None;
            }
        }
        let panel = egui::SidePanel::right("perfr_sampling_report")
            .resizable(false)
            .exact_width(visible);
        let inner = panel
            .frame(
                Frame::new()
                    .fill(theme::PANEL())
                    .inner_margin(Margin::symmetric(12, 8))
                    .stroke(Stroke::NONE),
            )
            .show(ctx, |ui| {
                let content = ui.max_rect().with_max_x(ui.max_rect().right() + width - visible);
                let mut child = ui.new_child(egui::UiBuilder::new().max_rect(content));
                let ui = &mut child;
                // Grid stripes match the manually painted Flat, Functions and Code rows.
                ui.visuals_mut().faint_bg_color = theme::REPORT_ROW_ALT();
                let tab_samples = match self.report_tab {
                    ReportTab::Flat => report.as_ref().map(|r| r.samples),
                    _ => self.tree.as_ref().map(|tree| tree.samples),
                };
                let title = match self.report_tab {
                    ReportTab::Inspector => "Inspector".into(),
                    ReportTab::Selection => "Rectangle selection".into(),
                    ReportTab::Compare => "Compare captures".into(),
                    ReportTab::Live => self.live_title(),
                    ReportTab::Modules => "Modules".into(),
                    ReportTab::Functions => "Functions".into(),
                    ReportTab::Code => "Code".into(),
                    _ => "Sampling report".into(),
                };
                ui.horizontal(|ui| {
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let close = icon_pill(ui, "×", "Close report (R)");
                        note_ui_rect("Close report", close.rect);
                        if close.clicked() { self.toggle_report(); }
                        // Copy the report: the drag-selected rows, or all of them.
                        // Ctrl+C does the same; this is the discoverable handle.
                        let ready = !self.report_tab.reads_samples() || tab_samples.is_some_and(|n| n > 0);
                        if ready && self.report_tab_is_table() && !self.report_view.is_empty() {
                            let n = self.report_view.copy_count(&self.report_selection);
                            let label = if self.report_selection.is_empty() { "Copy".to_string() } else { format!("Copy {n}") };
                            let resp = ui.button(label).on_hover_text("Copy the selected rows, or all — also Ctrl+C");
                            note_ui_rect("report:copy", resp.rect);
                            if resp.clicked() {
                                let ctx = ui.ctx().clone();
                                self.copy_report(&ctx);
                            }
                        }
                        ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                            ui.add(egui::Label::new(RichText::new(title).family(fonts::medium())
                                .size(15.0).color(theme::TEXT())).truncate());
                        });
                    });
                });
                if self.report_tab.reads_samples() || self.report_tab == ReportTab::Live {
                    let desc = if self.report_tab == ReportTab::Live {
                        describe_selection(&self.sampling_ranges)
                    } else {
                        let selection = self.describe_selection_named();
                        match report.as_ref().map(|r| r.samples).or_else(|| self.tree.as_ref().map(|t| t.samples)) {
                            Some(count) => format!("{} samples  ·  {selection}", fmt_int(count)),
                            None if self.local_sample_count > 0 => format!("{} samples selected", fmt_int(self.local_sample_count)),
                            None => selection,
                        }
                    };
                    ui.add(egui::Label::new(RichText::new(desc).size(12.0).color(theme::ACCENT())).truncate());
                }
                ui.add_space(5.0);
                ui.vertical(|ui| {
                    const TABS: [ReportTab; 11] = [
                        ReportTab::Live,
                        ReportTab::Flat,
                        ReportTab::Flame,
                        ReportTab::TopDown,
                        ReportTab::BottomUp,
                        ReportTab::Modules,
                        ReportTab::Functions,
                        ReportTab::Code,
                        ReportTab::Inspector,
                        ReportTab::Selection,
                        ReportTab::Compare,
                    ];
                    let tabs: Vec<ReportTab> = TABS
                        .iter()
                        .copied()
                        .filter(|t| self.has_service() || !t.needs_service())
                        .collect();
                    if let Some(tab) = report_tabs(ui, &tabs, self.report_tab) {
                        if self.report_tab != tab {
                            let was_tree_mode = self.report_tab.mode();
                            self.report_tab = tab;
                            // Switching between top-down and bottom-up needs a
                            // different tree; switching to or from Flat does not.
                            if !matches!(tab, ReportTab::Inspector | ReportTab::Selection | ReportTab::Compare)
                                && (tab.mode() != was_tree_mode || self.tree.is_none()) {
                                self.tree_expanded.clear();
                                if self.capture_is_local() {
                                    self.compute_local_reports();
                                } else {
                                    match &self.scope_report {
                                        Some((id, _)) => self.net.get_sampling_tree_scope(*id, tab.mode()),
                                        None => self.net.get_sampling_tree(&self.sampling_ranges, tab.mode()),
                                    }
                                }
                            }
                            if tab == ReportTab::Modules {
                                if let Some(pid) = self.selected_pid {
                                    self.net.get_modules(pid);
                                }
                            }
                        }
                    }
                });
                if self.report_tab.reads_samples() && tab_samples.is_none() && self.has_service() && !self.capture_is_local() {
                    ui.add_space(16.0);
                    if self.last_report_request_s > 0.0 && self.now_s - self.last_report_request_s < 3.0 {
                        ui.label("Preparing sampling report…");
                        ui.ctx().request_repaint_after(std::time::Duration::from_secs(3));
                    } else if ui.button("Request sampling report").clicked() {
                        self.request_reports();
                    }
                    return;
                }
                if self.report_tab.reads_samples() && tab_samples == Some(0) {
                    ui.add_space(16.0);
                    let whole = self.sampling_ranges.is_empty() && self.scope_report.is_none();
                    let message = if whole { "No CPU samples in this capture" } else { "No CPU samples in this selection" };
                    ui.label(RichText::new(message).family(fonts::medium()).size(13.0).color(theme::TEXT()));
                    if !whole && ui.button("Show whole capture").clicked() {
                        self.scope_report = None;
                        self.show_whole_capture_report();
                    }
                    if ui.button("View live statistics").clicked() {
                        self.report_tab = ReportTab::Live;
                    }
                    return;
                }
                if !matches!(self.report_tab, ReportTab::Inspector | ReportTab::Selection) {
                    // The filter on a line of its own, the panel's full
                    // width. On these tabs it is the control used most, and
                    // squeezed in after the tab strip at 150 px it read as an
                    // afterthought and was the first thing to be pushed off
                    // the row when the panel narrowed.
                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        let clear_w = if self.report_filter.is_empty() { 0.0 } else { 32.0 + ui.spacing().item_spacing.x };
                        let hint = if self.report_tab == ReportTab::Modules { "Filter modules" } else { "Filter functions" };
                        let filter = ui.add(
                            egui::TextEdit::singleline(&mut self.report_filter)
                                .id_salt("perfr_report_filter")
                                .desired_width((ui.available_width() - clear_w).max(80.0))
                                .hint_text(hint)
                                .font(FontId::monospace(12.0))
                                .margin(egui::Margin::symmetric(8, 5))
                                .background_color(theme::INPUT()),
                        );
                        note_ui_rect("report_filter", filter.rect);
                        // Escape makes the box surrender focus in the same frame, so
                        // the key is seen on the frame focus is lost.
                        if (filter.has_focus() || filter.lost_focus()) && ui.input(|i| i.key_pressed(Key::Escape)) {
                            self.report_filter.clear();
                        }
                        if !self.report_filter.is_empty() && icon_pill(ui, "×", "Clear the filter").clicked() {
                            self.report_filter.clear();
                        }
                    });
                    // Expand/collapse all, as the native tree's context menu
                    // offers. Only on the two tree tabs, on a row of their
                    // own under the filter, so the rows above never shift.
                    if matches!(self.report_tab, ReportTab::TopDown | ReportTab::BottomUp) {
                        ui.add_space(2.0);
                        ui.horizontal(|ui| {
                            if pill(ui, "Expand all", false)
                                .on_hover_text("Expand every node of this tree")
                                .clicked()
                            {
                                self.tree_expand_threshold = 0.0;
                                self.expand_all_tree_nodes();
                            }
                            if pill(ui, "Collapse all", false)
                                .on_hover_text("Collapse every node back to its roots")
                                .clicked()
                            {
                                self.tree_expand_threshold = 100.0;
                                self.tree_expanded.clear();
                            }
                            // The expansion slider of C++ perfr's call tree: how
                            // large a node's share of the samples must be for it
                            // to arrive open. Left, everything; right, only the
                            // hottest path.
                            ui.add_space(8.0);
                            let mut threshold = self.tree_expand_threshold;
                            // The slider first and the text after it, at a fixed
                            // width: with the text before the slider, "open all"
                            // and "open > 12%" were different widths, the slider
                            // moved under a still pointer, the value followed, the
                            // text changed back -- a flicker on every press.
                            let slider = ui
                                .scope(|ui| {
                                    // The knob is the rail's height / 2.5, and the
                                    // rail is the taller of the Body text and the
                                    // interact height: three quarters of both.
                                    let style = ui.style_mut();
                                    style.spacing.interact_size.y = 13.5;
                                    style.spacing.slider_width = 84.0;
                                    if let Some(body) = style.text_styles.get_mut(&egui::TextStyle::Body) {
                                        body.size = 10.0;
                                    }
                                    ui.add(egui::Slider::new(&mut threshold, 0.0..=100.0).show_value(false).step_by(1.0))
                                })
                                .inner;
                            note_ui_rect("tree_expand_slider", slider.rect);
                            if slider.changed() && (threshold - self.tree_expand_threshold).abs() >= 0.5 {
                                self.tree_expand_threshold = threshold;
                                if let Some(tree) = &self.tree {
                                    self.tree_expanded = expandable_paths_over(&tree.roots, threshold);
                                }
                            }
                            ui.add_sized(
                                Vec2::new(78.0, ui.spacing().interact_size.y),
                                egui::Label::new(
                                    RichText::new(if self.tree_expand_threshold <= 0.0 {
                                        "open all".to_string()
                                    } else {
                                        format!("open > {:.0}%", self.tree_expand_threshold)
                                    })
                                    .color(theme::MUTED())
                                    .size(self.ui_tweaks.report_font - 0.5),
                                ),
                            );
                        });
                    }
                    ui.add_space(2.0);
                }
                if matches!(self.report_tab, ReportTab::Inspector | ReportTab::Selection) {
                    egui::ScrollArea::both().auto_shrink([false, false]).show(ui, |ui| {
                        if self.report_tab == ReportTab::Inspector { self.chrome(ui); }
                        else { self.rect_summary_rows(ui); }
                    });
                    return;
                }
                if self.report_tab == ReportTab::Compare {
                    self.compare_panel(ui);
                    return;
                }
                if self.report_tab == ReportTab::Code && self.has_service() {
                    self.code_toolbar(ui);
                }
                // The Live tab owns its own layout: the histogram is pinned to
                // the bottom of the view, the table scrolls above it, so
                // clicking a row never reflows the table (C++ perfr's layout).
                if self.report_tab == ReportTab::Live {
                    self.live_rows(ui);
                } else {
                    // Both axes: a call tree or a long function name is wider
                    // than the panel, and the rows are the thing to scroll, not
                    // the panel to widen.
                    egui::ScrollArea::both()
                        .auto_shrink([false, false])
                        .scroll_source(egui::scroll_area::ScrollSource { drag: false, ..Default::default() })
                        .show(ui, |ui| {
                            match self.report_tab {
                                ReportTab::Flat => self.flat_report_rows(ui, report.as_ref()),
                                ReportTab::TopDown | ReportTab::BottomUp => self.call_tree_rows(ui),
                                ReportTab::Modules => self.module_rows(ui),
                                ReportTab::Live | ReportTab::Inspector | ReportTab::Selection | ReportTab::Compare => {}
                                ReportTab::Flame => self.flame_rows(ui),
                                ReportTab::Functions | ReportTab::Code if !self.has_service() => {}
                                ReportTab::Functions => self.function_rows(ui),
                                ReportTab::Code => self.code_rows(ui),
                            }
                        });
                }
                // Ctrl+C copies the report table (the row renderers above just
                // recorded it). The Code tab has its own selectable text, so
                // egui's own copy handles it; the other tabs are not row
                // tables. A copy event is consumed either way.
                if self.report_tab_is_table() {
                    // A browser fires a `copy` event on Ctrl/Cmd+C, which egui
                    // delivers as `Event::Copy`; also accept the key directly so
                    // a synthetic keypress works and nothing is missed. Not when
                    // a text field (the filter box) has focus -- its own copy
                    // wins there.
                    let focused = ui.memory(|m| m.focused().is_some());
                    let wants_copy = ui.input(|i| {
                        i.events.iter().any(|e| matches!(e, egui::Event::Copy))
                            || (!focused && i.modifiers.command && i.key_pressed(egui::Key::C))
                    });
                    if wants_copy {
                        let ctx = ui.ctx().clone();
                        self.copy_report(&ctx);
                    }
                }
            });
        if self.report_reveal_start.is_some() {
            // A narrow intermediate frame must never trigger edge collapse.
            return;
        }
        self.paint_report_splitter(ctx, inner.response.rect, screen_w);
        self.after_report_panel(ctx, inner.response.rect);
    }

    /// The handle between the timeline and the report, on the panel's left
    /// edge, read straight from the pointer like the lane scrollbar: a
    /// press that lands on it starts the drag, and while the button is
    /// held the panel's edge follows the pointer. No egui widget, so
    /// nothing else can claim the press -- the widget version lost it more
    /// often than it kept it.
    fn paint_report_splitter(&mut self, ctx: &Context, panel: Rect, screen_w: f32) {
        // A few points either side of the edge: the line is drawn at the
        // panel's edge and a hand lands on both sides of it. The timeline's
        // own drags (pan, selection, the lane scrollbar) stand down while a
        // splitter drag is on, so the overlap costs nothing.
        let handle = Rect::from_min_max(
            Pos2::new(panel.left() - 4.0, panel.top()),
            Pos2::new(panel.left() + 10.0, panel.bottom()),
        );
        let (down, origin, pos) = ctx.input(|i| (i.pointer.primary_down(), i.pointer.press_origin(), i.pointer.latest_pos()));
        // Read while the button is held, not only on the frame it went
        // down: the press origin stays put for the whole hold, so a press
        // frame that ran before this code saw it (the web runner runs a
        // frame from inside the pointerdown handler) still starts the drag.
        if down
            && self.report_splitter_grab.is_none()
            && origin.is_some_and(|p| handle.contains(p) && nothing_floats_over(ctx, p))
        {
            self.report_splitter_grab = origin.map(|p| p.x - panel.left());
        }
        if !down {
            self.report_splitter_grab = None;
        }
        let dragging = self.report_splitter_grab.is_some();
        if let (Some(grab), Some(p)) = (self.report_splitter_grab, pos) {
            // The panel's right edge is the screen's: its width is what is
            // left of the screen right of the pointer, less the grab offset.
            let right = ctx.screen_rect().right();
            let next = (right - (p.x - grab)).clamp(0.0, screen_w);
            if (next - panel.width()).abs() >= 0.5 {
                self.report_w_user = Some(next);
                self.needs_repaint = true;
            }
        }
        // Not through a window or a menu over the edge: a press there does
        // not start the drag, so the edge does not light up for it either.
        let hovering = pos.is_some_and(|p| handle.contains(p) && nothing_floats_over(ctx, p));
        if hovering || dragging {
            ctx.set_cursor_icon(egui::CursorIcon::ResizeHorizontal);
        }
        let active = hovering || dragging;
        // Over the two panels it sits between and under everything that
        // floats: on a layer of the windows' order the line was drawn after
        // them, down the middle of any window over the panel's edge.
        let painter = ctx.layer_painter(egui::LayerId::new(egui::Order::Background, egui::Id::new("perfr_report_splitter")));
        let x = panel.left() + 1.0;
        painter.line_segment(
            [Pos2::new(x, handle.top()), Pos2::new(x, handle.bottom())],
            Stroke::new(if active { 2.0 } else { 1.0 }, if active { theme::ACCENT() } else { theme::HAIR() }),
        );
        note_ui_rect("report_splitter", handle);
    }

    /// Notices the splitter at either edge. Under `REPORT_COLLAPSE_W` the
    /// panel is hidden and an edge tab shows; with less than that left for
    /// the timeline, a tab on the panel's left edge offers the timeline
    /// back. Either way the layout is one click from recovered.
    fn after_report_panel(&mut self, ctx: &Context, rect: Rect) {
        let w = rect.width();
        self.report_w_last = w;
        // The screen edge is read before the input lock: egui's context is
        // one lock, and taking it again inside the closure is a deadlock
        // that WASM (which cannot park a thread) turns into a panic.
        // Only on release: while the button is held the panel sits at its
        // minimum and a pointer that comes back left widens it again. A
        // collapse mid-drag left the panel gone and the drag with it, and
        // the edge tab was the only way back.
        let down = ctx.input(|i| i.pointer.primary_down());
        if w <= REPORT_COLLAPSE_W && !down && self.report_splitter_grab.is_none() {
            self.report_collapsed = true;
            self.needs_repaint = true;
            return;
        }
        if ctx.available_rect().width() < REPORT_COLLAPSE_W {
            self.paint_report_edge_tab(ctx, EdgeTab::TimelineHidden(rect.left()));
        }
    }

    /// A slim tab on a screen edge: a chevron pointing the way the panel
    /// will move, and a click that restores the default split.
    fn paint_report_edge_tab(&mut self, ctx: &Context, tab: EdgeTab) {
        let screen = ctx.screen_rect();
        let (x, points_left, id, hint) = match tab {
            EdgeTab::PanelHidden => (screen.right() - EDGE_TAB_W, true, "perfr_report_tab_right", "Show the report panel"),
            EdgeTab::TimelineHidden(left) => (left, false, "perfr_report_tab_left", "Show the timeline"),
        };
        let y = screen.center().y - EDGE_TAB_H / 2.0;
        egui::Area::new(egui::Id::new(id))
            .order(egui::Order::Foreground)
            .fixed_pos(Pos2::new(x, y))
            .interactable(true)
            .show(ctx, |ui| {
                let (r, resp) = ui.allocate_exact_size(Vec2::new(EDGE_TAB_W, EDGE_TAB_H), Sense::click());
                let painter = ui.painter();
                let fill = if resp.hovered() { theme::ACCENT() } else { theme::INPUT() };
                painter.rect_filled(r, 4.0, fill);
                painter.rect_stroke(r, 4.0, Stroke::new(1.0, theme::ACCENT()), StrokeKind::Inside);
                let c = Pos2::new(r.center().x, r.top() + 14.0);
                let dir = if points_left { -1.0 } else { 1.0 };
                painter.add(Shape::convex_polygon(
                    vec![
                        Pos2::new(c.x - 3.0 * dir, c.y - 5.0),
                        Pos2::new(c.x + 3.0 * dir, c.y),
                        Pos2::new(c.x - 3.0 * dir, c.y + 5.0),
                    ],
                    if resp.hovered() { theme::PANEL() } else { theme::TEXT() },
                    Stroke::NONE,
                ));
                let label = if points_left { "report" } else { "timeline" };
                let galley = painter.layout_no_wrap(
                    label.to_string(),
                    FontId::new(10.5, fonts::medium()),
                    if resp.hovered() { theme::PANEL() } else { theme::TEXT() },
                );
                // Rotated a quarter turn counter-clockwise: the text reads
                // bottom to top along the tab.
                let pos = Pos2::new(r.center().x - galley.size().y / 2.0, r.bottom() - 8.0);
                painter.add(egui::epaint::TextShape::new(pos, galley, theme::TEXT()).with_angle(-std::f32::consts::FRAC_PI_2));
                if resp.on_hover_text(hint).clicked() {
                    self.report_collapsed = false;
                    self.report_w_override = Some(SAMPLING_PANEL_DEFAULT_W);
                    self.needs_repaint = true;
                }
            });
    }

    fn flat_report_rows(&mut self, ui: &mut Ui, report: Option<&crate::net::SamplingReport>) {
        let Some(report) = report else { return };
        if report.samples == 0 {
            ui.label(RichText::new("No samples here.").color(theme::MUTED()).size(self.ui_tweaks.report_font));
            return;
        }
        self.hooked_hint(ui);
        // The line is there with or without a selection, as on the tree
        // tabs. Appearing with the first selected row, it pushed every row
        // down a line under the pointer in the middle of the drag: the range
        // under the pointer changed, could empty the selection, the line
        // went again, and a drag over five rows ended with one selected.
        ui.horizontal(|ui| {
            ui.set_min_height(22.0);
            if self.report_selection.is_empty() {
                ui.label(RichText::new("Drag rows to select functions").color(theme::MUTED()).size(self.ui_tweaks.report_font));
            } else {
                self.selection_hook_controls(ui);
            }
        });
        let filter = self.report_filter.trim().to_lowercase();
        let mut rows: Vec<&crate::net::SamplingRow> = report
            .rows
            .iter()
            .filter(|row| filter.is_empty() || contains_ci(&row.name, &filter) || contains_ci(&row.module, &filter))
            .collect();
        // Sorted by the column whose header was clicked; the service's own
        // order (self, descending) until then. Hooked first is how you see
        // every instrumented function at once, as C++ perfr's report sorts.
        let hooked_ids: HashSet<u64> = self.selected_hooks.iter().map(|h| h.function_id).collect();
        let (sort_col, sort_desc) = self.flat_sort;
        rows.sort_by(|a, b| {
            let ord = match sort_col {
                0 => hooked_ids
                    .contains(&a.function_id)
                    .cmp(&hooked_ids.contains(&b.function_id))
                    .then(a.self_count.cmp(&b.self_count)),
                1 => a.self_count.cmp(&b.self_count),
                2 => a.inclusive_count.cmp(&b.inclusive_count),
                3 => cmp_ci(&a.name, &b.name),
                _ => cmp_ci(&a.module, &b.module).then(a.name.cmp(&b.name)),
            };
            if sort_desc { ord.reverse() } else { ord }
        });
        if !filter.is_empty() {
            ui.label(
                RichText::new(format!("{} of {} functions match", rows.len(), report.rows.len()))
                    .color(theme::MUTED())
                    .size(self.ui_tweaks.report_font - 0.5),
            );
        }
        // Record the rows for Ctrl+C / Copy, in this on-screen order.
        {
            let mut view = crate::report_copy::ReportView::new(
                &["self%", "incl%", "function", "module"], &[true, true, false, false]);
            for r in &rows {
                view.push(r.function_id, vec![
                    crate::report_copy::pct(r.self_percent),
                    crate::report_copy::pct(r.inclusive_percent),
                    r.name.clone(),
                    r.module.clone(),
                ]);
            }
            self.set_report_view(view);
        }
        // Laid out by hand, like the Functions view: only the rows inside
        // the clip rect become widgets. The egui grid of 200 rows cost
        // 0.8 ms every frame, forty percent of an idle frame, and a report
        // has more rows than that on any real capture.
        let font = self.ui_tweaks.report_font;
        let bar_w = self.ui_tweaks.report_bar_w;
        let col_gap = self.ui_tweaks.report_col_gap;
        let row_h = font + self.ui_tweaks.report_row_gap + 6.0;
        let avail_w = ui.available_width().max(300.0);
        let hook_w = if self.has_service() { 52.0 } else { 0.0 };
        let module_w = if report.rows.iter().any(|row| !row.module.is_empty()) {
            (avail_w * 0.2).clamp(84.0, 150.0)
        } else { 0.0 };
        let widths = [hook_w, bar_w, bar_w, 0.0, module_w];
        let gaps = 2 + usize::from(hook_w > 0.0) + usize::from(module_w > 0.0);
        let name_w = (avail_w - hook_w - 2.0 * bar_w - module_w - gaps as f32 * col_gap).max(120.0);
        let all_selected_hooked = self.selection_all_hooked();
        let mut actions: Vec<(HookAction, u64, String, String)> = Vec::new();
        let mut sort_click: Option<u8> = None;
        let flat_sort = self.flat_sort;
        ui.horizontal(|ui| {
            // Match the manually positioned row columns: add_space supplies the gap.
            ui.spacing_mut().item_spacing.x = 0.0;
            for (i, (h, w)) in [
                (if self.has_service() { "hooked" } else { "" }, widths[0]),
                ("self", widths[1]),
                ("incl", widths[2]),
                ("function", name_w),
                ("module", widths[4]),
            ]
            .iter()
            .enumerate()
            {
                if *w == 0.0 { continue; }
                let (r, resp) = ui.allocate_exact_size(Vec2::new(*w, row_h), Sense::click());
                let active = flat_sort.0 == i as u8;
                let text_w = ui
                    .painter()
                    .text(
                        r.left_center(),
                        Align2::LEFT_CENTER,
                        *h,
                        FontId::new(font - 0.5, FontFamily::Proportional),
                        if active { theme::ACCENT() } else { theme::TEXT() },
                    )
                    .width();
                if active {
                    paint_sort_arrow(ui, Pos2::new(r.left() + text_w + 8.0, r.center().y), flat_sort.1);
                }
                note_ui_rect(&format!("sort:{h}"), r);
                if resp.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
                    sort_click = Some(i as u8);
                }
                if i < 3 || (i == 3 && module_w > 0.0) { ui.add_space(col_gap); }
            }
        });
        let clip = ui.clip_rect();
        let top = ui.cursor().top();
        let pitch = RowPitch::new(ui, row_h);
        let (first, last) = pitch.in_view(clip, top, rows.len());
        // Left-drag over the rows selects a range for a batch hook toggle.
        let ordered_ids: Vec<u64> = rows.iter().map(|r| r.function_id).collect();
        let rows_rect = Rect::from_min_size(
            Pos2::new(ui.cursor().left(), top),
            Vec2::new(avail_w, rows.len() as f32 * pitch.pitch),
        );
        self.handle_row_drag_select(ui, rows_rect, top, pitch.pitch, &ordered_ids);
        pitch.skip(ui, avail_w, first);
        for (n, row) in rows[first..last].iter().enumerate() {
            let hooked = hooked_ids.contains(&row.function_id) && row.function_id != 0;
            let selected = self.report_selection.contains(&row.function_id) && row.function_id != 0;
            let (row_rect, _) = ui.allocate_exact_size(Vec2::new(avail_w, row_h), Sense::hover());
            if ui.rect_contains_pointer(row_rect) {
                ui.painter().rect_filled(row_rect, 2.0, theme::REPORT_ROW_HOVER());
            } else if (first + n) % 2 == 1 {
                ui.painter().rect_filled(row_rect, 0.0, theme::REPORT_ROW_ALT());
            }
            if selected {
                ui.painter().rect_filled(row_rect, 0.0, Color32::from_rgba_unmultiplied(0x7A, 0xA4, 0xC2, 48));
            }
            let mut x = row_rect.left();
            // hooked: a painted box, like the Functions view; rows with no
            // function id (no file offset) show none.
            let check_rect = Rect::from_min_size(Pos2::new(x, row_rect.top()), Vec2::new(widths[0], row_h));
            if self.has_service() && row.function_id != 0 {
                let check = ui.interact(check_rect, ui.id().with(("rephook", first + n)), Sense::click());
                paint_hook_box(ui, check_rect, hooked);
                if check.clicked() {
                    actions.push((
                        if hooked { HookAction::Unhook } else { HookAction::Hook },
                        row.function_id,
                        row.name.clone(),
                        row.module.clone(),
                    ));
                }
            }
            if hook_w > 0.0 {
                note_ui_rect(&format!("hook:{}", row.name), check_rect);
                x += hook_w + col_gap;
            }
            // self and inclusive, as bars with the number on them
            for (pct, strong, w) in [(row.self_percent, true, widths[1]), (row.inclusive_percent, false, widths[2])] {
                let bar = Rect::from_min_size(Pos2::new(x, row_rect.center().y - 7.0), Vec2::new(w, 14.0));
                paint_percent_bar(ui, bar, pct as f64, strong);
                x += w + col_gap;
            }
            // function
            let name_rect = Rect::from_min_size(Pos2::new(x, row_rect.top()), Vec2::new(name_w, row_h));
            let label = ui.interact(name_rect, ui.id().with(("repname", first + n)), Sense::click());
            // A function that is not native code has a small tag after its
            // name, and the name leaves it room.
            let tag = language_tag(&row.language);
            let tag_w = tag.map_or(0.0, |_| LANGUAGE_TAG_W);
            let shown = truncate_to_width(&row.name, name_w - 4.0 - tag_w, font);
            // An elided name reads whole on hover.
            let label = if shown != row.name { label.on_hover_text(&row.name) } else { label };
            let name_end = ui
                .painter()
                .text(
                    name_rect.left_center(),
                    Align2::LEFT_CENTER,
                    shown,
                    FontId::new(font, FontFamily::Proportional),
                    if hooked { theme::ACCENT() } else { theme::TEXT() },
                )
                .right();
            if let Some((tag, what)) = tag {
                let tag_rect = Rect::from_min_size(Pos2::new(name_end + 5.0, row_rect.top()), Vec2::new(LANGUAGE_TAG_W - 5.0, row_h));
                ui.painter().text(
                    tag_rect.left_center(),
                    Align2::LEFT_CENTER,
                    tag,
                    FontId::new(font - LANGUAGE_TAG_SMALLER, FontFamily::Proportional),
                    LANGUAGE_TAG_COLOR,
                );
                ui.interact(tag_rect, ui.id().with(("replang", first + n)), Sense::hover()).on_hover_text(what);
                note_ui_rect(&format!("language:{}", row.name), tag_rect);
            }
            note_ui_rect(&format!("report:{}", row.name), name_rect);
            if let Some(action) = hook_menu(
                self.has_service(),
                &label, row.function_id,
                if selected { all_selected_hooked } else { hooked },
                if selected { self.report_selection.len() } else { 1 },
            ) {
                actions.push((action, row.function_id, row.name.clone(), row.module.clone()));
            }
            x += name_w + col_gap;
            if module_w == 0.0 { continue; }
            let module_rect = Rect::from_min_size(Pos2::new(x, row_rect.top()), Vec2::new(module_w, row_h));
            ui.interact(module_rect, ui.id().with(("repmodule", first + n)), Sense::hover())
                .on_hover_text(&row.module);
            ui.painter().text(
                module_rect.left_center(),
                Align2::LEFT_CENTER,
                truncate_to_width(&row.module, widths[4] - 4.0, font - 0.5),
                FontId::new(font - 0.5, FontFamily::Proportional),
                theme::MUTED(),
            );
        }
        pitch.skip(ui, avail_w, rows.len() - last);
        for (action, id, name, module) in actions {
            self.apply_row_hook_action(action, id, &name, &module);
        }
        if let Some(col) = sort_click {
            // Numbers and the hooked tick read best largest first, names
            // alphabetically; a second click on the same header flips it.
            toggle_sort(&mut self.flat_sort, col, col <= 2);
            self.needs_repaint = true;
        }
    }

    /// The Code tab: a toolbar (how it reads, what is open, the examples)
    /// and the rows, laid out by hand and only for the rows in view, with
    /// a gutter of line numbers or addresses. C++ perfr's `Viewer`, minus
    /// the sample heatmap for now.
    fn code_toolbar(&mut self, ui: &mut Ui) {
        use crate::code::CodeMode;
        let font = self.ui_tweaks.report_font;
        let mut load_example: Option<u8> = None;
        ui.horizontal(|ui| {
            let modes = [CodeMode::Source, CodeMode::Disassembly, CodeMode::Both];
            let labels: Vec<&str> = modes.iter().map(|m| m.label()).collect();
            let current = modes.iter().position(|m| *m == self.code_mode).unwrap_or(2);
            if let Some(i) = segmented(ui, &labels, current) {
                self.code_mode = modes[i];
            }
            ui.add_space(8.0);
            let examples = pill(ui, "Examples", false).on_hover_text("Code to look at with nothing captured");
            egui::Popup::menu(&examples).show(|ui| {
                let rust = ui.button("Rust: uprobes.rs (this repository)");
                note_ui_rect("code:example:rust", rust.rect);
                if rust.clicked() {
                    load_example = Some(0);
                    ui.close();
                }
                let cpp = ui.button("C++: UprobesUnwindingVisitor.cpp (this repository)");
                note_ui_rect("code:example:cpp", cpp.rect);
                if cpp.clicked() {
                    load_example = Some(1);
                    ui.close();
                }
                let asm = ui.button("Disassembly: a function of the running perfr, with its source");
                note_ui_rect("code:example:asm", asm.rect);
                if asm.clicked() {
                    load_example = Some(2);
                    ui.close();
                }
            });
            ui.add_space(8.0);
            // Copy the whole listing as plain text. Individual lines and
            // ranges are selectable in the view (drag, then Ctrl+C); this is
            // the "all of it" shortcut, and the reliable path on a headless
            // browser where a synthetic drag-select is awkward.
            let has_code = self.code_doc.is_some() || self.code_disasm.is_some();
            let copy = pill(ui, "Copy", false).on_hover_text("Copy the whole listing to the clipboard");
            note_ui_rect("code:copy", copy.rect);
            if copy.clicked() && has_code {
                let rows = crate::code::build_rows(self.code_mode, self.code_doc.as_ref(), self.code_disasm.as_ref());
                let text = crate::code::rows_to_text(&rows, self.code_doc.as_ref(), self.code_disasm.as_ref());
                self.code_copied_chars = text.chars().count();
                ui.ctx().copy_text(text);
            }
            ui.add_space(8.0);
            let what = match (&self.code_disasm, &self.code_doc) {
                (Some(d), _) => format!("{}  {}  {} instructions", d.function.name, d.function.module, d.lines.len()),
                (None, Some(doc)) => format!("{}  {}  {} lines", doc.name(), doc.lang.label(), doc.lines.len()),
                (None, None) => "Right-click a function in a report for its disassembly, or open an example.".to_string(),
            };
            ui.label(RichText::new(what).font(FontId::monospace(font - 0.5)).color(theme::MUTED()));
            if self.code_loading {
                ui.label(RichText::new("loading…").font(FontId::monospace(font - 0.5)).color(theme::ACCENT()));
            }
        });
        match load_example {
            Some(0) => {
                let doc = crate::code::CodeDoc::new(crate::code::EXAMPLE_RUST_PATH, crate::code::EXAMPLE_RUST);
                self.code_scroll_to = Some(doc.first_body_line());
                self.code_doc = Some(doc);
                self.code_disasm = None;
                self.code_mode = CodeMode::Source;
                self.code_error.clear();
            }
            Some(1) => {
                let doc = crate::code::CodeDoc::new(crate::code::EXAMPLE_CPP_PATH, crate::code::EXAMPLE_CPP);
                self.code_scroll_to = Some(doc.first_body_line());
                self.code_doc = Some(doc);
                self.code_disasm = None;
                self.code_mode = CodeMode::Source;
                self.code_error.clear();
            }
            Some(2) => {
                self.net.get_example_disassembly();
                self.code_loading = true;
                self.code_error.clear();
            }
            _ => {}
        }
        if !self.code_error.is_empty() {
            ui.label(RichText::new(&self.code_error).font(FontId::monospace(font - 0.5)).color(Color32::from_rgb(0xE5, 0x73, 0x73)));
        }
        if let Some(d) = &self.code_disasm {
            let src = match &self.code_doc {
                Some(doc) if d.files.contains(&doc.path) => doc.name().to_string(),
                _ if d.files.is_empty() => "no line table in the module: disassembly only".to_string(),
                _ => "source not loaded".to_string(),
            };
            ui.label(
                RichText::new(format!("{}  {:#x}  {} bytes  {}{}", d.arch, d.function.address, d.function.size, src, if d.truncated { "  (cut)" } else { "" }))
                    .font(FontId::monospace(font - 1.0))
                    .color(theme::MUTED()),
            );
        }
    }

    fn code_rows(&mut self, ui: &mut Ui) {
        use crate::code::{token_color, CodeMode, CodeRow, Language, TokenKind};
        let font = self.ui_tweaks.report_font;
        // Rows, rebuilt when what they are built from changes.
        let key = (
            self.code_mode as u8,
            self.code_doc.as_ref().map(|d| d.lines.len() ^ (d.path.len() << 20)).unwrap_or(0),
            self.code_disasm.as_ref().map(|d| d.function.address ^ (d.lines.len() as u64) << 40).unwrap_or(0),
        );
        if key != self.code_rows_key {
            self.code_rows = crate::code::build_rows(self.code_mode, self.code_doc.as_ref(), self.code_disasm.as_ref());
            self.code_rows_key = key;
        }
        if self.code_rows.is_empty() {
            return;
        }
        let mono = FontId::monospace(font);
        let row_h = font + 5.0;
        let gutter_w = 64.0;
        let avail_w = ui.available_width().max(300.0);
        let clip = ui.clip_rect();
        let top = ui.cursor().top();
        let pitch = RowPitch::new(ui, row_h);
        if let Some(row) = self.code_scroll_to.take() {
            let y = top + row as f32 * pitch.pitch;
            ui.scroll_to_rect(Rect::from_min_size(Pos2::new(clip.left(), y), Vec2::new(1.0, row_h)), Some(egui::Align::TOP));
        }
        let (first, last) = pitch.in_view(clip, top, self.code_rows.len());
        pitch.skip(ui, avail_w, first);
        let pointer = ui.ctx().pointer_hover_pos();
        // The widest line in view sets the horizontal extent, so the scroll
        // area can scroll sideways to the end of a long line.
        let mut widest = avail_w;
        for i in first..last {
            let (rect, _) = ui.allocate_exact_size(Vec2::new(avail_w, row_h), Sense::hover());
            // An owned handle so the row's background and gutter can be painted
            // before the selectable text label is placed on top.
            let painter = ui.painter().clone();
            let hovered = pointer.is_some_and(|p| rect.contains(p));
            let row = &self.code_rows[i];
            let is_annotation = matches!(row, CodeRow::Source { .. }) && self.code_mode == CodeMode::Both;
            if is_annotation {
                painter.rect_filled(rect, 0.0, Color32::from_rgb(0x2C, 0x2F, 0x33));
            } else if hovered {
                painter.rect_filled(rect, 0.0, theme::REPORT_ROW_HOVER());
            } else if i % 2 == 1 {
                painter.rect_filled(rect, 0.0, theme::REPORT_ROW_ALT());
            }
            let text_x = rect.left() + gutter_w + 8.0;
            // The code text of the row as a coloured job, or None when the
            // document it indexes is gone. Placed as a selectable label after the
            // gutter, so a drag selects across rows and Ctrl+C (or the Copy
            // button) yields the text -- see `code::rows_to_text`.
            let job: Option<egui::text::LayoutJob> = match row {
                CodeRow::Source { line } => self.code_doc.as_ref().map(|doc| {
                    painter.text(
                        Pos2::new(rect.left() + gutter_w - 4.0, rect.center().y),
                        Align2::RIGHT_CENTER,
                        (line + 1).to_string(),
                        FontId::monospace(font - 1.0),
                        theme::MUTED(),
                    );
                    let text = &doc.lines[*line];
                    let mut job = egui::text::LayoutJob::default();
                    for s in doc.spans(*line) {
                        job.append(&text[s.start..s.end], 0.0, egui::TextFormat { font_id: mono.clone(), color: token_color(s.kind), ..Default::default() });
                    }
                    job
                }),
                CodeRow::Asm { index } => self.code_disasm.as_ref().map(|d| {
                    let ins = &d.lines[*index];
                    painter.text(
                        Pos2::new(rect.left() + gutter_w - 4.0, rect.center().y),
                        Align2::RIGHT_CENTER,
                        format!("{:x}", ins.address),
                        FontId::monospace(font - 1.0),
                        token_color(TokenKind::Address),
                    );
                    let mut job = egui::text::LayoutJob::default();
                    // The bytes, dim, then the instruction, then the call
                    // target as a comment.
                    let bytes = format!("{:<24}", ins.bytes);
                    job.append(&bytes, 0.0, egui::TextFormat { font_id: FontId::monospace(font - 1.5), color: Color32::from_rgb(0x5A, 0x60, 0x66), ..Default::default() });
                    let (spans, _) = crate::code::lex_line(Language::Asm, &ins.text, Default::default());
                    for s in spans {
                        job.append(&ins.text[s.start..s.end], 0.0, egui::TextFormat { font_id: mono.clone(), color: token_color(s.kind), ..Default::default() });
                    }
                    if !ins.target.is_empty() {
                        job.append(&format!("   ; {}", ins.target), 0.0, egui::TextFormat { font_id: mono.clone(), color: token_color(TokenKind::Comment), ..Default::default() });
                    }
                    if self.code_mode == CodeMode::Both {
                        if let Some(tail) = crate::code::other_file_tail(ins, self.code_doc.as_ref()) {
                            job.append(&format!("   {tail}"), 0.0, egui::TextFormat { font_id: FontId::monospace(font - 1.5), color: Color32::from_rgb(0x5A, 0x60, 0x66), ..Default::default() });
                        }
                    }
                    job
                }),
            };
            if let Some(job) = job {
                // Measure for the horizontal extent, then place the same text
                // as a selectable label filling the row height at text_x.
                let width = ui.fonts(|f| f.layout_job(job.clone())).size().x;
                widest = widest.max(gutter_w + 8.0 + width + 16.0);
                let text_rect = Rect::from_min_size(Pos2::new(text_x, rect.top()), Vec2::new(width.max(1.0), rect.height()));
                ui.put(
                    text_rect,
                    egui::Label::new(job)
                        .selectable(true)
                        .halign(egui::Align::Min)
                        .wrap_mode(egui::TextWrapMode::Extend),
                );
            }
        }
        pitch.skip(ui, avail_w, self.code_rows.len() - last);
        if widest > avail_w {
            // Claim the width so ScrollArea::both offers the sideways scroll.
            ui.allocate_exact_size(Vec2::new(widest, 0.0), Sense::hover());
        }
    }

    fn is_hooked(&self, function_id: u64) -> bool {
        function_id != 0 && self.selected_hooks.iter().any(|h| h.function_id == function_id)
    }

    /// Hooks or unhooks one function picked from a report row. The hook
    /// list is the capture row's: the pill appears there, and the next
    /// Record arms it, the way C++ perfr's "Hook" in the sampling report
    /// works.
    fn apply_hook_action(&mut self, action: HookAction, function_id: u64, name: &str, module: &str) {
        if !self.host.service() {
            return;
        }
        match action {
            HookAction::Hook => {
                if !self.is_hooked(function_id) {
                    self.selected_hooks.push(FunctionHit {
                        function_id,
                        name: name.to_string(),
                        module: module.to_string(),
                        size: 0,
                        safety: String::new(),
                        safety_reason: String::new(),
                    });
                }
            }
            HookAction::Unhook => self.selected_hooks.retain(|h| h.function_id != function_id),
            HookAction::Disassemble => {
                if let Some(pid) = self.selected_pid.filter(|p| *p > 0) {
                    self.net.get_disassembly(pid, function_id);
                    self.code_loading = true;
                    self.code_error.clear();
                    self.report_tab = ReportTab::Code;
                }
            }
        }
        self.needs_repaint = true;
    }

    fn scope_function(&self, pid: u32, name: &str) -> Option<FunctionHit> {
        if self.selected_pid != Some(pid) { return None; }
        let loaded = if self.functions_pid == Some(pid) { self.functions.as_slice() } else { &[] };
        unique_named_function(name, loaded.iter().chain(self.selected_hooks.iter()))
    }

    /// Row hook actions operate on the selection when the clicked row is
    /// selected. Disassembly always belongs to the clicked function alone.
    fn apply_row_hook_action(&mut self, action: HookAction, id: u64, name: &str, module: &str) {
        if !self.host.service() {
            return;
        }
        for target in row_hook_targets(action, id, &self.report_selection) {
            let (target_name, target_module) = if target == id {
                (name.to_string(), module.to_string())
            } else {
                self.hook_metadata(target)
            };
            self.apply_hook_action(action, target, &target_name, &target_module);
        }
    }

    fn hook_metadata(&self, id: u64) -> (String, String) {
        self.functions.iter().find(|f| f.function_id == id)
            .map(|f| (f.name.clone(), f.module.clone()))
            .or_else(|| self.sampling.as_ref()?.rows.iter().find(|r| r.function_id == id)
                .map(|r| (r.name.clone(), r.module.clone())))
            .or_else(|| {
                let mut stack: Vec<_> = self.tree.as_ref()?.roots.iter().collect();
                while let Some(node) = stack.pop() {
                    if node.function_id == id { return Some((node.name.clone(), node.module.clone())); }
                    stack.extend(&node.children);
                }
                None
            })
            .unwrap_or_default()
    }

    /// Left-drag over a report's rows to select a contiguous range (shift adds
    /// to the prior selection). `ordered_ids[k]` is the function id of the
    /// k-th displayed row (0 for a row with none, e.g. a thread node, which is
    /// not selectable). Registered over the whole rows rect before the per-row
    /// widgets, so a click still reaches a row's checkbox and only a click on
    /// empty space clears the selection.
    fn handle_row_drag_select(&mut self, ui: &Ui, rows_rect: Rect, top: f32, row_h: f32, ordered_ids: &[u64]) {
        if ordered_ids.is_empty() || row_h <= 0.0 {
            return;
        }
        let resp = ui.interact(rows_rect, ui.id().with("perfr_report_row_select"), Sense::click_and_drag());
        self.row_drag_from_response(&resp, top, row_h, ordered_ids);
    }

    /// The drag-select logic given an already-registered interaction. Split out
    /// so a grid-laid report (the call trees) can register the interaction over
    /// its area before drawing -- so per-row checkboxes still take clicks --
    /// and feed it here with the row geometry recorded while drawing.
    fn row_drag_from_response(&mut self, resp: &egui::Response, top: f32, row_h: f32, ordered_ids: &[u64]) {
        if ordered_ids.is_empty() || row_h <= 0.0 {
            return;
        }
        let shift = resp.ctx.input(|i| i.modifiers.shift);
        if resp.drag_started() {
            if let Some(p) = resp.ctx.input(|i| i.pointer.press_origin()) {
                let base = if shift { self.report_selection.clone() } else { std::collections::HashSet::new() };
                self.report_drag = Some((p.y - top, base));
            }
        }
        if let Some((anchor_rel, base)) = self.report_drag.clone() {
            if let Some(p) = resp.interact_pointer_pos() {
                let n = ordered_ids.len() as isize;
                let a = ((anchor_rel / row_h).floor() as isize).clamp(0, n - 1);
                let b = (((p.y - top) / row_h).floor() as isize).clamp(0, n - 1);
                let (lo, hi) = (a.min(b) as usize, a.max(b) as usize);
                let mut sel = base;
                for &id in &ordered_ids[lo..=hi] {
                    if id != 0 {
                        sel.insert(id);
                    }
                }
                self.report_selection = sel;
            }
        }
        if resp.drag_stopped() {
            self.report_drag = None;
            self.needs_repaint = true;
        }
        // A plain click on empty row space clears the selection.
        if resp.clicked() && !shift {
            self.report_selection.clear();
        }
    }

    /// Whether every selected function is currently hooked (so the batch button
    /// unhooks rather than hooks).
    fn selection_all_hooked(&self) -> bool {
        !self.report_selection.is_empty() && self.report_selection.iter().all(|id| self.is_hooked(*id))
    }

    /// Hook every selected function, or unhook them all if they already are.
    fn toggle_hooks_for_selection(&mut self) {
        let ids: Vec<u64> = self.report_selection.iter().copied().collect();
        if ids.is_empty() {
            return;
        }
        let action = if ids.iter().all(|id| self.is_hooked(*id)) {
            HookAction::Unhook
        } else {
            HookAction::Hook
        };
        for id in ids {
            let (name, module) = self.hook_metadata(id);
            self.apply_hook_action(action, id, &name, &module);
        }
    }

    /// The batch-hook controls a report shows once a drag has selected rows.
    fn selection_hook_controls(&mut self, ui: &mut Ui) {
        let n = self.report_selection.len();
        if n == 0 { return; }
        if !self.has_service() {
            ui.label(format!("{n} selected"));
            if ui.small_button("Clear").clicked() { self.report_selection.clear(); }
            return;
        }
        let label = if self.selection_all_hooked() { format!("Unhook {n}") } else { format!("Hook {n}") };
        if pill(ui, &label, false)
            .on_hover_text("Hook or unhook the selected functions (left-drag rows to select)")
            .clicked()
        {
            self.toggle_hooks_for_selection();
        }
        if pill(ui, "Clear", false).on_hover_text("Clear the selection").clicked() {
            self.report_selection.clear();
        }
    }

    /// Auto-profiling: a pill to switch it (live, mid-capture, or for the
    /// next Record) and its budget, bound to the service's settings like
    /// Auto-unhook.
    fn auto_profile_control(&mut self, ui: &mut Ui) {
        let resp = pill(ui, "Auto", self.auto_profile).on_hover_text(
            "Auto-profile: the service samples, hooks the functions the samples point at (widest first, never one \
             the analyzer calls unsafe), and unhooks what does not pay -- too hot, silent, or over the budget -- \
             every two seconds, converging on an overview of where the time goes. Uses kernel uprobes. \
             Switching it off leaves the hooks as they are.",
        );
        if resp.clicked() {
            self.auto_profile = !self.auto_profile;
            if self.status.capturing {
                self.net.set_auto_profile(self.auto_profile);
            }
        }
        if !self.auto_profile {
            return;
        }
        let Some(settings) = self.server_settings.as_mut() else { return };
        let mut budget = settings.get("auto_profile_scopes_per_s").and_then(|v| v.as_u64()).unwrap_or(1000);
        if ui
            .add(egui::DragValue::new(&mut budget).range(10..=1_000_000).speed(10.0).suffix(" scopes/s"))
            .on_hover_text("Auto-profiling's budget: the most scopes a second, over every function it hooks. Kept by the service.")
            .changed()
        {
            settings["auto_profile_scopes_per_s"] = serde_json::Value::from(budget);
            let body = settings.clone();
            self.net.put_settings(&body);
        }
    }

    /// Auto-unhook: a checkbox and the rate, bound to the service's persisted
    /// settings. A change is PUT back at once (the whole object, so other
    /// keys survive) and applies to the next Record.
    fn auto_unhook_control(&mut self, ui: &mut Ui) {
        let Some(settings) = self.server_settings.as_mut() else { return };
        let mut on = settings.get("auto_unhook").and_then(|v| v.as_bool()).unwrap_or(true);
        let mut per_s = settings.get("max_hook_calls_per_s").and_then(|v| v.as_u64()).unwrap_or(100_000);
        let mut k = (per_s as f64 / 1000.0).max(1.0);
        let mut changed = false;
        if ui
            .checkbox(&mut on, "Auto-unhook")
            .on_hover_text(
                "Switch off a hooked function that fires past the rate, mid-capture, on either engine. \
                 A function that hot is not something to time with a hook -- the samples already show it -- \
                 and hooked it costs the target about a core. When it fires, the status line turns amber and \
                 an instant marks the moment on the thread. Kept by the service (~/.config/perfr/settings.json).",
            )
            .changed()
        {
            changed = true;
        }
        if on {
            ui.label(RichText::new("above").size(11.0).color(theme::MUTED()));
            if ui
                .add(egui::DragValue::new(&mut k).range(1.0..=10_000.0).speed(5.0).suffix(" k calls/s").max_decimals(0))
                .changed()
            {
                per_s = (k.round() as u64).max(1) * 1000;
                changed = true;
            }
        }
        if changed {
            settings["auto_unhook"] = serde_json::Value::Bool(on);
            settings["max_hook_calls_per_s"] = serde_json::Value::from(per_s);
            let body = settings.clone();
            self.net.put_settings(&body);
        }
    }

    /// The file-given process priorities the rail sorts by, from the
    /// current rules and process names. Names change (a process is named
    /// when the service first sees it, comm can change), so this is redone
    /// about as often as the names refresh, and at once after an edit.
    fn apply_track_order(&mut self) {
        // The order is a setting the service keeps, edited in its part of
        // the settings window: a page without one has no rules to apply.
        if !self.host.service() {
            return;
        }
        self.track_order.receive();
        if self.track_order.rules.is_empty() {
            if !self.tracks.process_priority.is_empty() {
                self.tracks.process_priority.clear();
                self.relayout_tracks();
            }
            self.track_order_applied_s = self.now_s;
            return;
        }
        if self.track_order_applied_s >= 0.0 && self.now_s - self.track_order_applied_s < 1.0 {
            return;
        }
        self.track_order_applied_s = self.now_s;
        let mut pids: Vec<u32> = self.processes.iter().map(|p| p.pid).collect();
        pids.extend(self.trace_processes.iter().map(|p| p.pid));
        pids.extend(self.tracks.process_order.iter().copied());
        pids.sort_unstable();
        pids.dedup();
        let mut priority: crate::tracks::FastMap<u32, usize> = Default::default();
        for pid in pids {
            let asked = self.process_asked_names(pid);
            let path = self
                .processes
                .iter()
                .find(|p| p.pid == pid)
                .map(|p| p.path.clone())
                .unwrap_or_default();
            let base = path.rsplit('/').next().unwrap_or("").to_string();
            let names = asked.lines().chain([base.as_str(), path.as_str()]);
            if let Some(rank) = self.track_order.rules.rank(names.filter(|n| !n.is_empty())) {
                priority.insert(pid, rank);
            }
        }
        if priority != self.tracks.process_priority {
            self.tracks.process_priority = priority;
            self.relayout_tracks();
        }
    }

    /// The name a process is remembered by: the one on the rail, without
    /// the `@host` a linked machine's processes carry. Empty for a process
    /// that has none, which nothing can be remembered for.
    fn remembered_name(&self, pid: u32) -> String {
        let name = self.process_display_name(pid);
        let name = match MachineId::from_pid(pid) {
            MachineId::Peer(_) => name.rsplit_once(" @").map_or(name.as_str(), |(own, _)| own).to_string(),
            _ => name,
        };
        // "process" is what a pid with no name is shown as.
        if name == "process" || is_self_pid(pid) {
            String::new()
        } else {
            name
        }
    }

    /// A thread's name as an order finds it by: empty when the thread has
    /// none of its own and is shown by its number.
    fn ordered_thread_name(&self, pid: u32, tid: u32) -> String {
        let name = self.thread_display_name(pid, tid);
        if name == tid.to_string() {
            String::new()
        } else {
            name
        }
    }

    /// The rail as it stands, for writing an order from or matching one
    /// against: every process with its tracks top to bottom.
    fn rail_sections(&self) -> Vec<crate::track_order::RailSection> {
        self.tracks
            .rail()
            .into_iter()
            .map(|(pid, keys)| crate::track_order::RailSection {
                pid,
                name: self.remembered_name(pid),
                tracks: keys
                    .into_iter()
                    .map(|(key, follows)| {
                        let owner = key.owner();
                        let graph = match key {
                            TrackKey::Value(lane) => value_lane_name(&self.index, &self.intern, lane),
                            _ => String::new(),
                        };
                        crate::track_order::RailTrack { key, thread: self.ordered_thread_name(owner.pid, owner.tid), graph, follows }
                    })
                    .collect(),
            })
            .collect()
    }

    /// The order of the rail by number: what the capture carries.
    fn exact_track_order(&self) -> String {
        crate::track_order::write_exact(&self.rail_sections())
    }

    /// The order of the rail by name: what is remembered for the target.
    /// The service's and the viewer's own rows are not part of it: they
    /// are last and folded on every capture, whatever it is of.
    fn named_track_order(&self) -> String {
        let sections: Vec<_> =
            self.rail_sections().into_iter().filter(|s| !self.tracks.is_auto_process(s.pid) && !is_self_pid(s.pid)).collect();
        crate::track_order::write_by_name(&self.arranging.process, &sections)
    }

    /// Applies and keeps the rail orders, once a frame: asks for the order
    /// remembered for the target, writes the orders again after a change
    /// by hand, works out what the order in force asks of the rail, and
    /// tells the service the order its capture is shown in.
    fn arrange_tracks(&mut self) {
        let service = self.has_service();
        // The order remembered for the target, asked for when the target
        // is another process name than the last one asked about.
        if service {
            let name = self.tracks.order_hints.target.map(|pid| self.remembered_name(pid)).unwrap_or_default();
            if !name.is_empty() && name != self.arranging.process {
                self.arranging.process = name.clone();
                self.arranging.remembered = None;
                self.arranging.path.clear();
                self.arranging.applied_s = -1.0;
                self.net.get_track_order(&name);
            }
        }
        // A change by hand is the new order: of the capture, and of what
        // is remembered when that is on.
        let hand = self.tracks.hand_gen();
        if hand != self.arranging.hand_gen {
            self.arranging.hand_gen = hand;
            if self.arranging.capture.is_some() {
                self.arranging.capture = Some(crate::track_order::Arrangement::parse(&self.exact_track_order()));
            }
            if self.arranging.remembered.is_some() {
                self.remember_track_order(true);
            }
            self.arranging.applied_s = -1.0;
        }
        // What the order asks depends on names, which arrive over time, and
        // on what is on the rail: worked out again about once a second,
        // and at once when the rail has more or fewer rows.
        let rail = (self.tracks.process_order.len(), self.tracks.track_order.len());
        let due = self.arranging.applied_s < 0.0 || self.now_s - self.arranging.applied_s >= 1.0 || rail != self.arranging.applied_to;
        if due && !self.tracks.any_dragging() {
            self.arranging.applied_s = self.now_s;
            self.arranging.applied_to = rail;
            let asked = match self.arranging.active() {
                Some(order) => {
                    let target = self.tracks.order_hints.target;
                    let sections = self.rail_sections();
                    let processes: Vec<crate::track_order::RailProcess> = sections
                        .iter()
                        .map(|s| {
                            let path = self.processes.iter().find(|p| p.pid == s.pid).map(|p| p.path.clone()).unwrap_or_default();
                            let base = path.rsplit('/').next().unwrap_or("").to_string();
                            let mut names: Vec<String> = self.process_asked_names(s.pid).lines().map(str::to_string).collect();
                            names.extend([s.name.clone(), base, path]);
                            crate::track_order::RailProcess { pid: s.pid, names, target: target == Some(s.pid) }
                        })
                        .collect();
                    let tracks: Vec<crate::track_order::RailTrack> = sections.into_iter().flat_map(|s| s.tracks).collect();
                    order.resolve(&processes, &tracks)
                }
                None => Default::default(),
            };
            if self.tracks.set_arrangement(asked.processes, asked.tracks, asked.hosts) {
                self.needs_repaint = true;
            }
        }
        // The service keeps the order its capture is shown in, so a save
        // or a share made from it opens the same way. Told once the capture
        // has stopped: while it runs the rail follows the work, and the
        // order of one second is not the next one's.
        let settled = !self.status.capturing && !self.status.demo && !self.recording;
        if service && settled && !self.capture_is_local() && self.index.event_count() > 0 && self.now_s - self.arranging.sent_s >= 1.0 {
            self.send_capture_order();
        }
    }

    /// Tells the service the order the capture is shown in, when that is
    /// not the one it has. Returns the order's tag, which a download names
    /// so the service waits for this order before writing the file
    /// (`/api/capture/export?order=`).
    fn send_capture_order(&mut self) -> u64 {
        self.arranging.sent_s = self.now_s;
        let text = self.exact_track_order();
        let tag = perfr_live_protocol::track_order_tag(&text);
        if text != self.arranging.sent {
            self.net.put_capture_order(&text);
            self.arranging.sent = text;
        }
        tag
    }

    /// Remembers the rail's order for the target's name, or forgets it.
    /// The service keeps it as a text file, and the rail is in that order
    /// the next time a process of that name is captured.
    fn remember_track_order(&mut self, on: bool) {
        if self.arranging.process.is_empty() {
            return;
        }
        if !on {
            if self.arranging.remembered.take().is_some() {
                self.net.put_track_order(&self.arranging.process, None);
                self.arranging.applied_s = -1.0;
            }
            return;
        }
        let text = self.named_track_order();
        if self.arranging.remembered.as_ref().map(|(t, _)| t) != Some(&text) {
            self.net.put_track_order(&self.arranging.process, Some(&text));
            let parsed = crate::track_order::Arrangement::parse(&text);
            self.arranging.remembered = Some((text, parsed));
            self.arranging.applied_s = -1.0;
        }
    }

    /// The "Remember track order" option, where it is offered: a checkbox
    /// that says whether the service keeps an order for the target's name.
    /// Returns nothing to do when there is no target to remember for.
    fn remember_track_order_item(&mut self, ui: &mut Ui) {
        if !self.has_service() || self.arranging.process.is_empty() {
            return;
        }
        let mut on = self.arranging.remembered.is_some();
        let label = format!("Remember track order for {}", self.arranging.process);
        let item = ui.checkbox(&mut on, label);
        note_ui_rect("remember-track-order", item.rect);
        let kept = if self.arranging.path.is_empty() { String::new() } else { format!("\n\nKept in {}", self.arranging.path) };
        let changed = item.changed();
        item.on_hover_text(format!(
            "Keeps the order the tracks are in now, and every change made to it by hand, as a text file. The next \
             capture of a process named {} starts in that order; tracks the file does not name come after, in the \
             usual order. The file lists track names, one per line, and can be edited: `*` matches any run of \
             characters and `?` one.{kept}",
            self.arranging.process
        ));
        if changed {
            self.remember_track_order(on);
        }
    }

    /// Sends the track order text to the service's settings when it differs
    /// from what was last exchanged. The whole object goes, so other keys
    /// survive; a change applies to the rail at once.
    fn sync_track_order_setting(&mut self) {
        if self.track_order.text == self.track_order.synced {
            return;
        }
        let Some(settings) = self.server_settings.as_mut() else { return };
        settings["track_order"] = serde_json::Value::String(self.track_order.text.clone());
        self.track_order.synced = self.track_order.text.clone();
        let body = settings.clone();
        self.net.put_settings(&body);
    }

    /// The track order file, in the settings window: the text as it stands,
    /// loaded from or saved to a plain file so a layout can be shared.
    fn track_order_control(&mut self, ui: &mut Ui, ctx: &Context) {
        ui.label(RichText::new("Track order").color(theme::MUTED()).size(10.5)).on_hover_text(
            "One process name pattern per line: `*` matches anything, `?` one character, case does not \
             matter, `#` starts a comment. Matched against the process name, its executable's name and \
             its path (a pattern with a `/` against the path only). Processes the file names come first \
             on the rail, in file order; the rest keep their usual order. Kept by the service \
             (~/.config/perfr/settings.json), so it holds across sessions. This orders processes, for every \
             capture; the order of the tracks under them is remembered per target, with the box below.",
        );
        let edit = ui.add(
            egui::TextEdit::multiline(&mut self.track_order.text)
                .id_salt("perfr_track_order")
                .font(FontId::monospace(11.0))
                .desired_rows(5)
                .desired_width(f32::INFINITY)
                .hint_text("# e.g.\nMyGame*\nperfr"),
        );
        if edit.changed() && self.track_order.reparse() {
            self.track_order_applied_s = -1.0;
        }
        if edit.lost_focus() {
            self.sync_track_order_setting();
        }
        ui.horizontal(|ui| {
            let load = ui.add_enabled(self.track_order.import.is_none(), egui::Button::new("Load file…"));
            if load.clicked() {
                self.track_order.import = Some(crate::track_order::open(ctx.clone()));
            }
            if ui.add_enabled(!self.track_order.text.trim().is_empty(), egui::Button::new("Save file…")).clicked() {
                if let Err(e) = crate::track_order::save(&self.track_order.text) {
                    self.track_order.message = e;
                }
            }
            if ui.add_enabled(!self.track_order.text.is_empty(), egui::Button::new("Clear")).clicked() {
                self.track_order.text.clear();
                self.track_order.reparse();
                self.track_order_applied_s = -1.0;
                self.sync_track_order_setting();
            }
            let n = self.track_order.rules.len();
            let leading = self.tracks.process_priority.len();
            let status = match (n, leading) {
                (0, _) => "no rules".to_string(),
                (n, 0) => format!("{n} rule(s), none match a process on the rail"),
                (n, m) => format!("{n} rule(s), {m} process(es) lead the rail"),
            };
            ui.label(RichText::new(status).size(11.0).color(theme::MUTED()));
        });
        if !self.track_order.message.is_empty() {
            ui.label(RichText::new(&self.track_order.message).size(11.0).color(theme::ACCENT()));
        }
        // A file pick that landed between frames is applied and persisted.
        if self.track_order.import.is_none() && self.track_order.text != self.track_order.synced && !edit.has_focus() {
            self.sync_track_order_setting();
        }
    }

    /// The line above a report that says what is hooked and what to do
    /// about it: hooks arm on the next Record, not on the capture in view.
    fn hooked_hint(&self, ui: &mut Ui) {
        if !self.has_service() {
            return;
        }
        // Always one line, so hooking a row does not shift the rows under
        // it: with nothing hooked the line says so, in the muted colour.
        let (text, accent) = hooked_hint_line(
            self.selected_hooks.len(),
            auto_hooked_count(&self.status.auto_profile_status),
            self.status.capturing,
        );
        let color = if accent { theme::ACCENT() } else { theme::MUTED() };
        ui.label(RichText::new(text).color(color).size(self.ui_tweaks.report_font - 0.5));
    }

    /// A loud banner when a hook was blamed for the target's death: the
    /// suspect, how it was judged, and a hint to look at the ☠ row. Dismissable.
    fn hook_crash_banner(&mut self, ui: &mut Ui) {
        let Some(crash) = self.hook_crash.clone() else { return };
        let font = self.ui_tweaks.report_font;
        let bg = Color32::from_rgb(0x4A, 0x1F, 0x1F);
        let frame = egui::Frame::new().fill(bg).inner_margin(egui::Margin::symmetric(8, 5)).corner_radius(4.0);
        frame.show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new("\u{2620} the target crashed").color(Color32::from_rgb(0xFF, 0xB4, 0xB4)).size(font).strong());
                ui.label(RichText::new(&crash.summary).color(Color32::from_rgb(0xEE, 0xD2, 0xD2)).size(font - 0.5));
                if pill(ui, "Dismiss", false).clicked() {
                    self.hook_crash = None;
                }
            });
        });
    }

    /// The report tabs whose rows are recorded for copy (an aligned table).
    /// Code has its own selectable text; Live/Inspector/Selection are not
    /// row tables of this kind.
    fn report_tab_is_table(&self) -> bool {
        matches!(
            self.report_tab,
            ReportTab::Flat | ReportTab::TopDown | ReportTab::BottomUp | ReportTab::Modules | ReportTab::Functions
        )
    }

    /// Put the report on the clipboard: the drag-selected rows, or the whole
    /// table when nothing is selected, laid out as an aligned monospace table.
    fn copy_report(&mut self, ctx: &Context) {
        if !self.report_tab_is_table() {
            return;
        }
        let text = self.report_view.to_text(&self.report_selection);
        if text.is_empty() {
            return;
        }
        self.report_copied_chars = text.chars().count();
        ctx.copy_text(text);
    }

    /// Marks every node of the current tree expanded.
    ///
    /// Walks the tree that was actually delivered, so this cannot expand past
    /// the serialization caps -- the service already truncated at 24 levels
    /// and 24 children per node, and there is nothing below that to open.
    fn expand_all_tree_nodes(&mut self) {
        let Some(tree) = self.tree.clone() else { return };
        self.tree_expanded = all_expandable_paths(&tree.roots);
    }

    /// One row per node, indented by depth, with a click target on the
    /// expander. A node opens or folds on its triangle, or on its name with
    /// Ctrl held; a plain click on the name leaves the tree as it is, since
    /// that is also where a row is right-clicked, hovered and dragged from,
    /// and a tree that moved under each of those lost the reader's place.
    /// Rendered from a clone so the expansion set stays mutable while the
    /// tree is read.
    fn call_tree_rows(&mut self, ui: &mut Ui) {
        let Some(tree) = self.tree.clone() else {
            ui.label(RichText::new("No call tree yet.").color(theme::MUTED()).size(self.ui_tweaks.report_font));
            return;
        };
        if tree.samples == 0 {
            ui.label(RichText::new("No samples here.").color(theme::MUTED()).size(self.ui_tweaks.report_font));
            return;
        }
        let all_selected_hooked = self.selection_all_hooked();
        let hooked_ids: std::collections::HashSet<_> = self.selected_hooks.iter().map(|f| f.function_id).collect();
        let mut tree_actions: Vec<(HookAction, u64, String, String)> = Vec::new();
        self.hooked_hint(ui);
        // Keep the rows stationary when a drag creates the first selection.
        ui.horizontal(|ui| {
            ui.set_min_height(22.0);
            if self.report_selection.is_empty() {
                ui.label(RichText::new("Drag rows to select functions").color(theme::MUTED()).size(self.ui_tweaks.report_font));
            } else {
                self.selection_hook_controls(ui);
            }
        });
        // Record actual tree row geometry for selection without interfering
        // with the grid's checkboxes and context menus.
        let area = ui.available_rect_before_wrap();
        let mut geom: Vec<(u64, Rect)> = Vec::new();
        // Collected for Ctrl+C / Copy: (id, depth, inclusive%, self, parent%,
        // name, module) in the order drawn. A local so the closure need not
        // borrow self; `report_view` is built from it after the grid.
        let mut view_rows: Vec<(u64, usize, f64, u64, f64, String, String)> = Vec::new();
        let service = self.has_service();
        egui::Grid::new(("perfr_call_tree_rows", service))
            .num_columns(if service { 6 } else { 5 })
            .spacing([self.ui_tweaks.report_col_gap, self.ui_tweaks.report_row_gap])
            .striped(true)
            .show(ui, |ui| {
                for (col, h) in ["hook", "inclusive", "self", "of parent", "function", "module"].iter().enumerate() {
                    if col == 0 && !service { continue; }
                    sort_header(ui, h, col as u8, &mut self.tree_sort, col < 4, self.ui_tweaks.report_font);
                }
                ui.end_row();
                // Explicit stack rather than recursion: the borrow of the
                // expansion set has to end before the next row is drawn.
                let mut stack: Vec<(&crate::net::TreeNodeJson, usize, String)> =
                    sorted_tree_indices(&tree.roots, self.tree_sort, &hooked_ids).into_iter().rev()
                        .map(|i| (&tree.roots[i], 0usize, i.to_string())).collect();
                let mut drawn = 0usize;
                let filter = self.report_filter.trim().to_lowercase();
                while let Some((node, depth, path)) = stack.pop() {
                    if drawn >= 500 {
                        break;
                    }
                    // With a filter, only the paths to matching nodes are
                    // drawn, and they are drawn open.
                    if !filter.is_empty() && !tree_node_matches(node, &filter) {
                        continue;
                    }
                    drawn += 1;
                    let expandable = !node.children.is_empty();
                    let expanded = self.tree_expanded.contains(&path) || !filter.is_empty();
                    let is_thread = node.kind == "thread";
                    let hooked = self.is_hooked(node.function_id);
                    let selected = self.report_selection.contains(&node.function_id);
                    // Hook checkbox (first column), like the flat report; a
                    // click toggles this one, a drag selects a range to batch.
                    let mut crect = ui.cursor();
                    if service {
                        let (rect, cresp) = ui.allocate_exact_size(
                            Vec2::new(16.0, self.ui_tweaks.report_font + 4.0), Sense::click(),
                        );
                        crect = rect;
                        if !is_thread && node.function_id != 0 {
                            note_ui_rect(&format!("hook:{}", node.name), crect);
                            paint_hook_box(ui, crect, hooked);
                            if cresp.clicked() {
                                tree_actions.push((
                                    if hooked { HookAction::Unhook } else { HookAction::Hook },
                                    node.function_id,
                                    node.name.clone(),
                                    node.module.clone(),
                                ));
                            }
                        }
                    } else {
                        crect.set_height(self.ui_tweaks.report_font + 4.0);
                    }
                    geom.push((if is_thread { 0 } else { node.function_id }, crect));
                    view_rows.push((
                        if is_thread { 0 } else { node.function_id },
                        depth, node.inclusive_percent, node.exclusive, node.of_parent_percent,
                        node.name.clone(), node.module.clone(),
                    ));
                    // Inclusive as a bar, the way the native Inclusive column
                    // paints it: the shape of the hot path is visible down the
                    // column without reading a single number.
                    percent_bar(ui, node.inclusive_percent, true, self.ui_tweaks.report_bar_w);
                    ui.label(
                        RichText::new(if node.exclusive > 0 {
                            format!("{}", node.exclusive)
                        } else {
                            String::new()
                        })
                        .color(theme::MUTED())
                        .monospace()
                        .size(self.ui_tweaks.report_font),
                    );
                    percent_bar(ui, node.of_parent_percent, false, self.ui_tweaks.report_bar_w);
                    let mut toggle = false;
                    ui.horizontal(|ui| {
                        ui.add_space(depth as f32 * self.ui_tweaks.report_indent);
                        // A painted triangle, not a glyph: the font atlas has
                        // no chevron and renders one as a replacement box.
                        let (chevron, chevron_clicked) = inline_chevron(ui, expandable.then_some(expanded));
                        if expandable {
                            note_ui_rect_fmt(format_args!("chevron:{}", node.name), chevron);
                        }
                        toggle |= chevron_clicked;
                        // A hooked function reads in blue in every report, the
                        // way the flat report already marks it.
                        let name_color = if is_thread {
                            theme::MUTED()
                        } else if hooked {
                            theme::ACCENT()
                        } else {
                            theme::TEXT()
                        };
                        let label = ui.add(
                            egui::Label::new(
                                RichText::new(&node.name)
                                    .color(name_color)
                                    .size(self.ui_tweaks.report_font),
                            )
                            .sense(egui::Sense::click()),
                        );
                        let label = label.on_hover_text(if node.address != 0 {
                            format!("{}\n{}\n{:#x}", node.name, node.module, node.address)
                        } else {
                            node.name.clone()
                        });
                        if let Some((tag, what)) = language_tag(&node.language) {
                            let tag = ui
                                .label(RichText::new(tag).color(LANGUAGE_TAG_COLOR).size(self.ui_tweaks.report_font - LANGUAGE_TAG_SMALLER))
                                .on_hover_text(what);
                            note_ui_rect(&format!("language:{}", node.name), tag.rect);
                        }
                        let ctrl = ui.input(|i| i.modifiers.ctrl || i.modifiers.command);
                        toggle |= expandable && name_click_toggles(label.clicked(), ctrl);
                        if !is_thread {
                            note_ui_rect(&format!("tree:{}", node.name), label.rect);
                            if let Some(action) = hook_menu(self.has_service(), &label, node.function_id, if selected { all_selected_hooked } else { hooked }, if selected { self.report_selection.len() } else { 1 }) {
                                tree_actions.push((action, node.function_id, node.name.clone(), node.module.clone()));
                            }
                        }
                    });
                    if toggle {
                        if expanded {
                            self.tree_expanded.remove(&path);
                        } else {
                            self.tree_expanded.insert(path.clone());
                        }
                    }
                    ui.label(RichText::new(&node.module).color(theme::MUTED()).size(self.ui_tweaks.report_font - 0.5));
                    ui.end_row();

                    if expanded {
                        for i in sorted_tree_indices(&node.children, self.tree_sort, &hooked_ids).into_iter().rev() {
                            stack.push((&node.children[i], depth + 1, format!("{path}/{i}")));
                        }
                    }
                }
            });
        {
            let mut view = crate::report_copy::ReportView::new(
                &["inclusive", "self", "of parent", "function", "module"],
                &[true, true, true, false, false]);
            for (id, depth, incl, excl, ofp, name, module) in view_rows {
                let indented = format!("{}{name}", "  ".repeat(depth));
                view.push(id, vec![
                    crate::report_copy::pct(incl as f32),
                    if excl > 0 { excl.to_string() } else { String::new() },
                    crate::report_copy::pct(ofp as f32),
                    indented,
                    module,
                ]);
            }
            self.set_report_view(view);
        }
        self.select_grid_rows(ui, area, &geom);
        for (action, id, name, module) in tree_actions {
            self.apply_row_hook_action(action, id, &name, &module);
        }
    }

    fn select_grid_rows(&mut self, ui: &Ui, area: Rect, geom: &[(u64, Rect)]) {
        if !geom.is_empty() {
            let top = geom[0].1.top();
            let row_h = if geom.len() >= 2 {
                (geom[1].1.top() - geom[0].1.top()).max(1.0)
            } else {
                geom[0].1.height() + self.ui_tweaks.report_row_gap
            };
            // Grid child UIs consume egui's background drag response. Observe
            // primary drags without installing an overlay that steals checkbox
            // clicks or right-click menus from those children.
            let body = Rect::from_min_max(Pos2::new(area.left(), top),
                Pos2::new(area.right(), geom.last().unwrap().1.bottom())).intersect(ui.clip_rect());
            let (down, origin, pointer, shift) = ui.input(|i| (
                i.pointer.primary_down(), i.pointer.press_origin(), i.pointer.interact_pos(), i.modifiers.shift));
            if down {
                if let (Some(origin), Some(pointer)) = (origin, pointer) {
                    if self.report_drag.is_none() && body.contains(origin) && origin.distance(pointer) >= 6.0 {
                        self.report_drag = Some((origin.y - top,
                            if shift { self.report_selection.clone() } else { Default::default() }));
                    }
                    if let Some((anchor, base)) = &self.report_drag {
                        let mut selected = base.clone();
                        let a = (top + anchor).min(pointer.y);
                        let b = (top + anchor).max(pointer.y);
                        for (id, rect) in geom {
                            if *id != 0 && rect.bottom() >= a && rect.top() <= b { selected.insert(*id); }
                        }
                        self.report_selection = selected;
                    }
                }
            } else {
                self.report_drag = None;
            }
            for (fid, crect) in geom {
                if *fid != 0 && self.report_selection.contains(fid) {
                    let band = Rect::from_min_max(
                        Pos2::new(crect.left() - 2.0, crect.center().y - row_h / 2.0),
                        Pos2::new(area.right(), crect.center().y + row_h / 2.0),
                    );
                    ui.painter().rect_filled(band, 0.0, Color32::from_rgba_unmultiplied(0x7A, 0xA4, 0xC2, 40));
                }
            }
        }
    }

    fn module_rows(&mut self, ui: &mut Ui) {
        let Some(mut modules) = self.modules.clone() else {
            ui.label(
                RichText::new("No modules loaded — pick a process and load symbols.")
                    .color(theme::MUTED())
                    .size(self.ui_tweaks.report_font),
            );
            return;
        };
        egui::Grid::new("perfr_module_rows")
            .num_columns(3)
            .spacing([self.ui_tweaks.report_col_gap, self.ui_tweaks.report_row_gap])
            .striped(true)
            .show(ui, |ui| {
                for (col, h) in ["symbols", "module", "path"].iter().enumerate() {
                    sort_header(ui, h, col as u8, &mut self.module_sort, col == 0, self.ui_tweaks.report_font);
                }
                let (col, desc) = self.module_sort;
                modules.modules.sort_by(|a, b| {
                    let ord = match col { 0 => a.function_count.cmp(&b.function_count), 1 => cmp_ci(&a.name, &b.name), _ => cmp_ci(&a.path, &b.path) };
                    (if desc { ord.reverse() } else { ord }).then_with(|| a.path.cmp(&b.path))
                });
                ui.end_row();
                let filter = self.report_filter.trim().to_lowercase();
                let shown: Vec<&crate::net::ModuleRow> = modules
                    .modules
                    .iter()
                    .filter(|m| filter.is_empty() || contains_ci(&m.name, &filter) || contains_ci(&m.path, &filter))
                    .collect();
                // Record for Ctrl+C / Copy. Modules have no function id, so a
                // copy of a modules table is always the whole (filtered) list.
                let mut view = crate::report_copy::ReportView::new(
                    &["symbols", "module", "path"], &[true, false, false]);
                for m in &shown {
                    view.push(0, vec![m.function_count.to_string(), m.name.clone(), m.path.clone()]);
                }
                self.set_report_view(view);
                for row in shown {
                    ui.label(
                        RichText::new(row.function_count.to_string())
                            .color(theme::TEXT())
                            .monospace()
                            .size(self.ui_tweaks.report_font),
                    );
                    let label = ui.label(RichText::new(&row.name).color(theme::TEXT()).size(self.ui_tweaks.report_font));
                    note_ui_rect(&format!("module:{}", row.name), label.rect);
                    ui.label(RichText::new(&row.path).color(theme::MUTED()).size(self.ui_tweaks.report_font - 0.5));
                    ui.end_row();
                }
            });
    }

    fn nudge_selection(&mut self, dir: isize) {
        let Some(sel) = self.selected else {
            return;
        };
        if self.last_instances.is_empty() {
            return;
        }
        let Some(cur) = self
            .last_instances
            .iter()
            .position(|i| sel.matches_instance(i))
        else {
            return;
        };
        let y = self.last_instances[cur].y;
        let mut lane: Vec<usize> = self
            .last_instances
            .iter()
            .enumerate()
            .filter(|(_, i)| (i.y - y).abs() < 0.5)
            .map(|(i, _)| i)
            .collect();
        lane.sort_by(|a, b| {
            self.last_instances[*a]
                .x
                .partial_cmp(&self.last_instances[*b].x)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        let Some(pos) = lane.iter().position(|i| *i == cur) else {
            return;
        };
        let next = pos as isize + dir;
        if next < 0 || next >= lane.len() as isize {
            return;
        }
        self.selected = Some(ScopePick::from_instance(
            &self.last_instances[lane[next as usize]],
        ));
    }

    /// The Live table in force: the selection's when there is one, else
    /// the whole capture's, kept incrementally.
    fn live_table(&mut self) -> &crate::live::LiveTable {
        let ranges = self.sample_ranges();
        if ranges.is_empty() {
            return &self.live_all;
        }
        let events = self.index.event_count() as u64;
        let now = self.now_s;
        let stale = self.live_sel_ranges != ranges
            || (self.live_sel_events_seen != events && now - self.live_sel_computed_s >= LIVE_STATS_MIN_INTERVAL_S);
        if stale {
            self.live_sel = crate::live::LiveTable::from_events(
                self.index.lanes().flat_map(|(_, lane)| lane.events().iter()),
                &ranges,
            );
            self.live_sel_ranges = ranges;
            self.live_sel_events_seen = events;
            self.live_sel_computed_s = now;
        }
        &self.live_sel
    }

    fn live_title(&mut self) -> String {
        let t = self.live_table();
        let (scopes, samples, span) = (t.scope_count(), t.samples, t.span_ns());
        let rate = if span > 0 && samples > 0 {
            format!(", {:.0}/s", samples as f64 / (span as f64 / 1e9))
        } else {
            String::new()
        };
        format!("Live — {scopes} scopes, {samples} samples{rate}")
    }

    /// Live statistics by process, scope name and instrumentation source,
    /// with hook selection and a histogram for the focused row.
    fn live_rows(&mut self, ui: &mut Ui) {
        let font = self.ui_tweaks.report_font;
        let (mut rows, sample_threads): (Vec<crate::live::LiveRow>, Vec<(u32, u64)>) = {
            let t = self.live_table();
            (t.sorted_rows().into_iter().cloned().collect(), t.sample_threads())
        };
        if !sample_threads.is_empty() {
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new("samples by thread:").color(theme::MUTED()).size(font - 0.5));
                for (tid, n) in sample_threads.iter().take(12) {
                    let name = self.thread_label_by_tid(*tid);
                    ui.label(RichText::new(format!("{name} {n}")).color(theme::TEXT()).size(font - 0.5));
                }
            });
            ui.add_space(4.0);
        }
        if rows.is_empty() {
            ui.label(RichText::new("No scopes yet.").color(theme::MUTED()).size(font));
            return;
        }
        if self.recording {
            self.needs_repaint = true;
        }
        ui.horizontal(|ui| {
            ui.set_min_height(22.0);
            self.selection_hook_controls(ui);
        });
        let all_selected_hooked = self.selection_all_hooked();
        // Resolve names in one pass over symbols, not one scan per row or
        // sort comparison. Ambiguous labels deliberately have no hook target.
        let names: std::collections::HashSet<_> = rows.iter()
            .filter_map(|r| self.intern.get(r.name_id)).collect();
        let loaded = if self.functions_pid == self.selected_pid { self.functions.as_slice() } else { &[] };
        let mut functions: std::collections::HashMap<&str, Option<FunctionHit>> = std::collections::HashMap::new();
        for f in loaded.iter().chain(self.selected_hooks.iter()).filter(|f| f.function_id != 0 && names.contains(f.name.as_str())) {
            functions.entry(&f.name).and_modify(|old| {
                if old.as_ref().is_some_and(|old| old.function_id != f.function_id) { *old = None; }
            }).or_insert_with(|| Some(f.clone()));
        }
        let resolved: std::collections::HashMap<_, _> = rows.iter().map(|r| {
            let f = (self.selected_pid == Some(r.pid)).then(|| self.intern.get(r.name_id)
                .and_then(|name| functions.get(name)).and_then(|f| f.clone())).flatten();
            (r.key(), f)
        }).collect();
        // The histogram is pinned to the bottom of the Live view, as in C++
        // perfr: its height is fixed, so selecting a function fills this panel
        // rather than pushing the table around.
        egui::TopBottomPanel::bottom("perfr_live_histogram")
            .resizable(false)
            .exact_height(LIVE_HISTOGRAM_H)
            .frame(Frame::new().inner_margin(Margin { left: 0, right: 0, top: 6, bottom: 0 }))
            .show_inside(ui, |ui| {
                self.draw_live_histogram(ui, font);
            });
        // The table fills the space above the histogram and scrolls on its own.
        let mut clicked: Option<crate::live::LiveKey> = None;
        let mut actions = Vec::new();
        // The width the columns share, measured outside the scroll area: in
        // it the content may grow sideways without bound.
        let view_w = ui.available_width() - ui.spacing().scroll.allocated_width();
        egui::ScrollArea::both()
            .auto_shrink([false, false])
            .scroll_source(egui::scroll_area::ScrollSource { drag: false, ..Default::default() })
            .show(ui, |ui| {
                let area = ui.available_rect_before_wrap();
                let mut selection_rows = Vec::new();
                egui::Grid::new("perfr_live_rows")
                    .num_columns(10)
                    .spacing([self.ui_tweaks.report_col_gap, self.ui_tweaks.report_row_gap])
                    .striped(true)
                    .show(ui, |ui| {
                        sort_header(ui, if self.has_service() { "hook" } else { "" }, 9, &mut self.live_sort, true, font);
                        for (col, h) in ["type", "function", "count", "total", "avg", "min", "max", "std dev", "module"].iter().enumerate() {
                            sort_header(ui, h, col as u8, &mut self.live_sort, (2..=7).contains(&col), font);
                        }
                        let (col, desc) = self.live_sort;
                        let module = |r: &crate::live::LiveRow| resolved.get(&r.key())
                            .and_then(|f| f.as_ref()).map_or("", |f| f.module.as_str());
                        let hooked = |r: &crate::live::LiveRow| resolved.get(&r.key())
                            .and_then(|f| f.as_ref()).is_some_and(|f| self.is_hooked(f.function_id));
                        // Sorting is what makes the table jump: while a
                        // capture runs, counts change every frame and rows
                        // would trade places at frame rate. So the order is
                        // held and refreshed once a second (LIVE_SORT_EVERY_S)
                        // while capturing, once more when the capture ends,
                        // and at once on a header click; with no capture
                        // running it simply follows the data.
                        let capturing = self.recording || self.status.capturing;
                        let resort = !capturing
                            || self.live_resort_pending
                            || self.live_order_sort != self.live_sort
                            || self.live_order.is_empty()
                            || self.now_s - self.live_order_sorted_s >= LIVE_SORT_EVERY_S;
                        if resort {
                            rows.sort_by(|a, b| {
                                let an = self.intern.get(a.name_id).unwrap_or("");
                                let bn = self.intern.get(b.name_id).unwrap_or("");
                                let ord = match col {
                                    0 => a.type_label().cmp(b.type_label()),
                                    1 => cmp_ci(an, bn), 2 => a.count.cmp(&b.count),
                                    3 => a.total_ns.cmp(&b.total_ns), 4 => a.avg_ns().cmp(&b.avg_ns()),
                                    5 => a.min_ns.cmp(&b.min_ns), 6 => a.max_ns.cmp(&b.max_ns),
                                    7 => a.std_dev_ns().cmp(&b.std_dev_ns()),
                                    9 => hooked(a).cmp(&hooked(b)),
                                    _ => cmp_ci(module(a), module(b)),
                                };
                                (if desc { ord.reverse() } else { ord }).then(a.name_id.cmp(&b.name_id))
                            });
                            self.live_order = rows.iter().map(|r| r.key()).collect();
                            self.live_order_sorted_s = self.now_s;
                            self.live_order_sort = self.live_sort;
                            self.live_resort_pending = false;
                        } else {
                            rows = crate::live::arrange_by(rows, &self.live_order);
                        }
                        ui.end_row();
                        let filter = self.report_filter.trim().to_lowercase();
                        let shown: Vec<&crate::live::LiveRow> = rows
                            .iter()
                            .filter(|r| filter.is_empty() || self.intern.get(r.name_id).is_some_and(|n| contains_ci(n, &filter)))
                            .take(300)
                            .collect();
                        let stat_cells = |compact: bool| -> Vec<[String; 6]> {
                            let time = if compact { display_time_ns_compact } else { display_time_ns };
                            shown
                                .iter()
                                .map(|r| [
                                    r.count.to_string(),
                                    time(r.total_ns),
                                    time(r.avg_ns()),
                                    time(r.min_ns),
                                    time(r.max_ns),
                                    time(r.std_dev_ns()),
                                ])
                                .collect()
                        };
                        let mut stats = stat_cells(false);
                        // The numbers are what this table is for, so they
                        // keep their natural widths and the function name
                        // takes what is left, elided. A long templated name
                        // used to push every number out of the panel.
                        let name_w = {
                            let digit = ui.fonts(|f| f.glyph_width(&FontId::monospace(font), '0'));
                            let header = |h: &str| ui.fonts(|f| {
                                f.layout_no_wrap(format!("{h}   "), FontId::proportional(font - 0.5), Color32::WHITE).size().x
                            });
                            let widest = |chars: usize| chars as f32 * digit;
                            let fixed = header("hook").max(16.0)
                                + header("type").max(widest(shown.iter().map(|r| r.type_label().len()).max().unwrap_or(0)))
                                + 9.0 * self.ui_tweaks.report_col_gap;
                            let numbers = |stats: &[[String; 6]]| -> f32 {
                                ["count", "total", "avg", "min", "max", "std dev"].iter().enumerate()
                                    .map(|(i, h)| header(h).max(widest(stats.iter().map(|s| s[i].chars().count()).max().unwrap_or(0))))
                                    .sum()
                            };
                            let mut others = fixed + numbers(&stats);
                            // Still too wide with the name at its floor: four
                            // significant figures instead of three decimals,
                            // so all six numbers stay in a narrow panel.
                            if view_w - others < LIVE_NAME_MIN_W {
                                stats = stat_cells(true);
                                others = fixed + numbers(&stats);
                            }
                            let module_chars = shown.iter()
                                .filter_map(|r| resolved.get(&r.key()).and_then(|f| f.as_ref()))
                                .map(|f| f.module.chars().count()).max().unwrap_or(0);
                            let module_w = header("module").max((module_chars as f32 * (font - 0.5) * 0.58).min(LIVE_MODULE_W));
                            name_column_width(view_w, others, module_w, LIVE_NAME_MIN_W)
                        };
                        for (r, stat) in shown.into_iter().zip(stats) {
                            let focused = self.live_focus == Some(r.key());
                            let name = self.intern.get(r.name_id).unwrap_or("?").to_string();
                            let function = resolved.get(&r.key()).and_then(|f| f.as_ref());
                            let fid = function.as_ref().map_or(0, |f| f.function_id);
                            let hooked = self.is_hooked(fid);
                            let selected = fid != 0 && self.report_selection.contains(&fid);
                            let (rect, response) = ui.allocate_exact_size(Vec2::new(16.0, font + 4.0), Sense::click());
                            selection_rows.push((fid, rect));
                            if let Some(f) = function.filter(|_| self.has_service()) {
                                paint_hook_box(ui, rect, hooked);
                                note_ui_rect(&format!("hook:{name}"), rect);
                                if response.clicked() {
                                    actions.push((if hooked { HookAction::Unhook } else { HookAction::Hook }, f.clone()));
                                }
                            }

                            ui.label(RichText::new(r.type_label()).color(theme::MUTED()).monospace().size(font))
                                .on_hover_text(INSTRUMENTATION_TYPE_LEGEND);
                            let label = ui.scope(|ui| {
                                ui.set_max_width(name_w);
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(&name)
                                            .color(if focused || hooked { theme::ACCENT() } else { theme::TEXT() })
                                            .size(font),
                                    )
                                    .sense(Sense::click())
                                    .truncate()
                                    // The hover text below names it whole.
                                    .show_tooltip_when_elided(false),
                                )
                            }).inner;
                            note_ui_rect(&format!("live:{name}"), label.rect);
                            note_ui_rect(&format!("live-type:{}:{name}", r.type_label()), label.rect);
                            if let Some(f) = function {
                                if let Some(action) = hook_menu(self.has_service(), &label, fid,
                                    if selected { all_selected_hooked } else { hooked },
                                    if selected { self.report_selection.len() } else { 1 }) {
                                    actions.push((action, f.clone()));
                                }
                            }

                            if label.on_hover_text(format!("{name}\nProcess {}. Click for the duration histogram; drag rows to select functions", r.pid)).clicked() {
                                clicked = Some(r.key());
                            }
                            for v in stat {
                                ui.label(RichText::new(v).color(theme::MUTED()).monospace().size(font));
                            }
                            ui.label(RichText::new(function.map_or("", |f| f.module.as_str())).color(theme::MUTED()).size(font - 0.5));
                            ui.end_row();
                        }
                    });
                self.select_grid_rows(ui, area, &selection_rows);
            });
        for (action, f) in actions {
            self.apply_row_hook_action(action, f.function_id, &f.name, &f.module);
        }
        if let Some(id) = clicked {
            if self.live_focus == Some(id) {
                self.live_focus = None;
                self.search.clear();
            } else {
                self.live_focus = Some(id);
                // Linked to the timeline the way the search box is: every
                // instance of this scope lights up, the rest dims.
                self.search = self.intern.get(id.name_id).unwrap_or("").to_string();
            }
        }
    }

    /// The Live view's histogram, pinned at the bottom. Shows the selected
    /// row's duration distribution, or a hint when nothing is selected, so the
    /// panel is always present and the table never reflows on a click.
    fn draw_live_histogram(&mut self, ui: &mut Ui, font: f32) {
        let focused = self.live_focus.and_then(|id| {
            self.live_table().row(id).cloned().map(|row| (id, row))
        });
        match focused {
            Some((id, row)) => {
                let name = self.intern.get(id.name_id).unwrap_or("?").to_string();
                ui.label(
                    RichText::new(format!("{name} — {} calls, duration histogram (log scale)", row.count))
                        .color(theme::TEXT())
                        .size(font),
                );
                paint_histogram(ui, &row.hist, font);
            }
            None => {
                ui.centered_and_justified(|ui| {
                    ui.label(
                        RichText::new("Click a function above for its duration histogram")
                            .color(theme::MUTED())
                            .size(font - 0.5),
                    );
                });
            }
        }
    }

    /// The Flame tab: the top-down tree drawn as nested bars, width
    /// proportional to inclusive samples. Hover names a bar with its
    /// samples and share; a click highlights that function's instances on
    /// the timeline (and again to clear); the timeline's selected scope
    /// outlines the bars with its name.
    fn flame_rows(&mut self, ui: &mut Ui) {
        let font = self.ui_tweaks.report_font;
        let Some(tree) = self.tree.clone() else {
            ui.label(RichText::new("No call tree yet.").color(theme::MUTED()).size(font));
            return;
        };
        if tree.mode != "top_down" || tree.samples == 0 {
            if tree.samples == 0 {
                ui.label(RichText::new("No samples here.").color(theme::MUTED()).size(font));
            } else {
                ui.label(RichText::new("Fetching the top-down tree…").color(theme::MUTED()).size(font));
            }
            return;
        }
        // A double-click zooms to that bar's subtree; a double-click on the
        // zoomed root, or on nothing, zooms back out.
        let mut zoomed_roots: Vec<crate::net::TreeNodeJson> = Vec::new();
        let zoom_target = flame_node_at(&tree.roots, &self.flame_zoom).cloned();
        let (roots, zoomed): (&[crate::net::TreeNodeJson], bool) = match zoom_target {
            Some(node) if !self.flame_zoom.is_empty() => {
                zoomed_roots.push(node);
                (&zoomed_roots, true)
            }
            _ => (&tree.roots, false),
        };
        if zoomed {
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(format!("zoomed to {}", roots[0].name))
                        .color(theme::MUTED())
                        .size(font - 0.5),
                );
                if pill(ui, "Zoom out", false).on_hover_text("Back to the whole tree (or double-click the root bar)").clicked() {
                    self.flame_zoom.clear();
                }
            });
        }
        let width = ui.available_width().max(200.0);
        let bars = flame_layout(roots, width);
        let depth = bars.iter().map(|b| b.depth).max().unwrap_or(0) + 1;
        let row_h = (font + 7.0).max(16.0);
        // Click-sensing so a right-click can open the hook menu on the bar
        // under the pointer; the left click and double-click below still
        // read the raw pointer, as before.
        let (rect, resp) = ui.allocate_exact_size(Vec2::new(width, depth as f32 * row_h), Sense::click());
        let painter = ui.painter_at(rect);
        let pointer = ui.ctx().pointer_hover_pos();
        let selected_name = self.selected.and_then(|p| self.intern.get(p.name_id)).map(str::to_string);
        let mut hovered: Option<&FlameBar> = None;
        let mut clicked: Option<String> = None;
        let (click, double, secondary) = ui.input(|i| {
            (
                i.pointer.primary_clicked(),
                i.pointer.button_double_clicked(egui::PointerButton::Primary),
                i.pointer.secondary_clicked(),
            )
        });
        let mut zoom_change: Option<Vec<usize>> = None;
        // egui's hover, not raw containment: it is false while another layer
        // -- the hook menu just opened over these bars -- is under the
        // pointer, so the menu neither gets a tooltip drawn across it nor
        // passes its click through to the bar beneath.
        let flame_hovered = resp.hovered();
        for bar in &bars {
            let r = Rect::from_min_size(
                Pos2::new(rect.left() + bar.x, rect.top() + bar.depth as f32 * row_h),
                Vec2::new(bar.w.max(1.0), row_h - 1.0),
            );
            let base = if bar.is_thread {
                theme::INPUT()
            } else {
                let c = theme::display_argb(perfr_live_event::named_scope_color(bar.name.as_bytes(), bar.depth as u8));
                Color32::from_rgb((c >> 16) as u8, (c >> 8) as u8, c as u8)
            };
            let is_hover = flame_hovered && pointer.is_some_and(|p| r.contains(p));
            let dim = self.search_active() && !bar.name.contains(self.search.as_str());
            let fill = if is_hover {
                theme::ACCENT()
            } else if dim {
                Color32::from_rgba_unmultiplied(base.r(), base.g(), base.b(), 60)
            } else {
                base
            };
            painter.rect_filled(r, 2.0, fill);
            if !bar.is_thread {
                note_ui_rect(&format!("flame:{}", bar.name), r);
            }
            // Hooked functions read in blue everywhere; the flame bar is
            // coloured by function, so mark a hooked one with a blue outline
            // instead -- by id, the key every hook carries.
            if selected_name.as_deref() == Some(bar.name.as_str()) {
                painter.rect_stroke(r, 2.0, Stroke::new(1.5, theme::TEXT()), StrokeKind::Inside);
            } else if !bar.is_thread && self.is_hooked(bar.function_id) {
                painter.rect_stroke(r, 2.0, Stroke::new(1.5, theme::ACCENT()), StrokeKind::Inside);
            }
            if bar.w > 24.0 {
                let text = truncate_to_width(&bar.name, bar.w - 6.0, font - 1.0);
                painter.text(
                    Pos2::new(r.left() + 3.0, r.center().y),
                    Align2::LEFT_CENTER,
                    text,
                    FontId::new(font - 1.0, fonts::medium()),
                    if is_hover || bar.is_thread { theme::TEXT() } else { theme::PANEL() },
                );
            }
            if is_hover {
                hovered = Some(bar);
                if double {
                    // The zoomed root itself: back out one level. Anything
                    // else: make it the root.
                    zoom_change = Some(if zoomed && bar.depth == 0 {
                        let mut up = self.flame_zoom.clone();
                        up.pop();
                        up
                    } else if zoomed {
                        let mut down = self.flame_zoom.clone();
                        down.extend(bar.path.iter().skip(1));
                        down
                    } else {
                        bar.path.clone()
                    });
                } else if click {
                    clicked = Some(bar.name.clone());
                }
            }
        }
        if double && hovered.is_none() && pointer.is_some_and(|p| rect.contains(p)) {
            zoom_change = Some(Vec::new());
        }
        if let Some(z) = zoom_change {
            self.flame_zoom = z;
            self.needs_repaint = true;
            clicked = None;
            // The first click of the pair already toggled the search filter
            // to this bar: a double-click means zoom, not filter.
            if let Some(bar) = hovered {
                if self.search == bar.name {
                    self.search.clear();
                }
            }
        }
        // A right-click latches the bar under the pointer (a thread root or
        // empty space clears it), and the same hook menu as a report row
        // opens on it: Hook / Unhook, or its disassembly. The latch outlives
        // the click because the pointer leaves the bar for the menu.
        if secondary && pointer.is_some_and(|p| rect.contains(p)) {
            self.flame_menu = hovered
                .filter(|b| !b.is_thread)
                .map(|b| (b.function_id, b.name.clone(), b.module.clone()));
        }
        if let Some((function_id, name, module)) = self.flame_menu.clone() {
            let hooked = self.is_hooked(function_id);
            if let Some(action) = hook_menu(self.has_service(), &resp, function_id, hooked, 1) {
                self.apply_hook_action(action, function_id, &name, &module);
                self.flame_menu = None;
            }
        }
        if let Some(bar) = hovered {
            let text = format!("{}\n{} samples, {:.1}% of the selection", bar.name, bar.samples, bar.percent);
            // The bars are painted, not widgets, so there is no response to
            // hang a tooltip on: one at the pointer, as the scope tooltip.
            let _ = egui::Tooltip::always_open(
                ui.ctx().clone(),
                ui.layer_id(),
                egui::Id::new("perfr_flame_tip"),
                egui::PopupAnchor::Pointer,
            )
            .gap(12.0)
            .show(|ui| {
                ui.set_max_width(hover_box_width(ui.ctx().screen_rect().width()));
                ui.label(RichText::new(text).size(font));
            });
        }
        if let Some(name) = clicked {
            if !name.is_empty() {
                if self.search == name {
                    self.search.clear();
                } else {
                    self.search = name;
                }
            }
        }
    }

    /// A thread's name by tid alone, for rows that carry no pid.
    fn thread_label_by_tid(&self, tid: u32) -> String {
        self.thread_names
            .iter()
            .find(|((_, t), _)| *t == tid)
            .map(|(_, n)| n.clone())
            .or_else(|| self.intern.get(tid).map(str::to_string))
            .unwrap_or_else(|| tid.to_string())
    }

    /// Scope-local hook actions and a sampling report over its instances.
    fn paint_scope_menu(&mut self, ctx: &Context) {
        let Some((pick, pos)) = self.scope_menu else { return };
        let name = self.intern.get(pick.name_id).unwrap_or("scope").to_string();
        let mut close = false;
        let resp = egui::Area::new(egui::Id::new("perfr_scope_menu"))
            .order(egui::Order::Foreground)
            .fixed_pos(pos)
            .show(ctx, |ui| {
                Frame::popup(ui.style()).fill(theme::PANEL()).show(ui, |ui| {
                    ui.set_min_width(220.0);
                    ui.label(RichText::new(&name).color(theme::TEXT()).size(11.5));
                    ui.label(
                        RichText::new(format!("{} on thread {}", display_time_ns(pick.duration_ns), pick.tid))
                            .color(theme::MUTED())
                            .size(10.5),
                    );
                    ui.add_space(4.0);
                    // Hooking is for the next capture, which only a page with
                    // a service takes.
                    if !self.has_service() {
                    } else if let Some(function) = self.scope_function(pick.pid, &name) {
                        let hooked = self.is_hooked(function.function_id);
                        let item = ui.button(if hooked { "Unhook function" } else { "Hook function" });
                        note_ui_rect("menu:hook", item.rect);
                        if item.clicked() {
                            self.apply_hook_action(if hooked { HookAction::Unhook } else { HookAction::Hook },
                                function.function_id, &function.name, &function.module);
                            close = true;
                        }
                    } else {
                        ui.label(RichText::new("Select this process and load an unambiguous function symbol to hook it")
                            .color(theme::MUTED()).size(10.5));
                    }
                    let report_item = ui.button("Sampling report for this scope");
                    note_ui_rect("menu:report", report_item.rect);
                    if report_item.clicked() {
                        self.sample_sels.clear();
                        self.measure = None;
                        self.sampling_ranges.clear();
                        self.scope_report = Some((pick.name_id, name.clone()));
                        let tab = if matches!(self.report_tab, ReportTab::Live | ReportTab::Modules | ReportTab::Compare) {
                            ReportTab::Flat
                        } else {
                            self.report_tab
                        };
                        // Not `report_open` alone: behind a collapsed panel
                        // the report loaded where nobody could see it.
                        self.open_right_tab(tab);
                        self.request_reports();
                        close = true;
                    }
                    let highlight_item = ui.button("Highlight every instance");
                    note_ui_rect("menu:highlight", highlight_item.rect);
                    if highlight_item.clicked() {
                        self.search = name.clone();
                        close = true;
                    }
                    if ui.button("Cancel").clicked() {
                        close = true;
                    }
                });
            });
        let fresh = std::mem::replace(&mut self.scope_menu_fresh, false);
        if close || (!fresh && resp.response.clicked_elsewhere()) || ctx.input(|i| i.key_pressed(Key::Escape)) {
            self.scope_menu = None;
        }
    }

    /// `describe_selection`, with the thread named when one is selected.
    fn describe_selection_named(&self) -> String {
        if let Some((_, name)) = &self.scope_report {
            let instances = self.sampling.as_ref().map(|r| r.range_count).unwrap_or(0);
            return format!("scope {name}, {instances} instances");
        }
        let text = describe_selection(&self.sampling_ranges);
        if let [(_, _, Some(tid))] = self.sampling_ranges.as_slice() {
            // A range names only its tid; the thread table is keyed by
            // (pid, tid), and the pid is whichever process owns that tid.
            let name = self
                .thread_names
                .iter()
                .find(|((_, t), _)| t == tid)
                .map(|(_, n)| n.clone())
                .or_else(|| self.intern.get(*tid).map(str::to_string));
            if let Some(name) = name {
                return text.replacen(&format!("thread {tid}"), &format!("thread {tid} {name}"), 1);
            }
        }
        text
    }

    /// The span of the current selection, `(start, end)` in capture
    /// nanoseconds, over every committed range and the drag in progress.
    fn selection_span(&self) -> Option<(u64, u64)> {
        selection_span(&self.sample_ranges())
    }

    /// The thread whose track (header or any lane) is at `y`, for a
    /// selection that should cover that thread's samples alone. The
    /// scheduler, machine and process rows and the empty space give `None`:
    /// every thread, as C++ perfr's SelectCallstacks does when the pick is
    /// not a thread track.
    fn thread_at_y(&self, y: f32) -> Option<u32> {
        match self.tracks.hit_at_y(y)? {
            RowId::Thread(t) | RowId::Async(t) => Some(t.tid),
            RowId::Lane(k) if !k.is_scheduler() && !is_self_pid(k.pid) => Some(k.tid),
            _ => None,
        }
    }

    fn presets_window(&mut self, ctx: &Context) {
        if !self.presets.open { return; }
        let mut open = true;
        egui::Window::new("Instrumentation presets").open(&mut open)
            .default_width(520.0).default_pos(ctx.screen_rect().center() - Vec2::new(260.0, 180.0)).show(ctx, |ui| {
                ui.label("Save hooked functions as portable files. Load several to combine them.");
                ui.label("Selections apply to the next capture. No process IDs, addresses or directory paths are saved.");
                ui.horizontal(|ui| {
                    ui.label("Name");
                    let name = ui.text_edit_singleline(&mut self.presets.name);
                    note_ui_rect("preset:name", name.rect);
                    let save = ui.add_enabled(!self.selected_hooks.is_empty(), egui::Button::new("Save selection…"));
                    note_ui_rect("preset:save", save.rect);
                    if save.clicked() {
                        let catalogue = if self.functions_pid == self.selected_pid { self.functions.as_slice() } else { &[] };
                        let result = crate::presets::Preset::from_selection(&self.presets.name, &self.selected_hooks, catalogue)
                            .and_then(|p| crate::presets::save(&p));
                        self.presets.message = result.err().unwrap_or_default();
                    }
                });
                ui.horizontal(|ui| {
                    let load = ui.add_enabled(self.presets.import.is_none(), egui::Button::new("Load presets…"));
                    note_ui_rect("preset:load", load.rect);
                    if load.clicked() { self.presets.import = Some(crate::presets::open(ctx.clone())); }
                    let apply = ui.add_enabled(!self.presets.loaded.is_empty(), egui::Button::new("Apply again"));
                    note_ui_rect("preset:apply", apply.rect);
                    if apply.clicked() { self.presets.queue(); self.presets.message.clear(); }
                    if !self.presets.loaded.is_empty() && ui.button("Forget loaded presets").on_hover_text("Keep the current hooked selection, but stop reapplying these files when you change process").clicked() {
                        self.presets.loaded.clear();
                        self.presets.queue();
                    }
                });
                if self.presets.pending {
                    ui.label(if self.selected_pid.is_none() { "Select a process to resolve the loaded presets." }
                        else if self.symbols.status != "ready" { "Waiting for the selected process's symbols…" }
                        else { "Resolving preset functions…" });
                }
                if !self.presets.message.is_empty() {
                    let message = ui.label(&self.presets.message);
                    note_ui_rect("preset:error", message.rect);
                }
                let count = ui.label(format!(
                    "{} loaded preset(s) · {}",
                    self.presets.loaded.len(),
                    format_hooked_count(self.selected_hooks.len(), auto_hooked_count(&self.status.auto_profile_status)),
                ));
                note_ui_rect("preset:count", count.rect);
                egui::ScrollArea::vertical().max_height(350.0).show(ui, |ui| {
                    for report in &self.presets.reports {
                        let summary = format!("{}: {} matched, {} added, {} missing, {} ambiguous",
                            report.name, report.matched, report.added, report.missing.len(), report.ambiguous.len());
                        let row = ui.label(&summary);
                        note_ui_rect(&format!("preset:report:{summary}"), row.rect);
                        if !report.missing.is_empty() || !report.ambiguous.is_empty() {
                            ui.label("Unresolved functions were skipped; exact module and symbol names must match this build.");
                            ui.collapsing(format!("Details for {}", report.name), |ui| {
                                for (reason, entries) in [("Missing", &report.missing), ("Ambiguous", &report.ambiguous)] {
                                    for f in entries.iter().take(50) { ui.label(format!("{reason}: {} · {}", f.module, f.name)); }
                                    if entries.len() > 50 { ui.label(format!("{} more {reason} functions", entries.len() - 50)); }
                                }
                                if ui.button("Copy all unresolved functions").clicked() {
                                    let text = report.missing.iter().map(|f| format!("Missing: {} · {}", f.module, f.name))
                                        .chain(report.ambiguous.iter().map(|f| format!("Ambiguous: {} · {}", f.module, f.name)))
                                        .collect::<Vec<_>>().join("\n");
                                    ui.ctx().copy_text(text);
                                }
                            });
                        }
                    }
                });
            });
        self.presets.open = open;
    }

    /// The width of the widest core name of the scheduler's lanes, and of
    /// the widest whole label (the core, and the thread of it after a gap):
    /// where the thread column and the frequency column start. Measured
    /// when the machines or the lanes change, not for each lane of each
    /// frame.
    fn lane_label_widths(&mut self, ui: &Ui) -> (f32, f32) {
        let lanes = TrackStrip::scheduler_core_count_in(&self.index);
        let key = (self.machines.generation(), lanes, ui.ctx().pixels_per_point().to_bits());
        if let Some((_, widths)) = self.lane_label_w.filter(|(have, _)| *have == key) {
            return widths;
        }
        let font = FontId::new(10.5, FontFamily::Proportional);
        let width = |text: String| ui.painter().layout_no_wrap(text, font.clone(), theme::MUTED()).size().x;
        let (mut core_w, mut thread_w) = (0.0f32, 0.0f32);
        for row in self.tracks.rows() {
            if let RowId::Lane(key) = row.id {
                if key.is_scheduler() {
                    let lane = self.machines.lane(u16::from(key.extra));
                    core_w = core_w.max(width(lane.and_then(|lane| lane.core.clone()).unwrap_or_else(|| leaf_label(key))));
                    if let Some(thread) = lane.and_then(|lane| lane.thread.clone()) {
                        thread_w = thread_w.max(width(thread));
                    }
                }
            }
        }
        let label_w = if thread_w > 0.0 { core_w + LANE_THREAD_GAP + thread_w } else { core_w };
        self.lane_label_w = Some((key, (core_w, label_w)));
        (core_w, label_w)
    }

    /// What a slice says of the core it ran on: the lane's name where it
    /// has one (`C1 · T1`), then the kind, top frequency and level 3.
    fn core_line(&self, cpu: u16) -> Option<String> {
        let name = self.machines.lane(cpu).and_then(|lane| {
            let core = lane.core.as_deref()?;
            Some(match lane.thread.as_deref() {
                Some(thread) => format!("{core} · {thread}"),
                None => core.to_string(),
            })
        });
        match (name, self.core_marks.describe(cpu)) {
            (Some(name), Some(what)) => Some(format!("{name}, {what}")),
            (name, what) => name.or(what),
        }
    }

    fn cpu_menu(&mut self, ui: &mut Ui) {
        if ui.button("Copy CPU info").clicked() {
            ui.ctx().copy_text(self.machines.copy_text(self.core_marks.cores()));
            ui.close();
        }
        if let Some(url) = self.machines.search_model() {
            if ui.button("Search CPU model").clicked() {
                ui.ctx().open_url(egui::OpenUrl::new_tab(url));
                ui.close();
            }
        }
        // The page is this build's own, for a part its table knows: a link
        // that came in a capture is never opened.
        if let Some(url) = self.machines.product_page() {
            if ui.button("Product page").clicked() {
                ui.ctx().open_url(egui::OpenUrl::new_tab(url));
                ui.close();
            }
        }
    }

    /// The diagram opened from the scheduler header.
    fn cpu_window(&mut self, ctx: &Context) {
        if !self.cpu_diagram {
            return;
        }
        let mut open = self.cpu_diagram;
        let (machines, marks) = (&self.machines, self.core_marks.cores());
        egui::Window::new("CPU")
            .open(&mut open)
            .resizable(true)
            .collapsible(false)
            .default_width(680.0)
            .frame(Frame::window(&ctx.style()).fill(theme::RAIL()))
            .show(ctx, |ui| {
                ui.set_min_width(560.0);
                crate::machine::paint_cpu_panel(ui, machines, marks, 640.0);
            });
        self.cpu_diagram = open;
    }

    /// Version, commit, build date and, on a release build, the tag.
    /// The monospace line is exactly what `perfr --version` prints.
    fn about_window(&mut self, ctx: &Context) {
        if !self.about_open {
            return;
        }
        let mut open = self.about_open;
        egui::Window::new("About perfr")
            .open(&mut open)
            .resizable(false)
            .collapsible(false)
            .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
            .frame(Frame::window(&ctx.style()).fill(theme::RAIL()))
            .show(ctx, |ui| {
                ui.set_min_width(440.0);
                about_row(ui, "Version", &perfr_build_info::version_label_str());
                about_commit_row(ui, perfr_build_info::git_hash());
                about_row(ui, "Built", perfr_build_info::build_date());
                let tag = perfr_build_info::release_tag();
                if !tag.is_empty() {
                    about_row(ui, "Release", tag);
                }
                ui.add_space(8.0);
                ui.label(RichText::new("perfr --version").color(theme::MUTED()).size(10.5));
                ui.label(
                    RichText::new(perfr_build_info::version_line())
                        .font(FontId::monospace(11.0))
                        .color(theme::TEXT()),
                );
            });
        self.about_open = open;
    }

    /// The settings, one window behind the gear: the process and its
    /// symbols, what to collect, unwinding, hooks and what is hooked, then
    /// the interface knobs. What used to be a strip across the top and a
    /// second window for the knobs.
    fn tweaks_window(&mut self, ctx: &Context) {
        if !self.capture_open {
            return;
        }
        // A page on a capture file has no capture to set up, and nowhere
        // to keep a track order file. The interface knobs are its too:
        // the More menu offered this window there and nothing opened.
        let has_service = self.has_service();
        let before = self.ui_tweaks;
        let mut open = self.capture_open;
        egui::Window::new("Settings")
            .open(&mut open)
            .resizable(true)
            .default_width(760.0)
            .default_pos(Pos2::new(12.0, 48.0))
            .frame(Frame::window(&ctx.style()).fill(theme::RAIL()))
            .show(ctx, |ui| {
                if has_service {
                    self.capture_strip(ui);
                    ui.add_space(6.0);
                    ui.separator();
                    ui.add_space(2.0);
                }
                ui.horizontal(|ui| {
                    ui.add_space(8.0);
                    section_label(ui, "INTERFACE");
                });
                let t = &mut self.ui_tweaks;
                ui.label(RichText::new("Sampling report").color(theme::MUTED()).size(10.5));
                ui.add(egui::Slider::new(&mut t.report_row_gap, 0.0..=16.0).text("row gap"));
                ui.add(egui::Slider::new(&mut t.report_col_gap, 4.0..=40.0).text("column gap"));
                ui.add(egui::Slider::new(&mut t.report_font, 8.0..=18.0).text("font size"));
                ui.add(egui::Slider::new(&mut t.report_bar_w, 20.0..=160.0).text("bar width"));
                ui.add(egui::Slider::new(&mut t.report_indent, 0.0..=32.0).text("tree indent"));
                ui.add(
                    egui::Slider::new(&mut t.track_sort_every_s, 0.0..=10.0)
                        .step_by(0.25)
                        .text("activity sort every (s), 0 = off"),
                )
                .on_hover_text("Tracks are re-ordered by scope count, then sample count, so the busiest are on top. A section you rearrange by hand is left alone.");
                ui.add_space(6.0);
                ui.label(RichText::new("Tracks").color(theme::MUTED()).size(10.5));
                let mut scale = self.tracks.scale;
                if ui.add(egui::Slider::new(&mut scale, 0.5..=2.0).text("track scale")).changed() {
                    self.tracks.scale = scale;
                    self.relayout_tracks();
                }
                ui.add_space(6.0);
                if has_service {
                    self.track_order_control(ui, ctx);
                    ui.add_space(6.0);
                    self.remember_track_order_item(ui);
                    ui.add_space(6.0);
                }
                if ui.button("Reset").clicked() {
                    self.ui_tweaks = UiTweaks::default();
                }
            });
        if !open {
            self.capture_user = true;
        }
        self.capture_open = open;
        if self.ui_tweaks != before {
            self.ui_tweaks.save();
        }
    }

    fn tick_follow(&mut self, dt: f32, hold_window: bool) {
        if !self.follow && !self.in_self_pane {
            // Whatever stopped the follow, it is not on its way anywhere.
            self.follow_to_rest = false;
        }
        if !self.follow || self.live_edge_ns == 0 || hold_window {
            return;
        }
        let target_t1 = self.live_edge_ns as f64;
        let target_t0 = (target_t1 - FOLLOW_NS).max(0.0);
        let k = 1.0 - (-dt / 0.10).exp();
        self.t0 += (target_t0 - self.t0) * k as f64;
        self.t1 += (target_t1 - self.t1) * k as f64;
        // The ease converges but never arrives: a few nanoseconds a frame
        // for a second after the edge stops moving, each one a new window
        // and a full listing and upload of a still picture. Under an eighth
        // of a pixel, land.
        let px_ns = (self.t1 - self.t0).max(1.0) / self.view_width.max(1) as f64;
        if (target_t0 - self.t0).abs() < px_ns * 0.125 && (target_t1 - self.t1).abs() < px_ns * 0.125 {
            self.t0 = target_t0;
            self.t1 = target_t1;
        }
        let mut goal = (target_t0, target_t1);
        if let Some((c0, c1)) = self.content_span() {
            let (t0, t1) = clamp_window_contain(self.t0, self.t1, c0, c1);
            self.t0 = t0;
            self.t1 = t1;
            goal = clamp_window_contain(target_t0, target_t1, c0, c1);
        }
        // There, for a follow that was only going to the end: it stops, and
        // the page stops drawing for it.
        if self.follow_to_rest && !self.in_self_pane {
            let near = |at: f64, goal: f64| (goal - at).abs() < px_ns * 0.125;
            if near(self.t0, goal.0) && near(self.t1, goal.1) {
                (self.t0, self.t1) = goal;
                self.follow = false;
                self.follow_to_rest = false;
                self.needs_repaint = true;
            }
        }
    }

    fn story_name_lists(&self) -> (Vec<((u32, u32), String)>, Vec<(u32, String)>) {
        let mut threads = Vec::new();
        let mut pids = Vec::new();
        for row in self.tracks.rows() {
            match row.id {
                RowId::Thread(t) | RowId::Async(t) => {
                    threads.push(((t.pid, t.tid), self.thread_display_name(t.pid, t.tid)));
                    if !pids.contains(&t.pid) {
                        pids.push(t.pid);
                    }
                }
                RowId::Process(pid) if !pids.contains(&pid) => pids.push(pid),
                _ => {}
            }
        }
        let processes = pids.into_iter().map(|pid| (pid, self.process_asked_names(pid))).collect();
        (threads, processes)
    }

    fn content_ns(&self) -> Option<(u64, u64)> {
        self.content_span().map(|(a, b)| (a.max(0.0) as u64, b.max(0.0) as u64))
    }

    /// The story's `capture` URL, when the page did not already pass
    /// `?capture=`, a file is not already open, and nothing is recording.
    fn story_maybe_fetch_capture(&mut self) {
        if self.static_capture.is_some() || self.held_stream.is_local() || self.recording || self.status.capturing {
            let _ = self.story.take_capture_url();
            return;
        }
        if let Some(url) = self.story.take_capture_url() {
            self.net.fetch_capture(&url);
        }
    }

    fn story_drive(&mut self) {
        // Without a story there is nothing to drive, and the name lists
        // below are a string per thread row, every frame.
        if self.story.doc.is_none() {
            return;
        }
        let content = self.content_ns();
        let current = perfr_story::Camera { t0_ns: self.t0, t1_ns: self.t1, scroll_y: self.lane_scroll };
        let (threads, processes) = self.story_name_lists();
        let drive = self.story.drive(
            &self.tracks,
            content,
            current,
            |pid, tid| {
                threads
                    .iter()
                    .find(|((p, t), _)| *p == pid && *t == tid)
                    .map(|(_, name)| name.clone())
                    .unwrap_or_else(|| tid.to_string())
            },
            |pid| {
                processes
                    .iter()
                    .find(|(p, _)| *p == pid)
                    .map(|(_, name)| name.clone())
                    .unwrap_or_else(|| "process".into())
            },
        );
        if let Some(ops) = drive.tracks {
            for (track, collapsed) in ops {
                if let Some(id) = crate::story::resolve_row(
                    &self.tracks,
                    &track,
                    |pid, tid| {
                        threads
                            .iter()
                            .find(|((p, t), _)| *p == pid && *t == tid)
                            .map(|(_, name)| name.clone())
                            .unwrap_or_else(|| tid.to_string())
                    },
                    |pid| {
                        processes
                            .iter()
                            .find(|(p, _)| *p == pid)
                            .map(|(_, name)| name.clone())
                            .unwrap_or_else(|| "process".into())
                    },
                ) {
                    self.tracks.set_collapsed(id, collapsed);
                }
            }
        }
        if let Some(cam) = drive.camera {
            self.t0 = cam.t0_ns;
            self.t1 = cam.t1_ns.max(cam.t0_ns + 1.0);
            if let Some((a, b)) = self.content_span() {
                let (t0, t1) = clamp_window_contain(self.t0, self.t1, a, b);
                self.t0 = t0;
                self.t1 = t1;
            }
            self.follow = false;
            self.user_set_view = true;
            self.vscroll.cancel();
            self.pending_vscroll = Some(cam.scroll_y.max(0.0));
            self.needs_repaint = true;
        }
    }

    /// Load a story document. Used by the story preview example.
    pub fn load_story(&mut self, text: &str) -> Result<(), String> {
        self.story.load_text(text)?;
        self.follow = false;
        Ok(())
    }

    /// Start Play. The camera eases between steps.
    pub fn play_story(&mut self) {
        self.story.play();
        self.follow = false;
        self.needs_repaint = true;
    }

    /// Open About. The story preview uses this for the version screenshot.
    pub fn open_about(&mut self) {
        self.about_open = true;
        self.needs_repaint = true;
    }

    /// Open the step list and the edit row.
    pub fn open_story_editor(&mut self) {
        self.story.open_editor();
        self.needs_repaint = true;
    }

    /// A handful of scheduler lanes and one thread, so a story has tracks to
    /// land on. This is not a recording of box3d.
    pub fn seed_story_preview(&mut self) {
        use perfr_live_event::{kind, LiveEvent};
        let origin = 1_000_000_000u64;
        let window = 1_000_000_000u64;
        let slice = |core: u8, dur: u64| LiveEvent {
            start_ns: origin,
            duration_ns: dur,
            tid: 0,
            pid: 0,
            kind: kind::SCHEDULING_SLICE,
            depth: 0,
            extra: core,
            _pad: 0,
            name_id: 0,
        };
        for core in 0..8u8 {
            let dur = if core < 4 { window * 8 / 10 } else { window / 50 };
            self.index.insert(slice(core, dur));
        }
        self.intern.insert_id(42, "Step");
        self.index.insert(LiveEvent {
            start_ns: origin + window / 3,
            duration_ns: window / 5,
            tid: 1,
            pid: 7,
            kind: kind::API_SCOPE,
            depth: 0,
            extra: 0,
            _pad: 0,
            name_id: 42,
        });
        self.thread_names.insert((7, 1), "box3d".into());
        self.trace_processes.push(crate::net::ProcessJson {
            pid: 7,
            name: "box3d".into(),
            cpu: 0.0,
            path: String::new(),
        });
        self.live_edge_ns = origin + window;
        self.refresh_content_bounds();
        self.follow = false;
        self.user_set_view = true;
        self.needs_repaint = true;
    }

    fn story_add_step(&mut self) {
        if self.story.doc.is_none() {
            self.story.ensure_blank();
        }
        let id = self.story.doc.as_ref().map(crate::story::next_step_id).unwrap_or_else(|| "step-1".into());
        let n = self.story.doc.as_ref().map(|d| d.steps.len() + 1).unwrap_or(1);
        let view = self.story_view_now();
        let mut step = crate::story::step_from_view(&id, view);
        step.title = format!("Step {n}");
        self.story.push_step(step);
        self.story.open = true;
    }

    fn story_view_now(&self) -> perfr_story::View {
        use perfr_story::{Fit, Scroll, TrackRef, View};
        let mut expanded = Vec::new();
        let mut collapsed = Vec::new();
        for row in self.tracks.rows() {
            let track = match row.id {
                RowId::Scheduler => TrackRef::Scheduler,
                RowId::Process(pid) => TrackRef::Process { pid },
                RowId::Thread(t) => TrackRef::Thread { pid: t.pid, tid: t.tid },
                RowId::Async(t) => TrackRef::Async { pid: t.pid, tid: t.tid },
                RowId::Lane(_) | RowId::Machine(_) => continue,
            };
            if self.tracks.collapsed(row.id) {
                collapsed.push(track);
            } else {
                expanded.push(track);
            }
        }
        let mut focused = Vec::new();
        if let Some((pid, tid)) = self.selected_thread {
            focused.push(TrackRef::Thread { pid, tid });
        }
        View {
            t0_ns: Some(self.t0.max(0.0) as u64),
            t1_ns: Some((self.t1.max(self.t0 + 1.0)) as u64),
            fit: Some(Fit::Span),
            scroll: Some(Scroll::Y { y: self.lane_scroll }),
            expanded,
            collapsed,
            focused,
            ..View::default()
        }
    }

    fn story_hit_at(&self, pos: Pos2, body: Rect) -> Option<crate::story::Hit> {
        use perfr_story::TrackRef;
        if !body.contains(pos) {
            return None;
        }
        let y = pos.y - body.top();
        let row = self.tracks.hit_at_y(y)?;
        let track = match row {
            RowId::Scheduler => TrackRef::Scheduler,
            RowId::Process(pid) => TrackRef::Process { pid },
            RowId::Thread(t) => TrackRef::Thread { pid: t.pid, tid: t.tid },
            RowId::Async(t) => TrackRef::Async { pid: t.pid, tid: t.tid },
            RowId::Lane(k) if k.is_scheduler() => TrackRef::Scheduler,
            RowId::Lane(k) => TrackRef::Thread { pid: k.pid, tid: k.tid },
            RowId::Machine(_) => return None,
        };
        let placed = self.tracks.rows().iter().find(|r| r.id == row);
        let (row_y, row_h) = placed.map(|r| (r.y, r.height)).unwrap_or((y, 1.0));
        let frac = ((y - row_y) / row_h.max(1.0)).clamp(0.0, 1.0);
        Some(crate::story::Hit {
            time_ns: time_at_x(pos.x, body, self.t0, self.t1),
            track,
            y: frac,
        })
    }

    fn paint_story_overlays(&self, ui: &Ui, body: Rect) {
        let content = self.content_ns();
        self.story.paint(
            ui,
            body,
            &self.tracks,
            &self.index,
            &self.intern,
            content,
            self.t0,
            self.t1,
            |pid, tid| self.thread_display_name(pid, tid),
            |pid| self.process_asked_names(pid),
        );
    }
}

impl eframe::App for PerfrLiveApp {
    fn update(&mut self, ctx: &Context, _frame: &mut eframe::Frame) {
        self.presets.receive();
        self.now_s = ctx.input(|i| i.time);
        // Hover boxes wrap at egui's default 500 px, which turned a long
        // templated name into a tall, narrow column while most of the window
        // sat empty beside it. Let them use most of the width instead; the
        // box is still only as wide as its text needs.
        let tooltip_w = hover_box_width(ctx.screen_rect().width());
        if ctx.style().spacing.tooltip_width != tooltip_w {
            ctx.style_mut(|style| style.spacing.tooltip_width = tooltip_w);
        }
        self.pointer_readout = ctx.input(|i| {
            let p = &i.pointer;
            format!(
                "{{\"down\":{},\"pressed\":{},\"pos\":{},\"origin\":{},\"dragging\":{},\"grab\":{},\"w_user\":{}}}",
                p.primary_down(),
                p.primary_pressed(),
                p.latest_pos().map(|q| format!("[{:.0},{:.0}]", q.x, q.y)).unwrap_or("null".into()),
                p.press_origin().map(|q| format!("[{:.0},{:.0}]", q.x, q.y)).unwrap_or("null".into()),
                p.is_decidedly_dragging(),
                self.report_splitter_grab.map(|g| (g as i32).to_string()).unwrap_or("null".into()),
                self.report_w_user.map(|w| (w as i32).to_string()).unwrap_or("null".into())
            )
        });
        // The self-profile pane needs the same scopes the track injection does,
        // so a frame is instrumented when either wants it.
        let devf = DevFrame::begin(self.self_pane_open);
        {
            let _frame_scope = devf.scope(TID_UI, NAME_FRAME);
            let interaction = ctx.input(|i| {
                chrome_interaction(
                    i.pointer.any_down() || i.pointer.any_pressed() || i.pointer.any_released(),
                    !i.keys_down.is_empty(),
                    i.events.iter().any(|e| {
                        matches!(
                            e,
                            egui::Event::Text(_)
                                | egui::Event::Key { .. }
                                | egui::Event::MouseWheel { .. }
                                | egui::Event::PointerButton { .. }
                        )
                    }),
                )
            });
            if interaction {
                self.end_replay();
            }
            let search_sel_changed = self.last_dirty.is_none_or(|d| {
                d.selected != pick_key(self.selected)
                    || d.hover != pick_key(self.hover)
                    || (d.search == 0) == self.search_active()
            });
            self.idle_skip_chrome = skip_idle_chrome(
                self.wants_live_repaint() || self.needs_repaint || self.follow,
                interaction,
                search_sel_changed,
            );
            if !self.idle_skip_chrome {
                apply_perfr_visuals(ctx);
            }
            let dt_raw = ctx.input(|i| i.stable_dt);
            let dt = dt_raw.clamp(0.0, 0.05);
            self.note_fps(dt_raw);
            self.frame_period_s = ctx.input(|i| i.unstable_dt);
            {
                let (prepare_ns, paint_ns) = crate::timeline::take_gpu_times();
                self.last_gpu_prepare_us = prepare_ns as f32 / 1_000.0;
                self.last_gpu_paint_us = paint_ns as f32 / 1_000.0;
            }
            self.apply_layout(ctx);
            self.sync_fullscreen(ctx);
            self.take_dropped_traces(ctx);
            self.pump_trace_load();
            self.pump_baseline();
            {
                let _net = devf.scope(TID_NET, NAME_NET);
                {
                    let _drain = devf.scope(TID_NET, NAME_DRAIN_NET);
                    self.drain_net();
                    self.refresh_search();
                }
                // A live capture that just ended lands on the top-down call
                // tree by default -- "where did the time go" -- with the report
                // panel open. Detected on the falling edge of capturing here,
                // the signal that arrives reliably (CaptureStarted/Finished set
                // the flag outside apply_status's own transition tracking).
                let capturing_now = self.status.capturing || self.recording;
                if self.capture_was_active && !capturing_now && self.has_service() {
                    if (!self.report_open || self.report_collapsed) && !reduced_motion(ctx) {
                        self.report_reveal_start = Some(self.now_s);
                    }
                    self.report_tab = ReportTab::TopDown;
                    self.report_open = true;
                    if self.report_collapsed || self.report_w_last < REPORT_COLLAPSE_W {
                        self.report_collapsed = false;
                        self.report_w_override = Some(SAMPLING_PANEL_DEFAULT_W);
                    }
                    // The previous capture or selection can still have rows.
                    // Do not offer them for copying while the new report loads.
                    self.sampling = None;
                    self.tree = None;
                    self.scope_report = None;
                    self.local_sample_count = 0;
                    self.set_report_view(Default::default());
                    self.report_selection.clear();
                    self.show_whole_capture_report();
                    self.needs_repaint = true;
                }
                self.capture_was_active = capturing_now;
                // The capture timer: the capture clock when it is known (the
                // live edge past the start), the viewer's clock in between.
                let observed_s = (self.capture_start_ns > 0 && self.live_edge_ns > self.capture_start_ns)
                    .then(|| (self.live_edge_ns - self.capture_start_ns) as f64 / 1e9);
                capture_timer_tick(
                    &mut self.capture_timer,
                    capturing_now || self.status.demo,
                    observed_s,
                    self.now_s,
                );
                self.tick_eviction();
                {
                    let _follow = devf.scope(TID_UI, NAME_TICK_FOLLOW);
                    let steal = ctx.wants_keyboard_input();
                    let arrows_pan = self.selected.is_none();
                    let hold_window = !steal
                        && ctx.input(|i| {
                            is_time_zoom_gesture(
                                i.raw_scroll_delta.y,
                                i.zoom_delta(),
                                i.key_down(Key::W),
                                i.key_down(Key::S),
                            ) || any_time_pan_held(
                                i.key_down(Key::A),
                                i.key_down(Key::D),
                                i.key_down(Key::ArrowLeft),
                                i.key_down(Key::ArrowRight),
                                arrows_pan,
                            )
                        });
                    self.tick_follow(dt, hold_window);
                }
                let now = ctx.input(|i| i.time);
                let has_service = self.has_service();
                if has_service && now - self.last_status_request > 0.25 {
                    self.last_status_request = now;
                    self.net.get_status();
                }
                // A closed WebSocket is retried every couple of seconds, so a
                // restarted service picks the page back up on its own.
                if crate::frames::ws_retry_due(
                    has_service,
                    self.ws_ok,
                    self.ws_incompatible.is_some(),
                    now,
                    self.last_ws_retry_s,
                ) {
                    self.last_ws_retry_s = now;
                    self.net.reconnect_ws_if_closed();
                }
                // Symbols for the selected process, their status while they
                // load, and the hook search: every frame, throttled inside.
                // This used to run only while the socket was down, so a
                // selected process never had its symbols loaded.
                if has_service {
                    self.tick_capture_net(now);
                }
                if has_service
                    && should_poll_processes(now, self.last_process_request)
                {
                    self.last_process_request = now;
                    self.net.get_processes();
                }
                // Local WS index is the paint path. Hitting /api/timeline every
                // frame rebuilt the server index and pegged a core after Stop.
                if self.index.event_count() == 0
                    && self.trace_name.is_none()
                    && now - self.last_view_request > 0.1
                {
                    self.last_view_request = now;
                    let t0 = self.t0.max(0.0) as u64;
                    let t1 = (self.t1 as u64).max(t0 + 1);
                    self.net.pull_view(t0, t1, self.view_width.max(16));
                }
            }

            self.story.tick(dt * 1000.0);
            if self.story.needs_frames() {
                ctx.request_repaint();
            }
            let sat = safe_area_insets();
            {
                let _chrome = devf.scope(TID_UI, NAME_CHROME);
                let bar_h = if self.chrome_collapsed() || self.was_narrow {
                    32.0
                } else {
                    36.0
                };
                // `?chrome=compact` (an iframe) drops the transport bar; the
                // story bar below carries Share instead.
                if !self.story.compact {
                    egui::TopBottomPanel::top("perfr_transport")
                        .exact_height(bar_h + sat[0])
                        .frame(
                            Frame::new()
                                .fill(theme::PANEL())
                                .inner_margin(Margin {
                                    left: 4 + sat_i8(sat[3]),
                                    right: 4 + sat_i8(sat[1]),
                                    top: 4 + sat_i8(sat[0]),
                                    bottom: 4,
                                })
                                .stroke(Stroke::NONE)
                                .shadow(egui::Shadow {
                                    offset: [0, 2],
                                    blur: 10,
                                    spread: 0,
                                    color: Color32::from_black_alpha(80),
                                }),
                        )
                        .show(ctx, |ui| self.transport(ui));
                }
                if self.story.visible() {
                    let story_h = self.story.bar_height();
                    // A compact page has no transport bar: the two of its
                    // controls a reader of a story still wants ride at the
                    // right end of the story's.
                    let extras = if self.story.compact {
                        let on = self.fullscreen || self.immersive;
                        crate::story::BarExtras {
                            share: self.share_state(),
                            fullscreen: Some((on, fullscreen_hint(on))),
                        }
                    } else {
                        crate::story::BarExtras::default()
                    };
                    egui::TopBottomPanel::top("perfr_story")
                        .exact_height(story_h + sat[0] * f32::from(self.story.compact))
                        .frame(
                            Frame::new()
                                .fill(theme::PANEL())
                                .inner_margin(Margin {
                                    left: 6 + sat_i8(sat[3]),
                                    right: 6 + sat_i8(sat[1]),
                                    top: 4 + if self.story.compact { sat_i8(sat[0]) } else { 0 },
                                    bottom: 2,
                                })
                                .stroke(Stroke::NONE),
                        )
                        .show(ctx, |ui| {
                            let cmds = self.story.bar(ui, extras);
                            for cmd in cmds {
                                match cmd {
                                    crate::story::StoryCmd::AddStep => self.story_add_step(),
                                    crate::story::StoryCmd::Share => self.open_share(),
                                    crate::story::StoryCmd::Fullscreen(on) => self.set_fullscreen(ui.ctx(), on),
                                }
                            }
                        });
                    self.story.caption(ctx);
                }
            }

            if sat[2] > 0.5 {
                egui::TopBottomPanel::bottom("perfr_safe_bottom")
                    .exact_height(sat[2])
                    .show_separator_line(false)
                    .frame(Frame::new().fill(theme::RAIL()).inner_margin(0))
                    .show(ctx, |_| {});
            }

            self.refresh_sampling_report(ctx.input(|i| i.time));
            {
                let _report = devf.scope(TID_UI, NAME_REPORT_PANEL);
                self.sampling_panel(ctx);
            }
            self.tweaks_window(ctx);
            self.about_window(ctx);
            self.cpu_window(ctx);
            if self.host.share() {
                self.maybe_resume_share();
                self.share_window(ctx);
            }
            self.notice_window(ctx);
            self.story.windows(ctx);
            if self.host.service() {
                self.presets_window(ctx);
                self.bench_window(ctx);
            }
            self.paint_scope_menu(ctx);
            {
                let _pane = devf.scope(TID_UI, NAME_SELF_PANE);
                self.self_pane(ctx, dt, &devf);
            }
            self.publish_selection();

            self.log_ui.open_on_first_log(&self.index);
            if self.log_ui.open {
                let t0 = self.t0;
                let t1 = self.t1;
                egui::TopBottomPanel::bottom("perfr_logs")
                    .resizable(true)
                    .default_height(180.0)
                    .height_range(72.0..=480.0)
                    .show_separator_line(true)
                    .frame(Frame::new().fill(theme::PANEL()).inner_margin(8))
                    .show(ctx, |ui| {
                        if let Some(crate::logs::LogAction::Focus(ns)) =
                            crate::logs::show(ui, &mut self.log_ui, &self.index, &self.intern, t0, t1)
                        {
                            self.focus_log_time(ns);
                        }
                    });
            }

            egui::CentralPanel::default()
                .frame(Frame::new().fill(theme::CANVAS()).inner_margin(0))
                .show(ctx, |ui| self.timeline(ui, dt, &devf));
            self.publish_ui_rects();
            self.had_keyboard_focus = ctx.wants_keyboard_input();

            if self.settle_frames > 0 {
                self.settle_frames -= 1;
                ctx.request_repaint();
            }
            let wanted_in_s = self.repaint_in_s.take();
            if self.wants_live_repaint() || self.needs_repaint {
                self.needs_repaint = false;
                ctx.request_repaint();
            } else {
                // The page looks in ten times a second when nothing asks
                // for a frame, and sooner when something has said when it
                // will want one.
                let wait_s = wanted_in_s.map_or(IDLE_POLL_S, |s| s.clamp(0.0, IDLE_POLL_S));
                ctx.request_repaint_after(std::time::Duration::from_secs_f64(wait_s));
            }
        }
        let devf_counts = devf.worker_span_counts();
        let devf_origin = devf.origin_ns().unwrap_or(0);
        let scopes = devf.finish();
        if self.self_pane_open && !scopes.is_empty() {
            intern_self_names(&mut self.intern);
            self.self_profile.push_frame(
                &scopes,
                devf_origin,
                crate::self_pane::FrameStats {
                    fps: self.fps_ema.max(0.0),
                    prims: self.last_n_prims,
                    lanes_kept: self.last_n_lanes_kept,
                    lanes_reused: self.last_n_lanes_reused,
                    pool_threads: perfr_live_render::parallelism() as u32,
                    worker_kept: devf_counts.0,
                    worker_dropped: devf_counts.1,
                    frame_period_us: self.frame_period_s * 1e6,
                    outside_us: (self.frame_period_s * 1e6
                        - self.self_profile.last_frame_span_ns() as f32 / 1e3)
                        .max(0.0),
                    gpu_prepare_us: self.last_gpu_prepare_us,
                    gpu_paint_us: self.last_gpu_paint_us,
                },
            );
            // The pane's timeline: this frame's scopes on their absolute
            // clock (the frame origin plus each scope's offset), one lane
            // per viewer thread, plus the fps as a value lane. Kept to the
            // last minute.
            let live_edge = &mut self.self_tl.live_edge_ns;
            for sc in &scopes {
                let ev = LiveEvent {
                    start_ns: devf_origin.saturating_add(sc.start_rel_ns),
                    duration_ns: sc.duration_ns.max(1),
                    tid: sc.tid,
                    pid: VIEWER_PID,
                    kind: kind::API_SCOPE,
                    depth: sc.depth,
                    extra: 0,
                    _pad: 0,
                    name_id: sc.name_id,
                };
                *live_edge = (*live_edge).max(ev.end_ns());
                self.self_tl.index.insert(ev);
            }
            let (up_ns, up_bytes) = crate::timeline::last_instance_upload();
            for (name, v) in [
                (NAME_FPS, self.fps_ema.max(0.0)),
                (NAME_POOL_WAKE_US, self.last_pool_wake_us),
                (NAME_POOL_TAIL_US, self.last_pool_tail_us),
                (NAME_LISTING_INLINE, if self.listing_inline { 1.0 } else { 0.0 }),
                (NAME_N_PRIMS, self.last_n_prims as f32),
                (NAME_LANES_KEPT, self.last_n_lanes_kept as f32),
                (NAME_POOL_THREADS, perfr_live_render::parallelism() as f32),
                (NAME_WORKER_SPANS, devf_counts.0 as f32),
                (NAME_SPANS_DROPPED, devf_counts.1 as f32),
                (NAME_UPLOAD_INST_US, up_ns as f32 / 1_000.0),
                (NAME_UPLOAD_INST_BYTES, up_bytes as f32),
                (NAME_FRAME_PERIOD_US, self.frame_period_s * 1e6),
                (
                    NAME_OUTSIDE_FRAME_US,
                    (self.frame_period_s * 1e6 - self.self_profile.last_frame_span_ns() as f32 / 1e3).max(0.0),
                ),
                (NAME_GPU_PREPARE_US, self.last_gpu_prepare_us),
                (NAME_GPU_PAINT_US, self.last_gpu_paint_us),
                (NAME_WASM_MEM, wasm_mem_bytes().unwrap_or(0.0)),
            ] {
                self.self_tl.index.insert(LiveEvent::from_value(
                    devf_origin.max(1),
                    VIEWER_PID,
                    TID_STATS,
                    name,
                    v,
                ));
            }
            if self.self_profile.frames_seen() % 600 == 0 {
                let cutoff = self.self_tl.live_edge_ns.saturating_sub(SELF_TIMELINE_RETAIN_NS);
                self.self_tl.index.retain(|e| e.end_ns() >= cutoff);
            }
            // Content bounds, so fit-to-capture and the follow clamp know the
            // pane's extent.
            if let Some((a, b)) = self.self_tl.index.time_bounds() {
                if b > a {
                    self.self_tl.content_t0 = Some(a as f64);
                    self.self_tl.content_t1 = Some(b as f64);
                }
            }
            {
                self.self_profile.publish(
                    &self.intern,
                    self.index.event_count() as u64,
                    self.tracks.layout_gen(),
                    self.index.lane_gen(),
                );
            }
        }
    }
}

/// The reason the service gave for refusing a start, if `error` is its
/// answer to one. A request's error is all a refusal sends back: the line
/// `Net` makes of the path, the HTTP status and the reason.
fn refused_start(error: &str) -> Option<&str> {
    let answer = ["/api/capture/start: ", "/api/demo/start: ", "/api/bench/start: "]
        .iter()
        .find_map(|path| error.strip_prefix(path))?;
    let reason = match answer.split_once(' ') {
        Some((status, reason)) if status.len() == 3 && status.bytes().all(|b| b.is_ascii_digit()) => reason,
        _ => answer,
    };
    Some(reason.trim())
}

/// The hooked set as one number, whatever its order: what a sort by the
/// hooked column depends on besides the list.
fn hooked_fingerprint(hooks: &[FunctionHit]) -> u64 {
    use std::hash::{Hash, Hasher};
    hooks.iter().fold(hooks.len() as u64, |sum, hook| {
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        hook.function_id.hash(&mut hasher);
        sum.wrapping_add(hasher.finish())
    })
}

fn section(ui: &mut Ui, label: &str) {
    ui.add_space(16.0);
    ui.label(
        RichText::new(label)
            .family(fonts::medium())
            .size(10.0)
            .extra_letter_spacing(1.6)
            .color(theme::MUTED()),
    );
    ui.add_space(6.0);
}

/// The line over a thread's track: the scheme's text colour at a tenth, so
/// it is light on a dark scheme and dark on a light one, and in both a
/// shade of the track's own ground and not a rule across the page.
fn track_divider() -> Color32 {
    theme::TEXT().gamma_multiply(0.10)
}

fn row_process_wash(id: RowId, dragging: bool) -> Color32 {
    match id {
        RowId::Scheduler | RowId::Machine(_) => theme::RAIL(),
        RowId::Process(pid) => theme::process_track_wash_role(pid, theme::WashRole::Process),
        // By the owner's pid, never the host's: a guest keeps its own
        // process's tint, which is the first thing that says it is one.
        RowId::Thread(t) | RowId::Async(t) => {
            if dragging {
                theme::process_track_wash_role(t.pid, theme::WashRole::Process)
            } else {
                theme::process_track_wash(t.pid)
            }
        }
        RowId::Lane(key) if key.is_scheduler() => theme::TRACK(),
        RowId::Lane(key) => theme::process_track_wash_role(key.pid, theme::WashRole::Leaf),
    }
}

/// Case-insensitive, multi-token substring test: every whitespace-separated
/// token in `needle` must appear somewhere in `hay`. `needle` is assumed
/// already lower-cased (callers lower-case the filter once). An empty needle
/// matches. So "step world" matches "b3Step_World".
/// The tag a report puts after the name of a function that is not native
/// code, and what the tag says on hover; nothing for native code. The
/// language is what the service said of the frame (`perfr_live_event::
/// language`): a name is never read for it.
fn language_tag(language: &str) -> Option<(&'static str, &'static str)> {
    match perfr_live_event::language::named(language) {
        perfr_live_event::language::PYTHON => Some(("py", "A Python function, read from the interpreter")),
        _ => None,
    }
}

/// The tag is quieter than the name it follows: smaller, and in a gold
/// that reads on a dark panel and on a light one.
const LANGUAGE_TAG_COLOR: Color32 = Color32::from_rgb(0xC8, 0xA2, 0x44);
const LANGUAGE_TAG_SMALLER: f32 = 2.0;
/// Room a flat row keeps for it after the name, the gap included.
const LANGUAGE_TAG_W: f32 = 20.0;

fn contains_ci(hay: &str, needle: &str) -> bool {
    let hay = hay.to_lowercase();
    needle.split_whitespace().all(|token| hay.contains(token))
}

/// Whether a call-tree node, or anything under it, matches the filter.
fn tree_node_matches(node: &crate::net::TreeNodeJson, needle: &str) -> bool {
    contains_ci(&node.name, needle)
        || contains_ci(&node.module, needle)
        || node.children.iter().any(|c| tree_node_matches(c, needle))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HookAction {
    Hook,
    Unhook,
    /// Open the function's disassembly, with its source, in the Code tab.
    Disassemble,
}

/// Names in manual scopes are arbitrary labels. Never pick an arbitrary
/// overload/module when more than one function matches a captured name.
fn unique_named_function<'a>(name: &str, functions: impl Iterator<Item = &'a FunctionHit>) -> Option<FunctionHit> {
    let mut result: Option<FunctionHit> = None;
    for f in functions.filter(|f| f.function_id != 0 && f.name == name) {
        if result.as_ref().is_some_and(|old| old.function_id != f.function_id) { return None; }
        result = Some(f.clone());
    }
    result
}

/// Resolve the action before mutation so mixed selections get one operation.
fn row_hook_targets(action: HookAction, clicked: u64, selection: &std::collections::HashSet<u64>) -> Vec<u64> {
    if clicked == 0 { return Vec::new(); }
    if action == HookAction::Disassemble || !selection.contains(&clicked) {
        return vec![clicked];
    }
    let mut ids: Vec<_> = selection.iter().copied().filter(|id| *id != 0).collect();
    ids.sort_unstable();
    ids
}

/// Sort siblings, retaining original indices for expansion IDs and ancestry.
fn sorted_tree_indices(nodes: &[crate::net::TreeNodeJson], sort: (u8, bool), hooked: &std::collections::HashSet<u64>) -> Vec<usize> {
    let mut indices: Vec<_> = (0..nodes.len()).collect();
    indices.sort_by(|&a, &b| {
        let (a_node, b_node) = (&nodes[a], &nodes[b]);
        let ord = match sort.0 {
            0 => hooked.contains(&a_node.function_id).cmp(&hooked.contains(&b_node.function_id)),
            1 => a_node.inclusive_percent.total_cmp(&b_node.inclusive_percent),
            2 => a_node.exclusive.cmp(&b_node.exclusive),
            3 => a_node.of_parent_percent.total_cmp(&b_node.of_parent_percent),
            4 => cmp_ci(&a_node.name, &b_node.name),
            _ => cmp_ci(&a_node.module, &b_node.module),
        };
        (if sort.1 { ord.reverse() } else { ord }).then(a.cmp(&b))
    });
    indices
}

fn sort_header(ui: &mut Ui, name: &str, col: u8, sort: &mut (u8, bool), descending: bool, font: f32) {
    let active = sort.0 == col;
    let response = ui.add(egui::Label::new(RichText::new(format!("{name}   "))
        .color(if active { theme::ACCENT() } else { theme::TEXT() }).size(font - 0.5)).sense(Sense::click()));
    if active { paint_sort_arrow(ui, Pos2::new(response.rect.right() - 5.0, response.rect.center().y), sort.1); }
    note_ui_rect(&format!("sort:{name}"), response.rect);
    if response.on_hover_cursor(egui::CursorIcon::PointingHand).on_hover_text("Click to sort; click again to reverse").clicked() {
        toggle_sort(sort, col, descending);
    }
}

/// The right-click menu of a function in a report: hook it for dynamic
/// instrumentation, or unhook it. Not `offered` on a page with no capture
/// service: a hook arms on the next Record, and such a page has none. A function the service could not place
/// in a file (the vDSO, an imported capture) says so instead.
fn hook_menu(offered: bool, label: &egui::Response, function_id: u64, hooked: bool, count: usize) -> Option<HookAction> {
    if !offered {
        return None;
    }
    let mut action = None;
    label.context_menu(|ui| {
        if function_id == 0 {
            ui.label(RichText::new("Not hookable: no file offset for this function").color(theme::MUTED()).size(11.0));
            return;
        }
        let item = if count > 1 {
            ui.button(format!("{} {count} selected functions", if hooked { "Unhook" } else { "Hook" }))
        } else if hooked {
            ui.button("Unhook function")
        } else {
            ui.button("Hook function for dynamic instrumentation")
        };
        note_ui_rect("menu:hook", item.rect);
        if item.clicked() {
            action = Some(if hooked { HookAction::Unhook } else { HookAction::Hook });
            ui.close();
        }
        let code = ui.button("Show disassembly and source");
        note_ui_rect("menu:disassemble", code.rect);
        if code.clicked() {
            action = Some(HookAction::Disassemble);
            ui.close();
        }
    });
    action
}

/// A thin vertical rule between clusters of controls.
fn vsep(ui: &mut Ui) {
    ui.add_space(6.0);
    let (rect, _) = ui.allocate_exact_size(Vec2::new(1.0, 18.0), Sense::hover());
    ui.painter().line_segment(
        [rect.center_top(), rect.center_bottom()],
        Stroke::new(1.0, Color32::from_white_alpha(26)),
    );
    ui.add_space(6.0);
}

/// The small-caps label that names a group of controls.
fn section_label(ui: &mut Ui, text: &str) {
    ui.label(
        RichText::new(text)
            .family(fonts::medium())
            .size(9.5)
            .extra_letter_spacing(1.2)
            .color(theme::MUTED()),
    );
}

const RECORD_RED: Color32 = Color32::from_rgb(0xE0, 0x4A, 0x4A);

/// An icon-only button: a pill-sized box with a painted glyph. The label
/// names it for the harness and the tooltip says what it does; the font has
/// no glyphs for these, so they are drawn.
fn icon_button(ui: &mut Ui, label: &str, tip: &str, paint: fn(&egui::Painter, Rect, Color32)) -> egui::Response {
    let resp = ui
        .add(
            egui::Button::new(RichText::new(" ").size(1.0))
                .fill(theme::TRACK())
                .stroke(Stroke::new(1.0, theme::HAIR()))
                .min_size(Vec2::new(28.0, 22.0))
                .corner_radius(4),
        )
        .on_hover_text(tip);
    let color = if resp.hovered() { theme::TEXT() } else { theme::MUTED() };
    paint(ui.painter(), resp.rect, color);
    note_ui_rect(label, resp.rect);
    resp
}


/// The one primary action: a red dot to record, a square on red to stop.
/// The dot pulses while recording. Also the X key.
fn record_button(ui: &mut Ui, recording: bool) -> egui::Response {
    let label = if recording { "Stop" } else { "Record" };
    let resp = ui.add(
        egui::Button::new(RichText::new(" ").size(1.0))
            .fill(if recording { RECORD_RED } else { theme::TRACK() })
            .stroke(if recording { Stroke::NONE } else { Stroke::new(1.0, theme::HAIR()) })
            .min_size(Vec2::new(72.0, 24.0))
            .corner_radius(4),
    );
    let c = resp.rect.left_center() + Vec2::new(13.0, 0.0);
    ui.painter().text(
        c + Vec2::new(11.0, 0.0), Align2::LEFT_CENTER, label,
        FontId::new(12.0, fonts::medium()),
        if recording { Color32::WHITE } else { theme::TEXT() },
    );
    if recording {
        let t = ui.input(|i| i.time);
        let pulse = 0.55 + 0.45 * ((t * 3.0).sin() as f32 * 0.5 + 0.5);
        ui.painter().rect_filled(
            Rect::from_center_size(c, Vec2::splat(9.0)),
            1.5,
            Color32::from_white_alpha((235.0 * pulse) as u8),
        );
        ui.ctx().request_repaint_after(std::time::Duration::from_millis(50));
    } else {
        ui.painter().circle_filled(c, 5.0, RECORD_RED);
        if resp.hovered() {
            ui.painter().circle_stroke(c, 7.0, Stroke::new(1.0, theme::TEXT()));
        }
    }
    note_ui_rect(label, resp.rect);
    resp
}

/// Two overlapping sheets.
fn paint_copy_icon(painter: &egui::Painter, rect: Rect, color: Color32) {
    let c = rect.center();
    let s = Stroke::new(1.4, color);
    painter.rect_stroke(
        Rect::from_min_max(Pos2::new(c.x - 5.5, c.y - 6.5), Pos2::new(c.x + 2.0, c.y + 2.5)),
        1.0,
        s,
        StrokeKind::Inside,
    );
    painter.rect_stroke(
        Rect::from_min_max(Pos2::new(c.x - 2.0, c.y - 2.5), Pos2::new(c.x + 5.5, c.y + 6.5)),
        1.0,
        s,
        StrokeKind::Inside,
    );
}

/// A tick, shown in place of the copy icon once the link is on the clipboard.
fn paint_check_icon(painter: &egui::Painter, rect: Rect, color: Color32) {
    let c = rect.center();
    let s = Stroke::new(1.8, theme::ACCENT());
    let _ = color;
    painter.line_segment([Pos2::new(c.x - 5.0, c.y + 0.5), Pos2::new(c.x - 1.5, c.y + 4.0)], s);
    painter.line_segment([Pos2::new(c.x - 1.5, c.y + 4.0), Pos2::new(c.x + 6.0, c.y - 4.0)], s);
}

/// A tray with an arrow pointing down into it.
fn paint_save_icon(painter: &egui::Painter, rect: Rect, color: Color32) {
    let c = rect.center();
    let s = Stroke::new(1.5, color);
    painter.line_segment([Pos2::new(c.x, c.y - 6.0), Pos2::new(c.x, c.y + 2.0)], s);
    painter.line_segment([Pos2::new(c.x - 3.5, c.y - 1.5), Pos2::new(c.x, c.y + 2.0)], s);
    painter.line_segment([Pos2::new(c.x + 3.5, c.y - 1.5), Pos2::new(c.x, c.y + 2.0)], s);
    painter.line_segment([Pos2::new(c.x - 6.0, c.y + 2.0), Pos2::new(c.x - 6.0, c.y + 6.0)], s);
    painter.line_segment([Pos2::new(c.x - 6.0, c.y + 6.0), Pos2::new(c.x + 6.0, c.y + 6.0)], s);
    painter.line_segment([Pos2::new(c.x + 6.0, c.y + 6.0), Pos2::new(c.x + 6.0, c.y + 2.0)], s);
}

/// A gear: a ring with eight teeth and a hub.
fn paint_gear_icon(painter: &egui::Painter, rect: Rect, color: Color32) {
    let c = rect.center();
    let s = Stroke::new(1.5, color);
    painter.circle_stroke(c, 4.2, s);
    painter.circle_filled(c, 1.4, color);
    for i in 0..8 {
        let a = i as f32 * std::f32::consts::FRAC_PI_4;
        let (sin, cos) = a.sin_cos();
        painter.line_segment(
            [Pos2::new(c.x + cos * 4.6, c.y + sin * 4.6), Pos2::new(c.x + cos * 6.8, c.y + sin * 6.8)],
            s,
        );
    }
}

/// A bin: lid, body, two slats.
fn paint_clear_icon(painter: &egui::Painter, rect: Rect, color: Color32) {
    let c = rect.center();
    let s = Stroke::new(1.5, color);
    painter.line_segment([Pos2::new(c.x - 6.0, c.y - 4.0), Pos2::new(c.x + 6.0, c.y - 4.0)], s);
    painter.line_segment([Pos2::new(c.x - 2.0, c.y - 6.5), Pos2::new(c.x + 2.0, c.y - 6.5)], s);
    painter.line_segment([Pos2::new(c.x - 4.5, c.y - 4.0), Pos2::new(c.x - 3.5, c.y + 6.0)], s);
    painter.line_segment([Pos2::new(c.x + 4.5, c.y - 4.0), Pos2::new(c.x + 3.5, c.y + 6.0)], s);
    painter.line_segment([Pos2::new(c.x - 3.5, c.y + 6.0), Pos2::new(c.x + 3.5, c.y + 6.0)], s);
    painter.line_segment([Pos2::new(c.x - 1.5, c.y - 1.5), Pos2::new(c.x - 1.2, c.y + 4.0)], s);
    painter.line_segment([Pos2::new(c.x + 1.5, c.y - 1.5), Pos2::new(c.x + 1.2, c.y + 4.0)], s);
}

/// Joined buttons for one choice among a few: the selected one is filled.
/// Returns the index clicked, if any.
fn segmented(ui: &mut Ui, options: &[&str], selected: usize) -> Option<usize> {
    let mut clicked = None;
    ui.spacing_mut().item_spacing.x = 0.0;
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 0.0;
        let last = options.len().saturating_sub(1);
        for (i, label) in options.iter().enumerate() {
            let on = i == selected;
            let mut radius = egui::CornerRadius::ZERO;
            if i == 0 {
                radius.nw = 4;
                radius.sw = 4;
            }
            if i == last {
                radius.ne = 4;
                radius.se = 4;
            }
            let resp = ui.add(
                egui::Button::new(
                    RichText::new(*label)
                        .family(fonts::medium())
                        .size(11.0)
                        .color(if on { theme::CANVAS() } else { theme::TEXT() }),
                )
                .fill(if on { theme::ACCENT() } else { theme::TRACK() })
                .stroke(if on { Stroke::NONE } else { Stroke::new(1.0, theme::HAIR()) })
                .min_size(Vec2::new(0.0, 22.0))
                .corner_radius(radius),
            );
            note_ui_rect(label, resp.rect);
            if resp.clicked() && !on {
                clicked = Some(i);
            }
        }
    });
    ui.spacing_mut().item_spacing.x = 8.0;
    clicked
}

fn reduced_motion(ctx: &Context) -> bool {
    #[cfg(target_arch = "wasm32")]
    if let Some(query) = web_sys::window()
        .and_then(|window| window.match_media("(prefers-reduced-motion: reduce)").ok().flatten())
    {
        return query.matches();
    }
    ctx.style().animation_time <= 0.0
}

/// Keep the sampling views together when the tools need a second line.
fn report_tabs(ui: &mut Ui, tabs: &[ReportTab], selected: ReportTab) -> Option<ReportTab> {
    let mut clicked = None;
    let split = if ui.available_width() < 400.0 {
        4
    } else if tabs.len() > 8 {
        6
    } else {
        tabs.len()
    };
    for group in tabs.chunks(split) {
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 3.0;
            for &tab in group {
                let on = tab == selected;
                let text = RichText::new(tab.label()).family(fonts::medium()).size(12.0)
                    .color(if on { theme::CANVAS() } else { theme::TEXT() });
                let resp = ui.add(egui::Button::new(text)
                    .fill(if on { theme::ACCENT() } else { Color32::TRANSPARENT })
                    .stroke(Stroke::NONE)
                    .min_size(Vec2::new(0.0, 24.0))
                    .corner_radius(4));
                note_ui_rect(tab.label(), resp.rect);
                if resp.clicked() { clicked = Some(tab); }
            }
        });
    }
    clicked
}

/// The narrow bar's Record/Stop pill: the wider of the two labels.
const RECORD_PILL_W: f32 = 42.0;

fn pill(ui: &mut Ui, label: &str, selected: bool) -> egui::Response {
    pill_min_w(ui, label, selected, 0.0)
}

/// A [`pill`] at least `min_w` wide.
fn pill_min_w(ui: &mut Ui, label: &str, selected: bool, min_w: f32) -> egui::Response {
    let fill = if selected {
        theme::ACCENT()
    } else {
        theme::TRACK()
    };
    let text = if selected { theme::CANVAS() } else { theme::TEXT() };
    let resp = ui.add(
        egui::Button::new(
            RichText::new(label)
                .family(fonts::medium())
                .size(11.0)
                .color(text),
        )
        .fill(fill)
        .stroke(if selected {
            Stroke::NONE
        } else {
            Stroke::new(1.0, theme::HAIR())
        })
        .min_size(Vec2::new(min_w, 22.0))
        .corner_radius(4),
    );
    note_ui_rect(label, resp.rect);
    resp
}

thread_local! {
    /// The pills and track rows painted this frame, by label, for the
    /// `window.__perfr_ui` readout: the headless harness clicks a button or
    /// a thread header by name instead of by a pixel position that moves
    /// whenever the layout does.
    ///
    /// Held as the JSON it is published as, written in place: a list of
    /// labels and rectangles turned into text at the end of the frame was
    /// three allocations a row, for every row of the capture, every frame.
    static UI_RECTS: std::cell::RefCell<String> = const { std::cell::RefCell::new(String::new()) };
}

/// Writes text into a JSON string literal, escaped as JSON asks. Rust's
/// debug form, used before, writes `\u{1b}` and `\0` where JSON wants
/// `\u001b` and `\u0000`: one function name with a control character in
/// it and the whole readout no longer parsed.
struct JsonText<'a>(&'a mut String);

impl std::fmt::Write for JsonText<'_> {
    fn write_str(&mut self, text: &str) -> std::fmt::Result {
        for c in text.chars() {
            match c {
                '"' => self.0.push_str("\\\""),
                '\\' => self.0.push_str("\\\\"),
                '\n' => self.0.push_str("\\n"),
                '\r' => self.0.push_str("\\r"),
                '\t' => self.0.push_str("\\t"),
                c if (c as u32) < 0x20 || c == '\u{7f}' => {
                    let _ = write!(self.0, "\\u{:04x}", c as u32);
                }
                c => self.0.push(c),
            }
        }
        Ok(())
    }
}

/// `text` as a JSON string literal, quotes included.
fn json_str(text: &str) -> String {
    use std::fmt::Write;
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    let _ = JsonText(&mut out).write_str(text);
    out.push('"');
    out
}

/// A thread-state code (`perfr_live_event::thread_state`) as a short name and
/// a one-line description, for the hover tooltip over a thread-state bar.
fn thread_state_label(code: u8) -> (&'static str, &'static str) {
    use perfr_live_event::thread_state as ts;
    match code {
        ts::RUNNING => ("Running", "executing on a CPU"),
        ts::RUNNABLE => ("Runnable", "ready to run, waiting for a CPU"),
        ts::INTERRUPTIBLE_SLEEP => ("Sleeping", "interruptible sleep — waiting on I/O, a lock or an event"),
        ts::UNINTERRUPTIBLE_SLEEP => ("Uninterruptible sleep", "in a syscall that cannot be interrupted, usually disk or DMA"),
        ts::STOPPED => ("Stopped", "suspended by job control (SIGSTOP)"),
        ts::TRACED => ("Traced", "stopped under a debugger"),
        ts::DEAD => ("Dead", "exiting"),
        ts::ZOMBIE => ("Zombie", "exited, waiting to be reaped"),
        ts::PARKED => ("Parked", "a kernel thread, parked"),
        ts::IDLE => ("Idle", "an idle kernel task"),
        _ => ("Unknown", "unrecognised state code"),
    }
}

/// The Live tab's "type" column legend, shown on hover.
const INSTRUMENTATION_TYPE_LEGEND: &str = "Instrumentation type\n\
    D — dynamic: a function hooked with Frida or a kernel uprobe, no recompile\n\
    MS — manual scope: perfr_start / perfr_stop in the code\n\
    MA — manual async: an async span drawn on its own track";

fn about_row(ui: &mut Ui, label: &str, value: &str) {
    ui.horizontal(|ui| {
        ui.add_sized([72.0, 18.0], egui::Label::new(RichText::new(label).color(theme::MUTED()).size(12.0)));
        ui.label(RichText::new(value).font(FontId::monospace(12.0)).color(theme::TEXT()));
    });
}

fn about_commit_row(ui: &mut Ui, hash: &str) {
    ui.horizontal(|ui| {
        ui.add_sized([72.0, 18.0], egui::Label::new(RichText::new("Commit").color(theme::MUTED()).size(12.0)));
        if let Some(url) = perfr_build_info::commit_url(hash) {
            let link = ui
                .add(
                    egui::Button::new(
                        RichText::new(hash).font(FontId::monospace(12.0)).color(theme::ACCENT()).underline(),
                    )
                    .frame(false)
                    .min_size(Vec2::ZERO),
                )
                .on_hover_text("Open this commit on GitHub");
            if link.clicked() {
                ui.ctx().open_url(egui::OpenUrl::new_tab(url));
            }
        } else {
            ui.label(RichText::new(hash).font(FontId::monospace(12.0)).color(theme::TEXT()));
        }
    });
}

pub(crate) fn note_ui_rect(label: &str, rect: Rect) {
    note_ui_rect_fmt(format_args!("{label}"), rect);
}

/// [`note_ui_rect`] for a label made of parts, without building it first.
fn note_ui_rect_fmt(label: std::fmt::Arguments<'_>, rect: Rect) {
    use std::fmt::Write;
    UI_RECTS.with(|v| {
        let out = &mut *v.borrow_mut();
        out.push_str(if out.is_empty() { "[[\"" } else { ",[\"" });
        let _ = JsonText(out).write_fmt(label);
        let _ = write!(
            out,
            "\",{:.0},{:.0},{:.0},{:.0}]",
            rect.left(),
            rect.top(),
            rect.width(),
            rect.height()
        );
    });
}

/// The geometry of a list laid out by hand, one `allocate_exact_size` per
/// row: each row is `row_h` tall and the layout puts an item spacing after
/// it, so row `k` starts `k * pitch` below the first.
///
/// The lists took the row height for that distance. Which rows are in view,
/// how much room the rows out of view are given, and which row a drag is
/// over were all computed three pixels a row short: a drag over five rows
/// selected seven, and further down a long list the rows drawn were not
/// the ones the scroll bar pointed at.
#[derive(Clone, Copy)]
struct RowPitch {
    pitch: f32,
    spacing: f32,
}

impl RowPitch {
    fn new(ui: &Ui, row_h: f32) -> Self {
        let spacing = ui.spacing().item_spacing.y;
        RowPitch { pitch: row_h + spacing, spacing }
    }

    /// The rows `first..last` that `clip` shows, of `len` rows starting at `top`.
    fn in_view(self, clip: Rect, top: f32, len: usize) -> (usize, usize) {
        let first = ((clip.top() - top) / self.pitch).floor().max(0.0) as usize;
        let last = (((clip.bottom() - top) / self.pitch).ceil().max(0.0) as usize + 1).min(len);
        (first.min(last), last)
    }

    /// Room for `rows` rows that are not drawn: with the spacing the layout
    /// adds after it, exactly what the rows would have taken.
    fn skip(self, ui: &mut Ui, width: f32, rows: usize) {
        if rows > 0 {
            ui.allocate_exact_size(Vec2::new(width, rows as f32 * self.pitch - self.spacing), Sense::hover());
        }
    }
}

/// A click on a column header: the same column flips the direction, a new
/// one takes its natural direction (`desc_first` for numbers and ticks).
fn toggle_sort(sort: &mut (u8, bool), col: u8, desc_first: bool) {
    *sort = if sort.0 == col { (col, !sort.1) } else { (col, desc_first) };
}

/// A small triangle: down for descending, up for ascending.
fn paint_sort_arrow(ui: &Ui, at: Pos2, desc: bool) {
    let (w, h) = (3.5, 3.5);
    let pts = if desc {
        vec![Pos2::new(at.x - w, at.y - h * 0.5), Pos2::new(at.x + w, at.y - h * 0.5), Pos2::new(at.x, at.y + h * 0.5)]
    } else {
        vec![Pos2::new(at.x - w, at.y + h * 0.5), Pos2::new(at.x + w, at.y + h * 0.5), Pos2::new(at.x, at.y - h * 0.5)]
    };
    ui.painter().add(egui::Shape::convex_polygon(pts, theme::TEXT(), Stroke::NONE));
}

/// Case-insensitive ordering without allocating a lowercase copy per
/// comparison: a sort of a few thousand rows runs this tens of thousands of
/// times a frame while the header is clicked.
fn cmp_ci(a: &str, b: &str) -> std::cmp::Ordering {
    a.chars()
        .map(|c| c.to_ascii_lowercase())
        .cmp(b.chars().map(|c| c.to_ascii_lowercase()))
}

/// The hooked checkbox of a hand-laid report row: a 12 px box, ticked in
/// the accent when hooked.
fn paint_hook_box(ui: &Ui, cell: Rect, hooked: bool) {
    let box_r = Rect::from_center_size(cell.center(), Vec2::splat(12.0));
    ui.painter().rect(
        box_r,
        2.0,
        if hooked { theme::ACCENT() } else { theme::INPUT() },
        Stroke::new(1.0, if hooked { theme::ACCENT() } else { theme::MUTED() }),
        StrokeKind::Inside,
    );
    if hooked {
        ui.painter().line_segment(
            [Pos2::new(box_r.left() + 3.0, box_r.center().y), Pos2::new(box_r.center().x, box_r.bottom() - 3.0)],
            Stroke::new(1.5, theme::CANVAS()),
        );
        ui.painter().line_segment(
            [Pos2::new(box_r.center().x, box_r.bottom() - 3.0), Pos2::new(box_r.right() - 2.0, box_r.top() + 3.0)],
            Stroke::new(1.5, theme::CANVAS()),
        );
    }
}

/// `percent_bar` painted at a given rect, for rows laid out by hand.
fn paint_percent_bar(ui: &Ui, rect: Rect, percent: f64, strong: bool) {
    let painter = ui.painter();
    painter.rect_filled(rect, 2.0, theme::INPUT());
    let fraction = (percent / 100.0).clamp(0.0, 1.0) as f32;
    if fraction > 0.0 {
        let mut filled = rect;
        filled.set_width(rect.width() * fraction);
        painter.rect_filled(
            filled,
            2.0,
            theme::INPUT().lerp_to_gamma(theme::ACCENT(), if strong { 0.32 } else { 0.16 }),
        );
    }
    painter.text(
        rect.right_center() - Vec2::new(5.0, 0.0),
        egui::Align2::RIGHT_CENTER,
        format!("{percent:.1}%"),
        FontId::monospace(11.0),
        theme::TEXT(),
    );
}

/// Empties this frame's rectangles into a JSON text.
fn take_ui_rects_json() -> String {
    let mut out = UI_RECTS.with(|v| std::mem::take(&mut *v.borrow_mut()));
    if out.is_empty() {
        out.push('[');
    }
    out.push(']');
    out
}

/// CSS px (visual viewport). egui `screen_rect` is points and follows
/// `pixels_per_point`, so a 390 CSS-px iPhone at 3× DPR looks like 1170
/// and would keep the 196 px desktop track column.
fn css_viewport_width(ctx: &Context) -> f32 {
    #[cfg(target_arch = "wasm32")]
    {
        if let Some(w) = web_sys::window()
            .and_then(|win| win.visual_viewport())
            .map(|vv| vv.width() as f32)
            .filter(|w| w.is_finite() && *w > 1.0)
        {
            return w;
        }
        if let Some(w) = web_sys::window()
            .and_then(|win| win.inner_width().ok())
            .and_then(|v| v.as_f64())
            .map(|w| w as f32)
            .filter(|w| w.is_finite() && *w > 1.0)
        {
            return w;
        }
    }
    ctx.screen_rect().width()
}

fn is_narrow_width(width: f32) -> bool {
    width < NARROW_MAX_PX
}

fn header_w_for(width: f32) -> f32 {
    if is_narrow_width(width) {
        (width * 0.24).clamp(HEADER_W_NARROW_MIN, HEADER_W_NARROW_MAX)
    } else {
        HEADER_W_WIDE
    }
}

fn chrome_collapsed(immersive: bool, fullscreen: bool, narrow: bool) -> bool {
    immersive || (fullscreen && narrow)
}

fn sat_i8(v: f32) -> i8 {
    v.round().clamp(0.0, 120.0) as i8
}

#[cfg(any(target_arch = "wasm32", test))]
fn parse_css_px(s: &str) -> f32 {
    s.trim()
        .trim_end_matches("px")
        .trim()
        .parse::<f32>()
        .unwrap_or(0.0)
        .max(0.0)
}

/// `[top, right, bottom, left]` from `env(safe-area-inset-*)`.
fn safe_area_insets() -> [f32; 4] {
    #[cfg(target_arch = "wasm32")]
    {
        let Some(window) = web_sys::window() else {
            return [0.0; 4];
        };
        let Some(el) = window.document().and_then(|d| d.document_element()) else {
            return [0.0; 4];
        };
        let Ok(Some(style)) = window.get_computed_style(&el) else {
            return [0.0; 4];
        };
        let px = |name: &str| {
            style
                .get_property_value(name)
                .ok()
                .map(|s| parse_css_px(&s))
                .unwrap_or(0.0)
        };
        [px("--sat"), px("--sar"), px("--sab"), px("--sal")]
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        [0.0; 4]
    }
}

/// What the fullscreen button does, for its hover text.
fn fullscreen_hint(on: bool) -> &'static str {
    if on {
        "Exit fullscreen"
    } else if !fullscreen_api_enabled() && page_is_framed() {
        "Open in a tab of its own (this frame may not go fullscreen)"
    } else {
        "Enter fullscreen"
    }
}

/// Whether the page is shown inside another page's frame.
fn page_is_framed() -> bool {
    #[cfg(target_arch = "wasm32")]
    {
        let Some(window) = web_sys::window() else {
            return false;
        };
        // `parent` is the window itself at the top; reading it across
        // origins is allowed, and a failure to can only mean a frame.
        match window.parent() {
            Ok(Some(parent)) => !js_sys::Object::is(&parent, &window),
            Ok(None) => false,
            Err(_) => true,
        }
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        false
    }
}

fn open_page_in_new_tab() {
    #[cfg(target_arch = "wasm32")]
    {
        if let Some(window) = web_sys::window() {
            if let Ok(href) = window.location().href() {
                let _ = window.open_with_url_and_target(&href, "_blank");
            }
        }
    }
}

fn fullscreen_api_enabled() -> bool {
    #[cfg(target_arch = "wasm32")]
    {
        wasm_fullscreen_flag("fullscreenEnabled") || wasm_fullscreen_flag("webkitFullscreenEnabled")
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        true
    }
}

#[cfg(target_arch = "wasm32")]
fn wasm_fullscreen_flag(name: &str) -> bool {
    let Some(doc) = web_sys::window().and_then(|w| w.document()) else {
        return false;
    };
    let v = wasm_bindgen::JsValue::from(doc);
    js_sys::Reflect::get(&v, &wasm_bindgen::JsValue::from_str(name))
        .ok()
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
}

#[cfg(target_arch = "wasm32")]
fn wasm_call(target: &wasm_bindgen::JsValue, name: &str) -> bool {
    use wasm_bindgen::JsCast;
    let Ok(f) = js_sys::Reflect::get(target, &wasm_bindgen::JsValue::from_str(name)) else {
        return false;
    };
    let Ok(f) = f.dyn_into::<js_sys::Function>() else {
        return false;
    };
    f.call0(target).is_ok()
}

#[cfg(target_arch = "wasm32")]
fn request_any_fullscreen(el: &web_sys::Element) -> bool {
    let v = wasm_bindgen::JsValue::from(el.clone());
    wasm_call(&v, "requestFullscreen")
        || wasm_call(&v, "webkitRequestFullscreen")
        || wasm_call(&v, "webkitRequestFullScreen")
}

#[cfg(target_arch = "wasm32")]
fn exit_any_fullscreen(doc: &web_sys::Document) {
    let v = wasm_bindgen::JsValue::from(doc.clone());
    if !wasm_call(&v, "exitFullscreen") {
        let _ = wasm_call(&v, "webkitExitFullscreen");
    }
}

fn page_is_fullscreen(ctx: &Context) -> bool {
    #[cfg(target_arch = "wasm32")]
    {
        let _ = ctx;
        let Some(doc) = web_sys::window().and_then(|w| w.document()) else {
            return false;
        };
        if doc.fullscreen_element().is_some() {
            return true;
        }
        let v = wasm_bindgen::JsValue::from(doc);
        js_sys::Reflect::get(
            &v,
            &wasm_bindgen::JsValue::from_str("webkitFullscreenElement"),
        )
        .ok()
        .map(|el| !el.is_null() && !el.is_undefined())
        .unwrap_or(false)
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        ctx.input(|i| i.viewport().fullscreen.unwrap_or(false))
    }
}

fn set_page_fullscreen(ctx: &Context, on: bool) {
    ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(on));
    #[cfg(target_arch = "wasm32")]
    {
        let Some(doc) = web_sys::window().and_then(|w| w.document()) else {
            return;
        };
        if on {
            let mut tried = false;
            if let Some(el) = doc.document_element() {
                tried = request_any_fullscreen(&el);
            }
            if !tried {
                if let Some(body) = doc.body() {
                    let el: web_sys::Element = body.into();
                    tried = request_any_fullscreen(&el);
                }
            }
            if !tried {
                if let Some(el) = doc.get_element_by_id("the_canvas_id") {
                    let _ = request_any_fullscreen(&el);
                }
            }
        } else {
            exit_any_fullscreen(&doc);
        }
    }
}

/// A chip at the top of the lanes naming something that narrows the view,
/// with a cross; returns its width and whether it was clicked. `right` is
/// the x its right edge sits at, so several line up leftwards.
fn paint_focus_chip(ui: &Ui, area: Rect, right: f32, text: &str, id: &str) -> (f32, bool) {
    if !area.is_finite() || area.width() < 24.0 {
        return (0.0, false);
    }
    let font = FontId::monospace(11.0);
    let galley = ui.fonts(|f| f.layout_no_wrap(text.to_string(), font, theme::TEXT()));
    let pad = Vec2::new(6.0, 3.0);
    // Room for a painted cross after the text: the WASM font atlas has no
    // multiplication sign and renders one as a box.
    const CROSS_W: f32 = 14.0;
    let size = galley.size() + pad * 2.0 + Vec2::new(CROSS_W, 0.0);
    let rect = Rect::from_min_size(Pos2::new(right - size.x, area.top() + 6.0), size);
    if !area.intersects(rect) {
        return (0.0, false);
    }
    let resp = ui.interact(rect, egui::Id::new(id), Sense::click());
    let painter = ui.ctx().layer_painter(egui::LayerId::new(
        egui::Order::Foreground,
        egui::Id::new(id).with("paint"),
    ));
    let fill = if resp.hovered() { theme::ACCENT() } else { Color32::from_black_alpha(160) };
    painter.rect_filled(rect, 3.0, fill);
    painter.rect_stroke(rect, 3.0, Stroke::new(1.0, theme::ACCENT()), StrokeKind::Inside);
    let ink = if resp.hovered() { theme::PANEL() } else { theme::TEXT() };
    painter.galley(rect.min + pad, galley, ink);
    let c = Pos2::new(rect.right() - pad.x - 4.0, rect.center().y);
    painter.line_segment([Pos2::new(c.x - 3.0, c.y - 3.0), Pos2::new(c.x + 3.0, c.y + 3.0)], Stroke::new(1.3, ink));
    painter.line_segment([Pos2::new(c.x - 3.0, c.y + 3.0), Pos2::new(c.x + 3.0, c.y - 3.0)], Stroke::new(1.3, ink));
    let resp = resp.on_hover_text("Click, or press Escape, to show everything again");
    (size.x, resp.clicked())
}


fn format_rate(bps: f32) -> String {
    if bps >= 1_000_000.0 {
        format!("{:.2} MB/s", bps / 1_000_000.0)
    } else if bps >= 1_000.0 {
        format!("{:.0} KB/s", bps / 1_000.0)
    } else {
        format!("{:.0} B/s", bps.max(0.0))
    }
}

fn fullscreen_pill(ui: &mut Ui, on: bool) -> egui::Response {
    let fill = if on { theme::ACCENT() } else { theme::TRACK() };
    let resp = ui
        .add(
            egui::Button::new(RichText::new(" ").size(1.0))
                .fill(fill)
                .stroke(if on {
                    Stroke::NONE
                } else {
                    Stroke::new(1.0, theme::HAIR())
                })
                .min_size(Vec2::new(28.0, 22.0))
                .corner_radius(4),
        )
        .on_hover_text(if on {
            "Exit fullscreen"
        } else {
            "Enter fullscreen"
        });
    let color = if on {
        theme::CANVAS()
    } else if resp.hovered() {
        theme::TEXT()
    } else {
        theme::MUTED()
    };
    paint_fullscreen_icon(ui.painter(), resp.rect, on, color);
    note_ui_rect("Fullscreen", resp.rect);
    resp
}

fn paint_fullscreen_icon(painter: &egui::Painter, rect: Rect, compressed: bool, color: Color32) {
    let stroke = Stroke::new(1.35, color);
    let box_r = Rect::from_center_size(rect.center(), Vec2::splat(11.0));
    let arm = 3.4;
    let corners = if compressed {
        let inner = box_r.shrink(2.2);
        [
            (inner.left_top(), -1.0, -1.0),
            (inner.right_top(), 1.0, -1.0),
            (inner.left_bottom(), -1.0, 1.0),
            (inner.right_bottom(), 1.0, 1.0),
        ]
    } else {
        [
            (box_r.left_top(), 1.0, 1.0),
            (box_r.right_top(), -1.0, 1.0),
            (box_r.left_bottom(), 1.0, -1.0),
            (box_r.right_bottom(), -1.0, -1.0),
        ]
    };
    for (origin, dx, dy) in corners {
        painter.line_segment([origin, origin + Vec2::new(dx * arm, 0.0)], stroke);
        painter.line_segment([origin, origin + Vec2::new(0.0, dy * arm)], stroke);
    }
}

fn value_lane_name(index: &TrackIndex, intern: &InternTable, key: LaneKey) -> String {
    if let Some(lane) = index.lane(key) {
        if let Some(e) = lane.events().last() {
            if let Some(n) = intern.get(e.name_id) {
                return n.to_string();
            }
        }
    }
    intern
        .get(key.tid)
        .map(str::to_string)
        .unwrap_or_else(|| leaf_label(key))
}

fn latest_value_label(index: &TrackIndex, key: LaneKey, intern: &InternTable) -> String {
    let Some(lane) = index.lane(key) else {
        return String::new();
    };
    let Some(e) = lane.events().last() else {
        return String::new();
    };
    let Some(v) = e.value_f32() else {
        return String::new();
    };
    if intern.get(e.name_id) == Some("wasm_mem") {
        return fmt_bytes(v);
    }
    if intern.get(e.name_id) == Some("fps") {
        return format!("{v:.1}");
    }
    format!("{v:.2}")
}

fn fmt_bytes(bytes: f32) -> String {
    let mib = bytes / (1024.0 * 1024.0);
    if mib >= 1.0 {
        format!("{mib:.1} MiB")
    } else {
        format!("{bytes:.0} B")
    }
}

fn wasm_mem_bytes() -> Option<f32> {
    #[cfg(target_arch = "wasm32")]
    {
        Some(core::arch::wasm32::memory_size(0) as f32 * 65536.0)
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let ok = std::fs::read_to_string("/proc/self/statm").ok()?;
        let pages = ok.split_whitespace().next()?.parse::<f32>().ok()?;
        Some(pages * 4096.0)
    }
}

const VALUE_STROKE_PX: f32 = 1.3;
const VALUE_TICK_PTS: f32 = 4.0;

/// Last sample in each rounded device-pixel column (step-after). One x → one y.
fn bucket_last_per_device_px(samples: &[(f32, f32)], pixels_per_point: f32) -> Vec<(f32, f32)> {
    let ppp = pixels_per_point.max(1e-6);
    let mut out: Vec<(i32, f32)> = Vec::new();
    for &(x, v) in samples {
        let px = (x * ppp).round() as i32;
        if let Some(last) = out.last_mut() {
            if last.0 == px {
                last.1 = v;
                continue;
            }
        }
        out.push((px, v));
    }
    out.into_iter()
        .map(|(px, v)| (px as f32 / ppp, v))
        .collect()
}

/// Hold-then-jump corners: `(x0,y0) → (x1,y0) → (x1,y1) → …`. No interpolation.
/// A single sample is a short horizontal tick.
fn step_graph_points(samples: &[(f32, f32)], tick: f32) -> Vec<(f32, f32)> {
    match samples {
        [] => Vec::new(),
        &[(x, y)] => vec![(x - tick, y), (x + tick, y)],
        _ => {
            let mut out = Vec::with_capacity(samples.len() * 2);
            out.push(samples[0]);
            for w in samples.windows(2) {
                let (_, y0) = w[0];
                let (x1, y1) = w[1];
                out.push((x1, y0));
                if y1 != y0 {
                    out.push((x1, y1));
                }
            }
            out
        }
    }
}

fn value_extent(samples: &[(f32, f32)]) -> (f32, f32) {
    let mut min_v = samples[0].1;
    let mut max_v = samples[0].1;
    for &(_, v) in samples {
        min_v = min_v.min(v);
        max_v = max_v.max(v);
    }
    if (max_v - min_v).abs() < 1e-6 {
        max_v = min_v + 1.0;
    }
    (min_v, max_v)
}

/// The values at the bottom and the top of a graph. A graph spans what is
/// in view, so a small change fills the lane. A Node Health lane is the
/// exception: its axis starts at zero and has a least top of its own
/// (`perfr_live_event::health`), so a CPU at 3 percent draws near the
/// floor and the lanes of the track compare at a glance.
fn value_axis(key: LaneKey, name: Option<&str>, samples: &[(f32, f32)]) -> (f32, f32) {
    let (min_v, max_v) = value_extent(samples);
    if !perfr_live_event::health::is_health_pid(key.pid) {
        return (min_v, max_v);
    }
    match name.and_then(perfr_live_event::health::lane_by_name) {
        // The largest sample itself: `value_extent` lifts a flat line's top.
        Some(lane) => perfr_live_event::health::axis(lane, samples.iter().map(|&(_, v)| v).fold(0.0, f32::max)),
        None => (min_v, max_v),
    }
}

/// The vertical line under the pointer, across every track, as C++ perfr
/// draws it: what lines a scope on one thread up with the others.
fn paint_cursor_line(ui: &Ui, body: Rect, x: f32) {
    let x = body.left() + x;
    if x < body.left() || x > body.right() {
        return;
    }
    ui.painter_at(body).line_segment(
        [Pos2::new(x, body.top()), Pos2::new(x, body.bottom())],
        Stroke::new(1.0, Color32::from_rgba_unmultiplied(0xEC, 0xEF, 0xF1, 110)),
    );
}

/// Include the samples bracketing the view and hold the newest value up to
/// the capture edge, even when this lane has received no new samples.
fn value_graph_samples(
    lane: &perfr_live_render::Lane,
    t0: u64,
    t1: u64,
    width: f32,
    capture_end_ns: u64,
) -> Vec<(f32, f32)> {
    if t1 <= t0 {
        return Vec::new();
    }
    let span = (t1 - t0) as f64;
    let events = lane.events();
    let mut samples: Vec<(f32, f32)> = Vec::new();
    // From the last sample before the window to the first one after
    // it: a step graph holds its value until the next sample, so the
    // curve must enter the window at the value it had, not start at
    // the first sample inside it -- zoomed out, that was most of a
    // lane drawn empty.
    let mut i = lane.first_ending_after(t0).saturating_sub(1);
    while let Some(e) = events.get(i) {
        if let Some(v) = e.value_f32() {
            let x = ((e.start_ns as f64 - t0 as f64) / span * width as f64) as f32;
            samples.push((x, v));
        }
        i += 1;
        if e.start_ns >= t1 {
            break;
        }
    }
    let end = capture_end_ns.min(t1);
    if let (Some(last), Some(&(_, value))) = (events.last(), samples.last()) {
        if last.start_ns < end && end > t0 {
            let x = ((end - t0) as f64 / span * width as f64) as f32;
            samples.push((x, value));
        }
    }
    samples
}

#[allow(clippy::too_many_arguments)]
fn paint_value_graphs(
    ui: &Ui,
    body: Rect,
    t0: u64,
    t1: u64,
    layout: &[(LaneKey, f32)],
    index: &TrackIndex,
    intern: &InternTable,
    scale: f32,
    y_cull: Option<YCull>,
    hover_x: Option<f32>,
    capture_end_ns: u64,
) {
    if t1 <= t0 {
        return;
    }
    let span = (t1 - t0) as f64;
    let painter = ui.painter_at(body);
    let ppp = ui.pixels_per_point();
    let hover_t = hover_x.map(|x| t0.saturating_add((x.max(0.0) as f64 / body.width().max(1.0) as f64 * span) as u64));
    for &(key, y, h) in &value_lanes_in_view(layout, scale, y_cull) {
        let Some(lane) = index.lane(key) else {
            continue;
        };
        let events = lane.events();
        let samples = value_graph_samples(lane, t0, t1, body.width(), capture_end_ns);
        if samples.is_empty() {
            continue;
        }
        // The value under the pointer: the last sample at or before it.
        let hovered = hover_t.and_then(|t| {
            let at = events.partition_point(|e| e.start_ns <= t);
            (at > 0).then(|| events[at - 1])
        });
        let (min_v, max_v) = value_axis(key, events.last().and_then(|e| intern.get(e.name_id)), &samples);
        let bucketed = bucket_last_per_device_px(&samples, ppp);
        let graph_argb = theme::display_argb(perfr_live_event::named_scope_color(
            intern
                .get(lane.events().last().map(|e| e.name_id).unwrap_or(key.tid))
                .map(str::as_bytes)
                .unwrap_or(&key.tid.to_le_bytes()),
            1,
        ));
        let color = c32(graph_argb);
        let pad = 3.0;
        let inner_h = (h - pad * 2.0).max(1.0);
        let span_v = (max_v - min_v).max(1e-6);
        let mapped: Vec<(f32, f32)> = bucketed
            .into_iter()
            .map(|(x, v)| {
                let t = (v - min_v) / span_v;
                let py = body.top() + y + h - pad - t * inner_h;
                (body.left() + x, py)
            })
            .collect();
        let stepped = step_graph_points(&mapped, VALUE_TICK_PTS);
        if stepped.len() >= 2 {
            let pts: Vec<Pos2> = stepped.iter().map(|&(px, py)| Pos2::new(px, py)).collect();
            painter.add(Shape::line(pts, Stroke::new(VALUE_STROKE_PX, color)));
        }
        // The readout at the pointer: a dot on the curve where the cursor
        // line crosses it and the name and value beside it, for every
        // graph in view.
        if let (Some(x), Some(e), Some(v)) = (hover_x, hovered, hovered.and_then(|e| e.value_f32())) {
            let t = (v - min_v) / span_v;
            let py = body.top() + y + h - pad - t.clamp(0.0, 1.0) * inner_h;
            let px = body.left() + x;
            let name = intern.get(e.name_id).unwrap_or("value");
            let text = format!("{name} {}", format_value(intern, e.name_id, v));
            let font = FontId::monospace(10.5);
            let ink = label_ink(graph_argb);
            let galley = ui.fonts(|f| f.layout_no_wrap(text, font.clone(), ink));
            let w = galley.size().x + 8.0;
            // Right of the line unless that runs off the body.
            let left = if px + 8.0 + w > body.right() { px - 8.0 - w } else { px + 8.0 };
            // Keep the readout stationary vertically; only the dot follows the value.
            let label_h = galley.size().y + 4.0;
            let top = body.top() + y + (h - label_h) * 0.5;
            let bg = Rect::from_min_size(Pos2::new(left, top), Vec2::new(w, label_h));
            painter.rect_filled(bg, 3.0, color);
            painter.galley(Pos2::new(left + 4.0, top + 2.0), galley, ink);
            painter.circle_filled(Pos2::new(px, py), 3.0, color);
        }
    }
}

/// A value as the graph's tooltip and readout show it: bytes for memory
/// lanes, one decimal for rates, two otherwise.
fn format_value(intern: &InternTable, name_id: u32, v: f32) -> String {
    match intern.get(name_id) {
        Some("wasm_mem") => fmt_bytes(v),
        Some("fps") => format!("{v:.1}"),
        _ => format!("{v:.2}"),
    }
}

fn count_visible_scopes(
    index: &TrackIndex,
    layout: &[(LaneKey, f32)],
    t0: u64,
    t1: u64,
    y_cull: Option<YCull>,
) -> u32 {
    if t1 <= t0 {
        return 0;
    }
    let mut n = 0u32;
    for (key, y) in layout {
        if key.kind != kind::API_SCOPE && key.kind != kind::API_TRACK {
            continue;
        }
        if let Some(cull) = y_cull {
            if !cull.hits(*y, lane_height(*key)) {
                continue;
            }
        }
        let Some(lane) = index.lane(*key) else {
            continue;
        };
        // Every event from the first that ends after `t0` to the last that
        // starts before `t1`: the events are in order of start, so that is
        // a difference of two positions, not a walk between them.
        let first = lane.first_ending_after(t0);
        let past = lane.events().partition_point(|e| e.start_ns < t1).max(first);
        n = n.saturating_add(u32::try_from(past - first).unwrap_or(u32::MAX));
    }
    n
}

fn icon_pill(ui: &mut Ui, label: &str, tip: &str) -> egui::Response {
    ui.add(
        egui::Button::new(
            RichText::new(label)
                .family(fonts::medium())
                .size(12.0)
                .color(theme::MUTED()),
        )
        .fill(theme::TRACK())
        .stroke(Stroke::new(1.0, theme::HAIR()))
        .min_size(Vec2::new(28.0, 22.0))
        .corner_radius(4),
    )
    .on_hover_text(tip)
}

fn status_row(ui: &mut Ui, label: &str, value: &str) {
    ui.horizontal(|ui| {
        ui.label(RichText::new(label).size(11.5).color(muted()));
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            ui.label(
                RichText::new(value)
                    .font(FontId::new(12.0, FontFamily::Monospace))
                    .color(theme::TEXT()),
            );
        });
    });
}

fn fmt_int(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().rev().enumerate() {
        if i > 0 && i % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    out.chars().rev().collect()
}

/// Every path in a tree that has children, in the same `0/2/1` form the rows
/// are keyed by.
///
/// Walks the tree that was actually delivered, so it cannot expand past the
/// serialization caps: the service already truncated at 24 levels and 24
/// children per node, and there is nothing below that to open.
fn all_expandable_paths(roots: &[crate::net::TreeNodeJson]) -> std::collections::HashSet<String> {
    expandable_paths_over(roots, -1.0)
}

/// The paths of every node with children whose inclusive share of the
/// samples is over `threshold` percent, and whose ancestors all are too:
/// `ExpandRecursivelyWithThreshold` in C++ perfr's CallTreeWidget, where
/// the slider sets the threshold and 0 opens the whole tree.
fn expandable_paths_over(roots: &[crate::net::TreeNodeJson], threshold: f32) -> std::collections::HashSet<String> {
    let mut paths = std::collections::HashSet::new();
    let mut stack: Vec<(&crate::net::TreeNodeJson, String)> =
        roots.iter().enumerate().map(|(i, n)| (n, i.to_string())).collect();
    while let Some((node, path)) = stack.pop() {
        if node.children.is_empty() || node.inclusive_percent as f32 <= threshold {
            continue;
        }
        for (i, child) in node.children.iter().enumerate() {
            stack.push((child, format!("{path}/{i}")));
        }
        paths.insert(path);
    }
    paths
}

/// A chevron that allocates its own space, for use inside a grid cell where
/// there is no row rectangle to position against.
///
/// Same reason as [`chevron`]: the WASM font atlas has no glyph for the
/// triangles, so drawing them as text renders a replacement box. `open` is
/// `None` for a leaf, which reserves the same width so sibling labels line up.
/// Returns where it is and whether it was clicked.
fn inline_chevron(ui: &mut Ui, open: Option<bool>) -> (Rect, bool) {
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(12.0, 12.0), Sense::click());
    let Some(open) = open else { return (rect, false) };
    let c = rect.center();
    let color = if resp.hovered() { theme::TEXT() } else { theme::MUTED() };
    let pts = if open {
        vec![
            Pos2::new(c.x - 3.5, c.y - 2.0),
            Pos2::new(c.x + 3.5, c.y - 2.0),
            Pos2::new(c.x, c.y + 2.5),
        ]
    } else {
        vec![
            Pos2::new(c.x - 2.0, c.y - 3.5),
            Pos2::new(c.x + 2.5, c.y),
            Pos2::new(c.x - 2.0, c.y + 3.5),
        ]
    };
    ui.painter().add(Shape::convex_polygon(pts, color, Stroke::NONE));
    (rect, resp.clicked())
}

/// Whether a click on a call tree node's name opens or folds it: only with
/// Ctrl (Cmd on a Mac) held. The triangle beside the name does it on a plain
/// click.
fn name_click_toggles(clicked: bool, ctrl: bool) -> bool {
    clicked && ctrl
}

/// A percentage as a filled bar with the number drawn on top, the way the Qt
/// UI's `ProgressBarItemDelegate` paints the Inclusive column. Reading down a
/// column of bars finds the hot path far faster than reading down a column of
/// numbers.
fn percent_bar(ui: &mut Ui, percent: f64, strong: bool, width: f32) {
    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, 14.0), Sense::hover());
    paint_percent_bar(ui, rect, percent, strong);
}

/// How often the Live table re-sorts while a capture runs.
const LIVE_SORT_EVERY_S: f64 = 1.0;
/// How often the Live tab recomputes while events stream in.
const LIVE_STATS_MIN_INTERVAL_S: f64 = 0.25;
/// The Live table's function names shrink to this before a number column
/// is pushed out of view.
const LIVE_NAME_MIN_W: f32 = 80.0;
/// The most the Live table's module column claims while names are elided.
const LIVE_MODULE_W: f32 = 120.0;

/// How wide a table's function name may be when the other columns take
/// `others` of `view_w`: what is left after the module, or, when that is
/// under `min_w`, what is left before it (the module, the last column, is
/// what scrolls out first), and never under `min_w`.
fn name_column_width(view_w: f32, others: f32, module_w: f32, min_w: f32) -> f32 {
    let rest = view_w - others;
    if rest - module_w >= min_w { rest - module_w } else { rest.max(min_w) }
}

/// A file the viewer opens as a perfr capture rather than a Chrome or
/// Perfetto trace.
/// What a page with no service says to a `.perfr.zip`: the bundle holds
/// symbols and samples that the service turns into a stream, and there is
/// nobody here to do it.
fn bundle_needs_service(name: &str) -> String {
    format!("{name}: a .perfr.zip is opened by the perfr service. Open it from perfr, or save it there as a .perfr.stream and open that here.")
}

fn is_bundle_name(name: &str) -> bool {
    name.to_ascii_lowercase().ends_with(perfr_capture_suffix())
}

/// `.perfr.zip`, the suffix `perfr-capture` writes. Spelled here so the
/// viewer does not depend on the arrow crates for one string.
fn perfr_capture_suffix() -> &'static str {
    ".perfr.zip"
}

/// `(start, end)` over a set of `(start, end, tid)` ranges, or `None` when
/// there are none.
fn selection_span(ranges: &[(u64, u64, Option<u32>)]) -> Option<(u64, u64)> {
    let a = ranges.iter().map(|r| r.0).min()?;
    let b = ranges.iter().map(|r| r.1).max()?;
    Some((a, b.max(a)))
}

/// Knobs for how the report rows are laid out. Adjustable live from the UI
/// pill, kept in the browser's local storage so they survive a reload.
#[derive(Clone, Copy, Debug, PartialEq)]
struct UiTweaks {
    report_row_gap: f32,
    report_col_gap: f32,
    report_font: f32,
    report_bar_w: f32,
    report_indent: f32,
    /// How often the rail re-sorts tracks by activity (scopes, then
    /// samples), in seconds; 0 turns the automatic order off.
    track_sort_every_s: f32,
}

impl Default for UiTweaks {
    fn default() -> Self {
        UiTweaks {
            report_row_gap: 2.0,
            report_col_gap: 10.0,
            report_font: 12.0,
            report_bar_w: 66.0,
            report_indent: 4.0,
            track_sort_every_s: 1.0,
        }
    }
}

#[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
const UI_TWEAKS_KEY: &str = "perfr_ui_tweaks";
#[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
const THEME_KEY: &str = "perfr_theme";

/// The colour scheme the reader last chose, from `localStorage`. `None` on
/// native or a fresh browser -- the caller leaves Nord, the default, in
/// place. An explicit saved key, including `perfr`, is returned as-is.
fn read_saved_theme() -> Option<String> {
    #[cfg(target_arch = "wasm32")]
    {
        web_sys::window()
            .and_then(|w| w.local_storage().ok().flatten())
            .and_then(|s| s.get_item(THEME_KEY).ok().flatten())
            .filter(|k| !k.is_empty())
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        None
    }
}

/// Remember the chosen scheme so it survives a reload. No-op on native.
fn save_theme(key: &str) {
    #[cfg(target_arch = "wasm32")]
    {
        if let Some(s) = web_sys::window().and_then(|w| w.local_storage().ok().flatten()) {
            let _ = s.set_item(THEME_KEY, key);
        }
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let _ = key;
    }
}

#[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
impl UiTweaks {
    fn to_json(self) -> String {
        format!(
            r#"{{"report_row_gap":{},"report_col_gap":{},"report_font":{},"report_bar_w":{},"report_indent":{},"track_sort_every_s":{}}}"#,
            self.report_row_gap,
            self.report_col_gap,
            self.report_font,
            self.report_bar_w,
            self.report_indent,
            self.track_sort_every_s
        )
    }

    /// A lenient parse: any key missing keeps its default, so an older
    /// saved set still loads after a knob is added.
    fn from_json(text: &str) -> UiTweaks {
        let mut t = UiTweaks::default();
        let field = |key: &str| -> Option<f32> {
            let i = text.find(&format!("\"{key}\":"))? + key.len() + 3;
            let rest = &text[i..];
            let end = rest.find([',', '}']).unwrap_or(rest.len());
            // `NaN` parses, and `clamp` hands a NaN back as it came.
            rest[..end].trim().parse().ok().filter(|v: &f32| !v.is_nan())
        };
        if let Some(v) = field("report_row_gap") {
            t.report_row_gap = v.clamp(0.0, 16.0);
        }
        if let Some(v) = field("report_col_gap") {
            t.report_col_gap = v.clamp(4.0, 40.0);
        }
        if let Some(v) = field("report_font") {
            t.report_font = v.clamp(8.0, 18.0);
        }
        if let Some(v) = field("report_bar_w") {
            t.report_bar_w = v.clamp(20.0, 160.0);
        }
        if let Some(v) = field("report_indent") {
            t.report_indent = v.clamp(0.0, 32.0);
        }
        if let Some(v) = field("track_sort_every_s") {
            t.track_sort_every_s = v.clamp(0.0, 10.0);
        }
        t
    }

    fn load() -> UiTweaks {
        #[cfg(target_arch = "wasm32")]
        {
            if let Some(text) = web_sys::window()
                .and_then(|w| w.local_storage().ok().flatten())
                .and_then(|s| s.get_item(UI_TWEAKS_KEY).ok().flatten())
            {
                return UiTweaks::from_json(&text);
            }
        }
        UiTweaks::default()
    }

    fn save(self) {
        #[cfg(target_arch = "wasm32")]
        {
            if let Some(storage) = web_sys::window().and_then(|w| w.local_storage().ok().flatten()) {
                let _ = storage.set_item(UI_TWEAKS_KEY, &self.to_json());
            }
        }
    }
}

/// One bar of the flame graph, in panel pixels.
#[derive(Clone, Debug, PartialEq)]
struct FlameBar {
    x: f32,
    w: f32,
    depth: usize,
    /// Child indices from the roots down to this bar: what a double-click
    /// zooms to.
    path: Vec<usize>,
    name: String,
    /// The function index's id and module, from the tree node: what a hook
    /// is keyed by, so a bar can be hooked and reads hooked by id rather
    /// than by name. 0 when the service could not place the function.
    function_id: u64,
    module: String,
    samples: u64,
    percent: f64,
    /// A thread root: drawn plain and labelled, never coloured by name.
    is_thread: bool,
}

/// The node a zoom path points at: the first index picks a root, the rest
/// descend through children.
fn flame_node_at<'a>(roots: &'a [crate::net::TreeNodeJson], path: &[usize]) -> Option<&'a crate::net::TreeNodeJson> {
    let (first, rest) = path.split_first()?;
    let mut node = roots.get(*first)?;
    for i in rest {
        node = node.children.get(*i)?;
    }
    Some(node)
}

/// Lays the top-down tree out as flame bars across `width` pixels: the
/// roots share the top row by inclusive samples, each node's children sit
/// under it in the tree's order. Bars under half a pixel are dropped, so a
/// million-node tree is a few thousand bars.
fn flame_layout(roots: &[crate::net::TreeNodeJson], width: f32) -> Vec<FlameBar> {
    let total: u64 = roots.iter().map(|r| r.inclusive).sum();
    if total == 0 {
        return Vec::new();
    }
    let scale = width as f64 / total as f64;
    let mut out = Vec::new();
    // Reversed so the first root pops first; children likewise.
    let mut order: Vec<(&crate::net::TreeNodeJson, f64, usize, Vec<usize>)> = Vec::new();
    let mut x = 0.0f64;
    for (i, r) in roots.iter().enumerate() {
        order.push((r, x, 0, vec![i]));
        x += r.inclusive as f64 * scale;
    }
    let mut stack: Vec<(&crate::net::TreeNodeJson, f64, usize, Vec<usize>)> = order.into_iter().rev().collect();
    while let Some((node, x, depth, path)) = stack.pop() {
        let w = node.inclusive as f64 * scale;
        if w < 0.5 {
            continue;
        }
        out.push(FlameBar {
            x: x as f32,
            w: w as f32,
            depth,
            path: path.clone(),
            name: node.name.clone(),
            function_id: node.function_id,
            module: node.module.clone(),
            samples: node.inclusive,
            percent: 100.0 * node.inclusive as f64 / total as f64,
            is_thread: node.kind == "thread",
        });
        let mut cx = x;
        let mut children: Vec<(&crate::net::TreeNodeJson, f64, usize, Vec<usize>)> = Vec::new();
        for (ci, c) in node.children.iter().enumerate() {
            let mut cpath = path.clone();
            cpath.push(ci);
            children.push((c, cx, depth + 1, cpath));
            cx += c.inclusive as f64 * scale;
        }
        stack.extend(children.into_iter().rev());
    }
    out
}

/// The mark of a core on its scheduler header, from `left`: a chip with the
/// core's kind (`P`, `E`, or its cache where that is what differs) and its
/// top frequency in GHz after it. The stronger kind is in the accent colour
/// and the highest frequency in the text's, so the cores a thread should
/// want stand out of the column. Each part is drawn only if it ends before
/// `right`. Returns where what was drawn ends, `left` when nothing was.
/// Between a scheduler lane's core name and the thread of it.
const LANE_THREAD_GAP: f32 = 6.0;

fn paint_core_mark(painter: &egui::Painter, r: Rect, left: f32, right: f32, mark: &crate::cores::CoreMark) -> f32 {
    let mut x = left;
    if !mark.chip.is_empty() {
        let color = if mark.strong { theme::ACCENT() } else { theme::MUTED() };
        let galley = painter.layout_no_wrap(mark.chip.clone(), FontId::new(9.0, fonts::medium()), color);
        // A hair short of the row, so the chips of two lanes do not touch.
        let height = (r.height() - 2.0).clamp(8.0, 13.0);
        let chip = Rect::from_min_size(
            Pos2::new(x, r.center().y - height / 2.0),
            Vec2::new(galley.size().x + 7.0, height),
        );
        if chip.right() > right {
            return x;
        }
        let fill = if mark.strong { theme::ACCENT().gamma_multiply(0.18) } else { theme::INPUT() };
        painter.rect_filled(chip, 3.0, fill);
        painter.galley(
            Pos2::new(chip.center().x - galley.size().x / 2.0, chip.center().y - galley.size().y / 2.0),
            galley,
            color,
        );
        x = chip.right();
    }
    if !mark.freq.is_empty() {
        let color = if mark.fastest { theme::TEXT() } else { theme::MUTED() };
        let galley = painter.layout_no_wrap(mark.freq.clone(), FontId::new(9.5, fonts::medium()), color);
        let at = if x > left { x + 4.0 } else { x };
        if at + galley.size().x > right {
            return x;
        }
        let end = at + galley.size().x;
        painter.galley(Pos2::new(at, r.center().y - galley.size().y / 2.0), galley, color);
        x = end;
    }
    x
}

/// The htop-like per-core utilization on a scheduler header: a colour-coded
/// bar (when the header column is wide enough) and the percentage, both
/// right-aligned so the cores line up. The bar starts after `clear_left`,
/// where the label and the core's mark end, and is left out when that
/// leaves it too short to read.
fn paint_core_util(painter: &egui::Painter, r: Rect, clear_left: f32, util: f32) {
    let util = util.clamp(0.0, 1.0);
    let color = util_color(util);
    let pct = (util * 100.0).round() as i32;
    painter.text(
        Pos2::new(r.right() - 6.0, r.center().y),
        Align2::RIGHT_CENTER,
        format!("{pct}%"),
        FontId::new(9.5, fonts::medium()),
        color,
    );
    // A bar left of the percentage, only when the header is wide enough to
    // keep clear of the "Core N" label and the mark after it.
    let bar_right = r.right() - 34.0;
    let bar_left = (r.right() - 86.0).max(clear_left + 6.0);
    if bar_right - bar_left >= 24.0 {
        let track = Rect::from_min_max(
            Pos2::new(bar_left, r.center().y - 4.0),
            Pos2::new(bar_right, r.center().y + 4.0),
        );
        painter.rect_filled(track, 2.0, theme::INPUT());
        let fill = Rect::from_min_size(track.min, Vec2::new(track.width() * util, track.height()));
        painter.rect_filled(fill, 2.0, color);
    }
}

/// Green → yellow → orange → red by utilization. The stops are perfr's own
/// scope-palette colours (`perfr_live_event::color`), so the core meters read
/// in the same green/yellow/orange/red the timeline paints scopes with.
fn util_color(util: f32) -> Color32 {
    // (position, rgb) -- green, tan/yellow, orange, red from the scope palette.
    const STOPS: [(f32, (u8, u8, u8)); 4] = [
        (0.0, (0x57, 0xA6, 0x4A)),
        (0.5, (0xD7, 0xAB, 0x69)),
        (0.8, (0xF8, 0x65, 0x16)),
        (1.0, (0xE7, 0x44, 0x35)),
    ];
    let u = util.clamp(0.0, 1.0);
    let mut i = 0;
    while i + 1 < STOPS.len() && u > STOPS[i + 1].0 {
        i += 1;
    }
    let (a_pos, a) = STOPS[i];
    let (b_pos, b) = STOPS[(i + 1).min(STOPS.len() - 1)];
    let t = if b_pos > a_pos { (u - a_pos) / (b_pos - a_pos) } else { 0.0 };
    let mix = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * t) as u8;
    Color32::from_rgb(mix(a.0, b.0), mix(a.1, b.1), mix(a.2, b.2))
}

/// `name` cut to what fits in `width` pixels at `font` size, with an
/// ellipsis; a rough per-character width is enough for a bar label.
fn truncate_to_width(name: &str, width: f32, font: f32) -> String {
    let per_char = font * 0.58;
    let fits = (width / per_char).floor().max(0.0) as usize;
    if name.chars().count() <= fits {
        return name.to_string();
    }
    if fits < 2 {
        return String::new();
    }
    let mut s: String = name.chars().take(fits - 1).collect();
    s.push('…');
    s
}

/// The duration histogram of one Live row: log-scale buckets, tallest bar
/// full height, with a few tick labels along the bottom.
fn paint_histogram(ui: &mut Ui, hist: &[u32; crate::live::HIST_BUCKETS], font: f32) {
    let first = hist.iter().position(|n| *n > 0).unwrap_or(0).saturating_sub(1);
    let last = hist.iter().rposition(|n| *n > 0).unwrap_or(0) + 1;
    let last = last.min(crate::live::HIST_BUCKETS - 1);
    let buckets = &hist[first..=last];
    let peak = buckets.iter().copied().max().unwrap_or(1).max(1) as f32;
    let width = ui.available_width().max(120.0);
    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, 96.0), Sense::hover());
    let painter = ui.painter();
    painter.rect_filled(rect, 3.0, theme::INPUT());
    let plot = rect.shrink2(Vec2::new(6.0, 6.0)).with_max_y(rect.bottom() - 18.0);
    let bw = plot.width() / buckets.len() as f32;
    for (i, n) in buckets.iter().enumerate() {
        if *n == 0 {
            continue;
        }
        let h = plot.height() * (*n as f32 / peak);
        let x0 = plot.left() + i as f32 * bw;
        painter.rect_filled(
            Rect::from_min_max(Pos2::new(x0 + 1.0, plot.bottom() - h), Pos2::new(x0 + bw - 1.0, plot.bottom())),
            1.0,
            theme::ACCENT(),
        );
    }
    // Tick labels: every few buckets, the bucket's lower bound.
    let step = (buckets.len() / 5).max(1);
    for i in (0..buckets.len()).step_by(step) {
        let x = plot.left() + i as f32 * bw;
        painter.text(
            Pos2::new(x, rect.bottom() - 4.0),
            Align2::LEFT_BOTTOM,
            display_time_ns(crate::live::hist_bucket_floor_ns(first + i)),
            FontId::new(font - 2.0, fonts::medium()),
            theme::MUTED(),
        );
    }
}

/// At or under this width the report panel counts as collapsed (its
/// content cannot get narrower than about 90 px anyway); with less than
/// this left beside it, the timeline counts as hidden.
const REPORT_COLLAPSE_W: f32 = 100.0;
const EDGE_TAB_W: f32 = 18.0;
const EDGE_TAB_H: f32 = 96.0;

/// Which edge the report splitter reached.
#[derive(Clone, Copy)]
enum EdgeTab {
    /// The panel is collapsed against the right edge.
    PanelHidden,
    /// The panel fills the width; its left edge is at this x.
    TimelineHidden(f32),
}

/// Starting width of the sampling report panel. Wide enough for the flat
/// report's two bars, a function name and a module; the user can drag it.
const SAMPLING_PANEL_DEFAULT_W: f32 = 600.0;
/// The report panel opens at this share of the screen width, between
/// 320 px and the default above.
const SAMPLING_PANEL_SHARE: f32 = 0.34;

/// Whether clicking this pick selects its thread for the scheduler's
/// colouring: only a scope on a thread track does. A scheduler slice, a
/// thread-state bar, a sample tick or a value point can be selected and
/// inspected, but they leave the thread focus where it was.
fn pick_selects_thread(pick: ScopePick) -> bool {
    matches!(pick.kind, kind::API_SCOPE | kind::FUNCTION_CALL)
}

/// The thread focus from the two ways a thread gets selected: its header
/// (`selected_thread`) or one of its scopes (`selected`). A header
/// selection wins, and a selected pick that is not a thread scope does not
/// count.
fn thread_focus_from(
    selected_thread: Option<(u32, u32)>,
    selected: Option<ScopePick>,
    target_pid: Option<u32>,
) -> ThreadFocus {
    let selected = selected_thread.or_else(|| {
        selected.filter(|p| pick_selects_thread(*p)).map(|p| (p.pid, p.tid))
    });
    ThreadFocus { selected, target_pid }
}

/// A header row that can be dragged to reorder, with a collapse chevron on
/// it. Returns whether the chevron was clicked, the row's drag response, and
/// where a reorder drag began this frame -- `None` when nothing started or
/// when the press landed on the chevron, since egui starts a drag response
/// on the press itself and a click on the triangle must not lift the row.
///
/// The order matters and is the whole point of this function: the row-wide
/// drag hit is registered first, the chevron second. egui hit-tests
/// back-to-front, and when the topmost widget under the pointer senses only
/// drags it swallows the click rather than pass it to a click widget
/// underneath. With the row registered after the chevron, a click exactly on
/// the triangle did nothing, and only a click slightly beside it (caught by
/// the nearest-widget fallback) toggled the row -- which felt like broken
/// picking. Registered this way round the chevron is on top and takes the
/// click, and the row still takes a drag from anywhere else on it, which is
/// the "button on a scroll area" case egui handles as one expects.
fn draggable_header(
    ui: &mut Ui,
    row: Rect,
    chevron_x: f32,
    open: bool,
    id: (&str, u32, u32),
) -> (bool, egui::Response, Option<Pos2>) {
    let drag = ui.interact(row, ui.id().with((id, "drag")), Sense::drag());
    let toggled = chevron(ui, row, chevron_x, open, id);
    let chev = Rect::from_center_size(
        Pos2::new(row.left() + chevron_x, row.center().y),
        Vec2::splat(14.0),
    );
    let reorder_from = if drag.drag_started() {
        drag.interact_pointer_pos().filter(|p| !chev.contains(*p))
    } else {
        None
    };
    (toggled, drag, reorder_from)
}

fn chevron(ui: &mut Ui, row: Rect, x: f32, open: bool, id: (&str, u32, u32)) -> bool {
    let hit = Rect::from_center_size(Pos2::new(row.left() + x, row.center().y), Vec2::splat(14.0));
    let resp = ui.interact(hit, ui.id().with(id), Sense::click());
    let c = hit.center();
    let color = if resp.hovered() {
        theme::TEXT()
    } else {
        theme::MUTED()
    };
    // WASM font atlas lacks ▾/▸; paint a 5–6px triangle instead.
    let pts = if open {
        vec![
            Pos2::new(c.x - 3.5, c.y - 2.0),
            Pos2::new(c.x + 3.5, c.y - 2.0),
            Pos2::new(c.x, c.y + 2.5),
        ]
    } else {
        vec![
            Pos2::new(c.x - 2.0, c.y - 3.5),
            Pos2::new(c.x + 2.5, c.y),
            Pos2::new(c.x - 2.0, c.y + 3.5),
        ]
    };
    ui.painter()
        .add(Shape::convex_polygon(pts, color, Stroke::NONE));
    resp.clicked()
}

/// Where the primary button went down, for a drag that should keep the
/// grabbed row under the pointer rather than where the pointer had got to
/// by the time egui reported the drag.
fn press_origin(ui: &Ui) -> Option<Pos2> {
    ui.input(|i| i.pointer.press_origin())
}

fn paint_handle_dots(painter: &egui::Painter, r: Rect, active: bool) {
    let color = if active {
        theme::INSERT()
    } else {
        Color32::from_rgb(0x3E, 0x42, 0x4A)
    };
    let cx = r.center().x;
    let cy = r.center().y;
    for dy in [-3.5_f32, 0.0, 3.5] {
        for dx in [-2.4_f32, 2.4] {
            painter.circle_filled(Pos2::new(cx + dx, cy + dy), 1.05, color);
        }
    }
}

/// The body with nothing in it. `service` is whether the page can record:
/// the viewer's own page can only be given a file.
fn paint_empty(ui: &Ui, rect: Rect, dropping: bool, service: bool) {
    let painter = ui.painter_at(rect);
    painter.rect_filled(
        Rect::from_min_max(Pos2::new(rect.left(), rect.bottom() - 80.0), rect.max),
        0.0,
        Color32::from_rgba_unmultiplied(0, 0, 0, 48),
    );
    painter.text(
        rect.center() + Vec2::new(0.0, -10.0),
        Align2::CENTER_CENTER,
        if dropping && service {
            "Drop a trace or a perf.data"
        } else if dropping {
            "Drop a capture or a trace"
        } else if service {
            "Idle"
        } else {
            "No capture"
        },
        FontId::new(15.0, fonts::medium()),
        theme::TEXT(),
    );
    painter.text(
        rect.center() + Vec2::new(0.0, 12.0),
        Align2::CENTER_CENTER,
        if service {
            "Open or drop a Chrome .json or a perf.data  ·  or Record a process"
        } else {
            "Open or drop a .perfr.stream, a Chrome .json, a Perfetto trace or a perf.data"
        },
        FontId::new(12.0, FontFamily::Proportional),
        muted(),
    );
}

fn paint_quiet_grid(ui: &Ui, rect: Rect, t0: f64, t1: f64, light: bool) {
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, 0.0, theme::timeline_canvas(light));
    if t1 <= t0 {
        return;
    }
    let span = (t1 - t0).max(1.0);
    let (major, _) = tick_steps(span, rect.width());
    let mut t = (t0 / major).floor() * major;
    // A step under an ulp of `t` would never advance it: bail rather than
    // spin (see `fit_content_window`).
    if !steps_forward(t, major) {
        return;
    }
    while t <= t1 {
        let x = rect.left() + ((t - t0) / span) as f32 * rect.width();
        if x >= rect.left() && x <= rect.right() {
            painter.line_segment(
                [Pos2::new(x, rect.top()), Pos2::new(x, rect.bottom())],
                Stroke::new(1.0, theme::quiet_grid_line(light)),
            );
        }
        let next = t + major;
        if next <= t {
            break;
        }
        t = next;
    }
}

fn paint_playhead(ui: &Ui, rect: Rect, t0: f64, t1: f64, play_t: f64, light: bool) {
    if t1 <= t0 || play_t < t0 || play_t > t1 {
        return;
    }
    let x = rect.left() + ((play_t - t0) / (t1 - t0)) as f32 * rect.width();
    let painter = ui.painter_at(rect);
    let color = theme::playhead_color(light);
    painter.line_segment(
        [Pos2::new(x, rect.top()), Pos2::new(x, rect.bottom())],
        Stroke::new(1.0, color),
    );
    painter.rect_filled(
        Rect::from_center_size(Pos2::new(x, rect.top() + 3.0), Vec2::new(7.0, 6.0)),
        1.0,
        color,
    );
}

fn format_value_pick(intern: &InternTable, pick: ScopePick) -> Option<String> {
    if pick.kind != kind::VALUE {
        return None;
    }
    let v = f32::from_bits(pick.duration_ns as u32);
    Some(format_value(intern, pick.name_id, v))
}

fn pick_value_at(
    index: &TrackIndex,
    layout: &[(LaneKey, f32)],
    t0: u64,
    t1: u64,
    width: f32,
    x: f32,
    y: f32,
    scale: f32,
) -> Option<ScopePick> {
    if width <= 0.0 || t1 <= t0 {
        return None;
    }
    let s = scale.max(0.01);
    let key = layout.iter().find_map(|(k, ly)| {
        if k.kind != kind::VALUE {
            return None;
        }
        let h = lane_height(*k) * s;
        if y >= *ly && y < *ly + h {
            Some(*k)
        } else {
            None
        }
    })?;
    let lane = index.lane(key)?;
    let span = (t1 - t0) as f64;
    let t = t0.saturating_add((x.max(0.0) as f64 / width as f64 * span) as u64);
    let mut i = lane.first_ending_after(t.saturating_sub(1));
    let mut best: Option<(u64, LiveEvent)> = None;
    while let Some(e) = lane.events().get(i) {
        if e.start_ns >= t1 {
            break;
        }
        if e.kind == kind::VALUE {
            let dist = e.start_ns.abs_diff(t);
            if best.map(|(d, _)| dist < d).unwrap_or(true) {
                best = Some((dist, *e));
            }
            if e.start_ns >= t {
                break;
            }
        }
        i += 1;
    }
    best.map(|(_, e)| ScopePick::from_event(e))
}

fn paint_flow_arrows(
    ui: &Ui,
    body: Rect,
    t0: f64,
    t1: f64,
    layout: &[(LaneKey, f32)],
    flows: &[FlowEdge],
    scale: f32,
) {
    if flows.is_empty() || t1 <= t0 {
        return;
    }
    let span = (t1 - t0).max(1.0);
    let painter = ui.painter_at(body);
    let stroke = Stroke::new(1.15, Color32::from_rgba_unmultiplied(0xFF, 0xC1, 0x07, 200));
    // Each thread's first lane, looked up once: scanning the layout for
    // both ends of every arrow in view was lanes x arrows a frame.
    let mut thread_y: HashMap<(u32, u32), f32> = HashMap::with_capacity(layout.len());
    for (k, y) in layout {
        thread_y
            .entry((k.pid, k.tid))
            .or_insert_with(|| body.top() + *y + lane_height(*k) * scale.max(0.01) * 0.5);
    }
    for edge in flows {
        let x0 = body.left() + ((edge.from.start_ns as f64 - t0) / span) as f32 * body.width();
        let x1 = body.left() + ((edge.to.start_ns as f64 - t0) / span) as f32 * body.width();
        if !x0.is_finite() || !x1.is_finite() {
            continue;
        }
        if (x0 < body.left() && x1 < body.left()) || (x0 > body.right() && x1 > body.right()) {
            continue;
        }
        let y_of = |pid: u32, tid: u32| -> Option<f32> { thread_y.get(&(pid, tid)).copied() };
        let Some(y0) = y_of(edge.from.pid, edge.from.tid) else {
            continue;
        };
        let Some(y1) = y_of(edge.to.pid, edge.to.tid) else {
            continue;
        };
        let mid = (x0 + x1) * 0.5;
        painter.add(Shape::CubicBezier(
            egui::epaint::CubicBezierShape::from_points_stroke(
                [
                    Pos2::new(x0, y0),
                    Pos2::new(mid, y0),
                    Pos2::new(mid, y1),
                    Pos2::new(x1, y1),
                ],
                false,
                Color32::TRANSPARENT,
                stroke,
            ),
        ));
        painter.circle_filled(Pos2::new(x1, y1), 2.4, stroke.color);
    }
}

/// The callstack a sample tick carries, leaf first: the sampled frames of
/// its thread at its timestamp, one lane per depth in the index.
fn sample_callstack(index: &TrackIndex, intern: &InternTable, pick: ScopePick) -> Vec<String> {
    let mut frames: Vec<(u8, u32)> = index
        .lanes()
        .filter(|(k, _)| k.pid == pick.pid && k.tid == pick.tid && k.kind == kind::FUNCTION_CALL)
        .filter_map(|(k, lane)| {
            lane.overlapping(pick.start_ns, pick.start_ns.saturating_add(1))
                .filter(|e| e.extra == perfr_live_event::extra::SAMPLED_FRAME && e.start_ns == pick.start_ns)
                .map(|e| (k.depth, e.name_id))
        })
        .collect();
    frames.sort_by_key(|(depth, _)| std::cmp::Reverse(*depth));
    frames
        .iter()
        .map(|(_, id)| intern.get(*id).map(str::to_string).unwrap_or_else(|| format!("#{id}")))
        .collect()
}

fn show_scope_tooltip(
    ui: &Ui,
    intern: &InternTable,
    processes: &[ProcessJson],
    args: &HashMap<ArgKey, u32>,
    pick: ScopePick,
    callstack: &[String],
    callstack_copied: bool,
    core: Option<&str>,
) {
    let _ = egui::Tooltip::always_open(
        ui.ctx().clone(),
        ui.layer_id(),
        egui::Id::new("perfr-scope-tip"),
        egui::PopupAnchor::Pointer,
    )
    .at_pointer()
    .gap(8.0)
    .show(|ui| {
        ui.set_min_width(148.0);
        ui.set_max_width(hover_box_width(ui.ctx().screen_rect().width()));
        if pick.kind == kind::SCHEDULING_SLICE {
            let tname = intern
                .get(pick.tid)
                .map(str::to_string)
                .unwrap_or_else(|| format!("{}", pick.tid));
            let pname = processes
                .iter()
                .find(|p| p.pid == pick.pid)
                .map(|p| p.name.as_str())
                .filter(|s| !s.is_empty())
                .unwrap_or("process");
            ui.label(
                RichText::new("CPU Core activity")
                    .family(fonts::medium())
                    .size(12.0)
                    .color(theme::TEXT()),
            );
            ui.label(
                RichText::new(match core {
                    Some(what) => format!("Core: {} ({what})", pick.extra),
                    None => format!("Core: {}", pick.extra),
                })
                .font(FontId::monospace(11.0))
                .color(theme::MUTED()),
            );
            ui.label(
                RichText::new(format!("Process: {pname} [{}]", pick.pid))
                    .font(FontId::monospace(11.0))
                    .color(theme::MUTED()),
            );
            ui.label(
                RichText::new(format!("Thread: {tname} [{}]", pick.tid))
                    .font(FontId::monospace(11.0))
                    .color(theme::MUTED()),
            );
            return;
        }
        if pick.kind == kind::SAMPLE {
            // A sample: its callstack, leaf first, the way C++ perfr's
            // sample bar tooltip reads. The tick's name is the leaf.
            let tname = intern
                .get(pick.tid)
                .map(str::to_string)
                .unwrap_or_else(|| format!("{}", pick.tid));
            ui.label(
                RichText::new("Callstack sample")
                    .family(fonts::medium())
                    .size(12.0)
                    .color(theme::TEXT()),
            );
            ui.label(
                RichText::new(format!("Thread: {tname} [{}]", pick.tid))
                    .font(FontId::monospace(11.0))
                    .color(theme::MUTED()),
            );
            ui.label(
                RichText::new(if callstack_copied { "copied to the clipboard" } else { "click to copy" })
                    .font(FontId::monospace(10.5))
                    .color(if callstack_copied { theme::ACCENT() } else { theme::MUTED() }),
            );
            if callstack.is_empty() {
                ui.label(
                    RichText::new("no frames for this sample")
                        .font(FontId::monospace(11.0))
                        .color(theme::MUTED()),
                );
            }
            const MAX_FRAMES: usize = 40;
            for (i, frame) in callstack.iter().take(MAX_FRAMES).enumerate() {
                ui.label(
                    RichText::new(frame)
                        .font(FontId::monospace(10.5))
                        .color(if i == 0 { theme::TEXT() } else { theme::MUTED() }),
                );
            }
            if callstack.len() > MAX_FRAMES {
                ui.label(
                    RichText::new(format!("… {} more", callstack.len() - MAX_FRAMES))
                        .font(FontId::monospace(10.5))
                        .color(theme::MUTED()),
                );
            }
            return;
        }
        if pick.kind == kind::THREAD_STATE {
            let tname = intern
                .get(pick.tid)
                .map(str::to_string)
                .unwrap_or_else(|| format!("{}", pick.tid));
            let (label, desc) = thread_state_label(pick.extra);
            ui.label(
                RichText::new("Thread state").family(fonts::medium()).size(12.0).color(theme::TEXT()),
            );
            ui.label(
                RichText::new(format!("{label} — {desc}"))
                    .font(FontId::monospace(11.0))
                    .color(theme::TEXT()),
            );
            ui.label(
                RichText::new(format!("Thread: {tname} [{}]", pick.tid))
                    .font(FontId::monospace(11.0))
                    .color(theme::MUTED()),
            );
            ui.label(
                RichText::new(format!("Duration: {}", format_ns(pick.duration_ns as f64)))
                    .font(FontId::monospace(11.0))
                    .color(theme::MUTED()),
            );
            return;
        }
        let name = intern
            .get(pick.name_id)
            .map(str::to_string)
            .unwrap_or_else(|| format!("#{}", pick.name_id));
        let source = if pick.event_flags & perfr_live_event::event_flags::DYNAMIC != 0
            || pick.kind == kind::FUNCTION_CALL { Some("Dynamic instrumentation") }
            else if pick.kind == kind::API_SCOPE { Some("Manual instrumentation") }
            else if pick.kind == kind::API_TRACK { Some("Manual async instrumentation") }
            else { None };
        if let Some(source) = source {
            ui.label(RichText::new(source).size(11.0).color(theme::MUTED()));
        }
        let dur =
            format_value_pick(intern, pick).unwrap_or_else(|| format_ns(pick.duration_ns as f64));
        ui.label(
            RichText::new(name)
                .family(fonts::medium())
                .size(12.0)
                .color(theme::TEXT()),
        );
        ui.label(
            RichText::new(dur)
                .font(FontId::monospace(11.0))
                .color(theme::MUTED()),
        );
        let key = ArgKey {
            start_ns: pick.start_ns,
            duration_ns: pick.duration_ns,
            pid: pick.pid,
            tid: pick.tid,
            name_id: pick.name_id,
        };
        if let Some(id) = args.get(&key) {
            if let Some(text) = intern.get(*id) {
                ui.label(
                    RichText::new(text)
                        .font(FontId::monospace(10.5))
                        .color(theme::MUTED()),
                );
            }
        }
    });
}

fn overlay_instance(
    index: &TrackIndex,
    layout: &[(LaneKey, f32)],
    t0: u64,
    t1: u64,
    width: f32,
    pick: ScopePick,
    scale: f32,
    intern: Option<&InternTable>,
) -> Option<perfr_live_render::ScopeInstance> {
    let key = pick.lane_key();
    let y = layout.iter().find(|(k, _)| *k == key)?.1;
    let h = lane_height(key) * scale.max(0.01);
    // The lane is in order of start: found, not looked for from its first
    // event, which a selection in a long lane paid on every listed frame.
    let events = index.lane(key)?.events();
    let from = events.partition_point(|ev| ev.start_ns < pick.start_ns);
    let e = events[from..]
        .iter()
        .take_while(|ev| ev.start_ns == pick.start_ns)
        .find(|ev| ev.name_id == pick.name_id)
        .copied()?;
    let span = (t1 - t0) as f64;
    let radius = (h * 0.14).clamp(2.0, 3.0);
    Some(instance_for_event(
        &e, t0, t1, span, width, y, h, radius, intern,
    ))
}

fn scale_instances_ppp(instances: &mut [ScopeInstance], ppp: f32) {
    let s = ppp.max(0.01);
    for inst in instances {
        inst.x *= s;
        inst.y *= s;
        inst.w *= s;
        inst.h *= s;
        inst.radius *= s;
    }
}

/// The least of a frame the stream's backlog gets, and the most.
const INGEST_MIN_NS: u64 = 4_000_000;
const INGEST_MAX_NS: u64 = 100_000_000;
/// The share of the time between two frames that ingest may take.
const INGEST_FRAME_SHARE: f64 = 0.4;

/// How long one frame may spend applying queued stream messages, given the
/// time since the frame before.
///
/// The limit is there for a burst: the whole ring on connect, a capture
/// read back. Applied in one go that is the page frozen for as long as it
/// takes. It is a share of the frame period, not a fixed amount, because
/// what arrives between two frames grows with the time between them: a
/// fixed megabyte a frame, which this replaces, was a third of what a busy
/// capture sent at four frames a second, so a viewer that was already slow
/// also fell further behind the stream with every frame, without end.
fn ingest_budget_ns(since_last_frame_ns: u64) -> u64 {
    ((since_last_frame_ns as f64 * INGEST_FRAME_SHARE) as u64).clamp(INGEST_MIN_NS, INGEST_MAX_NS)
}

/// Hands the queued messages to `ingest`, oldest first, until none is left,
/// `ingest` refuses one, or `budget_ns` has passed on `now`. At least one is
/// taken, whatever the budget. A clock that stands still (the wasm clock
/// before its hook is installed) drains the queue.
fn drain_for(
    queue: &mut std::collections::VecDeque<Vec<u8>>,
    budget_ns: u64,
    now: impl Fn() -> u64,
    mut ingest: impl FnMut(&[u8]) -> bool,
) {
    let started = now();
    while let Some(bytes) = queue.pop_front() {
        if !ingest(&bytes) || now().saturating_sub(started) >= budget_ns {
            break;
        }
    }
}

/// Whether adding `step` to `t` moves it forward. It does not when the step
/// is under an ulp of `t`, zero, negative or not a number, and a tick loop
/// over such a step would never end.
fn steps_forward(t: f64, step: f64) -> bool {
    t + step > t
}

fn tick_steps(span_ns: f64, width_px: f32) -> (f64, f64) {
    let target = span_ns / (width_px.max(1.0) as f64 / 92.0);
    let exp = target.max(1.0).log10().floor();
    let base = 10f64.powf(exp);
    let major = if target < base * 2.0 {
        base
    } else if target < base * 5.0 {
        base * 2.0
    } else {
        base * 5.0
    };
    (major, major / 5.0)
}

/// Can a tick label be drawn at `x` without touching the previous one or
/// running off the end of the bar? Labels are variable width (`"12ms"` next
/// to `"1.250s"`), so spacing alone cannot guarantee they do not collide;
/// this is checked per label against what was actually drawn.
fn label_fits(x: f32, width: f32, last_right: f32, right_edge: f32) -> bool {
    const GAP_PX: f32 = 6.0;
    x >= last_right + GAP_PX && x + width <= right_edge - 2.0
}

/// `origin_ns` is the start of the capture: ruler labels are relative to it,
/// the way perfr shows capture time. Without it the labels carry the raw
/// CLOCK_MONOTONIC value -- time since boot, tens of thousands of seconds --
/// which is both meaningless to read and wide enough to overlap its neighbour.
fn paint_timebar(ui: &Ui, rect: Rect, t0: f64, t1: f64, origin_ns: f64) {
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, 0.0, theme::CANVAS());
    if t1 <= t0 {
        return;
    }
    let span = (t1 - t0).max(1.0);
    let (_major, minor) = tick_steps(span, rect.width());
    let mut t = (t0 / minor).floor() * minor;
    if !steps_forward(t, minor) {
        return;
    }
    // Signed: a window may start left of zero, and counting its first
    // tick as tick 0 put the long ticks wherever the window began.
    let mut step_i = (t / minor).round() as i64;
    let font = FontId::new(10.5, FontFamily::Monospace);
    let tick_color = theme::MUTED().lerp_to_gamma(theme::TEXT(), 0.45);
    let mut last_label_right = f32::NEG_INFINITY;
    while t <= t1 {
        let x = rect.left() + ((t - t0) / span) as f32 * rect.width();
        if x >= rect.left() && x <= rect.right() {
            let is_major = step_i.rem_euclid(5) == 0;
            let h = if is_major { 9.0 } else { 4.0 };
            painter.line_segment(
                [
                    Pos2::new(x, rect.bottom() - h),
                    Pos2::new(x, rect.bottom() - 2.0),
                ],
                Stroke::new(
                    1.0,
                    if is_major {
                        Color32::from_gray(150)
                    } else {
                        Color32::from_gray(70)
                    },
                ),
            );
            if is_major {
                // Signed, not clamped. Clamping turned every tick left of
                // `origin_ns` into the same "0ns", which reads as a broken
                // ruler rather than as "this is before the origin".
                let text = format_ns(t - origin_ns);
                let galley = painter.layout_no_wrap(text, font.clone(), tick_color);
                let label_x = x + 4.0;
                let width = galley.rect.width();
                // Drop a label rather than let it overlap: a gap in the ruler
                // is readable, two numbers on top of each other are not.
                if label_fits(label_x, width, last_label_right, rect.right()) {
                    painter.galley(Pos2::new(label_x, rect.top() + 4.0), galley, tick_color);
                    last_label_right = label_x + width;
                }
            }
        }
        let next = t + minor;
        if next <= t {
            break;
        }
        t = next;
        step_i += 1;
    }
}

fn time_at_x(x: f32, rect: Rect, t0: f64, t1: f64) -> u64 {
    let span = (t1 - t0).max(1.0);
    let frac = ((x - rect.left()) / rect.width().max(1.0)) as f64;
    (t0 + frac.clamp(0.0, 1.0) * span).max(0.0) as u64
}

fn x_at_time(t: u64, rect: Rect, t0: f64, t1: f64) -> f32 {
    let span = (t1 - t0).max(1.0);
    let w = rect.width().max(0.0); // a degenerate rect must not make min > max
    rect.left() + (((t as f64 - t0) / span) as f32 * w).clamp(0.0, w)
}

/// Draws the committed multi-select bands plus any in-progress drag.
///
/// A lone selection keeps the original look -- the area outside it is dimmed
/// and its edges drawn white. Two or more do not compose that way (dimming
/// outside each would darken the others), so a multi-band selection is marked
/// by a translucent fill inside each band instead, with white edges. The
/// in-progress drag always carries its duration label.
fn paint_selection_overlay(
    ui: &Ui,
    rect: Rect,
    t0: f64,
    t1: f64,
    committed: &[TimeMeasure],
    active: Option<TimeMeasure>,
    draw_label: bool,
    sample_band: &dyn Fn(u32) -> Option<(f32, f32)>,
) {
    paint_selection_bands(ui, rect, t0, t1, committed, active, draw_label, sample_band, &|_| true);
}

/// [`paint_selection_overlay`], for the selections `paints` says yes to.
/// The look is decided by all of them, so the lanes can be given theirs in
/// two calls: the selections on the sample bars of the tracks at rest go
/// under a track being moved, and the others over it.
fn paint_selection_bands(
    ui: &Ui,
    rect: Rect,
    t0: f64,
    t1: f64,
    committed: &[TimeMeasure],
    active: Option<TimeMeasure>,
    draw_label: bool,
    // The on-screen top/bottom of a thread's sample bar, for a selection that
    // began on one: it is drawn confined to that bar (C++ perfr's
    // per-thread callstack selection), not as a full-height column.
    sample_band: &dyn Fn(u32) -> Option<(f32, f32)>,
    paints: &dyn Fn(&TimeMeasure) -> bool,
) {
    if t1 <= t0 || !rect.is_positive() {
        return;
    }
    let bands: Vec<TimeMeasure> = committed
        .iter()
        .copied()
        .chain(active)
        .filter(|m| m.start_ns != m.stop_ns)
        // A rectangle's selection marks the sample bars it counts. Where
        // there is no bar to mark, the rectangle itself is the picture: a
        // full-height band would say every thread.
        .filter(|m| !m.from_rect || m.sample_tid.and_then(sample_band).is_some())
        .collect();
    if bands.is_empty() {
        return;
    }
    let painter = ui.painter_at(rect);
    let edge_x = |m: &TimeMeasure| {
        let min_t = m.start_ns.min(m.stop_ns);
        let max_t = m.start_ns.max(m.stop_ns);
        (
            x_at_time(min_t, rect, t0, t1),
            x_at_time(max_t, rect, t0, t1),
        )
    };
    // Where a band paints vertically: a per-thread selection sits on its
    // sample bar; anything else spans the whole height.
    let band_y = |m: &TimeMeasure| -> (f32, f32, bool) {
        match m.sample_tid.and_then(sample_band) {
            Some((a, b)) => (a.max(rect.top()), b.min(rect.bottom()), true),
            None => (rect.top(), rect.bottom(), false),
        }
    };

    // The familiar single-selection look -- dim outside, full-height white
    // edges -- only for a lone process-wide selection. A per-thread one, or
    // several, are drawn as filled bands instead.
    let lone_full = bands.len() == 1 && !band_y(&bands[0]).2;
    if lone_full {
        let (x0, x1) = edge_x(&bands[0]);
        if (x1 - x0).abs() >= 0.5 && paints(&bands[0]) {
            if x0 > rect.left() {
                painter.rect_filled(
                    Rect::from_min_max(rect.min, Pos2::new(x0, rect.bottom())),
                    0.0,
                    MEASURE_DIM,
                );
            }
            if x1 < rect.right() {
                painter.rect_filled(
                    Rect::from_min_max(Pos2::new(x1, rect.top()), rect.max),
                    0.0,
                    MEASURE_DIM,
                );
            }
            for x in [x0, x1] {
                painter.line_segment(
                    [Pos2::new(x, rect.top()), Pos2::new(x, rect.bottom())],
                    Stroke::new(1.0, Color32::WHITE),
                );
            }
        }
    } else {
        for m in bands.iter().filter(|m| paints(m)) {
            let (x0, x1) = edge_x(m);
            if (x1 - x0).abs() < 0.5 {
                continue;
            }
            let (yt, yb, confined) = band_y(m);
            painter.rect_filled(
                Rect::from_min_max(Pos2::new(x0, yt), Pos2::new(x1, yb)),
                0.0,
                MEASURE_FILL,
            );
            for x in [x0, x1] {
                painter.line_segment(
                    [Pos2::new(x, yt), Pos2::new(x, yb)],
                    Stroke::new(1.0, Color32::WHITE),
                );
            }
            // Frame a bar-confined band top and bottom so it reads as a
            // selected strip, the way the C++ bar highlights.
            if confined {
                for y in [yt, yb] {
                    painter.line_segment(
                        [Pos2::new(x0, y), Pos2::new(x1, y)],
                        Stroke::new(1.0, Color32::WHITE),
                    );
                }
            }
        }
    }

    if draw_label {
        // The process-wide dimension arrow is drawn separately, pinned under
        // the ruler so it stays visible however far the lanes are scrolled
        // (see `paint_measure_arrows`).
        // A per-thread drag still shows its duration at the cursor, on its bar.
        if let Some(m) = active.filter(|m| m.start_ns != m.stop_ns && m.sample_tid.is_some()) {
            let min_t = m.start_ns.min(m.stop_ns);
            let max_t = m.start_ns.max(m.stop_ns);
            let text = display_time_ns(max_t.saturating_sub(min_t));
            let stop_x = x_at_time(m.stop_ns, rect, t0, t1);
            let y = m.label_y.clamp(rect.top() + 8.0, rect.bottom() - 8.0);
            let align = if m.stop_ns < m.start_ns {
                Align2::LEFT_CENTER
            } else {
                Align2::RIGHT_CENTER
            };
            painter.text(
                Pos2::new(stop_x, y),
                align,
                text,
                FontId::new(12.0, fonts::medium()),
                Color32::WHITE,
            );
        }
    }
}

/// Samples in the union of `ranges`, from the viewer's own index: a SAMPLE
/// tick counts when its time falls inside a window and the window's thread
/// filter (if any) is its thread. Lanes are sorted by start, so each window
/// is a binary search plus the run inside it.
fn count_samples_in(index: &TrackIndex, ranges: &[(u64, u64, Option<u32>)]) -> u64 {
    let mut n = 0u64;
    for (key, lane) in index.lanes() {
        if key.kind != kind::SAMPLE {
            continue;
        }
        let ev = lane.events();
        for &(a, b, tid) in ranges {
            if tid.is_some_and(|t| t != key.tid) {
                continue;
            }
            let lo = ev.partition_point(|e| e.start_ns < a);
            let hi = ev.partition_point(|e| e.start_ns <= b);
            n += hi.saturating_sub(lo) as u64;
        }
    }
    n
}

/// The report panel's one-line description of what is selected.
fn describe_selection(ranges: &[(u64, u64, Option<u32>)]) -> String {
    let total: u64 = ranges.iter().map(|(a, b, _)| b.saturating_sub(*a)).sum();
    let ms = total as f64 / 1e6;
    match ranges {
        [] => "whole capture".to_string(),
        [(a, b, Some(tid))] => {
            format!("thread {tid}, {:.1} ms selected", (b.saturating_sub(*a)) as f64 / 1e6)
        }
        [(a, b, None)] => format!("over {:.1} ms selected", (b.saturating_sub(*a)) as f64 / 1e6),
        // One window on several threads is what a rectangle selects.
        [(a, b, Some(_)), rest @ ..] if rest.iter().all(|(c, d, tid)| c == a && d == b && tid.is_some()) => {
            format!("{} threads, {:.1} ms selected", ranges.len(), (b.saturating_sub(*a)) as f64 / 1e6)
        }
        _ => format!("{} selections, {ms:.1} ms total", ranges.len()),
    }
}

/// `perfr_display_formats::GetDisplayTime`: `"%.3f %s"` with the same unit steps.
fn display_time_ns(ns: u64) -> String {
    let ns = ns as f64;
    if ns < 1_000.0 {
        format!("{ns:.3} ns")
    } else if ns < 1_000_000.0 {
        format!("{:.3} us", ns / 1_000.0)
    } else if ns < 1_000_000_000.0 {
        format!("{:.3} ms", ns / 1_000_000.0)
    } else if ns < 60_000_000_000.0 {
        format!("{:.3} s", ns / 1_000_000_000.0)
    } else if ns < 3_600_000_000_000.0 {
        format!("{:.3} min", ns / 60_000_000_000.0)
    } else if ns < 86_400_000_000_000.0 {
        format!("{:.3} h", ns / 3_600_000_000_000.0)
    } else {
        format!("{:.3} days", ns / 86_400_000_000_000.0)
    }
}

/// A duration in four significant figures, for a table short of room:
/// "595.0 us" where `display_time_ns` writes "594.957 us".
fn display_time_ns_compact(ns: u64) -> String {
    if ns < 1_000 {
        return format!("{ns} ns");
    }
    let (v, unit) = [(1e3, "us"), (1e6, "ms"), (1e9, "s"), (60e9, "min"), (3600e9, "h"), (86400e9, "days")]
        .iter()
        .rev()
        .find(|(scale, _)| ns as f64 >= *scale)
        .map(|(scale, unit)| (ns as f64 / scale, *unit))
        .unwrap();
    // Seconds run to 60 before minutes take over; the rest to 1000.
    if v >= 100.0 {
        format!("{v:.1} {unit}")
    } else if v >= 10.0 {
        format!("{v:.2} {unit}")
    } else {
        format!("{v:.3} {unit}")
    }
}

/// `QtTextRenderer::AddTextTrailingCharsPrioritized`: keep `elapsed`, ellipsize the name.
fn elide_to_width(s: &str, max_w: f32, measure: &mut impl FnMut(&str) -> f32) -> String {
    if s.is_empty() || measure(s) <= max_w {
        return s.to_string();
    }
    if measure("…") > max_w {
        return String::new();
    }
    let chars: Vec<char> = s.chars().collect();
    let mut lo = 0usize;
    let mut hi = chars.len();
    while lo < hi {
        let mid = (lo + hi).div_ceil(2);
        let mut cand: String = chars[..mid].iter().collect();
        cand.push('…');
        if measure(&cand) <= max_w {
            lo = mid;
        } else {
            hi = mid.saturating_sub(1);
        }
    }
    if lo == 0 {
        "…".into()
    } else {
        let mut out: String = chars[..lo].iter().collect();
        out.push('…');
        out
    }
}

/// How wide a hover box may grow before its text wraps: most of the window,
/// never less than egui's default. A long templated function name reads on
/// one or two lines instead of twenty.
fn hover_box_width(window_w: f32) -> f32 {
    (window_w * 0.85 - 24.0).max(500.0)
}

fn live_repaint(demo: bool, capturing: bool, dragging: bool, selected: bool) -> bool {
    demo || capturing || dragging || selected
}

fn chrome_interaction(pointer_down: bool, keys: bool, text_or_wheel: bool) -> bool {
    pointer_down || keys || text_or_wheel
}

/// Skip rebuilding inspector/header widgets on the 100ms idle wake.
fn skip_idle_chrome(live: bool, interaction: bool, search_sel_changed: bool) -> bool {
    !live && !interaction && !search_sel_changed
}

/// Header rail uses the row's own clip, not the body-leaf Y-cull window.
fn header_row_intersects_clip(row_y: f32, row_h: f32, clip_y0: f32, clip_y1: f32) -> bool {
    row_y + row_h >= clip_y0 && row_y <= clip_y1
}

fn timeslice_text(name: &str, elapsed: &str) -> String {
    format!("{name} {elapsed}")
}

fn timeslice_label_fitting(
    name: &str,
    elapsed: &str,
    max_w: f32,
    measure: &mut impl FnMut(&str) -> f32,
) -> String {
    let full = timeslice_text(name, elapsed);
    if measure(&full) <= max_w {
        return full;
    }
    if measure(elapsed) < max_w {
        let leading = format!("{name} ");
        let elided = elide_to_width(&leading, max_w - measure(elapsed), measure);
        format!("{elided}{elapsed}")
    } else {
        elide_to_width(&full, max_w, measure)
    }
}

/// Draw origin for a clip label so the *glyphs* sit in the vertical
/// middle of the scope bar. `mesh` is `Galley::mesh_bounds` (tighter than
/// the line box). A 11 pt galley is ~16 px tall; `LEFT_BOTTOM` plus that
/// height pinned the ink to the top of compact (14 px) and even 20 px bars.
fn clip_label_origin(box_rect: Rect, pos_x: f32, mesh: Rect, galley_size: Vec2) -> Pos2 {
    const PAD_X: f32 = 2.0;
    let glyph = if mesh.height() > 0.5 {
        mesh
    } else {
        Rect::from_min_size(Pos2::ZERO, galley_size)
    };
    let mid_y = 0.5 * (box_rect.top() + box_rect.bottom());
    Pos2::new(pos_x + PAD_X, mid_y - glyph.center().y)
}

/// `TimerTrack::DrawTimesliceText` as an egui overlay on instanced boxes.
fn paint_clip_labels(
    ui: &Ui,
    body: Rect,
    intern: &InternTable,
    instances: &[ScopeInstance],
    x_shift: f32,
    set: ClipLabelSet,
    dragged: Option<TrackKey>,
    cache: &mut ClipLabelCache,
) {
    if instances.is_empty() {
        return;
    }
    let font = FontId::new(11.0, fonts::medium());
    let fonts = ui.fonts(|f| f.clone());
    if cache.min_w <= 0.0 {
        cache.min_w = cache.measure(&fonts, &font, "W");
    }
    let min_w = cache.min_w;
    let view = body.intersect(ui.clip_rect());
    if !view.is_positive() {
        return;
    }
    for inst in instances {
        if inst.kind == kind::VALUE {
            continue;
        }
        if let Some(key) = dragged {
            let on = key.owns(inst.pid, inst.tid, inst.kind);
            match set {
                ClipLabelSet::All => {}
                ClipLabelSet::Rest if on => continue,
                ClipLabelSet::Dragged if !on => continue,
                _ => {}
            }
        } else if set == ClipLabelSet::Dragged {
            continue;
        }
        if inst.kind != kind::API_SCOPE && inst.kind != kind::API_TRACK {
            continue;
        }
        if inst.w <= min_w {
            continue;
        }
        let box_rect = Rect::from_min_size(
            Pos2::new(body.left() + inst.x + x_shift, body.top() + inst.y),
            Vec2::new(inst.w, inst.h),
        );
        let clip = box_rect.intersect(view);
        if clip.width() <= min_w || clip.height() < 8.0 {
            continue;
        }
        let pos_x = box_rect.left().max(body.left());
        let max_size = (box_rect.right() - pos_x).max(0.0);
        if max_size <= min_w {
            continue;
        }
        let Some(galley) = cache.galley(&fonts, &font, intern, inst, max_size - 2.0) else {
            continue;
        };
        let pos = clip_label_origin(box_rect, pos_x, galley.mesh_bounds, galley.size());
        ui.painter_at(clip).galley(pos, galley, label_ink(inst.color));
    }
}

/// Readable text over a scope box: near-black on a light fill, near-white on
/// a dark one. Rec. 601 luma. The old code always used white, which a light
/// scheme's paler accent boxes (Solarized yellow, say) washed out.
fn label_ink(fill_argb: u32) -> Color32 {
    let r = (fill_argb >> 16) & 0xFF;
    let g = (fill_argb >> 8) & 0xFF;
    let b = fill_argb & 0xFF;
    let luma = (r * 54 + g * 183 + b * 19) / 256;
    if luma > 150 {
        Color32::from_rgb(0x14, 0x16, 0x1A)
    } else {
        Color32::WHITE
    }
}

fn format_ns(t: f64) -> String {
    let sign = if t < 0.0 { "-" } else { "" };
    let t = t.abs();
    if t >= 1e9 {
        format!("{sign}{:.3}s", t / 1e9)
    } else if t >= 1e6 {
        format!("{sign}{:.1}ms", t / 1e6)
    } else if t >= 1e3 {
        format!("{sign}{:.0}µs", t / 1e3)
    } else {
        format!("{sign}{t:.0}ns")
    }
}

/// The capture timer's state. `base_s` is the elapsed observed on the
/// capture clock (live edge minus capture start) at viewer time
/// `anchored_at_s`; between observations the viewer's clock carries it, so
/// it ticks smoothly when no event arrives, and an observation that
/// disagrees by more than `CAPTURE_TIMER_REANCHOR_S` re-anchors it (a viewer
/// that joined late, a stalled socket). `shown_s` is what is drawn; it
/// freezes when the capture stops.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct CaptureTimer {
    base_s: f64,
    anchored_at_s: f64,
    shown_s: f64,
    running: bool,
}

const CAPTURE_TIMER_REANCHOR_S: f64 = 0.25;

fn capture_timer_tick(t: &mut CaptureTimer, capturing: bool, observed_s: Option<f64>, now_s: f64) {
    if capturing {
        if !t.running {
            let start = observed_s.unwrap_or(0.0);
            *t = CaptureTimer { base_s: start, anchored_at_s: now_s, shown_s: start, running: true };
            return;
        }
        let predicted = t.base_s + (now_s - t.anchored_at_s).max(0.0);
        if let Some(observed) = observed_s {
            if (observed - predicted).abs() > CAPTURE_TIMER_REANCHOR_S {
                t.base_s = observed;
                t.anchored_at_s = now_s;
                t.shown_s = observed;
                return;
            }
        }
        t.shown_s = predicted;
    } else if t.running {
        // The capture's own length when the clock is known: the last status
        // carries the live edge, and the stop latency would overshoot it.
        t.running = false;
        t.shown_s = observed_s.unwrap_or(t.shown_s);
    }
}

/// The capture timer's slot: room for the widest it reads short of ten
/// hours, `h:mm:ss`, so the digits never nudge what is beside it.
fn capture_timer_slot_w(ui: &Ui, font: &FontId) -> f32 {
    ui.fonts(|f| f.glyph_width(font, '0')) * 8.0
}

/// The slot of the size beside the timer: a gap, and room for the widest it
/// reads, `999.9 MB`.
fn capture_size_slot_w(ui: &Ui, font: &FontId) -> f32 {
    ui.fonts(|f| f.glyph_width(font, '0')) * 9.5
}

/// What [`PerfrLiveApp::capture_size`] found to show.
#[derive(Clone, Copy, Debug, PartialEq)]
struct CaptureSize {
    bytes: u64,
    ring_bytes: u64,
    /// The ring has started dropping its oldest events.
    full: bool,
}

/// Where the page is in dropping what the service's ring dropped
/// ([`PerfrLiveApp::tick_eviction`]).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Eviction {
    /// Everything held that ended before this has been dropped.
    done_ns: u64,
    /// The pass in progress: the time it drops before, and the lane it has
    /// reached (`None` before the first).
    pass: Option<(u64, Option<LaneKey>)>,
}

/// A pass starts when it would drop this share of the time held.
const EVICTION_SHARE: f64 = 0.05;

/// The events of the service's capture the page holds for each GiB its
/// memory may grow to. An event costs the page about 50 bytes (measured:
/// 900 MB of WebAssembly memory at 16 million events), and where the
/// memory ends an allocation that fails is the end of the page. 12 million
/// is 0.6 GB of each GiB, with room left for lanes to double.
const PAGE_EVENTS_PER_GIB: usize = 12_000_000;

/// The most events of the service's capture the page holds, for the memory
/// it may grow to. A ring sized in saved bytes can hold more events than a
/// page has room for, so past this many the page keeps the newest and
/// drops the rest, which the ring and a save still hold. With 4 GiB it is
/// 48 million, which is more than a 500 MB ring of the densest events (45
/// million); with the 2 GiB a browser may fall back to, 24 million.
fn page_event_cap(memory_limit_bytes: u64) -> usize {
    (memory_limit_bytes >> 30).clamp(1, 4) as usize * PAGE_EVENTS_PER_GIB
}

/// The most of them in one lane, whatever the memory. A lane is one
/// vector, which doubles when it is full, and on a 32-bit page a vector
/// ends at 2 GiB: one of more than 33 million events cannot double, and
/// the attempt is the end of the page.
const LANE_EVENT_CAP: usize = 24_000_000;

/// How far the page's memory may grow, in bytes. The pack is linked for
/// 4 GiB. The page that loads it makes the memory, and says in
/// `window.__perfr_wasm_max_pages` when the browser gave it less.
fn page_memory_limit() -> u64 {
    const LINKED: u64 = 4 << 30;
    #[cfg(target_arch = "wasm32")]
    {
        let pages = web_sys::window()
            .and_then(|w| js_sys::Reflect::get(&w, &wasm_bindgen::JsValue::from_str("__perfr_wasm_max_pages")).ok())
            .and_then(|v| v.as_f64())
            .filter(|pages| *pages >= 1.0);
        pages.map_or(LINKED, |pages| ((pages as u64) << 16).min(LINKED))
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        LINKED
    }
}

/// When the page holds more events than `cap`: the time to drop before, to
/// be left with nine tenths of `cap`. `None` while it is inside `cap`.
///
/// The events are not counted by time anywhere, so the time is an
/// estimate: what is held ended between the last cut and `held_to_ns`,
/// evenly enough that dropping a share of that span drops about that share
/// of the events. A pass that drops too few is followed by another.
fn page_cut(held: usize, cap: usize, done_ns: u64, held_from_ns: u64, held_to_ns: u64) -> Option<u64> {
    if held <= cap {
        return None;
    }
    let from = done_ns.max(held_from_ns);
    let span = held_to_ns.saturating_sub(from);
    let keep = cap - cap / 10;
    let share = (held - keep) as f64 / held as f64;
    // Past `from` by something, however short the span: a pass has to drop.
    Some(from + ((span as f64 * share) as u64).max(1))
}

/// Events in the lanes one frame of a pass visits (it visits one lane at
/// the least): a few milliseconds of a frame at the most.
const EVICTION_EVENTS_PER_FRAME: usize = 1 << 20;

/// Whether to start dropping what ended before `target_ns`, the service's
/// latest word, given that everything before `done_ns` already went and
/// what is held spans `held_from_ns..held_to_ns`.
///
/// While a capture runs the target moves a little with every status, and a
/// pass costs a walk of the lanes: it is worth one when what goes is
/// [`EVICTION_SHARE`] of the time held, so the page holds that much more
/// than the ring at the most. A capture that has ended moves it no more,
/// and what is on screen should be what a save holds: any difference is
/// dropped.
fn eviction_due(done_ns: u64, target_ns: u64, held_from_ns: u64, held_to_ns: u64, capturing: bool) -> bool {
    // What is held can begin after the last pass's cut, and before it (an
    // event that began early and ended late is still held).
    let from = done_ns.max(held_from_ns);
    if target_ns <= from {
        return false;
    }
    !capturing || (target_ns - from) as f64 >= EVICTION_SHARE * held_to_ns.saturating_sub(from) as f64
}

/// The ring size in the settings box: megabytes, with no more decimals
/// than the number of bytes needs (`500`, `67.108864`).
fn format_ring_mb(bytes: u64) -> String {
    let text = format!("{}.{:06}", bytes / 1_000_000, bytes % 1_000_000);
    text.trim_end_matches('0').trim_end_matches('.').to_string()
}

/// What was typed in that box, in bytes. A number of megabytes, with or
/// without `MB` after it.
fn parse_ring_mb(text: &str) -> Option<u64> {
    let text = text.trim();
    let number = text.strip_suffix("MB").or_else(|| text.strip_suffix("mb")).unwrap_or(text).trim();
    let mb: f64 = number.parse().ok()?;
    (mb.is_finite() && mb > 0.0 && mb < 1e12).then(|| (mb * 1e6).round() as u64)
}

/// How many functions auto-profiling currently has armed, from the status
/// object's `hooked` array. Manual hooks live in the viewer's selection and
/// are counted separately.
fn auto_hooked_count(status: &serde_json::Value) -> usize {
    status.get("hooked").and_then(|h| h.as_array()).map(|a| a.len()).unwrap_or(0)
}

/// One line for every place that says whether anything is hooked. Auto-profile
/// hooks are not in `selected_hooks`; counting only those made the settings
/// row and the top-down hint say "no functions hooked" while ten were armed.
fn format_hooked_count(manual: usize, auto: usize) -> String {
    match (manual, auto) {
        (0, 0) => "no functions hooked".to_string(),
        (0, 1) => "1 auto-profile function hooked".to_string(),
        (0, n) => format!("{n} auto-profile functions hooked"),
        (1, 0) => "1 function hooked".to_string(),
        (n, 0) => format!("{n} functions hooked"),
        (m, a) => format!("{m} manual, {a} auto-profile hooked"),
    }
}

fn hooked_hint_line(manual: usize, auto: usize, capturing: bool) -> (String, bool) {
    if manual == 0 && auto == 0 {
        ("no functions hooked — tick a row to instrument it on the next Record".to_string(), false)
    } else if manual == 0 {
        (format!("{} during this capture", format_hooked_count(0, auto)), true)
    } else if capturing {
        (format!("{} — they arm on the next Record", format_hooked_count(manual, auto)), true)
    } else {
        (format!("{} — press Record to instrument them", format_hooked_count(manual, auto)), true)
    }
}

/// The hover text of the status line while auto-profiling: what is hooked,
/// what each costs, and what it did last. Empty when it has not run.
fn auto_profile_summary(status: &serde_json::Value) -> String {
    let Some(obj) = status.as_object() else { return String::new() };
    let mut text = String::new();
    if let Some(hooked) = obj.get("hooked").and_then(|h| h.as_array()) {
        text.push_str("Hooked:\n");
        for h in hooked {
            let name = h.get("name").and_then(|n| n.as_str()).unwrap_or("?");
            let per_s = h.get("per_s").and_then(|n| n.as_f64()).unwrap_or(0.0);
            text.push_str(&format!("  {name}  {per_s:.0}/s\n"));
        }
    }
    if let Some(log) = obj.get("log").and_then(|l| l.as_array()).filter(|l| !l.is_empty()) {
        text.push_str("Lately:\n");
        for line in log {
            text.push_str(&format!("  {}\n", line.as_str().unwrap_or("")));
        }
    }
    text.trim_end().to_string()
}

/// `m:ss.t` under an hour, `h:mm:ss` from there: a timer, not a duration.
fn format_elapsed(s: f64) -> String {
    let s = s.max(0.0);
    let hours = (s / 3600.0).floor();
    if hours >= 1.0 {
        let rest = s - hours * 3600.0;
        let minutes = (rest / 60.0).floor();
        let seconds = (rest - minutes * 60.0).floor();
        format!("{hours:.0}:{minutes:02.0}:{seconds:02.0}")
    } else {
        let minutes = (s / 60.0).floor();
        let tenths = ((s - minutes * 60.0) * 10.0).floor() / 10.0;
        format!("{minutes:.0}:{tenths:04.1}")
    }
}

mod compare;

#[cfg(test)]
mod state_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_ring_size_reads_and_writes_as_megabytes() {
        assert_eq!(format_ring_mb(500_000_000), "500");
        assert_eq!(format_ring_mb(1_500_000), "1.5");
        assert_eq!(format_ring_mb(1 << 26), "67.108864");
        assert_eq!(format_ring_mb(1), "0.000001");
        assert_eq!(format_ring_mb(0), "0");
        assert_eq!(parse_ring_mb("500"), Some(500_000_000));
        assert_eq!(parse_ring_mb(" 1.5 MB "), Some(1_500_000));
        assert_eq!(parse_ring_mb("250mb"), Some(250_000_000));
        // Every size the service can report comes back as it was.
        for bytes in [1u64 << 20, 1 << 26, 500_000_000, (8 << 30) - 1, 123_456_789] {
            assert_eq!(parse_ring_mb(&format_ring_mb(bytes)), Some(bytes));
        }
        for text in ["", "lots", "-5", "0", "NaN", "inf", "1e30"] {
            assert_eq!(parse_ring_mb(text), None, "{text:?}");
        }
    }

    #[test]
    fn a_pass_starts_when_it_would_drop_a_share_of_what_is_held() {
        // 100 s held from 1000 s; nothing dropped yet.
        let s = 1_000_000_000u64;
        assert!(!eviction_due(0, 0, 1000 * s, 1100 * s, true), "the ring has dropped nothing");
        assert!(!eviction_due(0, 1004 * s, 1000 * s, 1100 * s, true), "4% of what is held");
        assert!(eviction_due(0, 1005 * s, 1000 * s, 1100 * s, true));
        // After a pass: counted from where it cut, though an event that
        // began before the cut is still held.
        assert!(!eviction_due(1005 * s, 1005 * s, 1000 * s, 1100 * s, true), "already dropped");
        assert!(!eviction_due(1005 * s, 1009 * s, 1000 * s, 1100 * s, true));
        assert!(eviction_due(1005 * s, 1010 * s, 1000 * s, 1100 * s, true));
        // The capture ended: whatever is left to drop goes.
        assert!(eviction_due(1005 * s, 1006 * s, 1000 * s, 1100 * s, false));
        assert!(!eviction_due(1005 * s, 1005 * s, 1000 * s, 1100 * s, false));
        // A cut from before what is held (another capture's) drops nothing.
        assert!(!eviction_due(0, 900 * s, 1000 * s, 1100 * s, false));
    }

    #[test]
    fn past_its_limit_the_page_cuts_to_nine_tenths_of_it() {
        // Inside the limit, and at it: nothing to do.
        assert_eq!(page_cut(900, 1_000, 0, 100, 200), None);
        assert_eq!(page_cut(1_000, 1_000, 0, 100, 200), None);
        // 2000 held over 1000 ns, 1000 allowed: 900 stay, 55% of the span goes.
        assert_eq!(page_cut(2_000, 1_000, 0, 5_000, 6_000), Some(5_550));
        // Counted from the last cut when what is held begins before it.
        assert_eq!(page_cut(2_000, 1_000, 5_500, 5_000, 6_000), Some(5_775));
        // A span of nothing still moves the cut.
        assert_eq!(page_cut(2_000, 1_000, 0, 7_000, 7_000), Some(7_001));
    }

    #[test]
    fn the_pages_limits_fit_its_memory_and_a_lane_can_always_double() {
        // An event at its worst is 64 bytes: its lane's vector just doubled.
        for gib in 1..=4u64 {
            assert!(page_event_cap(gib << 30) as u64 * 64 < gib << 30, "{gib} GiB");
        }
        assert_eq!(page_event_cap(2 << 30), 24_000_000);
        assert_eq!(page_event_cap(4 << 30), 48_000_000);
        // More than a full default ring of the densest events.
        assert!(page_event_cap(4 << 30) > 46_000_000);
        // Whatever a page says of its memory, there is a limit.
        assert_eq!(page_event_cap(0), 12_000_000);
        assert_eq!(page_event_cap(u64::MAX), 48_000_000);
        // A full lane's vector doubles to less than a 32-bit `isize::MAX`.
        let event = std::mem::size_of::<perfr_live_event::LiveEvent>() as u64;
        assert!(LANE_EVENT_CAP as u64 * 2 * event <= i32::MAX as u64);
    }

    #[test]
    fn the_ingest_budget_is_a_share_of_the_frame_period_within_bounds() {
        // No frame before this one, and a fast frame: the floor.
        assert_eq!(ingest_budget_ns(0), INGEST_MIN_NS);
        assert_eq!(ingest_budget_ns(1_000_000), INGEST_MIN_NS);
        // 60 fps and 4 fps: the share of the period.
        assert_eq!(ingest_budget_ns(16_600_000), 6_640_000);
        assert_eq!(ingest_budget_ns(250_000_000), INGEST_MAX_NS);
        assert!(ingest_budget_ns(50_000_000) > ingest_budget_ns(20_000_000));
    }

    #[test]
    fn the_queue_is_drained_until_the_budget_is_spent_and_always_by_one() {
        use std::cell::Cell;
        let queue = |n: usize| -> std::collections::VecDeque<Vec<u8>> { (0..n).map(|i| vec![i as u8]).collect() };
        // Each message costs 1 ms on this clock.
        let clock = Cell::new(0u64);
        let mut taken = Vec::new();
        let mut q = queue(10);
        drain_for(&mut q, 3_000_000, || clock.get(), |b| {
            taken.push(b[0]);
            clock.set(clock.get() + 1_000_000);
            true
        });
        assert_eq!(taken, [0, 1, 2], "oldest first, until the budget has passed");
        assert_eq!(q.len(), 7, "the rest waits for the next frame");

        // No budget at all still takes one: a message larger than the
        // budget must not stall the stream.
        let mut q = queue(3);
        let mut n = 0;
        drain_for(&mut q, 0, || 0, |_| {
            n += 1;
            true
        });
        assert_eq!((n, q.len()), (1, 2));

        // A megabyte was the old limit. Ten of them inside the budget all go.
        let mut q: std::collections::VecDeque<Vec<u8>> = (0..10).map(|_| vec![0u8; 1 << 20]).collect();
        let mut n = 0;
        drain_for(&mut q, 5_000_000, || 0, |_| {
            n += 1;
            true
        });
        assert_eq!((n, q.len()), (10, 0), "bytes are not what is counted");

        // A refused message ends the frame's ingest and is not put back.
        let mut q = queue(4);
        let mut n = 0;
        drain_for(&mut q, u64::MAX, || 0, |_| {
            n += 1;
            n < 2
        });
        assert_eq!((n, q.len()), (2, 2));
    }
    use crate::tracks::TrackStrip;
    use perfr_live_event::{chrome, kind, LiveEvent};


    fn proc(pid: u32, name: &str, path: &str) -> ProcessJson {
        ProcessJson {
            pid,
            name: name.into(),
            cpu: 0.0,
            path: path.into(),
        }
    }

    #[test]
    fn compact_durations_keep_four_significant_figures_in_the_same_units() {
        assert_eq!(display_time_ns_compact(500), "500 ns");
        assert_eq!(display_time_ns_compact(75_564), "75.56 us");
        assert_eq!(display_time_ns_compact(594_957), "595.0 us");
        assert_eq!(display_time_ns_compact(3_023_000), "3.023 ms");
        assert_eq!(display_time_ns_compact(12_899_000), "12.90 ms");
        assert_eq!(display_time_ns_compact(90_000_000_000), "1.500 min");
        // Never wider than the full form.
        for ns in [999, 1_000, 99_999_999, 123_456_789_012] {
            assert!(display_time_ns_compact(ns).len() <= display_time_ns(ns).len());
        }
    }

    #[test]
    fn a_long_name_gives_way_to_the_numbers_then_the_module_to_the_name() {
        // Room for everything: the name takes what the module leaves.
        assert_eq!(name_column_width(1000.0, 500.0, 120.0, 80.0), 380.0);
        // Tight: the module scrolls out before the name drops under its floor.
        assert_eq!(name_column_width(650.0, 500.0, 120.0, 80.0), 150.0);
        // Too narrow even for the numbers: the name stops at the floor.
        assert_eq!(name_column_width(400.0, 500.0, 120.0, 80.0), 80.0);
    }

    #[test]
    fn process_menu_orders_cpu_descending_with_stable_ties() {
        let mut rows = vec![proc(3, "third", ""), proc(1, "first", ""), proc(2, "second", "")];
        rows[2].cpu = 80.0;
        sort_processes_by_cpu(&mut rows);
        assert_eq!(rows.iter().map(|p| p.pid).collect::<Vec<_>>(), [2, 1, 3]);
        rows[2].cpu = 90.0;
        sort_processes_by_cpu(&mut rows);
        assert_eq!(rows.iter().map(|p| p.pid).collect::<Vec<_>>(), [3, 2, 1]);
        assert_eq!(selection_after_process_refresh(Some(2), &[], &rows).0, Some(2));
    }

    #[test]
    fn thread_background_does_not_depend_on_tid_parity() {
        let row = |tid| RowId::Thread(crate::tracks::ThreadId { pid: 42, tid });
        assert_eq!(row_process_wash(row(10), false), row_process_wash(row(11), false));
    }

    #[test]
    fn captured_names_resolve_only_to_unique_functions() {
        let first = FunctionHit { function_id: 1, name: "work".into(), module: "one".into(), size: 16, safety: String::new(), safety_reason: String::new() };
        let other = FunctionHit { function_id: 2, module: "two".into(), ..first.clone() };
        assert_eq!(unique_named_function("work", [&first, &first].into_iter()).unwrap().function_id, 1);
        assert!(unique_named_function("work", [&first, &other].into_iter()).is_none());
        assert!(unique_named_function("custom manual label", [&first].into_iter()).is_none());
        let unresolved = FunctionHit { function_id: 0, ..first.clone() };
        assert!(unique_named_function("work", [&unresolved].into_iter()).is_none());
    }

    #[test]
    fn tree_sort_preserves_original_paths_and_sibling_boundaries() {
        use crate::net::TreeNodeJson;
        let nodes = vec![
            TreeNodeJson { name: "Zulu".into(), module: "beta".into(), function_id: 1, inclusive_percent: 20.0,
                children: vec![TreeNodeJson { name: "child".into(), ..Default::default() }], ..Default::default() },
            TreeNodeJson { name: "Alpha".into(), module: "alpha".into(), function_id: 2, inclusive_percent: 80.0, ..Default::default() },
        ];
        let hooked = [1].into_iter().collect();
        assert_eq!(sorted_tree_indices(&nodes, (4, false), &hooked), vec![1, 0]);
        assert_eq!(sorted_tree_indices(&nodes, (5, true), &hooked), vec![0, 1]);
        assert_eq!(sorted_tree_indices(&nodes, (1, true), &hooked), vec![1, 0]);
        assert_eq!(sorted_tree_indices(&nodes, (0, true), &hooked), vec![0, 1]);
        assert_eq!(nodes[0].children[0].name, "child");
    }

    #[test]
    fn row_hook_actions_respect_selection_and_disassembly_target() {
        let selected = [0, 7, 9, 11].into_iter().collect();
        for action in [HookAction::Hook, HookAction::Unhook] {
            assert_eq!(row_hook_targets(action, 9, &selected), vec![7, 9, 11]);
            assert_eq!(row_hook_targets(action, 13, &selected), vec![13]);
            assert!(row_hook_targets(action, 0, &selected).is_empty());
        }
        assert_eq!(row_hook_targets(HookAction::Disassemble, 9, &selected), vec![9]);
    }

    #[test]
    fn process_filter_matches_pid_name_and_path() {
        assert!(process_matches_filter(42, "chrome", "/opt/chrome", ""));
        assert!(process_matches_filter(42, "chrome", "/opt/chrome", " 42 "));
        assert!(process_matches_filter(42, "chrome", "/opt/chrome", "CHR"));
        assert!(process_matches_filter(42, "chrome", "/opt/chrome", "opt/"));
        assert!(!process_matches_filter(
            42,
            "chrome",
            "/opt/chrome",
            "firefox"
        ));
        assert!(!process_matches_filter(42, "chrome", "/opt/chrome", "43"));
    }

    #[test]
    fn process_refresh_keeps_selection_or_clears_if_gone() {
        let list = [proc(10, "a", ""), proc(20, "b", "")];
        assert_eq!(selection_after_process_refresh(Some(20), &[], &list), (Some(20), vec![]));
        assert_eq!(selection_after_process_refresh(Some(99), &[], &list), (None, vec![]));
        assert_eq!(selection_after_process_refresh(None, &[], &list), (None, vec![]));
    }

    #[test]
    fn process_refresh_keeps_the_other_ticked_processes_that_still_run() {
        let list = [proc(10, "a", ""), proc(20, "b", ""), proc(30, "c", "")];
        assert_eq!(selection_after_process_refresh(Some(20), &[30, 99, 10], &list), (Some(20), vec![30, 10]));
        // The selected one exited: the first of the others the user ticked
        // is selected, which is not a process nobody asked for.
        assert_eq!(selection_after_process_refresh(Some(99), &[98, 30, 10], &list), (Some(30), vec![10]));
        assert_eq!(selection_after_process_refresh(Some(99), &[98], &list), (None, vec![]));
    }

    #[test]
    fn a_row_selects_one_process_and_a_box_adds_or_removes_one() {
        use ProcessPick::{Row, Tick};
        // A row is that process alone, as it always was.
        assert_eq!(pick_process(None, &[], Row(10)), (Some(10), vec![]));
        assert_eq!(pick_process(Some(10), &[], Row(20)), (Some(20), vec![]));
        assert_eq!(pick_process(Some(10), &[20, 30], Row(40)), (Some(40), vec![]));
        assert_eq!(pick_process(Some(10), &[20, 30], Row(10)), (Some(10), vec![20, 30]));
        // A box adds to what is selected, and is the selection when
        // nothing is.
        assert_eq!(pick_process(None, &[], Tick(10)), (Some(10), vec![]));
        assert_eq!(pick_process(Some(10), &[], Tick(20)), (Some(10), vec![20]));
        assert_eq!(pick_process(Some(10), &[20], Tick(30)), (Some(10), vec![20, 30]));
        // And takes away: one of the others, or the selected one, whose
        // place the first of the others takes.
        assert_eq!(pick_process(Some(10), &[20, 30], Tick(20)), (Some(10), vec![30]));
        assert_eq!(pick_process(Some(10), &[20, 30], Tick(10)), (Some(20), vec![30]));
        assert_eq!(pick_process(Some(10), &[], Tick(10)), (None, vec![]));
        // The row of a ticked process makes it the selected one of them:
        // the two trade places and nothing leaves the capture.
        assert_eq!(pick_process(Some(10), &[20, 30], Row(30)), (Some(30), vec![20, 10]));
    }

    #[test]
    fn the_picker_lists_the_ticked_processes_first_and_the_rest_as_they_come() {
        let list = [proc(10, "a", ""), proc(20, "b", ""), proc(30, "c", ""), proc(40, "d", "")];
        let pids = |order: Vec<usize>| order.into_iter().map(|i| list[i].pid).collect::<Vec<_>>();
        assert_eq!(pids(picker_order(&list, None, &[])), [10, 20, 30, 40]);
        assert_eq!(pids(picker_order(&list, Some(30), &[])), [30, 10, 20, 40]);
        assert_eq!(pids(picker_order(&list, Some(40), &[20, 99])), [20, 40, 10, 30]);
    }

    #[test]
    fn the_first_process_list_does_not_guess_pid_1_during_a_capture() {
        assert_eq!(default_pid_for_first_list(false, false, false, 0, true), None);
        assert_eq!(default_pid_for_first_list(true, true, true, 4242, true), None);
        assert_eq!(default_pid_for_first_list(true, true, true, 0, true), None);
        assert_eq!(default_pid_for_first_list(true, true, false, 4242, true), None);
        // Idle real service: the operator picks. Demo (no hooks) still gets pid 1.
        assert_eq!(default_pid_for_first_list(true, true, false, 0, true), None);
        assert_eq!(default_pid_for_first_list(true, false, false, 0, true), Some(1));
        assert_eq!(default_pid_for_first_list(true, false, false, 0, false), None);
        assert!(capture_blocks_symbol_load(true, 4242, 1));
        assert!(!capture_blocks_symbol_load(true, 4242, 4242));
        assert!(!capture_blocks_symbol_load(false, 4242, 1));
    }

    #[test]
    fn hooked_counts_include_auto_profile_hooks() {
        assert_eq!(format_hooked_count(0, 0), "no functions hooked");
        assert_eq!(format_hooked_count(0, 1), "1 auto-profile function hooked");
        assert_eq!(format_hooked_count(0, 10), "10 auto-profile functions hooked");
        assert_eq!(format_hooked_count(2, 0), "2 functions hooked");
        assert_eq!(format_hooked_count(2, 10), "2 manual, 10 auto-profile hooked");
        let status = serde_json::json!({
            "hooked": [
                {"name": "run_frame", "per_s": 60.0},
                {"name": "dispatch_game_systems", "per_s": 60.0}
            ]
        });
        assert_eq!(auto_hooked_count(&status), 2);
        assert_eq!(auto_hooked_count(&serde_json::Value::Null), 0);
        let (empty, accent) = hooked_hint_line(0, 0, false);
        assert!(!accent);
        assert!(empty.contains("no functions hooked"));
        let (auto, accent) = hooked_hint_line(0, 10, true);
        assert!(accent);
        assert!(!auto.contains("no functions hooked"));
        assert!(auto.contains("10 auto-profile"));
    }

    #[test]
    fn the_rail_target_is_the_first_process_named_that_has_rows() {
        let rows = |pid: u32| pid == 7 || pid == 9;
        assert_eq!(rail_target([None, None, None], rows), None);
        assert_eq!(rail_target([Some(7), Some(9), Some(9)], rows), Some(7));
        // The process picked is not on the rail: the capture's own target.
        assert_eq!(rail_target([Some(5), Some(9), Some(7)], rows), Some(9));
        assert_eq!(rail_target([Some(5), None, Some(7)], rows), Some(7));
        // A file: only the capture says.
        assert_eq!(rail_target([None, None, Some(7)], rows), Some(7));
        // Nothing has rows yet: what was named first, as before.
        assert_eq!(rail_target([Some(5), Some(6), None], rows), Some(5));
        assert_eq!(rail_target([None, Some(6), Some(4)], rows), Some(6));
    }

    #[test]
    fn a_dead_capture_target_is_not_readopted_from_status() {
        // Adopted once from the status target.
        assert_eq!(adopt_capture_target(None, None, 42), (Some(42), Some(42)));
        // The process refresh dropped it (the process exited): the next status
        // poll, still naming 42, must leave the selection empty.
        assert_eq!(adopt_capture_target(None, Some(42), 42), (None, Some(42)));
        // A new capture on another pid is adopted again.
        assert_eq!(adopt_capture_target(None, Some(42), 43), (Some(43), Some(43)));
        // A user's own pick is never overridden, and no target changes nothing.
        assert_eq!(adopt_capture_target(Some(7), Some(42), 43), (Some(7), Some(43)));
        assert_eq!(adopt_capture_target(None, Some(42), 0), (None, Some(42)));
    }

    #[test]
    fn process_list_polls_once_per_second_not_every_frame() {
        // Refreshes once the interval has elapsed, whatever the list/capture
        // state -- the picker stays live so its CPU ordering keeps up.
        assert!(should_poll_processes(1.0, 0.0));
        assert!(should_poll_processes(5.0, 0.0));
        assert!(should_poll_processes(0.0, -1.0));
        assert!(!should_poll_processes(0.5, 0.0));
        assert!(!should_poll_processes(0.999, 0.0));
        assert!((PROCESS_POLL_S - 1.0).abs() < f64::EPSILON);
    }

    #[test]
    fn iphone_dpr3_points_still_use_css_narrow_column() {
        assert!(is_narrow_width(390.0));
        let points_w = 390.0 * 3.0;
        let header_pts = header_w_for(390.0) * (points_w / 390.0);
        assert!(
            header_pts / points_w < 0.32,
            "track column must stay ~24% of a 390 CSS-px phone, got {}",
            header_pts / points_w
        );
        assert!(
            !is_narrow_width(points_w),
            "1170 points must not be treated as CSS width"
        );
    }

    #[test]
    fn narrow_phone_width_shrinks_track_column() {
        assert!(is_narrow_width(390.0));
        assert!(is_narrow_width(834.0));
        assert!(!is_narrow_width(1280.0));
        let phone = header_w_for(390.0);
        assert!(
            (HEADER_W_NARROW_MIN..HEADER_W_NARROW_MAX + 0.01).contains(&phone),
            "phone header_w={phone}"
        );
        assert!(phone < 1280.0 * 0.4);
        assert_eq!(header_w_for(1280.0), HEADER_W_WIDE);
        assert!(header_w_for(390.0) < header_w_for(1280.0) * 0.6);
    }

    #[test]
    fn chrome_collapse_is_immersive_or_narrow_fullscreen() {
        assert!(!chrome_collapsed(false, false, false));
        assert!(
            !chrome_collapsed(false, true, false),
            "desktop FS keeps toolbar"
        );
        assert!(chrome_collapsed(false, true, true));
        assert!(chrome_collapsed(true, false, true));
        assert!(chrome_collapsed(true, false, false));
    }

    #[test]
    fn parse_css_px_reads_safe_area() {
        assert!((parse_css_px("47px") - 47.0).abs() < 1e-6);
        assert_eq!(parse_css_px("0px"), 0.0);
        assert_eq!(parse_css_px(""), 0.0);
    }

    #[test]
    fn perfr_palette_matches_fusion() {
        assert_eq!(chrome::QT_WINDOW, 0xFF35_3535);
        assert_eq!(chrome::INPUT_BASE, 0xFF19_1919);
        assert_eq!(chrome::CANVAS, 0xFF43_4343);
        assert_eq!(chrome::SELECTED_TAB, 0xFF64_B5F6);
        assert_eq!(c32(chrome::QT_WINDOW), Color32::from_rgb(0x35, 0x35, 0x35));
    }

    #[test]
    fn follow_window_is_two_seconds() {
        assert!((FOLLOW_NS - 2e9).abs() < 1.0);
    }

    #[test]
    fn tabular_grouping_uses_commas() {
        assert_eq!(fmt_int(2_000_000), "2,000,000");
        assert_eq!(fmt_int(64), "64");
    }

    #[test]
    fn ruler_labels_never_overlap_or_run_off_the_end() {
        let right = 800.0;
        // First label always places.
        assert!(label_fits(10.0, 40.0, f32::NEG_INFINITY, right));
        // A second one too close to the first is dropped rather than drawn
        // on top of it.
        assert!(!label_fits(52.0, 40.0, 50.0, right));
        // Far enough along, it places again.
        assert!(label_fits(60.0, 40.0, 50.0, right));
        // A label that would spill past the bar's end is dropped.
        assert!(!label_fits(780.0, 40.0, 0.0, right));
    }

    #[test]
    fn ruler_labels_left_of_the_origin_are_signed_not_zero() {
        // Clamping to 0 painted "0ns" on every tick before the origin, which
        // is what a wrong origin looked like on screen.
        assert_eq!(format_ns(-1_250_000.0), "-1.2ms");
        assert_eq!(format_ns(-400.0), "-400ns");
        assert_eq!(format_ns(0.0), "0ns");
        assert_ne!(format_ns(-1_250_000.0), format_ns(-2_500_000.0));
    }

    #[test]
    fn ruler_labels_are_relative_to_the_capture_origin() {
        // Raw CLOCK_MONOTONIC is time since boot: tens of thousands of
        // seconds, which is both unreadable and wide enough to collide.
        let raw = 137_458_471_912_752.0;
        assert_eq!(format_ns(raw), "137458.472s");
        // Measured from the capture origin it is a sane, narrow label.
        let origin = 137_458_000_000_000.0;
        assert_eq!(format_ns(raw - origin), "471.9ms");
        assert!(format_ns(raw - origin).len() < format_ns(raw).len());
    }

    #[test]
    fn tick_steps_keep_major_minor_ratio() {
        let (major, minor) = tick_steps(2e9, 800.0);
        assert!(major > 0.0);
        assert!((major / minor - 5.0).abs() < 1e-6);
    }

    fn assert_cursor_time_locked(t0: f64, t1: f64, n0: f64, n1: f64, frac: f64) {
        let before = view_time_at(t0, t1, frac);
        let after = view_time_at(n0, n1, frac);
        let err = (before - after).abs();
        let limit = 1e-3_f64.max(before.abs().max(after.abs()) * f64::EPSILON * 256.0);
        assert!(
            err <= limit,
            "frac={frac}: cursor time {before} -> {after} (err={err}, limit={limit})"
        );
    }

    #[test]
    fn zoom_time_matches_timegraph_incremental_ratio() {
        let (t0, t1) = zoom_time(0.0, 2e9, 1, 0.5);
        let half = 1e9 / 1.1;
        assert!((t0 - (1e9 - half)).abs() < 1e-3);
        assert!((t1 - (1e9 + half)).abs() < 1e-3);
        let (back0, back1) = zoom_time(t0, t1, -1, 0.5);
        assert!((back0 - 0.0).abs() < 1e-3);
        assert!((back1 - 2e9).abs() < 1e-3);
    }

    #[test]
    fn zoom_time_at_left_keeps_t0() {
        // TimeGraphTest MouseWheel: leftmost timeline keeps min timestamp.
        let (t0, t1) = zoom_time(100.0, 100.0 + 2e9, 1, 0.0);
        assert!((t0 - 100.0).abs() < 1e-3);
        assert!(t1 < 100.0 + 2e9);
    }

    #[test]
    fn zoom_time_keeps_cursor_time_across_in_out_and_extremes() {
        // DAW / map zoom: t_mouse at frac is invariant. Repeat stability is
        // the test — 50 in then 50 out (and mixed, and the min/max span
        // clamps) must not walk the lock. Clamping t0 to 0 used to do that
        // on the default 0..2s view.
        let fracs = [0.0, 0.25, 0.5, 0.9];
        let windows = [
            (0.0, 2e9),
            (100.0, 100.0 + 2e9),
            (1.5e9, 1.5e9 + 50_000.0),
            (-1e8, 1.9e9),
        ];
        for frac in fracs {
            for (start0, start1) in windows {
                let t_mouse = view_time_at(start0, start1, frac);
                let mut t0 = start0;
                let mut t1 = start1;
                for _ in 0..50 {
                    let (n0, n1) = zoom_time(t0, t1, 1, frac);
                    assert_cursor_time_locked(t0, t1, n0, n1, frac);
                    t0 = n0;
                    t1 = n1;
                }
                assert!(
                    (view_time_at(t0, t1, frac) - t_mouse).abs()
                        <= 1e-3_f64.max(t_mouse.abs() * f64::EPSILON * 256.0)
                );
                for _ in 0..50 {
                    let (n0, n1) = zoom_time(t0, t1, -1, frac);
                    assert_cursor_time_locked(t0, t1, n0, n1, frac);
                    t0 = n0;
                    t1 = n1;
                }
                assert!(
                    (view_time_at(t0, t1, frac) - t_mouse).abs()
                        <= 1e-3_f64.max(t_mouse.abs() * f64::EPSILON * 256.0)
                );

                // Mixed in/out, including slamming into MIN/MAX span.
                t0 = start0;
                t1 = start1;
                let pattern = [1, 1, 1, -1, 1, -1, -1, 1];
                for _ in 0..32 {
                    for &step in &pattern {
                        let (n0, n1) = zoom_time(t0, t1, step, frac);
                        assert_cursor_time_locked(t0, t1, n0, n1, frac);
                        t0 = n0;
                        t1 = n1;
                    }
                }
                for _ in 0..256 {
                    let (n0, n1) = zoom_time(t0, t1, 1, frac);
                    assert_cursor_time_locked(t0, t1, n0, n1, frac);
                    t0 = n0;
                    t1 = n1;
                }
                assert!((t1 - t0 - ZOOM_MIN_NS).abs() < 1e-6);
                assert!(
                    (view_time_at(t0, t1, frac) - t_mouse).abs()
                        <= 1e-3_f64.max(t_mouse.abs() * f64::EPSILON * 256.0)
                );
                for _ in 0..256 {
                    let (n0, n1) = zoom_time(t0, t1, -1, frac);
                    assert_cursor_time_locked(t0, t1, n0, n1, frac);
                    t0 = n0;
                    t1 = n1;
                }
                assert!((t1 - t0 - ZOOM_MAX_NS).abs() < 1e-3);
                assert!(
                    (view_time_at(t0, t1, frac) - t_mouse).abs()
                        <= 1e-3_f64.max(t_mouse.abs() * f64::EPSILON * 256.0)
                );
            }
        }
    }

    #[test]
    fn zoom_out_from_t_zero_does_not_recenter() {
        // Old code: new_t0.max(0) then (0, 0+span) — zoom-out from the
        // default view grew only to the right and the cursor time walked.
        let (t0, t1) = zoom_time(0.0, 2e9, -1, 0.5);
        assert!(t0 < 0.0, "zoom-out around mid must extend before t=0");
        assert_cursor_time_locked(0.0, 2e9, t0, t1, 0.5);
        assert!(((t1 - t0) - 2e9 * 1.1).abs() < 1.0);
    }

    #[test]
    fn time_zoom_gesture_sees_wheel_pinch_and_ws() {
        assert!(is_time_zoom_gesture(20.0, 1.0, false, false));
        assert!(is_time_zoom_gesture(0.0, 1.2, false, false));
        assert!(is_time_zoom_gesture(0.0, 1.0, true, false));
        assert!(is_time_zoom_gesture(0.0, 1.0, false, true));
        assert!(!is_time_zoom_gesture(0.0, 1.0, false, false));
    }

    #[test]
    fn a_measured_span_too_narrow_for_its_label_has_it_beside_and_not_across_the_arrows() {
        // A ruler from 200 to 1600, a label 70 wide.
        let line = |x0: f32, x1: f32| measure_line(x0, x1, 70.0, 200.0, 1600.0);
        // Room for the label and an arrowhead either side: centred inside.
        assert_eq!(line(500.0, 700.0), Some(MeasureLine::Inside { text_left: 565.0 }));
        assert_eq!(line(500.0, 592.0), Some(MeasureLine::Inside { text_left: 511.0 }));
        // A pixel less: the label goes after the span, clear of the arrow
        // that points in at its right edge.
        assert_eq!(line(500.0, 591.0), Some(MeasureLine::Outside { text_left: 611.0 }));
        // However narrow, down to nothing: it is still annotated.
        assert_eq!(line(500.0, 500.5), Some(MeasureLine::Outside { text_left: 520.5 }));
        // Up against the ruler's right end the label goes before it.
        assert_eq!(line(1560.0, 1580.0), Some(MeasureLine::Outside { text_left: 1470.0 }));
        // Zoomed into a span past both of its edges: centred on what shows.
        assert_eq!(line(-5_000.0, 9_000.0), Some(MeasureLine::Inside { text_left: 865.0 }));
        // A wide span with only a sliver on screen is laid out as narrow.
        assert_eq!(line(1570.0, 9_000.0), Some(MeasureLine::Outside { text_left: 1480.0 }));
        assert_eq!(line(-900.0, 230.0), Some(MeasureLine::Outside { text_left: 250.0 }));
        // Off the ruler altogether.
        assert_eq!(line(10.0, 150.0), None);
        assert_eq!(line(1700.0, 1800.0), None);
        // A ruler too short for the label on either side keeps it on the ruler.
        assert_eq!(measure_line(210.0, 215.0, 70.0, 200.0, 260.0), Some(MeasureLine::Outside { text_left: 200.0 }));
    }

    #[test]
    fn zoom_scope_window_is_1_1x_duration_centered() {
        // TimeGraph::Zoom: mid ± 1.1 * (end-start) / 2
        let (t0, t1) = zoom_scope_window(1_000.0, 2_000.0);
        assert!((t0 - 950.0).abs() < 1e-6);
        assert!((t1 - 2_050.0).abs() < 1e-6);
        assert!(((t1 - t0) - 1_100.0).abs() < 1e-6);
    }

    #[test]
    fn pan_time_a_key_moves_window_earlier() {
        let (t0, t1) = pan_time(1_000.0, 2_000.0, PAN_RATIO);
        assert!((t0 - 900.0).abs() < 1e-6);
        assert!((t1 - 1_900.0).abs() < 1e-6);
    }

    #[test]
    fn held_pan_ratio_is_the_same_speed_at_60_and_120() {
        let r60 = pan_ratio_for_dt(1.0 / 60.0);
        let r120 = pan_ratio_for_dt(1.0 / 120.0);
        assert!(
            (r60 - 2.0 * r120).abs() < 1e-12,
            "120 Hz must not be 2x: r60={r60} r120={r120}"
        );
        let one_sec = PAN_RATIO * KEY_REPEAT_HZ;
        // 1/60 as f32 is not binary-exact; the rate still matches 3 windows/s.
        assert!((r60 * 60.0 - one_sec).abs() < 1e-6);
        assert!((r120 * 120.0 - one_sec).abs() < 1e-6);
        // Idle wake (100 ms) must not dump a larger step than one 60 Hz frame.
        assert_eq!(pan_ratio_for_dt(0.1), r60);
    }

    #[test]
    fn held_pan_covers_the_same_ground_in_one_60_or_two_120_frames() {
        let start = (1_000.0, 2_000.0);
        let (a0, a1) = pan_time(start.0, start.1, pan_ratio_for_dt(1.0 / 60.0));
        let mid = pan_time(start.0, start.1, pan_ratio_for_dt(1.0 / 120.0));
        let (b0, b1) = pan_time(mid.0, mid.1, pan_ratio_for_dt(1.0 / 120.0));
        assert!((a0 - b0).abs() < 1e-9);
        assert!((a1 - b1).abs() < 1e-9);
        // Each 120 Hz step is smaller than the old 10% key-repeat jump.
        assert!(a0 > 900.0);
        assert!((a1 - a0 - 1_000.0).abs() < 1e-9);
    }

    #[test]
    fn held_time_pan_dir_cancels_opposites_and_ignores_arrows_with_selection() {
        assert_eq!(held_time_pan_dir(true, false, false, false, true), 1.0);
        assert_eq!(held_time_pan_dir(false, true, false, false, true), -1.0);
        assert_eq!(held_time_pan_dir(true, true, false, false, true), 0.0);
        assert_eq!(held_time_pan_dir(true, false, false, true, true), 0.0);
        assert_eq!(held_time_pan_dir(false, false, true, false, true), 1.0);
        assert_eq!(held_time_pan_dir(false, false, true, false, false), 0.0);
        assert!(any_time_pan_held(true, true, false, false, true));
        assert!(!any_time_pan_held(false, false, true, false, false));
    }

    #[test]
    fn held_vscroll_ratio_is_the_same_speed_at_60_and_120() {
        let r60 = vscroll_ratio_for_dt(1.0 / 60.0);
        let r120 = vscroll_ratio_for_dt(1.0 / 120.0);
        assert!((r60 - 2.0 * r120).abs() < 1e-6);
        assert_eq!(vscroll_ratio_for_dt(0.1), r60);
    }

    #[test]
    fn held_zoom_scale_is_the_same_speed_at_60_and_120() {
        let s60 = zoom_scale_for_dt(1.0 / 60.0, 1.0);
        let s120 = zoom_scale_for_dt(1.0 / 120.0, 1.0);
        assert!(
            (s60 - s120 * s120).abs() < 1e-12,
            "120 Hz must not be 2x: s60={s60} s120={s120}"
        );
        assert_eq!(zoom_scale_for_dt(0.1, 1.0), s60);
        assert_eq!(zoom_scale_for_dt(1.0 / 60.0, 0.0), 1.0);
        assert_eq!(held_time_zoom_dir(true, false), 1.0);
        assert_eq!(held_time_zoom_dir(false, true), -1.0);
        assert_eq!(held_time_zoom_dir(true, true), 0.0);
    }

    #[test]
    fn held_zoom_covers_the_same_ground_in_one_60_or_two_120_frames() {
        let frac = 0.25;
        let start = (0.0, 2e9);
        let (a0, a1) =
            zoom_time_by_scale(start.0, start.1, zoom_scale_for_dt(1.0 / 60.0, 1.0), frac);
        let mid = zoom_time_by_scale(start.0, start.1, zoom_scale_for_dt(1.0 / 120.0, 1.0), frac);
        let (b0, b1) = zoom_time_by_scale(mid.0, mid.1, zoom_scale_for_dt(1.0 / 120.0, 1.0), frac);
        assert!((a0 - b0).abs() < 1e-6);
        assert!((a1 - b1).abs() < 1e-6);
        assert_cursor_time_locked(start.0, start.1, a0, a1, frac);
        // Fractional hold step is smaller than one discrete 1.1× ZoomTime.
        assert!((start.1 - start.0) / (a1 - a0) < 1.1);
    }

    #[test]
    fn held_zoom_keeps_cursor_time_across_120_hz_frames() {
        let fracs = [0.0, 0.25, 0.5, 0.9];
        for frac in fracs {
            let mut t0 = 0.0;
            let mut t1 = 2e9;
            let t_mouse = view_time_at(t0, t1, frac);
            for _ in 0..120 {
                let (n0, n1) =
                    zoom_time_by_scale(t0, t1, zoom_scale_for_dt(1.0 / 120.0, 1.0), frac);
                assert_cursor_time_locked(t0, t1, n0, n1, frac);
                t0 = n0;
                t1 = n1;
            }
            assert!(
                (view_time_at(t0, t1, frac) - t_mouse).abs()
                    <= 1e-3_f64.max(t_mouse.abs() * f64::EPSILON * 256.0)
            );
            for _ in 0..120 {
                let (n0, n1) =
                    zoom_time_by_scale(t0, t1, zoom_scale_for_dt(1.0 / 120.0, -1.0), frac);
                assert_cursor_time_locked(t0, t1, n0, n1, frac);
                t0 = n0;
                t1 = n1;
            }
            assert!(
                (view_time_at(t0, t1, frac) - t_mouse).abs()
                    <= 1e-3_f64.max(t_mouse.abs() * f64::EPSILON * 256.0)
            );
        }
    }

    #[test]
    fn capture_anchor_maps_track_x_into_the_view_window() {
        // View 200..300 inside a 0..1000 capture. Pinching at the track point
        // that is the view's midpoint anchors at 0.5.
        let f = 250.0f32 / 1000.0;
        assert!((capture_anchor_ratio(f, 0.0, 1000.0, 200.0, 300.0) - 0.5).abs() < 1e-6);
        // Left of the window clamps to its left edge, not to the capture start.
        assert_eq!(capture_anchor_ratio(0.0, 0.0, 1000.0, 200.0, 300.0), 0.0);
        assert_eq!(capture_anchor_ratio(1.0, 0.0, 1000.0, 200.0, 300.0), 1.0);
    }

    #[test]
    fn phone_or_finger_drag_moves_the_track_list() {
        assert!(vscroll_from_primary_drag(true, false));
        assert!(vscroll_from_primary_drag(false, true));
        assert!(vscroll_from_primary_drag(true, true));
        assert!(!vscroll_from_primary_drag(false, false));
    }

    #[test]
    fn stream_rate_reads_in_the_right_unit() {
        assert_eq!(format_rate(0.0), "0 B/s");
        assert_eq!(format_rate(312_000.0), "312 KB/s");
        assert_eq!(format_rate(1_240_000.0), "1.24 MB/s");
    }

    /// Runs `build` for a few egui frames while a pointer presses and
    /// releases at `at`, and reports what the widgets saw. Widget rects come
    /// from the previous frame, so the first frame lays out, the second
    /// presses, the third releases.
    fn click_at(at: Pos2, mut build: impl FnMut(&mut Ui) -> (bool, bool)) -> (bool, bool) {
        use egui::{Event, PointerButton, RawInput};
        let ctx = egui::Context::default();
        let mut toggled = false;
        let mut dragged = false;
        let frames: [Vec<Event>; 3] = [
            vec![],
            vec![
                Event::PointerMoved(at),
                Event::PointerButton {
                    pos: at,
                    button: PointerButton::Primary,
                    pressed: true,
                    modifiers: Default::default(),
                },
            ],
            vec![Event::PointerButton {
                pos: at,
                button: PointerButton::Primary,
                pressed: false,
                modifiers: Default::default(),
            }],
        ];
        for events in frames {
            let input = RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(400.0, 300.0))),
                events,
                ..Default::default()
            };
            let _ = ctx.run(input, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let (t, d) = build(ui);
                    toggled |= t;
                    dragged |= d;
                });
            });
        }
        (toggled, dragged)
    }

    fn pick_of_kind(kind: u8, pid: u32, tid: u32) -> ScopePick {
        ScopePick {
            name_id: 1,
            start_ns: 10,
            duration_ns: 5,
            pid,
            tid,
            kind,
            depth: 0,
            extra: 0,
            event_flags: 0,
        }
    }

    #[test]
    fn fitting_to_an_instant_gives_a_window_whose_ticks_can_advance() {
        // 10^14 ns since boot, as CLOCK_MONOTONIC on a machine up for a day.
        let t = 4.0e14;
        let (a, b) = fit_content_window(t, t);
        assert!(b - a >= MIN_FIT_SPAN_NS);
        let (major, minor) = tick_steps(b - a, 1400.0);
        assert!(a + major > a && a + minor > a, "ticks must move t at {t}: {major} {minor}");
        // A real span is untouched.
        assert_eq!(fit_content_window(100.0, 5_000_000.0), (100.0, 5_000_000.0));
    }

    #[test]
    fn a_flame_layout_shares_the_width_by_inclusive_samples_and_nests_children() {
        use crate::net::TreeNodeJson;
        let leaf = |name: &str, n: u64| TreeNodeJson { name: name.into(), inclusive: n, ..Default::default() };
        let roots = vec![
            TreeNodeJson {
                kind: "thread".into(),
                name: "main".into(),
                inclusive: 75,
                children: vec![
                    TreeNodeJson {
                        name: "a".into(),
                        function_id: 0xA11,
                        module: "libbox3d.so".into(),
                        inclusive: 50,
                        children: vec![leaf("b", 25)],
                        ..Default::default()
                    },
                    leaf("c", 20),
                ],
                ..Default::default()
            },
            TreeNodeJson { kind: "thread".into(), name: "worker".into(), inclusive: 25, ..Default::default() },
        ];
        let bars = flame_layout(&roots, 1000.0);
        let find = |n: &str| bars.iter().find(|b| b.name == n).unwrap();
        assert_eq!((find("main").x, find("main").w, find("main").depth), (0.0, 750.0, 0));
        assert!(find("main").is_thread);
        // A bar carries its node's function id and module -- what a hook is
        // keyed by -- and a thread root has neither.
        assert_eq!((find("a").function_id, find("a").module.as_str()), (0xA11, "libbox3d.so"));
        assert_eq!((find("main").function_id, find("main").module.as_str()), (0, ""));
        assert_eq!((find("worker").x, find("worker").w), (750.0, 250.0));
        assert_eq!((find("a").x, find("a").w, find("a").depth), (0.0, 500.0, 1));
        assert_eq!((find("c").x, find("c").w, find("c").depth), (500.0, 200.0, 1));
        assert_eq!((find("b").x, find("b").w, find("b").depth), (0.0, 250.0, 2));
        assert!((find("b").percent - 25.0).abs() < 1e-9);
        // Sub-pixel bars are dropped; an empty tree is no bars.
        let tiny = vec![TreeNodeJson { name: "t".into(), inclusive: 1_000_000, children: vec![leaf("x", 1)], ..Default::default() }];
        assert_eq!(flame_layout(&tiny, 1000.0).len(), 1);
        assert!(flame_layout(&[], 1000.0).is_empty());
        assert_eq!(truncate_to_width("UpdateTransforms", 40.0, 10.0), "Updat…");
        assert_eq!(truncate_to_width("Tick", 400.0, 10.0), "Tick");
    }

    #[test]
    fn ui_tweaks_round_trip_and_tolerate_missing_keys() {
        let t = UiTweaks {
            report_row_gap: 6.5,
            report_col_gap: 20.0,
            report_font: 12.0,
            report_bar_w: 80.0,
            report_indent: 16.0,
            track_sort_every_s: 2.5,
        };
        assert_eq!(UiTweaks::from_json(&t.to_json()), t);
        let partial = UiTweaks::from_json(r#"{"report_row_gap":9}"#);
        assert_eq!(partial.report_row_gap, 9.0);
        assert_eq!(partial.report_font, UiTweaks::default().report_font);
        // A saved set from before the activity sort keeps its default (on, 1 s).
        assert_eq!(partial.track_sort_every_s, 1.0);
        assert_eq!(UiTweaks::from_json(r#"{"track_sort_every_s":0}"#).track_sort_every_s, 0.0);
        // Out-of-range values are clamped, garbage keeps the defaults.
        assert_eq!(UiTweaks::from_json(r#"{"report_font":900}"#).report_font, 18.0);
        assert_eq!(UiTweaks::from_json("nonsense"), UiTweaks::default());
    }

    #[test]
    fn a_selection_span_covers_every_range_and_a_bundle_is_told_by_its_suffix() {
        assert_eq!(selection_span(&[]), None);
        assert_eq!(selection_span(&[(50, 60, None), (10, 20, Some(3))]), Some((10, 60)));
        assert!(is_bundle_name("capture-slice.perfr.zip"));
        assert!(is_bundle_name("Trace.PERFR.ZIP"));
        assert!(!is_bundle_name("trace.json.zip"));
        assert!(!is_bundle_name("trace.json"));
    }

    #[test]
    fn only_a_thread_scope_or_its_header_selects_the_thread() {
        let target = Some(7);
        // A scope on a thread track selects that thread.
        let scope = Some(pick_of_kind(kind::API_SCOPE, 7, 70));
        assert_eq!(thread_focus_from(None, scope, target).selected, Some((7, 70)));
        let call = Some(pick_of_kind(kind::FUNCTION_CALL, 7, 71));
        assert_eq!(thread_focus_from(None, call, target).selected, Some((7, 71)));
        // A scheduler slice, a thread state, a sample tick or a value do not.
        for k in [kind::SCHEDULING_SLICE, kind::THREAD_STATE, kind::SAMPLE, kind::VALUE] {
            let pick = Some(pick_of_kind(k, 7, 72));
            let focus = thread_focus_from(None, pick, target);
            assert_eq!(focus.selected, None, "kind {k}");
            assert_eq!(focus.target_pid, target);
        }
        // The header wins over a scope pick, and survives a slice pick.
        let slice = Some(pick_of_kind(kind::SCHEDULING_SLICE, 7, 72));
        assert_eq!(thread_focus_from(Some((7, 73)), slice, target).selected, Some((7, 73)));
        assert_eq!(thread_focus_from(Some((7, 73)), scope, target).selected, Some((7, 73)));
    }

    #[test]
    fn a_click_exactly_on_a_draggable_headers_chevron_toggles_it() {
        let row = Rect::from_min_size(Pos2::new(10.0, 40.0), Vec2::new(200.0, 22.0));
        let chevron_center = Pos2::new(row.left() + 16.0, row.center().y);
        let (toggled, reorder) = click_at(chevron_center, |ui| {
            let (t, _, reorder_from) = draggable_header(ui, row, 16.0, true, ("p", 7, 0));
            (t, reorder_from.is_some())
        });
        assert!(toggled, "the chevron must take a click landing on it");
        assert!(!reorder, "a click on the chevron must not lift the row");
    }

    #[test]
    fn a_click_on_the_rest_of_a_draggable_header_does_not_toggle_it() {
        let row = Rect::from_min_size(Pos2::new(10.0, 40.0), Vec2::new(200.0, 22.0));
        let (toggled, reorder) = click_at(Pos2::new(row.left() + 120.0, row.center().y), |ui| {
            let (t, _, reorder_from) = draggable_header(ui, row, 16.0, true, ("p", 7, 0));
            (t, reorder_from.is_some())
        });
        assert!(!toggled);
        assert!(reorder, "a press on the row body is where a reorder starts");
    }

    #[test]
    fn touch_vscroll_follows_the_finger_and_clamps_at_top() {
        // Finger down -> see earlier lanes -> smaller offset.
        assert_eq!(touch_vscroll_target(100.0, 30.0, 1000.0), 70.0);
        // Finger up -> scroll further down the stack.
        assert_eq!(touch_vscroll_target(100.0, -30.0, 1000.0), 130.0);
        // Never past the top or the last track.
        assert_eq!(touch_vscroll_target(10.0, 40.0, 1000.0), 0.0);
        assert_eq!(touch_vscroll_target(990.0, -40.0, 1000.0), 1000.0);
    }

    #[test]
    fn time_zoom_step_uses_scroll_then_egui_zoom_delta() {
        assert_eq!(time_zoom_step(20.0, 1.0), 1);
        assert_eq!(time_zoom_step(-20.0, 1.0), -1);
        assert_eq!(time_zoom_step(0.0, 1.2), 1);
        assert_eq!(time_zoom_step(0.0, 0.8), -1);
        assert_eq!(time_zoom_step(0.0, 1.0), 0);
    }

    #[test]
    fn display_time_matches_perfr_get_display_time() {
        assert_eq!(display_time_ns(12), "12.000 ns");
        assert_eq!(display_time_ns(12_345), "12.345 us");
        assert_eq!(display_time_ns(12_345_600), "12.346 ms");
        assert_eq!(display_time_ns(12_345_600_000), "12.346 s");
    }

    #[test]
    fn measure_maps_x_to_time_and_formats_span() {
        let rect = Rect::from_min_size(Pos2::new(100.0, 0.0), Vec2::new(200.0, 20.0));
        let t0 = 0.0;
        let t1 = 4_000_000_000.0;
        assert_eq!(time_at_x(100.0, rect, t0, t1), 0);
        assert_eq!(time_at_x(150.0, rect, t0, t1), 1_000_000_000);
        assert_eq!(time_at_x(200.0, rect, t0, t1), 2_000_000_000);
        let mid = time_at_x(150.0, rect, t0, t1);
        let end = time_at_x(200.0, rect, t0, t1);
        assert_eq!(display_time_ns(end - mid), "1.000 s");
        assert!((x_at_time(1_000_000_000, rect, t0, t1) - 150.0).abs() < 0.5);
    }

    #[test]
    fn clip_label_origin_centers_glyph_mesh_in_the_bar() {
        let bar = Rect::from_min_size(Pos2::new(10.0, 100.0), Vec2::new(80.0, 20.0));
        let mesh = Rect::from_min_max(Pos2::new(0.2, 2.0), Pos2::new(40.0, 11.0));
        let origin = clip_label_origin(bar, 10.0, mesh, Vec2::new(42.0, 16.0));
        assert!((origin.x - 12.0).abs() < 1e-5, "keep 2 px left pad");
        let glyph_mid = origin.y + mesh.center().y;
        assert!(
            (glyph_mid - bar.center().y).abs() < 1e-5,
            "mesh center must sit on the bar midline"
        );
        assert!(origin.y + mesh.min.y > bar.top() + 0.5);
        assert!(origin.y + mesh.max.y < bar.bottom() - 0.5);
    }

    #[test]
    fn clip_label_origin_centers_compact_and_wide_scope_bars() {
        // Compact phone scale 0.72 × 20 px API lane; wide desktop is 20 px.
        let mesh = Rect::from_min_max(Pos2::new(0.0, 2.0), Pos2::new(30.0, 11.0));
        for h in [14.4_f32, 20.0] {
            let bar = Rect::from_min_size(Pos2::ZERO, Vec2::new(60.0, h));
            let o = clip_label_origin(bar, 0.0, mesh, Vec2::new(32.0, 16.0));
            assert!(((o.y + mesh.center().y) - h * 0.5).abs() < 1e-4);
            assert!(
                o.y + mesh.min.y > 0.4,
                "must not sit on the top edge at h={h}"
            );
            assert!(
                o.y + mesh.max.y < h - 0.4,
                "must not sit on the bottom edge at h={h}"
            );
        }
    }

    #[test]
    fn timeslice_keeps_duration_when_name_is_elided() {
        let mut measure = |s: &str| s.chars().count() as f32;
        let label = timeslice_label_fitting("UpdateTransforms", "4.800 ms", 14.0, &mut measure);
        assert!(
            label.ends_with("4.800 ms"),
            "duration tail must stay: {label}"
        );
        assert!(label.contains('…'), "name should ellipsize first: {label}");
    }

    #[test]
    fn timeslice_full_string_when_box_is_wide() {
        let mut measure = |s: &str| s.chars().count() as f32;
        assert_eq!(
            timeslice_label_fitting("Tick", "18.000 ms", 80.0, &mut measure),
            "Tick 18.000 ms"
        );
    }

    #[test]
    fn hover_boxes_use_most_of_the_window_but_never_less_than_the_default() {
        assert_eq!(hover_box_width(2000.0), 2000.0 * 0.85 - 24.0);
        assert_eq!(hover_box_width(300.0), 500.0, "a small window keeps egui's default");
        assert!(hover_box_width(1280.0) > 1000.0);
    }

    #[test]
    fn capture_timer_runs_on_the_viewer_clock_between_observations() {
        let mut t = CaptureTimer::default();
        capture_timer_tick(&mut t, true, None, 10.0);
        assert!(t.running && t.shown_s == 0.0, "starts at zero when the capture clock is unknown");
        capture_timer_tick(&mut t, true, None, 10.5);
        assert!((t.shown_s - 0.5).abs() < 1e-9, "the viewer's clock carries it: {}", t.shown_s);
        // An observation close to the prediction does not re-anchor (no jitter).
        capture_timer_tick(&mut t, true, Some(0.9), 11.0);
        assert!((t.shown_s - 1.0).abs() < 1e-9, "{}", t.shown_s);
        assert_eq!(t.anchored_at_s, 10.0);
    }

    #[test]
    fn capture_timer_reanchors_on_a_capture_clock_that_disagrees() {
        // A viewer that joins a capture already 40 s old.
        let mut t = CaptureTimer::default();
        capture_timer_tick(&mut t, true, Some(40.0), 100.0);
        assert_eq!(t.shown_s, 40.0);
        capture_timer_tick(&mut t, true, Some(40.2), 100.2);
        assert!((t.shown_s - 40.2).abs() < 1e-9);
        // The socket stalled for a while: the capture clock says more.
        capture_timer_tick(&mut t, true, Some(45.0), 101.0);
        assert_eq!((t.shown_s, t.base_s, t.anchored_at_s), (45.0, 45.0, 101.0));
    }

    #[test]
    fn capture_timer_freezes_at_the_captures_length_when_it_stops() {
        let mut t = CaptureTimer::default();
        capture_timer_tick(&mut t, true, Some(0.0), 0.0);
        capture_timer_tick(&mut t, true, Some(5.9), 6.0);
        capture_timer_tick(&mut t, false, Some(6.1), 6.3);
        assert!(!t.running);
        assert_eq!(t.shown_s, 6.1, "the capture clock's length, not the stop latency");
        capture_timer_tick(&mut t, false, Some(6.1), 9.0);
        assert_eq!(t.shown_s, 6.1, "frozen");
        // Without a capture clock (the demo) the shown value is what stays.
        let mut d = CaptureTimer::default();
        capture_timer_tick(&mut d, true, None, 0.0);
        capture_timer_tick(&mut d, true, None, 3.0);
        capture_timer_tick(&mut d, false, None, 3.1);
        assert_eq!(d.shown_s, 3.0);
        // A new capture restarts from zero.
        d = CaptureTimer::default();
        capture_timer_tick(&mut d, true, Some(0.05), 20.0);
        assert!(d.running && d.shown_s < 0.1);
    }

    #[test]
    fn elapsed_reads_like_a_stopwatch() {
        assert_eq!(format_elapsed(0.0), "0:00.0");
        assert_eq!(format_elapsed(7.34), "0:07.3");
        assert_eq!(format_elapsed(65.0), "1:05.0");
        assert_eq!(format_elapsed(59.99), "0:59.9");
        assert_eq!(format_elapsed(3725.2), "1:02:05");
        assert_eq!(format_elapsed(-1.0), "0:00.0");
    }

    #[test]
    fn live_repaint_is_demo_capture_drag_or_selected() {
        assert!(!live_repaint(false, false, false, false));
        assert!(live_repaint(true, false, false, false));
        assert!(live_repaint(false, true, false, false));
        assert!(live_repaint(false, false, true, false));
        assert!(live_repaint(false, false, false, true));
    }

    #[test]
    fn skip_idle_chrome_on_timer_wake_only() {
        assert!(skip_idle_chrome(false, false, false));
        assert!(!skip_idle_chrome(true, false, false));
        assert!(!skip_idle_chrome(false, true, false));
        assert!(!skip_idle_chrome(false, false, true));
    }

    #[test]
    fn header_rows_not_dropped_by_body_ycull() {
        let thread_y = 0.0;
        let thread_h = 220.0;
        let clip_y0 = 0.0;
        let clip_y1 = 400.0;
        assert!(header_row_intersects_clip(
            thread_y, thread_h, clip_y0, clip_y1
        ));
        let body_cull = YCull::new(500.0, 700.0);
        assert!(
            !body_cull.hits(thread_y, 20.0),
            "title band is outside the body-leaf window"
        );
        assert!(
            header_row_intersects_clip(thread_y, thread_h, clip_y0, clip_y1),
            "visible thread keeps its header even if GPU Y-cull missed the title"
        );
        assert!(!header_row_intersects_clip(800.0, 40.0, clip_y0, clip_y1));
    }

    #[test]
    fn value_graphs_produced_under_y_cull() {
        let vk = LaneKey {
            pid: 1,
            tid: 1,
            kind: kind::VALUE,
            depth: 0,
            extra: 0,
        };
        let sk = LaneKey {
            pid: 1,
            tid: 1,
            kind: kind::API_SCOPE,
            depth: 0,
            extra: 0,
        };
        let layout = [(sk, 0.0), (vk, 100.0)];
        let none = value_lanes_in_view(&layout, 1.0, None);
        assert_eq!(none.len(), 1);
        assert_eq!(none[0].0.kind, kind::VALUE);
        let hit = value_lanes_in_view(&layout, 1.0, Some(YCull::new(80.0, 200.0)));
        assert_eq!(hit.len(), 1);
        let miss = value_lanes_in_view(&layout, 1.0, Some(YCull::new(0.0, 40.0)));
        assert!(miss.is_empty());
        let compact = value_lanes_in_view(&layout, 0.72, Some(YCull::new(90.0, 150.0)));
        assert_eq!(compact.len(), 1);
    }

    #[test]
    fn primitive_listing_scope_name_exists() {
        assert_eq!(
            perfr_live_event::dev::primitive_listing_name(),
            "PrimitiveListing"
        );
        assert_eq!(NAME_PRIMITIVE_LISTING, 30_028);
        let mut intern = InternTable::default();
        intern_self_names(&mut intern);
        assert_eq!(intern.get(NAME_PRIMITIVE_LISTING), Some("PrimitiveListing"));
    }

    #[test]
    fn visible_scope_count_uses_layout_and_window() {
        let mut idx = TrackIndex::default();
        idx.insert(LiveEvent {
            start_ns: 100,
            duration_ns: 50,
            tid: 1,
            pid: 1,
            kind: kind::API_SCOPE,
            depth: 0,
            extra: 0,
            _pad: 0,
            name_id: 1,
        });
        idx.insert(LiveEvent {
            start_ns: 300,
            duration_ns: 50,
            tid: 1,
            pid: 1,
            kind: kind::API_SCOPE,
            depth: 0,
            extra: 0,
            _pad: 0,
            name_id: 2,
        });
        idx.insert(LiveEvent {
            start_ns: 100,
            duration_ns: 50,
            tid: 1,
            pid: 1,
            kind: kind::THREAD_STATE,
            depth: 0,
            extra: 0,
            _pad: 0,
            name_id: 0,
        });
        idx.insert(LiveEvent::from_value(120, 1, 1, 9, 0.5));
        let key = idx
            .lanes()
            .find(|(k, _)| k.kind == kind::API_SCOPE)
            .unwrap()
            .0;
        let vk = idx.lanes().find(|(k, _)| k.kind == kind::VALUE).unwrap().0;
        let layout = vec![(key, 0.0), (vk, 40.0)];
        assert_eq!(count_visible_scopes(&idx, &layout, 90, 160, None), 1);
        assert_eq!(count_visible_scopes(&idx, &layout, 90, 400, None), 2);
        assert_eq!(count_visible_scopes(&idx, &[], 90, 400, None), 0);
        assert_eq!(
            count_visible_scopes(&idx, &layout, 90, 400, Some(YCull::new(0.0, 20.0))),
            2
        );
        assert_eq!(
            count_visible_scopes(&idx, &layout, 90, 400, Some(YCull::new(100.0, 200.0))),
            0
        );
    }

    #[test]
    fn value_tooltip_uses_human_units_not_duration_bits() {
        let mut intern = InternTable::default();
        intern.insert_id(30_023, "fps");
        intern.insert_id(30_024, "wasm_mem");
        intern.insert_id(5_100, "sine");
        let fps = ScopePick::from_event(LiveEvent::from_value(10, 2, 5, 30_023, 60.1));
        let mem = ScopePick::from_event(LiveEvent::from_value(
            10,
            2,
            5,
            30_024,
            12.4 * 1024.0 * 1024.0,
        ));
        let sine = ScopePick::from_event(LiveEvent::from_value(10, 1, 600, 5_100, 0.42));
        assert_eq!(format_value_pick(&intern, fps).as_deref(), Some("60.1"));
        assert_eq!(format_value_pick(&intern, mem).as_deref(), Some("12.4 MiB"));
        assert_eq!(format_value_pick(&intern, sine).as_deref(), Some("0.42"));
        let mut idx = TrackIndex::default();
        idx.insert(LiveEvent::from_value(1_000, 1, 600, 5_100, 0.25));
        let key = idx.lanes().next().unwrap().0;
        let hit = pick_value_at(&idx, &[(key, 0.0)], 0, 2_000, 100.0, 50.0, 10.0, 1.0);
        assert_eq!(hit.map(|p| p.name_id), Some(5_100));
        assert_eq!(hit.map(|p| p.kind), Some(kind::VALUE));
    }

    #[test]
    fn value_graph_holds_latest_value_as_capture_advances() {
        let mut index = TrackIndex::default();
        index.insert(LiveEvent::from_value(10, 1, 600, 5_100, 2.0));
        let key = index.lanes().next().unwrap().0;
        let samples = |index: &TrackIndex, t0, t1, end| {
            value_graph_samples(index.lane(key).unwrap(), t0, t1, 100.0, end)
        };
        assert_eq!(samples(&index, 0, 100, 30), vec![(10.0, 2.0), (30.0, 2.0)]);
        assert_eq!(samples(&index, 0, 100, 60), vec![(10.0, 2.0), (60.0, 2.0)]);
        // A viewport after the only sample still has a continuous line.
        assert_eq!(samples(&index, 20, 120, 80), vec![(-10.0, 2.0), (60.0, 2.0)]);
        // Stop at the viewport edge when the capture continues beyond it.
        assert_eq!(samples(&index, 0, 100, 150), vec![(10.0, 2.0), (100.0, 2.0)]);
        index.insert(LiveEvent::from_value(70, 1, 600, 5_100, 5.0));
        let points = step_graph_points(&samples(&index, 0, 100, 90), VALUE_TICK_PTS);
        assert_eq!(points, vec![(10.0, 2.0), (70.0, 2.0), (70.0, 5.0), (90.0, 5.0)]);
        // A real sample beyond the window already supplies its closing step.
        assert_eq!(samples(&index, 0, 50, 90), vec![(20.0, 2.0), (140.0, 5.0)]);
    }

    #[test]
    fn a_machine_health_graph_has_a_pinned_axis_and_any_other_spans_its_values() {
        use perfr_live_event::health;
        let samples = [(0.0, 2.0), (10.0, 4.0)];
        let cpu = LiveEvent::from_value(0, health::PID, health::group::CPU, health::lane::CPU, 0.0).lane_key();
        assert_eq!(value_axis(cpu, Some("CPU %"), &samples), (0.0, 100.0), "3 percent is near the floor");
        assert_eq!(value_axis(cpu, Some("IO pressure %"), &samples), (0.0, 10.0));
        assert_eq!(value_axis(cpu, Some("IO pressure %"), &[(0.0, 40.0)]), (0.0, 40.0), "the axis grows, never clips");
        // The same track on a linked machine.
        let remote = LaneKey { pid: (2 << perfr_live_event::dev::MACHINE_SHIFT) | health::PID, ..cpu };
        assert_eq!(value_axis(remote, Some("CPU %"), &samples), (0.0, 100.0));
        // A lane this viewer has no entry for, and a graph of any other process.
        assert_eq!(value_axis(cpu, Some("something newer"), &samples), (2.0, 4.0));
        assert_eq!(value_axis(cpu, None, &samples), (2.0, 4.0));
        let other = LaneKey { pid: 1234, ..cpu };
        assert_eq!(value_axis(other, Some("CPU %"), &samples), (2.0, 4.0));
    }

    #[test]
    fn value_graph_is_step_after_not_linear() {
        let samples = [(0.0, 1.0), (10.0, 2.0), (20.0, 1.0)];
        let bucketed = bucket_last_per_device_px(&samples, 1.0);
        assert_eq!(bucketed, vec![(0.0, 1.0), (10.0, 2.0), (20.0, 1.0)]);
        let pts = step_graph_points(&bucketed, VALUE_TICK_PTS);
        assert_eq!(
            pts,
            vec![
                (0.0, 1.0),
                (10.0, 1.0),
                (10.0, 2.0),
                (20.0, 2.0),
                (20.0, 1.0),
            ]
        );
        assert_ne!(pts, vec![(0.0, 1.0), (10.0, 2.0), (20.0, 1.0)]);
    }

    #[test]
    fn value_graph_keeps_last_sample_per_pixel() {
        let samples = [(0.1, 1.0), (0.2, 9.0), (10.0, 2.0)];
        let bucketed = bucket_last_per_device_px(&samples, 1.0);
        assert_eq!(bucketed, vec![(0.0, 9.0), (10.0, 2.0)]);
        assert_ne!(bucketed[0].0, bucketed[1].0);
        let pts = step_graph_points(&bucketed, VALUE_TICK_PTS);
        assert_eq!(pts, vec![(0.0, 9.0), (10.0, 9.0), (10.0, 2.0)]);
    }

    #[test]
    fn value_graph_single_sample_is_a_tick() {
        let pts = step_graph_points(&[(5.0, 1.0)], VALUE_TICK_PTS);
        assert_eq!(
            pts,
            vec![(5.0 - VALUE_TICK_PTS, 1.0), (5.0 + VALUE_TICK_PTS, 1.0)]
        );
    }

    #[test]
    fn time_slider_thumb_is_visible_over_capture() {
        let (x, w) = slider_thumb_x(80.0, 100.0, 0.0, 200.0, 200.0);
        assert!((x - 80.0).abs() < 0.01);
        assert!((w - 20.0).abs() < 0.01);
        let (t0, t1) = slider_pan_to_norm(80.0, 100.0, 0.0, 200.0, 0.25);
        assert!((t0 - 50.0).abs() < 1e-6);
        assert!((t1 - 70.0).abs() < 1e-6);
        assert!((t1 - t0 - 20.0).abs() < 1e-6);
        let (j0, j1) = slider_jump_to_norm(80.0, 100.0, 0.0, 200.0, 0.5);
        assert!((j0 - 90.0).abs() < 1e-6);
        assert!((j1 - 110.0).abs() < 1e-6);
        let (span0, span1) = slider_capture_span(0, 1_000, 100.0, 200.0);
        assert_eq!(span0, 0.0);
        assert_eq!(span1, 1_000.0);
    }

    #[test]
    fn chrome_fixture_builds_process_thread_counter_async() {
        let json = r#"{
          "traceEvents": [
            {"name":"process_name","ph":"M","pid":9,"args":{"name":"Browser"}},
            {"name":"thread_name","ph":"M","pid":9,"tid":3,"args":{"name":"CrBrowserMain"}},
            {"name":"work","ph":"B","ts":0,"pid":9,"tid":3},
            {"name":"work","ph":"E","ts":10,"pid":9,"tid":3},
            {"name":"done","ph":"X","ts":12,"dur":4,"pid":9,"tid":3},
            {"name":"cpu","ph":"C","ts":5,"pid":9,"args":{"value":3.5}},
            {"name":"job","ph":"S","ts":1,"pid":9,"tid":3,"id":1},
            {"name":"job","ph":"F","ts":8,"pid":9,"tid":3,"id":1}
          ]
        }"#;
        let (ing, evs) = perfr_live_chrome::ingest_collect(json.as_bytes()).unwrap();
        let mut idx = TrackIndex::default();
        for e in evs {
            idx.insert(e);
        }
        assert!(idx
            .lanes()
            .any(|(k, _)| k.kind == kind::API_SCOPE && k.tid == 3));
        assert!(idx.lanes().any(|(k, _)| k.kind == kind::VALUE));
        assert!(idx.lanes().any(|(k, _)| k.kind == kind::API_TRACK));
        assert_eq!(
            ing.process_names.get(&9).map(String::as_str),
            Some("Browser")
        );
        let mut strip = TrackStrip::default();
        strip.process_sort = ing.process_sort.clone();
        strip.sync(&idx, None);
        assert!(strip.process_order.contains(&9));
        assert!(strip.thread_order().iter().any(|t| t.pid == 9 && t.tid == 3));
        assert!(std::mem::size_of::<LiveEvent>() == 32);
    }

    #[test]
    fn fit_content_window_matches_cluster_and_does_not_snap_to_origin() {
        let cluster0 = 122_403_254_982_000.0;
        let cluster1 = 122_411_498_936_000.0;
        let (t0, t1) = fit_content_window(cluster0, cluster1);
        assert!((t0 - cluster0).abs() < 1e-9);
        assert!((t1 - cluster1).abs() < 1e-9);
        assert!(t0 > 1e14, "first paint must not be 0..34 h");
    }

    #[test]
    fn zoom_max_is_the_capture_span() {
        assert!((zoom_max_for_capture(8.24e9) - 8.24e9).abs() < 1.0);
        let span = 120e9;
        assert!((zoom_max_for_capture(span) - span).abs() < 1.0);
        assert!((zoom_max_for_capture(0.0) - ZOOM_MIN_NS).abs() < 1e-9);
    }

    #[test]
    fn chrome_metadata_ts0_does_not_define_first_paint() {
        let json = r#"[
          {"name":"thread_name","ph":"M","ts":0,"pid":1,"tid":1,"args":{"name":"Main"}},
          {"name":"tick","ph":"I","ts":0,"pid":1,"tid":1},
          {"name":"work","ph":"B","ts":122403254982,"pid":1,"tid":1},
          {"name":"work","ph":"E","ts":122411498936,"pid":1,"tid":1}
        ]"#;
        let (ing, evs) = perfr_live_chrome::ingest_collect(json.as_bytes()).unwrap();
        let (ca, cb) = ing.content_time_bounds().expect("content");
        assert_eq!(ca, 122_403_254_982_000);
        assert_eq!(cb, 122_411_498_936_000);
        let mut idx = TrackIndex::default();
        for e in evs {
            idx.insert(e);
        }
        let (ia, ib) = idx.time_bounds().expect("index bounds");
        assert_eq!(ia, ca);
        assert_eq!(ib, cb);
        let (t0, t1) = fit_content_window(ia as f64, ib as f64);
        assert!((t0 - ia as f64).abs() < 1.0 && (t1 - ib as f64).abs() < 1.0);
        assert!(t0 > 1e14);
        let (z0, z1) = zoom_time_by_scale_limited(
            t0,
            t1,
            1.0 + ZOOM_TIME_RATIO,
            0.5,
            zoom_max_for_capture((ib - ia) as f64),
        );
        assert_cursor_time_locked(t0, t1, z0, z1, 0.5);
        assert!(z1 - z0 < t1 - t0);
        let (h0, h1) = fit_content_window(ia as f64, ib as f64);
        assert!((h0 - ia as f64).abs() < 1.0 && (h1 - ib as f64).abs() < 1.0);
        let (s0, s1) = slider_capture_span(ca, cb, t0, t1);
        assert!(s0 > 1e14, "slider must not be 0..34 h: {s0}..{s1}");
        assert!(s1 - s0 < 20e9);
        let empty = clamp_window_contain(0.0, 2e9, ca as f64, cb as f64);
        assert!(
            (empty.0 - ca as f64).abs() < 1.0,
            "pan must not stay in empty time left of the cluster"
        );
        assert!(empty.1 <= cb as f64 + 1.0);
        assert!((empty.1 - empty.0 - 2e9).abs() < 1.0);
    }

    #[test]
    fn clamp_window_contain_keeps_zoomed_in_inside_capture() {
        let (t0, t1) = clamp_window_contain(0.0, 50.0, 1_000.0, 2_000.0);
        assert!((t0 - 1_000.0).abs() < 1e-9);
        assert!((t1 - 1_050.0).abs() < 1e-9);
        let (r0, r1) = clamp_window_contain(3_000.0, 3_080.0, 1_000.0, 2_000.0);
        assert!((r0 - 1_920.0).abs() < 1e-9);
        assert!((r1 - 2_000.0).abs() < 1e-9);
        let (ok0, ok1) = clamp_window_contain(1_200.0, 1_400.0, 1_000.0, 2_000.0);
        assert!((ok0 - 1_200.0).abs() < 1e-9);
        assert!((ok1 - 1_400.0).abs() < 1e-9);
    }

    #[test]
    fn clamp_window_contain_pins_when_span_exceeds_capture() {
        let (t0, t1) = clamp_window_contain(500.0, 1_800.0, 1_000.0, 2_000.0);
        assert!((t0 - 1_000.0).abs() < 1e-9);
        assert!((t1 - 2_000.0).abs() < 1e-9);
        let (left0, left1) = clamp_window_contain(-10_000.0, -8_700.0, 1_000.0, 2_000.0);
        assert!((left0 - 1_000.0).abs() < 1e-9);
        assert!((left1 - 2_000.0).abs() < 1e-9);
    }

    #[test]
    fn zoom_out_at_full_capture_is_a_noop() {
        let cap0 = 1_000.0;
        let cap1 = 2_000.0;
        let max = zoom_max_for_capture(cap1 - cap0);
        let (z0, z1) = zoom_time_by_scale_limited(cap0, cap1, 1.0 / 1.1, 0.5, max);
        let (c0, c1) = clamp_window_contain(z0, z1, cap0, cap1);
        assert!((c0 - cap0).abs() < 1e-9);
        assert!((c1 - cap1).abs() < 1e-9);
        let (wide0, wide1) =
            zoom_time_by_scale_limited(cap0, cap1, 1.0 / 1.1, 1.0, ZOOM_MAX_NS);
        let (p0, p1) = clamp_window_contain(wide0, wide1, cap0, cap1);
        assert!((p0 - cap0).abs() < 1e-9);
        assert!((p1 - cap1).abs() < 1e-9);
        assert!(p1 <= cap1 + 1e-9, "no empty time after last timestamp");
        assert!(p0 >= cap0 - 1e-9, "no empty time before first timestamp");
    }

    #[test]
    fn zoom_near_capture_edge_pins_instead_of_revealing_empty() {
        let cap0 = 1_000.0;
        let cap1 = 2_000.0;
        let (z0, z1) = zoom_time_by_scale_limited(1_000.0, 1_100.0, 1.0 / 1.1, 0.0, 10_000.0);
        let (c0, c1) = clamp_window_contain(z0, z1, cap0, cap1);
        assert!(c0 >= cap0 - 1e-9, "left edge must pin, not go before first");
        assert!((c1 - c0 - (z1 - z0)).abs() < 1e-6);
        let (z0, z1) = zoom_time_by_scale_limited(1_900.0, 2_000.0, 1.0 / 1.1, 1.0, 10_000.0);
        let (c0, c1) = clamp_window_contain(z0, z1, cap0, cap1);
        assert!(c1 <= cap1 + 1e-9, "right edge must pin, not go after last");
        assert!((c1 - c0 - (z1 - z0)).abs() < 1e-6);
    }

    #[test]
    fn expand_all_finds_every_node_that_has_children() {
        use crate::net::TreeNodeJson;
        let leaf = TreeNodeJson::default();
        let mid = TreeNodeJson { children: vec![leaf.clone(), leaf.clone()], ..Default::default() };
        let root = TreeNodeJson { children: vec![mid.clone()], ..Default::default() };
        let paths = all_expandable_paths(&[root, leaf.clone()]);
        // "0" (root) and "0/0" (mid) have children; the leaves and the second
        // root do not, so they are not expandable and get no entry.
        let mut got: Vec<String> = paths.into_iter().collect();
        got.sort();
        assert_eq!(got, vec!["0".to_string(), "0/0".to_string()]);
    }

    #[test]
    fn expand_all_on_an_empty_tree_expands_nothing() {
        assert!(all_expandable_paths(&[]).is_empty());
    }

    #[test]
    fn expansion_paths_address_siblings_separately() {
        use crate::net::TreeNodeJson;
        let leaf = TreeNodeJson::default();
        let branch = TreeNodeJson { children: vec![leaf.clone()], ..Default::default() };
        let root = TreeNodeJson {
            children: vec![branch.clone(), branch.clone()],
            ..Default::default()
        };
        let paths = all_expandable_paths(&[root]);
        // Two identical siblings must still be independently expandable, or
        // opening one would open the other.
        assert!(paths.contains("0/0"));
        assert!(paths.contains("0/1"));
    }
}
