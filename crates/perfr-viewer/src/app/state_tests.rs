// Copyright (c) 2026 The perfr Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Tests that hold a whole `PerfrLiveApp` and drive it the way a page does:
//! stream frames through `ingest`, status answers through `apply_status`,
//! and whole frames through `update` with synthetic input. No GPU and no
//! service: eframe's creation context for tests has no render state, and
//! the native `Net` sends nothing.

use super::*;
use eframe::egui::{Event, Modifiers, RawInput};
use perfr_live_protocol::encode_frame;

/// The app as a page with a service builds it: `perfr-client`'s.
pub(super) fn app() -> PerfrLiveApp {
    PerfrLiveApp::new(&eframe::CreationContext::_new_kittest(egui::Context::default()), Host::test_service())
}

/// The app as the viewer's own page builds it: no service, no sharing.
pub(super) fn viewer_app() -> PerfrLiveApp {
    PerfrLiveApp::new(&eframe::CreationContext::_new_kittest(egui::Context::default()), Host::viewer())
}

/// The app as the static site builds it: opened on `?capture=<url>`.
pub(super) fn static_app() -> PerfrLiveApp {
    let mut app = app();
    app.static_capture = Some("capture.perfr.stream".into());
    app
}

/// An app with a context and a clock, for tests that need whole frames.
pub(super) struct Page {
    pub app: PerfrLiveApp,
    pub ctx: egui::Context,
    frame: eframe::Frame,
    time: f64,
    size: Vec2,
    /// Every piece of text the last frame painted.
    texts: Vec<String>,
    /// And where each was painted.
    text_rects: Vec<Rect>,
}

impl Page {
    pub fn new() -> Self {
        Self::with(|_| {})
    }

    /// `setup` runs before the first frame.
    pub fn with(setup: impl FnOnce(&mut PerfrLiveApp)) -> Self {
        Self::on(Host::test_service(), setup)
    }

    /// The viewer's own page: no service behind it.
    pub fn viewer() -> Self {
        Self::on(Host::viewer(), |_| {})
    }

    fn on(host: Host, setup: impl FnOnce(&mut PerfrLiveApp)) -> Self {
        let ctx = egui::Context::default();
        let mut app = PerfrLiveApp::new(&eframe::CreationContext::_new_kittest(ctx.clone()), host);
        setup(&mut app);
        Page {
            app,
            ctx,
            frame: eframe::Frame::_new_kittest(),
            time: 0.0,
            size: Vec2::new(1280.0, 800.0),
            texts: Vec::new(),
            text_rects: Vec::new(),
        }
    }

    pub fn sized(mut self, w: f32, h: f32) -> Self {
        self.size = Vec2::new(w, h);
        self
    }

    /// One `update` with these input events, a sixtieth of a second on.
    pub fn frame(&mut self, events: Vec<Event>) -> egui::FullOutput {
        self.frame_with(events, Modifiers::NONE)
    }

    pub fn frame_with(&mut self, events: Vec<Event>, modifiers: Modifiers) -> egui::FullOutput {
        self.run(RawInput { modifiers, events, ..Default::default() })
    }

    /// A file dropped on the page, as the browser hands it over: a name
    /// and its bytes.
    pub fn drop_file(&mut self, name: &str, bytes: &[u8]) {
        let file = egui::DroppedFile { name: name.into(), bytes: Some(bytes.into()), ..Default::default() };
        self.run(RawInput { dropped_files: vec![file], ..Default::default() });
    }

    fn run(&mut self, input: RawInput) -> egui::FullOutput {
        self.time += 1.0 / 60.0;
        let input = RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, self.size)),
            time: Some(self.time),
            ..input
        };
        let (app, frame) = (&mut self.app, &mut self.frame);
        let out = self.ctx.run(input, |ctx| eframe::App::update(app, ctx, frame));
        self.texts.clear();
        self.text_rects.clear();
        for clipped in &out.shapes {
            collect_texts(&clipped.shape, &mut self.texts, &mut self.text_rects);
        }
        out
    }

    /// Where the last frame painted exactly this text.
    pub fn text_rect(&self, text: &str) -> Option<Rect> {
        self.texts.iter().position(|t| t == text).map(|i| self.text_rects[i])
    }

    /// Types into whatever has the keyboard focus.
    pub fn type_text(&mut self, text: &str) {
        self.frame(vec![Event::Text(text.into())]);
    }

    /// Whether the last frame painted exactly this text somewhere: a menu
    /// item or a label the `__perfr_ui` readout does not name.
    pub fn shows(&self, text: &str) -> bool {
        self.texts.iter().any(|t| t == text)
    }

    pub fn frames(&mut self, n: usize) {
        for _ in 0..n {
            self.frame(Vec::new());
        }
    }

    pub fn key(&mut self, key: Key) {
        self.frame(vec![key_event(key, true)]);
        self.frame(vec![key_event(key, false)]);
    }

    /// Where the last frame drew the widget the readout names `label`.
    pub fn rect_of(&self, label: &str) -> Option<Rect> {
        let rects: Vec<serde_json::Value> = serde_json::from_str(&self.app.ui_readout).ok()?;
        rects.iter().find_map(|r| {
            let r = r.as_array()?;
            if r.first()?.as_str()? != label {
                return None;
            }
            let n = |i: usize| r.get(i).and_then(|v| v.as_f64()).map(|v| v as f32);
            Some(Rect::from_min_size(Pos2::new(n(1)?, n(2)?), Vec2::new(n(3)?, n(4)?)))
        })
    }

    pub fn labels(&self) -> Vec<String> {
        let rects: Vec<serde_json::Value> = serde_json::from_str(&self.app.ui_readout).unwrap_or_default();
        rects
            .iter()
            .filter_map(|r| r.as_array()?.first()?.as_str().map(str::to_string))
            .collect()
    }

    pub fn press(&mut self, at: Pos2) {
        self.frame(vec![Event::PointerMoved(at)]);
        self.frame(vec![pointer_button(at, true)]);
    }

    pub fn release(&mut self, at: Pos2) {
        self.frame(vec![pointer_button(at, false)]);
    }

    pub fn click(&mut self, at: Pos2) {
        self.press(at);
        self.release(at);
        self.frame(Vec::new());
    }
}

fn collect_texts(shape: &Shape, texts: &mut Vec<String>, rects: &mut Vec<Rect>) {
    match shape {
        Shape::Vec(shapes) => shapes.iter().for_each(|s| collect_texts(s, texts, rects)),
        Shape::Text(text) => {
            texts.push(text.galley.text().to_string());
            rects.push(text.visual_bounding_rect());
        }
        _ => {}
    }
}

/// Takes the path a page with a GPU takes: the instances are listed and a
/// paint callback is queued for them, which nothing here ever renders. The
/// branch without a GPU draws a message in place of the lanes and skips
/// part of the frame (the lifted row of a track drag among it).
pub(super) fn draw_as_with_a_gpu(app: &mut PerfrLiveApp) {
    app.has_gpu = true;
}

pub(super) fn key_event(key: Key, pressed: bool) -> Event {
    Event::Key { key, physical_key: None, pressed, repeat: false, modifiers: Modifiers::NONE }
}

pub(super) fn pointer_button(pos: Pos2, pressed: bool) -> Event {
    Event::PointerButton { pos, button: PointerButton::Primary, pressed, modifiers: Modifiers::NONE }
}

pub(super) fn scope(pid: u32, tid: u32, start_ns: u64, duration_ns: u64, name_id: u32) -> LiveEvent {
    LiveEvent { start_ns, duration_ns, tid, pid, kind: kind::API_SCOPE, depth: 0, extra: 0, _pad: 0, name_id }
}

pub(super) fn sample(pid: u32, tid: u32, at_ns: u64) -> LiveEvent {
    LiveEvent { start_ns: at_ns, duration_ns: 1_000_000, tid, pid, kind: kind::SAMPLE, depth: 0, extra: 0, _pad: 0, name_id: 0 }
}

pub(super) fn hello() -> LiveFrame {
    LiveFrame::Hello { version: perfr_live_protocol::VERSION, event_size: std::mem::size_of::<LiveEvent>() as u16 }
}

pub(super) fn status_frame(capturing: bool, demo: bool) -> LiveFrame {
    LiveFrame::Status {
        capturing,
        demo,
        events_live: 0,
        events_capacity: 0,
        dropped: 0,
        spilled: 0,
        produced: 0,
        oldest_start_ns: 0,
        newest_end_ns: 0,
        ring_bytes: 1 << 26,
    }
}

/// `/api/status` as a service that can attach to processes answers it.
pub(super) fn service_status(capturing: bool) -> StatusJson {
    StatusJson { capturing, hooks: true, ring_bytes: 1 << 26, ..StatusJson::default() }
}

pub(super) fn stream(frames: &[LiveFrame]) -> Vec<u8> {
    frames.iter().flat_map(encode_frame).collect()
}

/// A capture as the service exports it: names, a status, events, the end.
pub(super) fn capture_stream(status: LiveFrame, events: Vec<LiveEvent>) -> Vec<u8> {
    stream(&[
        hello(),
        LiveFrame::InternedString { id: 7, text: "work".into() },
        LiveFrame::ProcessName { pid: 100, name: "target".into() },
        LiveFrame::ThreadName { pid: 100, tid: 101, name: "main".into() },
        status,
        LiveFrame::EventBatch { events },
        LiveFrame::CaptureFinished,
    ])
}

pub(super) fn feed(app: &mut PerfrLiveApp, frames: &[LiveFrame]) {
    app.ingest(&stream(frames)).expect("the test's own frames decode");
}

#[test]
fn the_app_is_built_without_a_browser_or_a_gpu() {
    let app = app();
    assert!(!app.has_gpu);
    assert_eq!(app.gpu_backend, "none");
    assert!(app.static_capture.is_none());
    assert_eq!(app.index.event_count(), 0);
}

#[test]
fn a_live_stream_lands_in_the_index_with_its_names() {
    let mut app = app();
    feed(
        &mut app,
        &[
            hello(),
            LiveFrame::CaptureStarted { pid: 100, start_ns: 1_000 },
            LiveFrame::InternedString { id: 7, text: "work".into() },
            LiveFrame::ThreadName { pid: 100, tid: 101, name: "main".into() },
            LiveFrame::EventBatch { events: vec![scope(100, 101, 2_000, 500, 7), scope(100, 101, 3_000, 500, 7)] },
        ],
    );
    assert_eq!(app.hello_count, 1);
    assert_eq!(app.index.event_count(), 2);
    assert_eq!(app.intern.get(7), Some("work"));
    assert_eq!(app.thread_display_name(100, 101), "main");
    assert_eq!(app.capture_start_ns, 1_000);
    assert_eq!(app.live_edge_ns, 3_500);
    assert_eq!(app.selected_pid, Some(100), "a capture started elsewhere names its target");
}

#[test]
fn whole_frames_run_headless_and_publish_the_readouts() {
    let mut page = Page::new();
    feed(
        &mut page.app,
        &[
            hello(),
            LiveFrame::CaptureStarted { pid: 100, start_ns: 1_000 },
            LiveFrame::ThreadName { pid: 100, tid: 101, name: "main".into() },
            LiveFrame::EventBatch { events: vec![scope(100, 101, 2_000, 500, 7)] },
        ],
    );
    page.frames(3);
    let labels = page.labels();
    for expected in ["Record", "More", "row:process:100", "row:thread:100:101"] {
        assert!(labels.iter().any(|l| l == expected), "{expected} is missing from {labels:?}");
    }
    assert!(page.rect_of("Record").is_some_and(|r| r.width() > 0.0));
    let sel: serde_json::Value = serde_json::from_str(&page.app.sel_readout).expect("__perfr_sel is JSON");
    assert_eq!(sel["events"], 1);
    assert_eq!(sel["hellos"], 1);
}

/// A static page that finished loading its `?capture=` stream.
fn loaded_static_app() -> PerfrLiveApp {
    let mut app = static_app();
    app.accept_stream(capture_stream(
        status_frame(false, false),
        vec![scope(100, 101, 5_000_000_000, 1_000_000, 7), scope(100, 101, 6_000_000_000, 1_000_000, 7)],
    ));
    app
}

#[test]
fn a_page_without_a_service_does_not_start_a_capture_over_its_file() {
    for start in [PerfrLiveApp::start_record, PerfrLiveApp::start_demo_path, PerfrLiveApp::start_bench] {
        let mut app = loaded_static_app();
        let view = (app.t0, app.t1);
        assert!(app.can_share());
        start(&mut app);
        assert!(!app.recording, "nothing answers a start, so nothing ever ends it");
        assert!(app.can_share(), "the stream Share posts was dropped");
        assert!(!app.follow, "the view left the file for a live edge that does not exist");
        assert_eq!((app.t0, app.t1), view);
        assert!(app.content_span().is_some());
        assert!(!app.wants_live_repaint());
    }
}

#[test]
fn a_narrow_static_page_has_no_record_demo_or_benchmark_control() {
    let mut page = Page::with(|app| *app = loaded_static_app()).sized(390.0, 800.0);
    page.frames(3);
    assert!(page.app.was_narrow);
    assert!(page.rect_of("Rec").is_none(), "Rec is drawn on a page with no service: {:?}", page.labels());
    let more = page.rect_of("More").expect("the narrow bar keeps More");
    page.click(more.center());
    page.frames(2);
    let labels = page.labels();
    assert!(labels.iter().any(|l| l == "Report"), "the More menu is open: {labels:?}");
    assert!(!labels.iter().any(|l| l == "Benchmark"), "{labels:?}");
    assert!(!page.shows("Demo"), "{:?}", page.texts);
}

#[test]
fn a_narrow_page_with_a_service_keeps_record_and_benchmark() {
    let mut page = Page::new().sized(390.0, 800.0);
    page.frames(3);
    assert!(page.rect_of("Rec").is_some(), "{:?}", page.labels());
    let more = page.rect_of("More").expect("the narrow bar keeps More");
    page.click(more.center());
    page.frames(2);
    let labels = page.labels();
    assert!(labels.iter().any(|l| l == "Benchmark"), "{labels:?}");
    assert!(page.shows("Demo"), "{:?}", page.texts);
}

/// A page whose service has answered and is idle.
fn connected_app() -> PerfrLiveApp {
    let mut app = app();
    app.apply_status(service_status(false));
    app
}

#[test]
fn record_stays_pressed_while_the_service_is_still_starting_the_capture() {
    let mut app = connected_app();
    app.start_record();
    // Attaching can take seconds, and the status says "not capturing"
    // for all of them.
    for _ in 0..40 {
        app.apply_status(service_status(false));
    }
    assert!(app.recording);
    app.apply_status(service_status(true));
    assert!(app.recording);
}

#[test]
fn a_capture_ended_by_someone_else_releases_record() {
    let mut app = connected_app();
    app.start_record();
    app.apply_status(service_status(true));
    // Another viewer, the HTTP API or an agent stopped it.
    app.apply_status(service_status(false));
    assert!(!app.recording, "Record stays pressed with nothing capturing");
    assert!(!app.wants_live_repaint());
}

#[test]
fn a_demo_ended_by_someone_else_releases_record() {
    let mut app = app();
    app.apply_status(StatusJson::default());
    app.start_record();
    app.apply_status(StatusJson { demo: true, capturing: true, ..StatusJson::default() });
    assert!(app.recording);
    app.apply_status(StatusJson::default());
    assert!(!app.recording);
}

#[test]
fn a_capture_ended_by_someone_else_opens_the_report_like_any_finished_capture() {
    let mut page = Page::with(|app| app.apply_status(service_status(false)));
    page.frames(2);
    let record = page.rect_of("Record").expect("the wide bar has Record");
    page.click(record.center());
    assert!(page.app.recording);
    page.app.apply_status(service_status(true));
    page.frames(2);
    assert!(!page.app.report_open);
    page.app.apply_status(service_status(false));
    page.frames(2);
    assert!(!page.app.recording);
    assert!(page.app.report_open, "the capture ended and the report did not open");
    assert_eq!(page.app.report_tab, ReportTab::TopDown);
    let first = page.rect_of("Flat").unwrap();
    assert!(page.shows("Preparing sampling report…"));
    page.frames(4);
    let middle = page.rect_of("Flat").unwrap();
    page.frames(12);
    let end = page.rect_of("Flat").unwrap();
    assert!(first.left() > middle.left() && middle.left() > end.left());
    assert_eq!(first.top(), end.top(), "the tab strip stays on its line");
    assert!(report_panel_is_showing(&page));
    assert!(page.rect_of("report_splitter").is_some());
}

#[test]
fn a_refused_start_releases_record_and_is_not_a_finished_capture() {
    let mut page = Page::with(|app| app.apply_status(service_status(false)));
    page.frames(2);
    page.app.start_record();
    page.frames(2);
    assert!(page.app.capture_timer.running);
    page.app.apply_net_error("/api/capture/start: 409 cannot attach to pid 4242: Operation not permitted".into());
    assert!(!page.app.recording, "the service refused and Record stays pressed");
    page.frames(2);
    assert!(!page.app.report_open, "a capture that never started has no report to open");
    assert!(!page.app.capture_timer.running);
    assert_eq!(page.app.capture_timer.shown_s, 0.0);
    assert!(page.app.error.contains("Operation not permitted"));
}

#[test]
fn an_error_of_another_request_leaves_a_starting_capture_alone() {
    let mut app = connected_app();
    app.start_record();
    app.apply_net_error("/api/processes: 500 busy".into());
    assert!(app.recording);
    // And once the capture runs, a refused benchmark is not its end.
    app.apply_status(service_status(true));
    app.apply_net_error("/api/bench/start: 409 the demo is running; stop it first".into());
    assert!(app.recording);
}

/// What `perf record -g` writes for a process with one thread: its name,
/// where its program is mapped, three samples with their call chains.
fn perf_data() -> Vec<u8> {
    use perfr_perf_data::testing::*;
    let e = Event1 { sample_type: CALLCHAIN_SAMPLE, id: 7 };
    let mut records = vec![e.comm(10, 10, "busy", true, 1_000), e.mmap2(10, 0x40_0000, 0x1000, 0x1000, "/opt/busy", 1_100)];
    for i in 0..3u64 {
        records.push(e.sample(10, 10, 2_000_000 + i * 1_000_000, 0x40_0010, &[CONTEXT_USER, 0x40_0010, 0x40_0201]));
    }
    records.push(finished_round());
    file(&[(attr(CALLCHAIN_SAMPLE, SAMPLE_ID_ALL | FREQ, 1000), vec![7])], &records, &[])
}

/// A `perf.data` holds addresses, not names. A page on its own draws it
/// with what the file has: the module and the offset of each frame.
#[test]
fn a_dropped_perf_data_is_read_by_the_page_when_no_service_names_its_frames() {
    // The viewer's own page, and a service too old (or not on Linux) to
    // say it opens them.
    for mut page in [Page::viewer(), Page::with(|app| app.apply_status(service_status(false)))] {
        page.frames(2);
        page.drop_file("perf.data", &perf_data());
        page.frames(4);
        assert!(page.app.error.is_empty(), "{}", page.app.error);
        assert!(!page.app.import_pending, "nothing was sent to a service");
        assert_eq!(page.app.trace_name.as_deref(), Some("perf.data"));
        assert_eq!(page.app.thread_names.get(&(10, 10)).map(String::as_str), Some("busy"));
        let process = page.app.trace_processes.iter().find(|p| p.pid == 10).expect("the recorded process");
        assert_eq!((process.name.as_str(), process.path.as_str()), ("busy", "perf.data"));
        let names: Vec<&str> = page.app.intern.iter().map(|(_, text)| text).collect();
        assert!(names.contains(&"busy+0x1010") && names.contains(&"busy+0x1200"), "{names:?}");
        // A tick and two frames per sample, and the report the page
        // computes from them.
        assert_eq!(page.app.index.event_count(), 9);
        let report = crate::local_report::flat_report(&page.app.index, &page.app.intern, &[], "");
        assert_eq!(report.samples, 3);
    }
}

/// The service reads the names from the binaries on its machine, so a
/// page that has one hands the file over instead of reading it.
#[test]
fn a_dropped_perf_data_goes_to_a_service_that_names_its_frames() {
    let mut page = Page::with(|app| app.apply_status(StatusJson { perf_data: true, ..service_status(false) }));
    page.frames(2);
    page.drop_file("perf.data.old", &perf_data());
    page.frames(2);
    assert!(page.app.error.is_empty(), "{}", page.app.error);
    assert!(page.app.import_pending, "the file was not handed to the service");
    assert!(page.app.trace_name.is_none() && page.app.index.event_count() == 0, "and was read here as well");

    // A gzip of one is not what the service takes: the page inflates it.
    let mut page = Page::with(|app| app.apply_status(StatusJson { perf_data: true, ..service_status(false) }));
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    std::io::Write::write_all(&mut gz, &perf_data()).unwrap();
    page.drop_file("run.data.gz", &gz.finish().unwrap());
    page.frames(4);
    assert!(!page.app.import_pending);
    assert_eq!(page.app.index.event_count(), 9);
}

/// A file named on the command line, or dropped on a page that is still
/// starting, is there before the service has said anything. It waits for
/// the answer rather than being read without names.
#[test]
fn a_perf_data_opened_before_the_first_status_waits_to_know_who_reads_it() {
    let mut page = Page::with(|_| {});
    page.drop_file("perf.data", &perf_data());
    page.frames(4);
    assert!(!page.app.import_pending && page.app.trace_name.is_none(), "it was opened before the service spoke");
    page.app.apply_status(StatusJson { perf_data: true, ..service_status(false) });
    page.frames(2);
    assert!(page.app.error.is_empty(), "{}", page.app.error);
    assert!(page.app.import_pending, "the file was not handed to the service");
    assert!(page.app.trace_name.is_none() && page.app.index.event_count() == 0, "and was read here as well");

    // A service that opens none says so, and the page reads the file.
    let mut page = Page::with(|_| {});
    page.drop_file("perf.data", &perf_data());
    page.frames(2);
    page.app.apply_status(service_status(false));
    page.frames(4);
    assert!(!page.app.import_pending);
    assert_eq!(page.app.index.event_count(), 9);

    // And one that never answers is not waited for past the time its link
    // takes to be called lost.
    let mut page = Page::with(|_| {});
    page.drop_file("perf.data", &perf_data());
    page.frames(60);
    assert!(page.app.trace_name.is_none(), "read within a second, with a service that may yet answer");
    page.frames(90);
    assert!(!page.app.import_pending);
    assert_eq!(page.app.index.event_count(), 9);
}

#[test]
fn a_dropped_file_that_is_not_a_trace_says_so_where_it_can_be_seen() {
    let mut page = Page::with(|app| app.apply_status(service_status(false)));
    page.frames(2);
    page.drop_file("notes.txt", b"hello");
    // The service keeps answering, four times a second.
    page.app.apply_status(service_status(false));
    page.frames(2);
    let message = "Not a Chrome or Perfetto trace, or a perf.data: notes.txt";
    assert!(!page.app.report_open, "the Inspector tab is not where this test looks");
    assert!(page.shows(message), "nothing on screen says the drop failed: {:?}", page.texts);
    // It stays until dismissed.
    for _ in 0..20 {
        page.app.apply_status(service_status(false));
        page.frames(30);
    }
    assert!(page.shows(message));
    let close = page.rect_of("notice:dismiss").expect("the notice has a dismiss button");
    assert!(Rect::from_min_size(Pos2::ZERO, page.size).contains_rect(close));
    page.click(close.center());
    page.frames(2);
    assert!(!page.shows(message));
    assert!(page.app.notice.is_none());
}

#[test]
fn a_stream_file_that_cannot_be_read_says_so_and_the_next_file_clears_it() {
    let mut page = Page::with(|app| app.apply_status(service_status(false)));
    page.frames(2);
    let mut cut = capture_stream(status_frame(false, false), vec![scope(100, 101, 5_000, 1_000, 7)]);
    cut.truncate(cut.len() - 3);
    page.drop_file("cut.perfr.stream", &cut);
    page.app.apply_status(service_status(false));
    page.frames(2);
    let notice = page.app.notice.clone().expect("a truncated stream is reported");
    assert!(page.shows(&notice), "{notice:?} is not on screen: {:?}", page.texts);
    page.drop_file("whole.perfr.stream", &capture_stream(status_frame(false, false), vec![scope(100, 101, 5_000, 1_000, 7)]));
    page.frames(2);
    assert!(page.app.notice.is_none(), "{:?}", page.app.notice);
}

#[test]
fn a_refused_start_tells_the_reader_why() {
    let mut page = Page::with(|app| app.apply_status(service_status(false)));
    page.frames(2);
    page.app.start_record();
    page.app.apply_net_error("/api/capture/start: 409 cannot attach to pid 4242: Operation not permitted".into());
    page.app.apply_status(service_status(false));
    page.frames(2);
    assert!(
        page.texts.iter().any(|t| t.contains("cannot attach to pid 4242")),
        "the refusal is not on screen: {:?}",
        page.texts
    );
    // The next Record is a new attempt.
    page.app.start_record();
    page.frames(2);
    assert!(page.app.notice.is_none());
}

#[test]
fn a_failing_status_poll_is_not_a_notice() {
    let mut app = connected_app();
    app.apply_net_error("/api/status: 502 Bad Gateway".into());
    assert!(app.notice.is_none());
    assert_eq!(app.error, "/api/status: 502 Bad Gateway");
}

#[test]
fn a_long_notice_wraps_inside_a_phone_sized_page() {
    let mut page = Page::new().sized(390.0, 700.0);
    page.frames(2);
    page.app.fail(format!("{}: could not read the capture", "a-very-long-file-name-".repeat(12)));
    page.frames(3);
    let screen = Rect::from_min_size(Pos2::ZERO, page.size);
    for label in ["notice", "notice:dismiss"] {
        let rect = page.rect_of(label).expect("the notice is drawn");
        assert!(screen.contains_rect(rect), "{label} at {rect:?} leaves the page");
    }
}

#[test]
fn the_reason_of_a_refused_start_is_what_follows_the_status_code() {
    assert_eq!(refused_start("/api/capture/start: 409 no such process"), Some("no such process"));
    assert_eq!(refused_start("/api/demo/start: 409 demo producer is already running"), Some("demo producer is already running"));
    assert_eq!(refused_start("/api/bench/start: 409 "), Some(""));
    assert_eq!(refused_start("/api/capture/start: TypeError: Failed to fetch"), Some("TypeError: Failed to fetch"));
    assert_eq!(refused_start("/api/capture/stop: 409 not capturing"), None);
    assert_eq!(refused_start("/api/status: 500 x"), None);
}

/// A stream of `n` samples, as a file on disk would hold it.
fn sampled_stream(n: u64) -> Vec<u8> {
    capture_stream(status_frame(false, false), (0..n).map(|i| sample(100, 101, 5_000_000 + i * 1_000_000)).collect())
}

/// What the service last said about its own capture.
fn service_report() -> crate::net::SamplingReport {
    crate::net::SamplingReport { samples: 999, ..Default::default() }
}

#[test]
fn a_stream_opened_on_a_page_with_a_service_reports_its_own_samples() {
    let mut app = connected_app();
    app.sampling = Some(service_report());
    app.accept_stream(sampled_stream(3));
    assert!(app.capture_is_local());
    assert_eq!(
        app.sampling.as_ref().map(|r| r.samples),
        Some(3),
        "the panel still holds the report of the service's capture"
    );
    assert!(app.tree.is_some(), "and the call tree is computed with it");
}

#[test]
fn a_selection_on_an_opened_stream_is_reported_from_the_file() {
    let mut page = Page::with(|app| app.apply_status(service_status(false)));
    page.app.accept_stream(sampled_stream(4));
    page.frames(2);
    // Select the first two samples: nothing but this page can answer for
    // them, and the service is never asked, so its report would never come.
    page.app.sample_sels.push(TimeMeasure { start_ns: 4_000_000, stop_ns: 6_500_000, label_y: 0.0, sample_tid: None, from_rect: false });
    page.frames(2);
    assert_eq!(page.app.sampling_ranges.len(), 1);
    assert_eq!(page.app.sampling.as_ref().map(|r| r.samples), Some(2));
}

#[test]
fn a_late_answer_about_the_services_capture_does_not_replace_the_files_report() {
    let mut app = connected_app();
    app.accept_stream(sampled_stream(3));
    app.apply_service_reports(Some(service_report()), None);
    assert_eq!(app.sampling.as_ref().map(|r| r.samples), Some(3));
    // Back on the service's capture, its answers count again.
    app.apply_frame(LiveFrame::CaptureStarted { pid: 100, start_ns: 1_000 });
    assert!(!app.capture_is_local());
    app.apply_service_reports(Some(service_report()), None);
    assert_eq!(app.sampling.as_ref().map(|r| r.samples), Some(999));
}

#[test]
fn save_is_off_while_a_file_is_on_screen() {
    let mut page = Page::with(|app| app.apply_status(service_status(false)));
    page.frames(2);
    let save = page.rect_of("Save").expect("the wide bar has Save");
    page.click(save.center());
    page.frames(2);
    assert!(page.shows("Capture (.perfr.zip)"), "Save opens its menu on a live page: {:?}", page.texts);
    page.key(Key::Escape);
    page.frames(2);
    assert!(!page.shows("Capture (.perfr.zip)"));

    // What Save downloads is the service's capture, not the file shown.
    page.app.accept_stream(sampled_stream(3));
    page.frames(2);
    let save = page.rect_of("Save").expect("Save keeps its place");
    page.click(save.center());
    page.frames(2);
    assert!(!page.shows("Capture (.perfr.zip)"), "Save offers the service's capture under a file's timeline");
}

/// A stream exported while its capture (or the demo) was still running:
/// the status frame inside says so.
fn stream_saved_mid_capture(demo: bool) -> Vec<u8> {
    capture_stream(status_frame(true, demo), vec![scope(100, 101, 5_000_000_000, 1_000_000, 7)])
}

#[test]
fn a_stream_saved_mid_capture_is_a_finished_capture_on_a_static_page() {
    for demo in [false, true] {
        let mut page = Page::with(|app| {
            *app = static_app();
            app.accept_stream(stream_saved_mid_capture(demo));
        });
        page.frames(10);
        let app = &page.app;
        assert!(!app.status.capturing && !app.status.demo, "the file's status still says a capture runs");
        assert!(!app.wants_live_repaint(), "the page repaints at display rate for a capture that is over");
        assert!(!app.capture_timer.running, "the timer counts on");
        let sel: serde_json::Value = serde_json::from_str(&app.sel_readout).unwrap();
        assert_eq!(sel["recording"], false);
    }
}

#[test]
fn a_stream_saved_mid_capture_is_not_a_capture_ending_on_a_live_page() {
    let mut page = Page::with(|app| app.apply_status(service_status(false)));
    page.frames(2);
    page.drop_file("mid.perfr.stream", &stream_saved_mid_capture(false));
    page.frames(2);
    // The service's next answer: it never captured.
    page.app.apply_status(service_status(false));
    page.frames(2);
    assert!(!page.app.report_open, "the file's stale status read as a capture that just stopped");
}

/// A connected page with the Self pane open and its timeline drawing.
fn page_with_self_pane() -> Page {
    let mut page = Page::with(|app| {
        app.apply_status(service_status(false));
        app.self_pane_open = true;
    });
    page.frames(6);
    assert!(page.app.self_tl.index.event_count() > 0, "the Self pane has frames of its own to draw");
    page
}

#[test]
fn x_starts_a_capture_with_the_self_pane_open() {
    let mut page = page_with_self_pane();
    let self_follow = page.app.self_tl.follow;
    let self_edge = page.app.self_tl.live_edge_ns;
    page.key(Key::X);
    assert!(page.app.recording, "the second timeline of the frame saw the same key press and stopped it");
    assert_eq!(page.app.live_edge_ns, DEMO_ORIGIN_NS, "the capture's timeline is the one that starts");
    assert_eq!(
        (page.app.self_tl.follow, page.app.self_tl.live_edge_ns >= self_edge),
        (self_follow, true),
        "Record ran against the Self pane's timeline"
    );
    page.key(Key::X);
    assert!(!page.app.recording);
}

#[test]
fn a_compact_story_page_has_fullscreen_on_its_bar_and_the_steps_text_on_screen() {
    let labels = |page: &Page| -> Vec<String> {
        let rects: Vec<serde_json::Value> = serde_json::from_str(&page.app.ui_readout).expect("the readout is JSON");
        rects.iter().filter_map(|r| r[0].as_str().map(str::to_string)).collect()
    };
    // What an iframe gets: `?story=demo&chrome=compact`.
    let mut page = Page::with(|app| {
        app.story = crate::story::StorySession::from_query(Some("demo"), true);
    });
    page.frames(3);
    let on_bar = labels(&page);
    for label in ["story:play", "story:prev", "story:next", "story:steps", "story:fullscreen"] {
        assert!(on_bar.iter().any(|l| l == label), "{label} is not on the bar: {on_bar:?}");
    }
    // One row: the fullscreen button is level with Play, at the right end.
    let rect = |label: &str| {
        let rects: Vec<serde_json::Value> = serde_json::from_str(&page.app.ui_readout).unwrap();
        let r = rects.iter().find(|r| r[0] == label).unwrap().clone();
        (r[1].as_f64().unwrap(), r[2].as_f64().unwrap())
    };
    let (play, full) = (rect("story:play"), rect("story:fullscreen"));
    assert_eq!(play.1, full.1, "the two are on one row");
    assert!(full.0 > play.0 + 200.0, "fullscreen is at the far end: {play:?} {full:?}");
    // A page for reading: no editor, no transport bar.
    assert!(!page.texts.iter().any(|t| t == "Edit" || t == "Close"), "{:?}", page.texts);
    assert!(!on_bar.iter().any(|l| l == "Record"), "{on_bar:?}");
    // The step's sentences are on screen without opening anything.
    assert!(
        page.texts.iter().any(|t| t.starts_with("This is the box3d demo capture")),
        "the current step's text is not shown: {:?}",
        page.texts
    );
    // The button asks for fullscreen; on the full viewer the story bar
    // leaves that to the transport bar and keeps its editor.
    let mut full_viewer = Page::with(|app| app.story.load_demo());
    full_viewer.frames(3);
    assert!(!labels(&full_viewer).iter().any(|l| l == "story:fullscreen"));
    assert!(full_viewer.texts.iter().any(|t| t == "Edit"));
}

#[test]
fn a_story_key_moves_one_step_with_the_self_pane_open() {
    let mut page = page_with_self_pane();
    page.app.story.load_demo();
    page.frames(3);
    assert!(page.texts.iter().any(|t| t.starts_with("1 / ")), "the story bar shows step 1: {:?}", page.texts);
    page.key(Key::CloseBracket);
    page.frames(2);
    assert!(page.texts.iter().any(|t| t.starts_with("2 / ")), "one press of ] is one step: {:?}", page.texts);
}

#[test]
fn a_story_drives_the_captures_timeline_not_the_self_panes() {
    let mut page = page_with_self_pane();
    feed(
        &mut page.app,
        &[
            LiveFrame::CaptureStarted { pid: 100, start_ns: 1_000_000_000 },
            LiveFrame::EventBatch { events: vec![scope(100, 101, 1_000_000_000, 4_000_000_000, 7)] },
            LiveFrame::CaptureFinished,
        ],
    );
    page.frames(2);
    assert!(page.app.self_tl.follow);
    page.app.story.load_demo();
    page.frames(4);
    assert!(page.app.self_tl.follow, "the story's camera was written into the Self pane's window");
    assert!(!page.app.follow, "and the capture's timeline is the one a story poses");
}

/// `n` functions as `/api/functions` lists them for a large binary.
fn function_list(n: usize) -> Vec<FunctionHit> {
    (0..n)
        .map(|i| FunctionHit {
            function_id: i as u64 + 1,
            name: format!("engine::subsystem_{:03}::Component::update_stage_{i:06}", i % 311),
            module: format!("libengine_{}.so", i % 17),
            size: (i as u64 * 37) % 4096,
            safety: String::new(),
            safety_reason: String::new(),
        })
        .collect()
}

/// A connected page showing the Functions tab over `n` listed functions.
fn functions_page(n: usize) -> Page {
    let mut page = Page::with(|app| {
        app.apply_status(service_status(false));
        app.selected_pid = Some(100);
        app.loaded_symbol_pid = Some(100);
        app.symbols.status = "ready".into();
        app.functions_pid = Some(100);
        app.set_functions(function_list(n), n);
        app.open_right_tab(ReportTab::Functions);
    });
    page.frames(3);
    assert!(page.texts.iter().any(|t| t.contains(&format!("{n} functions"))), "the list is drawn: {:?}", page.texts);
    page
}

fn ms_per_frame(page: &mut Page, frames: usize) -> f64 {
    let start = std::time::Instant::now();
    page.frames(frames);
    start.elapsed().as_secs_f64() * 1000.0 / frames as f64
}

/// Not a check: prints what a frame costs with each report tab's worst
/// case on screen. `cargo test --release -- --ignored --nocapture report_tab_frame_times`.
#[test]
#[ignore]
fn report_tab_frame_times() {
    let mut page = functions_page(200_000);
    println!("functions 200k, no filter:      {:8.2} ms/frame", ms_per_frame(&mut page, 20));
    page.app.report_filter = "stage_0001".into();
    page.frames(2);
    println!("functions 200k, filter:         {:8.2} ms/frame", ms_per_frame(&mut page, 20));
    page.app.report_filter.clear();
    page.app.functions_sort = (2, true);
    page.frames(2);
    println!("functions 200k, sorted by size: {:8.2} ms/frame", ms_per_frame(&mut page, 20));
    let mut idle = Page::with(|app| app.apply_status(service_status(false)));
    idle.frames(3);
    println!("no report panel:                {:8.2} ms/frame", ms_per_frame(&mut idle, 20));

    // Flat: a report of 20,000 functions.
    let mut flat = Page::with(|app| {
        app.apply_status(service_status(false));
        app.sampling = Some(crate::net::SamplingReport {
            samples: 1_000_000,
            rows: (0..20_000u64)
                .map(|i| crate::net::SamplingRow {
                    name: format!("engine::subsystem::Component::update_stage_{i:06}"),
                    module: format!("libengine_{}.so", i % 17),
                    self_count: 20_000 - i,
                    inclusive_count: 40_000 - i,
                    self_percent: 0.1,
                    inclusive_percent: 0.2,
                    function_id: i + 1,
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        });
        app.open_right_tab(ReportTab::Flat);
    });
    flat.frames(3);
    println!("flat 20k rows:                  {:8.2} ms/frame", ms_per_frame(&mut flat, 20));

    // Top-down: 200 threads of 250-deep stacks, 50,000 nodes, roots open.
    fn chain(depth: usize, tag: usize) -> crate::net::TreeNodeJson {
        let mut node = crate::net::TreeNodeJson { name: format!("leaf_{tag}"), inclusive: 1, ..Default::default() };
        for d in 0..depth {
            node = crate::net::TreeNodeJson {
                name: format!("frame_{tag}_{d}"),
                module: "libengine.so".into(),
                inclusive: 1,
                children: vec![node],
                ..Default::default()
            };
        }
        node
    }
    let mut tree = Page::with(|app| {
        app.apply_status(service_status(false));
        app.tree = Some(Arc::new(crate::net::SamplingTree {
            mode: "top_down".into(),
            samples: 200,
            roots: (0..200).map(|t| chain(250, t)).collect(),
            ..Default::default()
        }));
        app.open_right_tab(ReportTab::TopDown);
    });
    tree.frames(3);
    println!("top-down 50k nodes, collapsed:  {:8.2} ms/frame", ms_per_frame(&mut tree, 20));

    // Live: 20,000 distinct scope names.
    let mut live = Page::with(|app| {
        app.apply_status(service_status(false));
        let events: Vec<LiveEvent> = (0..20_000u32).map(|i| scope(100, 101, 1_000 + i as u64 * 10, 5, 1_000 + i)).collect();
        let mut frames = vec![hello(), LiveFrame::CaptureStarted { pid: 100, start_ns: 1_000 }];
        frames.extend((0..20_000u32).map(|i| LiveFrame::InternedString { id: 1_000 + i, text: format!("scope_{i:05}") }));
        frames.push(LiveFrame::EventBatch { events });
        feed(app, &frames);
        app.open_right_tab(ReportTab::Live);
    });
    live.frames(3);
    println!("live 20k names:                 {:8.2} ms/frame", ms_per_frame(&mut live, 20));
}

/// The ids of the rows the Functions tab offers to copy, in view order.
fn copy_ids(page: &Page) -> Vec<u64> {
    page.app.report_view.rows.iter().map(|r| r.id).collect()
}

#[test]
fn the_functions_tab_follows_its_filter_sort_list_and_hooks() {
    let mut page = functions_page(40);
    assert_eq!(copy_ids(&page), (1..=40).collect::<Vec<u64>>(), "the list arrives alphabetical and is shown so");
    assert_eq!(page.app.report_view.rows[0].cols.len(), 3);

    // A filter narrows the rows, and clearing it brings them back.
    page.app.report_filter = "stage_00003".into();
    page.frames(2);
    assert_eq!(copy_ids(&page), (31..=40).collect::<Vec<u64>>());
    page.app.report_filter.clear();
    page.frames(2);
    assert_eq!(copy_ids(&page).len(), 40);

    // A sort on another column reorders them.
    page.app.functions_sort = (2, true);
    page.frames(2);
    let sizes: Vec<u64> = copy_ids(&page).iter().map(|id| ((id - 1) * 37) % 4096).collect();
    assert!(sizes.windows(2).all(|w| w[0] >= w[1]), "largest first: {sizes:?}");

    // Sorted by the hooked column, a newly hooked function moves.
    page.app.functions_sort = (0, true);
    page.frames(2);
    let before = copy_ids(&page);
    let hook = page.app.functions[20].clone();
    page.app.selected_hooks.push(hook);
    page.frames(2);
    assert_eq!(copy_ids(&page)[0], 21, "the hooked function leads");
    assert_ne!(copy_ids(&page), before);

    // More functions from the service's search join the list.
    page.app.functions_sort = (1, false);
    let mut more = function_list(45);
    more.drain(..40);
    page.app.add_functions(more);
    page.frames(2);
    assert_eq!(copy_ids(&page).len(), 45);

    // Another tab's rows replace the copy view, and coming back restores it.
    page.app.sampling = Some(crate::net::SamplingReport {
        samples: 1,
        rows: vec![crate::net::SamplingRow {
            name: "hot".into(),
            module: "m".into(),
            self_count: 1,
            inclusive_count: 1,
            self_percent: 100.0,
            inclusive_percent: 100.0,
            function_id: 777,
            ..Default::default()
        }],
        ..Default::default()
    });
    page.app.report_tab = ReportTab::Flat;
    page.frames(2);
    assert_eq!(copy_ids(&page), vec![777]);
    page.app.report_tab = ReportTab::Functions;
    page.frames(2);
    assert_eq!(copy_ids(&page).len(), 45);

    // A new list for the process replaces the old one.
    page.app.set_functions(function_list(7), 7);
    page.frames(2);
    assert_eq!(copy_ids(&page).len(), 7);
}

/// A top-down tree: two threads, `main` over `work` over a leaf each.
fn small_tree() -> crate::net::SamplingTree {
    let node = |name: &str, id: u64, inclusive: u64, children: Vec<crate::net::TreeNodeJson>| crate::net::TreeNodeJson {
        kind: if id == 0 { "thread".into() } else { "function".into() },
        name: name.into(),
        module: "app".into(),
        function_id: id,
        inclusive,
        exclusive: if children.is_empty() { inclusive } else { 0 },
        inclusive_percent: inclusive as f64,
        of_parent_percent: 100.0,
        children,
        ..Default::default()
    };
    crate::net::SamplingTree {
        mode: "top_down".into(),
        samples: 100,
        roots: vec![
            node("Thread 1", 0, 60, vec![node("main", 1, 60, vec![node("work", 2, 60, vec![node("leaf_a", 3, 60, vec![])])])]),
            node("Thread 2", 0, 40, vec![node("main", 1, 40, vec![node("idle", 4, 40, vec![])])]),
        ],
        ..Default::default()
    }
}

/// The names of the rows the tree tab offers to copy, indentation included.
fn tree_rows(page: &Page) -> Vec<String> {
    page.app.report_view.rows.iter().map(|r| r.cols[3].clone()).collect()
}

#[test]
fn the_tree_tab_walks_what_is_expanded_in_sorted_order() {
    let mut page = Page::with(|app| {
        app.apply_status(service_status(false));
        app.apply_service_reports(None, Some(small_tree()));
        app.open_right_tab(ReportTab::TopDown);
    });
    page.frames(2);
    // The tree arrives open along every path (the threshold is 0).
    assert_eq!(
        tree_rows(&page),
        ["Thread 1", "  main", "    work", "      leaf_a", "Thread 2", "  main", "    idle"]
    );
    // Folding a node hides what is under it and nothing else.
    page.app.tree_expanded.remove("0/0");
    page.frames(2);
    assert_eq!(tree_rows(&page), ["Thread 1", "  main", "Thread 2", "  main", "    idle"]);
    // A filter draws the paths to the matches, open.
    page.app.report_filter = "leaf".into();
    page.frames(2);
    assert_eq!(tree_rows(&page), ["Thread 1", "  main", "    work", "      leaf_a"]);
    // Ascending by inclusive puts the lighter thread first.
    page.app.report_filter.clear();
    page.app.tree_sort = (1, false);
    page.frames(2);
    assert_eq!(tree_rows(&page)[0], "Thread 2");
}

#[test]
fn a_tree_node_folds_on_its_triangle_or_a_ctrl_click_and_not_on_a_click_on_its_name() {
    let mut page = Page::with(|app| {
        app.apply_status(service_status(false));
        app.apply_service_reports(None, Some(small_tree()));
        app.open_right_tab(ReportTab::TopDown);
    });
    page.frames(2);
    let open = ["Thread 1", "  main", "    work", "      leaf_a", "Thread 2", "  main", "    idle"];
    let folded = ["Thread 1", "  main", "    work", "Thread 2", "  main", "    idle"];
    assert_eq!(tree_rows(&page), open);
    let name = |page: &Page| page.rect_of("tree:work").expect("the node's name is in the readout").center();
    let triangle = |page: &Page| page.rect_of("chevron:work").expect("and so is its triangle").center();

    // A click on the name is not a click on the tree.
    let at = name(&page);
    page.click(at);
    assert_eq!(tree_rows(&page), open, "a click on a name folded its node");

    // The triangle folds the node, and opens it again.
    let at = triangle(&page);
    page.click(at);
    assert_eq!(tree_rows(&page), folded);
    let at = name(&page);
    page.click(at);
    assert_eq!(tree_rows(&page), folded, "a click on a name opened its node");
    let at = triangle(&page);
    page.click(at);
    assert_eq!(tree_rows(&page), open);

    // So does the name with Ctrl held.
    let ctrl_click = |page: &mut Page| {
        let at = name(page);
        page.frame_with(vec![Event::PointerMoved(at)], Modifiers::CTRL);
        page.frame_with(vec![pointer_button(at, true)], Modifiers::CTRL);
        page.frame_with(vec![pointer_button(at, false)], Modifiers::CTRL);
        page.frame(Vec::new());
    };
    ctrl_click(&mut page);
    assert_eq!(tree_rows(&page), folded);
    ctrl_click(&mut page);
    assert_eq!(tree_rows(&page), open);

    // A leaf has no triangle to click.
    assert!(page.rect_of("chevron:leaf_a").is_none());
}

/// A connected page with the Inspector tab open and the service's ring
/// size in its box.
fn inspector_page() -> Page {
    let mut page = Page::with(|app| {
        app.apply_status(service_status(false));
        app.open_right_tab(ReportTab::Inspector);
    });
    page.frames(3);
    assert_eq!(page.app.ring_mb, "67.108864");
    page
}

#[test]
fn a_ring_size_being_typed_survives_the_status_polls() {
    let mut page = inspector_page();
    let ring_box = page.text_rect("67.108864").expect("the Inspector shows the ring size in its box");
    page.click(ring_box.center());
    page.type_text("0");
    assert_eq!(page.app.ring_mb.len(), 10, "the click put the caret in the box: {:?}", page.app.ring_mb);
    let typed = page.app.ring_mb.clone();
    // The service answers four times a second, and pushes its stats over
    // the socket besides.
    for _ in 0..8 {
        page.app.apply_status(service_status(false));
        page.app.apply_frame(status_frame(false, false));
        page.frames(15);
    }
    assert_eq!(page.app.ring_mb, typed, "a status answer put the service's value back over what was typed");
}

#[test]
fn a_spill_path_being_typed_survives_the_status_polls() {
    let mut page = inspector_page();
    let hint = page.text_rect("/tmp/perfr-spill").expect("the empty spill path box shows its hint");
    page.click(hint.center());
    page.type_text("/data/spill");
    assert_eq!(page.app.spill_path, "/data/spill");
    page.app.apply_status(StatusJson { spill_path: Some("/var/old".into()), ..service_status(false) });
    page.frames(2);
    assert_eq!(page.app.spill_path, "/data/spill");
}

#[test]
fn the_ring_and_spill_boxes_follow_the_service_until_they_are_edited_and_again_after_apply() {
    let mut page = inspector_page();
    // Untouched, the boxes show what the service reports.
    page.app.apply_status(StatusJson { ring_bytes: 1 << 20, spill_path: Some("/var/spill".into()), ..service_status(false) });
    page.frames(2);
    assert_eq!((page.app.ring_mb.as_str(), page.app.spill_path.as_str()), ("1.048576", "/var/spill"));

    let ring_box = page.text_rect("1.048576").expect("the ring size");
    page.click(ring_box.center());
    page.type_text("0");
    let typed = page.app.ring_mb.clone();
    page.app.apply_status(StatusJson { ring_bytes: 1 << 20, ..service_status(false) });
    page.frames(2);
    assert_eq!(page.app.ring_mb, typed);

    // Apply sends it; from then on the box shows what the service made of it.
    let apply = page.rect_of("Apply").expect("the Inspector has Apply");
    page.click(apply.center());
    page.app.apply_status(StatusJson { ring_bytes: 1 << 24, ..service_status(false) });
    page.frames(2);
    assert_eq!(page.app.ring_mb, "16.777216");
}

/// A connected page showing a finished capture of one process, three threads.
fn three_thread_page() -> Page {
    three_thread_page_with(Vec::new())
}

/// The same, with `more` events in the capture besides a scope a thread.
fn three_thread_page_with(more: Vec<LiveEvent>) -> Page {
    let mut events: Vec<LiveEvent> =
        (0..3).map(|t| scope(100, 101 + t, 2_000_000 + t as u64 * 1_000, 5_000_000, 7)).collect();
    events.extend(more);
    let mut page = Page::with(|app| {
        app.apply_status(service_status(false));
        draw_as_with_a_gpu(app);
        feed(
            app,
            &[
                hello(),
                LiveFrame::CaptureStarted { pid: 100, start_ns: 1_000_000 },
                LiveFrame::EventBatch { events },
                LiveFrame::CaptureFinished,
            ],
        );
    });
    page.frames(4);
    page
}

/// Every rectangle a frame filled, with its colour, in the order painted.
fn filled_rects(out: &egui::FullOutput) -> Vec<(Rect, Color32)> {
    fn walk(shape: &Shape, into: &mut Vec<(Rect, Color32)>) {
        match shape {
            Shape::Vec(shapes) => shapes.iter().for_each(|s| walk(s, into)),
            Shape::Rect(r) => into.push((r.rect, r.fill)),
            _ => {}
        }
    }
    let mut into = Vec::new();
    for clipped in &out.shapes {
        walk(&clipped.shape, &mut into);
    }
    into
}

impl Page {
    /// Presses on `from` and drags to `to` in a few steps, button still down.
    fn drag(&mut self, from: Pos2, to: Pos2) {
        self.press(from);
        for step in 1..=6 {
            let at = from + (to - from) * (step as f32 / 6.0);
            self.frame(vec![Event::PointerMoved(at)]);
        }
    }
}

#[test]
fn process_name_leaves_room_for_restoring_hidden_threads() {
    let mut page = three_thread_page();
    page.app.processes.push(ProcessJson {
        pid: 100,
        name: "A process name that is far too long to fit in the header".into(),
        cpu: 0.0,
        path: String::new(),
    });
    for width in [300.0, 220.0, 140.0] {
        page.app.header_w = width;
        page.app.tracks.toggle_hidden(crate::tracks::ThreadId { pid: 100, tid: 102 });
        page.app.relayout_tracks();
        page.frames(2);
        let row = page.rect_of("row:process:100").expect("process header");
        let label = page.text_rects.iter().zip(&page.texts)
            .find(|(r, text)| row.contains(r.center()) && text.starts_with("A p"))
            .map(|(r, _)| *r).expect("process label");
        let restore = page.text_rect("1 hidden").expect("restore control");
        assert!(label.right() <= row.right() - 74.0, "process label enters the control's space");
        assert!(label.right() < restore.left());
        page.click(restore.center());
        page.frames(2);
        assert_eq!(page.app.tracks.hidden_count(), 0);
        assert!(page.rect_of("row:thread:100:102").is_some());
    }
}

#[test]
fn thread_header_stacks_name_and_id_and_keeps_hide_clear() {
    let mut page = three_thread_page();
    page.app.thread_names.insert((100, 102), "Render worker".into());
    page.frames(2);
    let name = page.text_rect("Render worker").expect("thread name");
    let id = page.text_rect("102").expect("thread id");
    assert!(name.bottom() <= id.top(), "name and ID should occupy separate lines");
    assert!((name.left() - id.left()).abs() <= 1.0);
    assert!(!page.texts.iter().any(|s| s.starts_with("thread  102")));

    for width in [220.0, 120.0] {
        page.app.header_w = width;
        page.app.thread_names.insert((100, 102), "A very long rendering worker name that cannot fit".into());
        page.frames(2);
        let row = page.rect_of("row:thread:100:102").unwrap();
        let hide = Pos2::new(row.right() - 12.0, row.top() + THREAD_H * page.app.tracks.scale * 0.5);
        let label = page.texts.iter().position(|s| s.starts_with("A very")).expect("truncated name");
        assert!(page.text_rects[label].right() <= hide.x - 7.0, "text overlaps the hide button");
        page.click(hide);
        page.frames(2);
        assert_eq!(page.app.tracks.hidden_count(), 1);
        let all = page.text_rect("all").expect("restore hidden threads");
        page.click(all.center());
        page.frames(2);
        assert_eq!(page.app.tracks.hidden_count(), 0);
        assert!(page.rect_of("row:thread:100:102").is_some());
    }
}

#[test]
fn a_track_dropped_outside_the_lanes_is_dropped() {
    let mut page = three_thread_page();
    let header = page.rect_of("row:thread:100:102").expect("the thread's header");
    let grab = Pos2::new(header.left() + 60.0, header.center().y);
    // Up into the toolbar, a row height and more above the lanes.
    let toolbar = Pos2::new(grab.x, 6.0);
    page.drag(grab, toolbar);
    assert!(page.app.tracks.dragging(), "the header is lifted");
    page.release(toolbar);
    page.frames(2);
    assert!(!page.app.tracks.any_dragging(), "the button is up and the row still follows the pointer");
    assert!(!page.app.wants_live_repaint());
}

#[test]
fn a_track_dropped_on_the_rail_still_lands_where_it_was_dropped() {
    let mut page = three_thread_page();
    let order = |page: &Page| -> Vec<u32> { page.app.tracks.thread_order().iter().map(|t| t.tid).collect() };
    let before = order(&page);
    assert_eq!(before.len(), 3);
    let first = page.rect_of(&format!("row:thread:100:{}", before[0])).expect("first header");
    let last = page.rect_of(&format!("row:thread:100:{}", before[2])).expect("last header");
    let grab = Pos2::new(first.left() + 60.0, first.center().y);
    let below = Pos2::new(grab.x, last.bottom() + 4.0);
    page.drag(grab, below);
    page.release(below);
    page.frames(2);
    assert!(!page.app.tracks.any_dragging());
    assert_eq!(order(&page), vec![before[1], before[2], before[0]], "dragged from the top to under the last");
}

#[test]
fn a_track_drag_ends_on_release_without_a_gpu_too() {
    let mut page = three_thread_page();
    // The lifted row is drawn by the GPU branch of the frame only.
    page.app.has_gpu = false;
    page.frames(2);
    let first = page.rect_of("row:thread:100:101").or(page.rect_of("row:thread:100:102")).expect("a header");
    let grab = Pos2::new(first.left() + 60.0, first.center().y);
    let to = grab + Vec2::new(0.0, 30.0);
    page.drag(grab, to);
    assert!(page.app.tracks.dragging());
    page.release(to);
    page.frames(2);
    assert!(!page.app.tracks.any_dragging());
}

#[test]
fn a_lifted_track_keeps_its_frame_bands_and_its_sample_bar() {
    // What was painted is told apart by colour, and the colours are the
    // scheme's.
    let _scheme = crate::theme::scheme_lock();
    // Six frames of a millisecond, marked by the first thread, and a sample
    // of the thread that will be moved.
    let frames = (0..6u64).map(|n| LiveEvent {
        kind: kind::FRAME,
        extra: n as u8,
        ..scope(100, 101, 2_000_000 + n * 1_000_000, 1_000_000, 0)
    });
    let mut page = three_thread_page_with(frames.chain([sample(100, 102, 3_000_000)]).collect());
    // Zoomed to the frames: bands too thin to tell apart are not drawn.
    (page.app.t0, page.app.t1) = (2_000_000.0, 8_000_000.0);
    let band = Color32::from_black_alpha(46);
    let bar = page.app.sample_bar_color();
    // What of `fill` a frame painted inside `within`, from `rects[from..]`.
    let painted = |rects: &[(Rect, Color32)], from: usize, fill: Color32, within: Rect| -> usize {
        let inside = |r: &Rect| r.top() >= within.top() - 0.5 && r.bottom() <= within.bottom() + 0.5;
        rects[from..].iter().filter(|(r, f)| *f == fill && inside(r)).count()
    };

    let out = page.frame(Vec::new());
    let row = page.rect_of("row:thread:100:102").expect("the thread's header");
    let at_rest = filled_rects(&out);
    // At rest a band runs down every track of the process in one piece.
    let bands = at_rest
        .iter()
        .filter(|(r, fill)| *fill == band && r.top() <= row.top() + 0.5 && r.bottom() >= row.bottom() - 0.5)
        .count();
    assert!(bands > 0, "the capture marks frames, and every other one is darker");
    assert_eq!(painted(&at_rest, 0, bar, row), 1, "the thread has a sample bar");

    let grab = Pos2::new(row.left() + 60.0, row.center().y);
    let to = grab + Vec2::new(0.0, 30.0);
    page.drag(grab, to);
    let out = page.frame(vec![Event::PointerMoved(to)]);
    assert!(page.app.tracks.dragging(), "the track is lifted");
    let lifted = page.rect_of("row:thread:100:102").expect("the lifted track");
    assert!((lifted.top() - row.top() - 30.0).abs() < 1.0, "it follows the pointer");

    // The lifted track's ground is painted over everything at rest. What
    // matters is what is painted on that ground afterwards.
    let rects = filled_rects(&out);
    let ground = row_process_wash(RowId::Thread(crate::tracks::ThreadId { pid: 100, tid: 102 }), true);
    let over = rects
        .iter()
        .rposition(|(r, fill)| *fill == ground && (r.top() - (lifted.top() + LIFT_NUDGE.y)).abs() < 0.5)
        .expect("the lifted track's ground");
    let ground = rects[over].0;
    assert_eq!(painted(&rects, over + 1, band, ground), bands, "the lifted track lost its frame bands");
    assert_eq!(painted(&rects, over + 1, bar, lifted), 1, "the lifted track lost its sample bar");
    // And each is painted once: not also under the ground, where it is lost.
    assert_eq!(painted(&rects, 0, bar, lifted), 1);
}

/// Every shape a frame painted, in the order painted.
fn shapes_in_order(out: &egui::FullOutput) -> Vec<&Shape> {
    fn walk<'a>(shape: &'a Shape, into: &mut Vec<&'a Shape>) {
        match shape {
            Shape::Vec(shapes) => shapes.iter().for_each(|s| walk(s, into)),
            other => into.push(other),
        }
    }
    let mut into = Vec::new();
    for clipped in &out.shapes {
        walk(&clipped.shape, &mut into);
    }
    into
}

#[test]
fn a_lifted_track_is_painted_over_what_the_tracks_at_rest_draw() {
    // The grounds are told apart by colour, and the colours are the scheme's.
    let _scheme = crate::theme::scheme_lock();
    let log = |tid: u32, at: u64| LiveEvent { kind: kind::LOG, extra: 2, ..scope(100, tid, at, 0, 0) };
    // A graph of the first thread, which lies between it and the second,
    // and a log line each for the second thread and the third.
    let mut page = three_thread_page_with(vec![
        LiveEvent::from_value(2_500_000, 100, 101, 9, 1.0),
        LiveEvent::from_value(4_000_000, 100, 101, 9, 3.0),
        log(102, 3_000_000),
        log(103, 3_500_000),
    ]);
    (page.app.t0, page.app.t1) = (2_000_000.0, 8_000_000.0);
    page.frames(2);
    // A graph's lane is told from its thread's other graphs by its name.
    let graph_key = LaneKey { pid: 100, tid: 101, kind: kind::VALUE, depth: 9, extra: 0 };
    let graph_row = format!("row:lane:100:101:{}", kind::VALUE);
    let thread = crate::tracks::ThreadId { pid: 100, tid: 102 };

    // Where in the frame's shapes a graph's curve is, and a log tick whose
    // top is inside `rows`.
    let curves = |shapes: &[&Shape]| -> Vec<usize> {
        let curve = |s: &&Shape| matches!(s, Shape::Path(p) if p.stroke.width == VALUE_STROKE_PX);
        shapes.iter().enumerate().filter(|(_, s)| curve(s)).map(|(i, _)| i).collect()
    };
    let ticks = |shapes: &[&Shape], rows: Rect| -> Vec<usize> {
        let tick = |s: &&Shape| match s {
            Shape::LineSegment { points, stroke } => {
                stroke.width == 1.5 && points[0].x == points[1].x && points[0].y >= rows.top() && points[0].y < rows.bottom()
            }
            _ => false,
        };
        shapes.iter().enumerate().filter(|(_, s)| tick(s)).map(|(i, _)| i).collect()
    };
    // The last ground of colour `fill` painted with its top at `top`.
    let ground_at = |shapes: &[&Shape], fill: Color32, top: f32| -> Option<usize> {
        shapes.iter().rposition(|s| matches!(s, Shape::Rect(r) if r.fill == fill && (r.rect.top() - top).abs() < 0.5))
    };

    let out = page.frame(Vec::new());
    let shapes = shapes_in_order(&out);
    let graph = page.rect_of(&graph_row).expect("the graph's row");
    let row = page.rect_of("row:thread:100:102").expect("the second thread's header");
    let third = page.rect_of("row:thread:100:103").expect("the third thread's header");
    assert_eq!(curves(&shapes).len(), 1, "one graph, one curve");
    assert_eq!(ticks(&shapes, row).len(), 1, "the second thread's log line");
    assert_eq!(ticks(&shapes, third).len(), 1, "the third thread's log line");
    assert!((graph.bottom() - row.top()).abs() < 1.0, "the graph lies right above the second thread");

    // The second thread, moved up over the graph.
    let grab = Pos2::new(row.left() + 60.0, row.top() + 8.0);
    let to = grab - Vec2::new(0.0, 12.0);
    page.drag(grab, to);
    let out = page.frame(vec![Event::PointerMoved(to)]);
    assert!(page.app.tracks.is_dragging_thread(thread), "the thread is lifted");
    let shapes = shapes_in_order(&out);
    let lifted = page.rect_of("row:thread:100:102").expect("the lifted track");
    let graph = page.rect_of(&graph_row).expect("the graph's row");
    let third = page.rect_of("row:thread:100:103").expect("the third thread's header");
    assert!(lifted.top() < graph.bottom() - 4.0 && lifted.bottom() > graph.bottom(), "it is over the graph");
    let ground = ground_at(&shapes, row_process_wash(RowId::Thread(thread), true), lifted.top() + LIFT_NUDGE.y)
        .expect("the lifted track's ground");
    let curve = curves(&shapes);
    assert_eq!(curve.len(), 1);
    assert!(curve[0] < ground, "the graph at rest is painted over the track being moved");
    let below = ticks(&shapes, third);
    assert_eq!(below.len(), 1);
    assert!(below[0] < ground, "a log tick at rest is painted over the track being moved");
    let own = ticks(&shapes, lifted);
    assert_eq!(own.len(), 1, "the lifted thread lost its log tick");
    assert!(own[0] > ground, "the lifted thread's log tick is under its ground");
    page.release(to);
    page.frames(2);
    assert!(!page.app.tracks.any_dragging());

    // And a graph that is moved has its curve on its own ground.
    let out = page.frame(Vec::new());
    assert_eq!(curves(&shapes_in_order(&out)).len(), 1);
    let graph = page.rect_of(&graph_row).expect("the graph's row");
    let grab = Pos2::new(graph.left() + 60.0, graph.center().y);
    let to = grab + Vec2::new(0.0, 12.0);
    page.drag(grab, to);
    let out = page.frame(vec![Event::PointerMoved(to)]);
    assert!(page.app.tracks.is_dragging(crate::tracks::TrackKey::Value(graph_key)), "the graph is lifted");
    let shapes = shapes_in_order(&out);
    let lifted = page.rect_of(&graph_row).expect("the lifted graph");
    let ground = ground_at(&shapes, row_process_wash(RowId::Lane(graph_key), true), lifted.top() + LIFT_NUDGE.y)
        .expect("the lifted graph's ground");
    let curve = curves(&shapes);
    assert_eq!(curve.len(), 1, "the lifted graph is drawn once");
    assert!(curve[0] > ground, "the lifted graph's curve is under its ground");
}

#[test]
fn a_selection_on_a_sample_bar_at_rest_is_painted_under_a_lifted_track() {
    let _scheme = crate::theme::scheme_lock();
    let mut page = three_thread_page_with(vec![sample(100, 101, 3_000_000), sample(100, 102, 3_000_000)]);
    (page.app.t0, page.app.t1) = (2_000_000.0, 8_000_000.0);
    // Samples selected on the bar of the first thread and of the second,
    // and a span of time selected for every thread.
    let selected = |sample_tid: Option<u32>| TimeMeasure { start_ns: 3_000_000, stop_ns: 5_000_000, label_y: 0.0, sample_tid, from_rect: false };
    page.app.sample_sels = vec![selected(Some(101)), selected(Some(102)), selected(None)];
    page.frames(2);
    let row = page.rect_of("row:thread:100:102").expect("the second thread's header");
    let grab = Pos2::new(row.left() + 60.0, row.top() + 8.0);
    let to = grab - Vec2::new(0.0, 12.0);
    page.drag(grab, to);
    let out = page.frame(vec![Event::PointerMoved(to)]);
    let thread = crate::tracks::ThreadId { pid: 100, tid: 102 };
    assert!(page.app.tracks.is_dragging_thread(thread), "the thread is lifted");

    let rects = filled_rects(&out);
    let lifted = page.rect_of("row:thread:100:102").expect("the lifted track");
    let wash = row_process_wash(RowId::Thread(thread), true);
    let ground = rects
        .iter()
        .rposition(|(r, fill)| *fill == wash && (r.top() - (lifted.top() + LIFT_NUDGE.y)).abs() < 0.5)
        .expect("the lifted track's ground");
    // Where the selection on the bar `label` names was painted.
    let on_bar = |label: &str| -> Vec<usize> {
        let bar = page.rect_of(label).expect("the thread's sample bar");
        let on = |r: &Rect| (r.top() - bar.top()).abs() < 0.5 && (r.bottom() - bar.bottom()).abs() < 0.5;
        rects.iter().enumerate().filter(|(_, (r, fill))| *fill == MEASURE_FILL && on(r)).map(|(i, _)| i).collect()
    };
    let at_rest = on_bar("sample_bar:100:101");
    assert_eq!(at_rest.len(), 1, "the selection on a bar at rest is painted once");
    assert!(at_rest[0] < ground, "it is painted over the track being moved");
    let own = on_bar("sample_bar:100:102");
    assert_eq!(own.len(), 1, "the lifted thread lost the selection on its bar");
    assert!(own[0] > ground, "the lifted thread's selection is under its ground");
    // The span of time crosses every track, the lifted one too.
    let every: Vec<usize> = rects
        .iter()
        .enumerate()
        .filter(|(_, (r, fill))| *fill == MEASURE_FILL && r.height() > lifted.height())
        .map(|(i, _)| i)
        .collect();
    assert_eq!(every.len(), 1, "the selection of every thread is painted once");
    assert!(every[0] > ground);
}

/// The three-thread page with a thread selected and a scope search on.
fn page_with_a_selection_and_a_search() -> Page {
    let mut page = three_thread_page();
    page.app.selected_thread = Some((100, 102));
    page.app.search = "work".into();
    page.frames(2);
    page
}

#[test]
fn escape_in_the_tracks_filter_clears_that_filter_and_nothing_else() {
    let mut page = page_with_a_selection_and_a_search();
    let filter = page.rect_of("filter:tracks").expect("the tracks box");
    page.click(filter.center());
    page.type_text("zz");
    assert_eq!(page.app.track_filter, "zz");
    page.key(Key::Escape);
    assert_eq!(page.app.track_filter, "", "Escape clears the box it was typed in");
    assert_eq!(page.app.selected_thread, Some((100, 102)), "and it took the selection with it");
    assert_eq!(page.app.search, "work", "and the scope search");
}

#[test]
fn escape_in_the_scope_search_clears_the_search_and_keeps_the_selection() {
    let mut page = three_thread_page();
    page.app.selected_thread = Some((100, 102));
    page.frames(2);
    let search = page.text_rect("Find scopes").expect("the empty search box shows its hint");
    page.click(search.center());
    page.type_text("work");
    assert_eq!(page.app.search, "work");
    page.key(Key::Escape);
    assert_eq!(page.app.search, "");
    assert_eq!(page.app.selected_thread, Some((100, 102)));
}

#[test]
fn escape_over_the_timeline_still_clears_the_search_and_the_selection() {
    let mut page = page_with_a_selection_and_a_search();
    page.key(Key::Escape);
    assert_eq!(page.app.search, "");
    assert_eq!(page.app.selected_thread, None);
    // And again after a text box was used and left.
    page.app.selected_thread = Some((100, 102));
    let filter = page.rect_of("filter:tracks").expect("the tracks box");
    page.click(filter.center());
    page.key(Key::Escape);
    assert_eq!(page.app.selected_thread, Some((100, 102)));
    page.key(Key::Escape);
    assert_eq!(page.app.selected_thread, None, "the second Escape is the timeline's");
}

#[test]
fn a_browser_shortcut_on_a_navigation_key_does_not_move_the_view() {
    let mut page = three_thread_page();
    let view = (page.app.t0, page.app.t1);
    for key in [Key::S, Key::W, Key::A, Key::D] {
        let held = Event::Key { key, physical_key: None, pressed: true, repeat: false, modifiers: Modifiers::CTRL };
        page.frame_with(vec![held], Modifiers::CTRL);
        page.frame_with(Vec::new(), Modifiers::CTRL);
        let up = Event::Key { key, physical_key: None, pressed: false, repeat: false, modifiers: Modifiers::CTRL };
        page.frame_with(vec![up], Modifiers::CTRL);
        assert_eq!((page.app.t0, page.app.t1), view, "Ctrl+{key:?} panned or zoomed");
    }
    // The bare key still does.
    page.frame(vec![key_event(Key::S, true)]);
    page.frames(3);
    page.frame(vec![key_event(Key::S, false)]);
    assert_ne!((page.app.t0, page.app.t1), view);
}

/// What the last timeline payload decided to upload: "Full", "Flags" or "Skip".
fn upload_mode_of(page: &Page) -> String {
    let draw: serde_json::Value = serde_json::from_str(&page.app.draw_readout).expect("the draw readout is JSON");
    draw["mode"].as_str().expect("a mode").to_string()
}

/// A finished capture of two scopes with different names, drawn as with a GPU.
fn two_name_page() -> Page {
    let mut page = Page::with(|app| {
        app.apply_status(service_status(false));
        draw_as_with_a_gpu(app);
        feed(
            app,
            &[
                hello(),
                LiveFrame::CaptureStarted { pid: 100, start_ns: 1_000_000 },
                LiveFrame::InternedString { id: 7, text: "alpha".into() },
                LiveFrame::InternedString { id: 8, text: "beta".into() },
                LiveFrame::EventBatch { events: vec![scope(100, 101, 2_000_000, 500_000_000, 7), scope(100, 101, 600_000_000, 500_000_000, 8)] },
                LiveFrame::CaptureFinished,
            ],
        );
    });
    page.frames(6);
    page
}

#[test]
fn a_search_for_another_name_with_as_many_matches_is_drawn() {
    let mut page = two_name_page();
    // A click on a Live row, a flame bar, "Highlight every instance".
    page.app.search = "alpha".into();
    page.frames(4);
    assert_eq!(page.app.search_ids.len(), 1);
    assert_eq!(upload_mode_of(&page), "Skip", "the frame is settled");
    page.app.search = "beta".into();
    page.frame(Vec::new());
    assert_eq!(page.app.search_ids.len(), 1, "one match again");
    assert_ne!(upload_mode_of(&page), "Skip", "the timeline keeps highlighting the previous search");
    page.frames(3);
    assert_eq!(upload_mode_of(&page), "Skip", "and settles again");
}

/// The arrows `paint_flow_arrows` draws for `flows` over `layout`: each
/// curve's four control points, in the order painted.
fn flow_curves(layout: &[(LaneKey, f32)], flows: &[FlowEdge]) -> Vec<[Pos2; 4]> {
    let ctx = egui::Context::default();
    let body = Rect::from_min_size(Pos2::new(200.0, 60.0), Vec2::new(1000.0, 600.0));
    let input = RawInput { screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 800.0))), ..Default::default() };
    let out = ctx.run(input, |ctx| {
        egui::CentralPanel::default().show(ctx, |ui| paint_flow_arrows(ui, body, 0.0, 1_000_000.0, layout, flows, 1.0));
    });
    fn curves(shape: &Shape, out: &mut Vec<[Pos2; 4]>) {
        match shape {
            Shape::Vec(shapes) => shapes.iter().for_each(|s| curves(s, out)),
            Shape::CubicBezier(curve) => out.push(curve.points),
            _ => {}
        }
    }
    let mut found = Vec::new();
    for clipped in &out.shapes {
        curves(&clipped.shape, &mut found);
    }
    found
}

fn lane(pid: u32, tid: u32, depth: u8) -> LaneKey {
    LaneKey { pid, tid, kind: kind::API_SCOPE, depth, extra: 0 }
}

fn flow(from: (u32, u32, u64), to: (u32, u32, u64)) -> FlowEdge {
    let end = |(pid, tid, start_ns): (u32, u32, u64)| perfr_live_chrome::FlowEnd { start_ns, pid, tid, name_id: 0 };
    FlowEdge { from: end(from), to: end(to) }
}

#[test]
fn flow_arrows_join_the_first_lane_of_each_thread_and_skip_what_is_off_screen() {
    // Thread 1 has two lanes (depths): an arrow goes to the first listed.
    let layout = [(lane(1, 1, 0), 10.0), (lane(1, 1, 1), 40.0), (lane(1, 2, 0), 90.0)];
    let flows = [
        flow((1, 1, 100_000), (1, 2, 300_000)),
        // Both ends right of the view: not drawn.
        flow((1, 1, 5_000_000), (1, 2, 6_000_000)),
        // A thread with no lane: not drawn.
        flow((1, 1, 100_000), (9, 9, 300_000)),
        flow((1, 2, 500_000), (1, 1, 900_000)),
    ];
    let curves = flow_curves(&layout, &flows);
    assert_eq!(curves.len(), 2);
    let h = lane_height(lane(1, 1, 0)) * 0.5;
    let y1 = 60.0 + 10.0 + h;
    let y2 = 60.0 + 90.0 + lane_height(lane(1, 2, 0)) * 0.5;
    assert_eq!(curves[0][0], Pos2::new(300.0, y1));
    assert_eq!(curves[0][3], Pos2::new(500.0, y2));
    assert_eq!(curves[1][0], Pos2::new(700.0, y2));
    assert_eq!(curves[1][3], Pos2::new(1100.0, y1));
}

/// Not a check: what a frame's flow arrows cost on a trace with many of
/// them in view. `cargo test --release -- --ignored --nocapture flow_arrow_times`.
#[test]
#[ignore]
fn flow_arrow_times() {
    let layout: Vec<(LaneKey, f32)> = (0..500u32).map(|t| (lane(1, t, 0), t as f32 * 20.0)).collect();
    let flows: Vec<FlowEdge> = (0..100_000u64)
        .map(|i| flow((1, (i % 500) as u32, i * 10), (1, ((i * 7 + 250) % 500) as u32, i * 10 + 500)))
        .collect();
    let start = std::time::Instant::now();
    let mut drawn = 0;
    for _ in 0..5 {
        drawn = flow_curves(&layout, &flows).len();
    }
    println!("100k flows over 500 lanes: {:8.2} ms/frame ({drawn} arrows)", start.elapsed().as_secs_f64() * 1000.0 / 5.0);
}

/// A finished capture of `threads` threads in one process, drawn as with a GPU.
fn many_thread_page(threads: u32) -> Page {
    let mut page = Page::with(|app| {
        app.apply_status(service_status(false));
        draw_as_with_a_gpu(app);
        let mut frames = vec![hello(), LiveFrame::CaptureStarted { pid: 100, start_ns: 1_000_000 }];
        frames.extend((0..threads).map(|t| LiveFrame::ThreadName { pid: 100, tid: 1_000 + t, name: format!("worker-{t}") }));
        frames.push(LiveFrame::EventBatch {
            events: (0..threads).map(|t| scope(100, 1_000 + t, 2_000_000 + t as u64, 5_000_000, 7)).collect(),
        });
        frames.push(LiveFrame::CaptureFinished);
        feed(app, &frames);
    });
    page.frames(6);
    page
}

/// Not a check: an idle frame of the timeline over a capture with many
/// threads. `cargo test --release -- --ignored --nocapture timeline_frame_times`.
#[test]
#[ignore]
fn timeline_frame_times() {
    let mut page = many_thread_page(5_000);
    println!("5,000 threads, idle frame:      {:8.3} ms/frame", ms_per_frame(&mut page, 200));
}

#[test]
fn the_ui_readout_is_the_json_it_always_was() {
    // What `take_ui_rects_json` wrote before it built the text in place:
    // Rust's debug form of the label, and whole-number geometry.
    let reference = |rects: &[(&str, Rect)]| {
        let items: Vec<String> = rects
            .iter()
            .map(|(label, r)| format!("[{:?},{:.0},{:.0},{:.0},{:.0}]", label, r.left(), r.top(), r.width(), r.height()))
            .collect();
        format!("[{}]", items.join(","))
    };
    let rects = [
        ("Record", Rect::from_min_size(Pos2::new(21.4, 7.5), Vec2::new(28.0, 22.0))),
        ("row:thread:100:101", Rect::from_min_size(Pos2::new(0.0, 85.6), Vec2::new(196.0, 21.0))),
        ("hook:ns::f(const char*, \"x\")", Rect::from_min_size(Pos2::new(-3.6, 1e6), Vec2::new(0.4, 0.5))),
        ("tree:a\\b\tc\nd", Rect::NOTHING),
        ("symbols-status:Waiting for symbols…", Rect::from_min_size(Pos2::new(700.0, 9.0), Vec2::new(151.5, 14.0))),
        ("", Rect::ZERO),
    ];
    let _ = take_ui_rects_json();
    assert_eq!(take_ui_rects_json(), "[]");
    for (label, rect) in rects {
        note_ui_rect(label, rect);
    }
    assert_eq!(take_ui_rects_json(), reference(&rects));
    assert_eq!(take_ui_rects_json(), "[]", "taking empties it");
    note_ui_rect("one", Rect::ZERO);
    assert_eq!(take_ui_rects_json(), r#"[["one",0,0,0,0]]"#);
}

#[test]
fn a_name_with_a_control_character_leaves_the_readouts_parseable() {
    // A function name with an escape sequence in it, as a mangled or
    // user-supplied scope name can have.
    let odd = "paint\u{1b}[31m\u{0}red\u{7f}";
    let mut tree = small_tree();
    tree.roots[0].children[0].name = odd.into();
    let mut page = Page::with(|app| {
        app.apply_status(service_status(false));
        app.apply_service_reports(None, Some(tree));
        app.open_right_tab(ReportTab::TopDown);
        app.report_filter = "\u{1b}".into();
    });
    page.frames(3);
    let rects: Vec<serde_json::Value> =
        serde_json::from_str(&page.app.ui_readout).expect("window.__perfr_ui is JSON whatever the names are");
    assert!(rects.iter().any(|r| r[0] == format!("tree:{odd}")), "the row is named as it is");
    let sel: serde_json::Value =
        serde_json::from_str(&page.app.sel_readout).expect("window.__perfr_sel is JSON whatever was typed");
    assert_eq!(sel["report_filter"], "\u{1b}");
}

/// An app with every piece of per-capture state set: a stream of process
/// 100 on screen and held for Share, names, a selection of every kind,
/// reports, a half-read frame.
fn app_with_everything_set() -> PerfrLiveApp {
    let mut app = connected_app();
    app.accept_stream(capture_stream(status_frame(false, false), vec![scope(100, 101, 5_000, 1_000, 7)]));
    app.tracks.ensure_catalogue(&app.index);
    let pick = ScopePick::from_event(scope(100, 101, 5_000, 1_000, 7));
    let measure = TimeMeasure { start_ns: 5_000, stop_ns: 5_500, label_y: 0.0, sample_tid: None, from_rect: false };
    app.selected = Some(pick);
    app.hover = Some(pick);
    app.selected_thread = Some((100, 101));
    app.scope_report = Some((7, "work".into()));
    app.scope_menu = Some((pick, Pos2::ZERO));
    app.sample_sels = vec![measure];
    app.measure = Some(measure);
    app.sampling = Some(service_report());
    app.tree = Some(Arc::new(small_tree()));
    app.sampling_ranges = vec![(5_000, 5_500, None)];
    app.rect_result = Some(RectResult::default());
    app.flame_zoom = vec![0];
    app.report_selection.insert(1);
    app.live_focus = Some(crate::live::LiveKey { pid: 100, name_id: 7, kind: kind::API_SCOPE });
    app.live_order = vec![crate::live::LiveKey { pid: 100, name_id: 7, kind: kind::API_SCOPE }];
    app.leftover = vec![1, 2, 3];
    app.core_util_key = Some((1, 2));
    app.capture_start_ns = 4_000;
    app.user_set_view = true;
    app.t0 = 5_000.0;
    app.t1 = 6_000.0;
    app.notice = Some("an earlier failure".into());
    app
}

/// Which of those are gone.
fn what_was_reset(app: &PerfrLiveApp) -> Vec<&'static str> {
    let old_events = app.index.lanes().any(|(k, _)| k.pid == 100);
    let checks: [(&'static str, bool); 27] = [
        ("index", !old_events),
        ("live_all", app.live_all.row(crate::live::LiveKey { pid: 100, name_id: 7, kind: kind::API_SCOPE }).is_none()),
        ("intern", app.intern.get(7) != Some("work")),
        ("thread_names", !app.thread_names.contains_key(&(100, 101))),
        ("trace_processes", !app.trace_processes.iter().any(|p| p.pid == 100)),
        ("tracks", app.tracks.catalogue_threads().is_empty()),
        ("selected", app.selected.is_none()),
        ("hover", app.hover.is_none()),
        ("selected_thread", app.selected_thread.is_none()),
        ("scope_report", app.scope_report.is_none()),
        ("scope_menu", app.scope_menu.is_none()),
        ("sample_sels", app.sample_sels.is_empty()),
        ("measure", app.measure.is_none()),
        ("sampling", app.sampling.as_ref().map(|r| r.samples) != Some(999)),
        ("tree", app.tree.as_ref().map(|t| t.samples) != Some(100)),
        ("sampling_ranges", app.sampling_ranges.is_empty()),
        ("rect_result", app.rect_result.is_none()),
        ("flame_zoom", app.flame_zoom.is_empty()),
        ("report_selection", app.report_selection.is_empty()),
        ("live_focus", app.live_focus.is_none()),
        ("live_order", app.live_order.is_empty()),
        ("held_stream", !app.held_stream.has_bytes() && !app.held_stream.is_local()),
        ("leftover", app.leftover.is_empty()),
        ("core_util_key", app.core_util_key.is_none()),
        ("capture_start_ns", app.capture_start_ns != 4_000),
        ("view", (app.t0, app.t1) != (5_000.0, 6_000.0)),
        ("notice", app.notice.is_none()),
    ];
    checks.into_iter().filter(|(_, reset)| *reset).map(|(name, _)| name).collect()
}

/// What each of the five ways a capture is replaced resets today. They are
/// five hand-written lists, and they differ; this pins them as they are, so
/// that folding them into one is a visible change to this table and not an
/// accident. Not every difference is meant: see the notes on each.
#[test]
fn what_each_way_of_replacing_the_capture_resets() {
    // Clear: the selection and the reports go, as nowhere else. The marquee
    // result, the flame zoom and the report's row selection stay.
    let mut app = app_with_everything_set();
    app.clear_everything();
    assert_eq!(
        what_was_reset(&app),
        [
            "index", "live_all", "intern", "thread_names", "trace_processes", "selected", "selected_thread",
            "scope_report", "scope_menu", "sample_sels", "measure", "sampling", "tree", "sampling_ranges",
            "held_stream", "view", "notice",
        ]
    );

    // A stream file: its own report replaces the old one (the file is
    // local), its bytes are the held stream, a half-read frame is dropped.
    // The selected thread, a scoped report and the open scope menu stay.
    let mut app = app_with_everything_set();
    app.accept_stream(stream(&[
        hello(),
        LiveFrame::InternedString { id: 9, text: "other".into() },
        LiveFrame::ProcessName { pid: 300, name: "another".into() },
        LiveFrame::EventBatch { events: vec![scope(300, 301, 9_000, 1_000, 9)] },
        LiveFrame::CaptureFinished,
    ]));
    assert_eq!(
        what_was_reset(&app),
        [
            "index", "live_all", "intern", "thread_names", "trace_processes", "selected", "hover", "sample_sels",
            "measure", "sampling", "tree", "sampling_ranges", "leftover", "view", "notice",
        ]
    );

    // A Chrome or Perfetto trace: the only one that rebuilds the track
    // strip. The reports of the previous capture stay in the panel.
    let mut app = app_with_everything_set();
    app.begin_trace_load(TraceLoad::from_bytes("t.json".into(), b"[]".to_vec()));
    assert_eq!(
        what_was_reset(&app),
        [
            "index", "live_all", "intern", "thread_names", "trace_processes", "tracks", "selected", "hover",
            "sample_sels", "measure", "held_stream", "view", "notice",
        ]
    );

    // A capture starting on the service: names stay interned (the service
    // sends each once per socket), and so do the selected thread and the
    // reports of the capture before.
    let mut app = app_with_everything_set();
    app.apply_frame(LiveFrame::CaptureStarted { pid: 200, start_ns: 9_000 });
    assert_eq!(
        what_was_reset(&app),
        [
            "index", "live_all", "thread_names", "trace_processes", "selected", "hover", "sample_sels", "measure",
            "held_stream", "capture_start_ns",
        ]
    );

    // A Hello, the start of a full resend: only what the resend brings again.
    let mut app = app_with_everything_set();
    app.apply_frame(hello());
    assert_eq!(what_was_reset(&app), ["index", "live_all", "thread_names", "trace_processes", "hover"]);
}

/// The three-thread capture, zoomed into its middle, with the report panel open.
fn page_with_report_panel() -> Page {
    let mut page = three_thread_page();
    page.app.open_right_tab(ReportTab::Inspector);
    page.app.apply_zoom_window(3_000_000.0, 5_000_000.0);
    page.frames(4);
    assert!(page.rect_of("report_splitter").is_some());
    page
}

#[test]
fn a_splitter_grab_on_the_timeline_side_resizes_the_panel_and_pans_nothing() {
    let mut page = page_with_report_panel();
    let view = (page.app.t0, page.app.t1);
    let width = page.app.report_w_last;
    let handle = page.rect_of("report_splitter").expect("the splitter");
    let lanes = page.rect_of("row:thread:100:101").expect("a lane row");
    // The handle reaches a few points into the timeline: grab it there, at
    // the height of the lanes, and pull left.
    let grab = Pos2::new(handle.left() + 1.5, lanes.center().y);
    let to = grab - Vec2::new(120.0, 0.0);
    page.drag(grab, to);
    page.release(to);
    page.frames(2);
    assert!(page.app.report_w_last > width + 100.0, "the panel follows the pointer: {width} -> {}", page.app.report_w_last);
    assert_eq!((page.app.t0, page.app.t1), view, "the same drag panned the timeline under it");
}

#[test]
fn a_splitter_grab_over_the_time_slider_does_not_jump_the_view() {
    let mut page = page_with_report_panel();
    let view = (page.app.t0, page.app.t1);
    let handle = page.rect_of("report_splitter").expect("the splitter");
    // The time slider is the strip along the bottom of the timeline.
    let grab = Pos2::new(handle.left() + 1.5, page.size.y - TIME_SLIDER_H * 0.5);
    let to = grab - Vec2::new(60.0, 0.0);
    page.drag(grab, to);
    page.release(to);
    page.frames(2);
    assert_eq!((page.app.t0, page.app.t1), view, "the press on the splitter also moved the time slider");
}

#[test]
fn a_drag_on_the_lanes_still_pans() {
    let mut page = page_with_report_panel();
    let view = (page.app.t0, page.app.t1);
    let lanes = page.rect_of("row:thread:100:101").expect("a lane row");
    let grab = Pos2::new(lanes.right() + 300.0, lanes.center().y);
    let to = grab - Vec2::new(120.0, 0.0);
    page.drag(grab, to);
    page.release(to);
    page.frames(2);
    assert!(page.app.t0 > view.0, "dragging the lanes left moves the view later");
}

fn wheel(dy: f32) -> Event {
    Event::MouseWheel { unit: egui::MouseWheelUnit::Point, delta: Vec2::new(0.0, dy), modifiers: Modifiers::NONE }
}

/// Many threads, so the lanes scroll, and the Benchmark window floating
/// over the middle of them.
fn page_with_a_window_over_the_lanes() -> (Page, Rect) {
    let mut page = many_thread_page(200);
    page.app.bench_open = true;
    page.frames(3);
    assert!(page.app.vscroll_max > 0.0, "the lanes are taller than the view");
    let rate = page.rect_of("bench:rate").expect("the Benchmark window is drawn");
    (page, rate)
}

#[test]
fn the_wheel_over_a_floating_window_leaves_the_lanes_under_it_alone() {
    let (mut page, rate) = page_with_a_window_over_the_lanes();
    let over_window = rate.center() - Vec2::new(0.0, 30.0);
    page.frame(vec![Event::PointerMoved(over_window)]);
    page.frame(vec![wheel(-120.0)]);
    page.frames(3);
    assert_eq!(page.app.lane_scroll, 0.0, "the lanes scrolled under the window the wheel was over");

    // Over the lanes themselves it scrolls them, as before.
    let lanes = Pos2::new(page.size.x - 80.0, page.size.y - 120.0);
    page.frame(vec![Event::PointerMoved(lanes)]);
    page.frame(vec![wheel(-120.0)]);
    page.frames(3);
    assert!(page.app.lane_scroll > 0.0);
}

#[test]
fn a_press_on_a_window_over_the_splitter_is_not_a_splitter_grab() {
    let (mut page, rate) = page_with_a_window_over_the_lanes();
    // The report panel's edge under the window.
    page.app.open_right_tab(ReportTab::Inspector);
    page.app.report_w_override = Some(page.size.x - rate.center().x);
    page.frames(3);
    let handle = page.rect_of("report_splitter").expect("the splitter");
    let rate = page.rect_of("bench:rate").expect("the window is still there");
    assert!(handle.left() > rate.left() - 40.0 && handle.right() < rate.right() + 40.0, "{handle:?} is under {rate:?}");
    let width = page.app.report_w_last;
    let on_window = Pos2::new(handle.center().x, rate.center().y - 30.0);
    page.drag(on_window, on_window - Vec2::new(0.0, 4.0));
    assert!(page.app.report_splitter_grab.is_none(), "a press on the window grabbed the splitter beneath it");
    page.release(on_window);
    page.frames(2);
    assert_eq!(page.app.report_w_last, width);
}

/// The report panel as dragging its splitter to the right edge leaves it:
/// hidden behind its edge tab, with a width of next to nothing remembered.
fn collapse_report_panel(page: &mut Page) {
    page.app.open_right_tab(ReportTab::Flat);
    page.frames(2);
    page.app.report_w_user = Some(12.0);
    page.frames(3);
    assert!(page.app.report_collapsed, "a panel that narrow collapses once the button is up");
}

fn report_panel_is_showing(page: &Page) -> bool {
    page.app.report_open && !page.app.report_collapsed && page.app.report_w_last > REPORT_COLLAPSE_W
}

#[test]
fn the_functions_pill_brings_a_collapsed_report_panel_back() {
    let mut page = three_thread_page();
    page.app.selected_pid = Some(100);
    collapse_report_panel(&mut page);
    page.app.capture_open = true;
    page.frames(3);
    let pill = page.rect_of("Functions").expect("the settings have a Functions pill");
    page.click(pill.center());
    page.frames(4);
    assert_eq!(page.app.report_tab, ReportTab::Functions);
    assert!(report_panel_is_showing(&page), "the panel showed for a frame and collapsed again");
}

#[test]
fn a_scope_report_from_the_menu_brings_a_collapsed_report_panel_back() {
    let mut page = three_thread_page();
    collapse_report_panel(&mut page);
    let pick = ScopePick::from_event(scope(100, 101, 2_000_000, 5_000_000, 7));
    page.app.scope_menu = Some((pick, Pos2::new(500.0, 300.0)));
    page.frames(3);
    let item = page.rect_of("menu:report").expect("the scope menu offers its report");
    page.click(item.center());
    page.frames(4);
    assert!(page.app.scope_report.is_some());
    assert!(report_panel_is_showing(&page), "the report loaded into a panel that stayed hidden");
}

#[test]
fn the_settings_item_opens_the_interface_knobs_on_a_static_page() {
    let mut page = Page::with(|app| *app = loaded_static_app());
    page.frames(3);
    let more = page.rect_of("More").expect("More");
    page.click(more.center());
    page.frames(2);
    let item = page.text_rect("Settings").expect("the menu offers Settings");
    page.click(item.center());
    page.frames(3);
    assert!(page.shows("INTERFACE"), "the menu item did nothing: {:?}", page.texts);
    assert!(page.shows("track scale"));
    // What needs a service is not offered: the capture settings, the hook
    // list's pill, the track order file that is kept by the service.
    assert!(page.rect_of("Functions").is_none(), "{:?}", page.labels());
    assert!(!page.shows("Record"));
    // And the knobs work.
    let before = page.app.ui_tweaks;
    page.app.ui_tweaks.report_font = 15.0;
    page.frames(2);
    assert_ne!(page.app.ui_tweaks, before);
}

#[test]
fn the_settings_window_of_a_page_with_a_service_keeps_its_capture_settings() {
    let mut page = three_thread_page();
    page.app.capture_open = true;
    page.frames(3);
    assert!(page.shows("INTERFACE"));
    assert!(page.rect_of("Functions").is_some(), "the capture settings are above the knobs: {:?}", page.labels());
}

#[test]
fn a_capture_that_stops_asks_for_its_report_once() {
    let mut page = Page::with(|app| app.apply_status(service_status(false)));
    page.frames(2);
    page.app.start_record();
    page.app.apply_status(service_status(true));
    page.frames(3);
    page.app.sample_sels.push(TimeMeasure { start_ns: 1, stop_ns: 2, label_y: 0.0, sample_tid: None, from_rect: false });
    page.frames(2);
    let asked = page.app.report_requests;
    page.app.stop_record();
    page.app.apply_status(service_status(false));
    page.frames(3);
    assert_eq!(page.app.report_requests - asked, 1, "the service scans the capture once per request");
    assert!(page.app.report_open);
    assert_eq!(page.app.report_tab, ReportTab::TopDown);
    assert!(page.app.sample_sels.is_empty() && page.app.sampling_ranges.is_empty(), "the report is over the whole capture");
}

/// Three threads with a 5 ms scope each from 2 ms, and samples: thread 101
/// at 2.5, 3.5 and 7.5 ms, thread 102 at 3 ms, thread 103 at 3, 4 and 8.5 ms.
fn sampled_three_thread_page() -> Page {
    let at = |tid: u32, tenths_ms: u64| sample(100, tid, tenths_ms * 100_000);
    three_thread_page_with(vec![at(101, 25), at(101, 35), at(101, 75), at(102, 30), at(103, 30), at(103, 40), at(103, 85)])
}

/// The top and bottom, in the timeline's body, of thread `tid`'s track.
fn track_band(page: &Page, tid: u32) -> (f32, f32) {
    page.app
        .tracks
        .rows()
        .iter()
        .find_map(|r| match r.id {
            RowId::Thread(t) if t.tid == tid => Some((r.y, r.y + r.height)),
            _ => None,
        })
        .expect("the thread has a track")
}

/// Commits a rectangle over `ms.0..ms.1` of the capture and `y.0..y.1` of
/// the body, as the release of a Ctrl-drag does.
fn select_rect(page: &mut Page, ms: (f32, f32), y: (f32, f32)) {
    // A body 1000 px wide showing 0..10 ms: 100 px a millisecond.
    (page.app.t0, page.app.t1) = (0.0, 10_000_000.0);
    let body = Rect::from_min_size(Pos2::ZERO, Vec2::new(1000.0, 600.0));
    let ctx = page.ctx.clone();
    page.app.commit_rect_selection(Pos2::new(ms.0 * 100.0, y.0), Pos2::new(ms.1 * 100.0, y.1), body, &ctx);
}

#[test]
fn a_rectangle_selects_the_samples_of_the_threads_it_crosses() {
    let mut page = sampled_three_thread_page();
    let (top, _) = track_band(&page, 101);
    let (_, bottom) = track_band(&page, 102);
    assert!(top < bottom, "101 is drawn above 102");
    select_rect(&mut page, (2.0, 5.0), (top + 1.0, bottom - 1.0));
    let rect = page.app.rect_result.clone().expect("the rectangle is kept");
    // 101 at 2.5 and 3.5 ms and 102 at 3 ms: not 101's at 7.5 ms, which is
    // after the rectangle, nor 103's, whose track it does not reach.
    assert_eq!((rect.samples, rect.sampled_threads), (3, 2));
    assert_eq!(rect.stats.count, 2, "the scopes it covers are still listed");
    assert_eq!(page.app.report_tab, ReportTab::Selection);
    page.frames(2);
    let mut ranges = page.app.sampling_ranges.clone();
    ranges.sort();
    assert_eq!(ranges, vec![(rect.t0_ns, rect.t1_ns, Some(101)), (rect.t0_ns, rect.t1_ns, Some(102))]);
    assert_eq!(page.app.local_sample_count, 3);
    assert_eq!(describe_selection(&page.app.sampling_ranges), "2 threads, 3.0 ms selected");
    // The rectangle's selection goes with the rectangle.
    page.app.clear_rect_result();
    page.frames(2);
    assert!(page.app.sample_sels.is_empty() && page.app.sampling_ranges.is_empty(), "the report is over the whole capture again");
}

#[test]
fn a_rectangle_replaces_a_dragged_selection_and_leaves_a_later_one_when_it_goes() {
    let mut page = sampled_three_thread_page();
    let dragged = TimeMeasure { start_ns: 1, stop_ns: 2, label_y: 0.0, sample_tid: None, from_rect: false };
    page.app.sample_sels.push(dragged);
    let (top, bottom) = track_band(&page, 103);
    select_rect(&mut page, (2.0, 5.0), (top + 1.0, bottom - 1.0));
    assert_eq!(page.app.sample_sels.len(), 1);
    assert!(page.app.sample_sels[0].from_rect && page.app.sample_sels[0].sample_tid == Some(103));
    // A Shift-drag adds to it; clearing the rectangle takes only its own.
    page.app.sample_sels.push(dragged);
    page.app.clear_rect_result();
    assert_eq!(page.app.sample_sels.len(), 1);
    assert!(!page.app.sample_sels[0].from_rect);
}

#[test]
fn a_rectangle_over_samples_and_no_scope_opens_the_sampling_report() {
    let mut page = sampled_three_thread_page();
    page.app.report_open = false;
    let (top, bottom) = track_band(&page, 103);
    // 8 to 9.5 ms: the scopes ended at 7, and 103 was sampled at 8.5.
    select_rect(&mut page, (8.0, 9.5), (top + 1.0, bottom - 1.0));
    let rect = page.app.rect_result.clone().unwrap();
    assert_eq!((rect.stats.count, rect.samples, rect.sampled_threads), (0, 1, 1));
    assert!(page.app.report_open);
    assert_eq!(page.app.report_tab, ReportTab::Flat);
    // Already on a tab that reads samples: it is left where it is.
    page.app.report_tab = ReportTab::BottomUp;
    select_rect(&mut page, (8.0, 9.5), (top + 1.0, bottom - 1.0));
    assert_eq!(page.app.report_tab, ReportTab::BottomUp);
}

#[test]
fn a_rectangle_over_no_thread_leaves_the_sampling_selection_alone() {
    let mut page = sampled_three_thread_page();
    let dragged = TimeMeasure { start_ns: 1, stop_ns: 2, label_y: 0.0, sample_tid: None, from_rect: false };
    page.app.sample_sels.push(dragged);
    let process = page
        .app
        .tracks
        .rows()
        .iter()
        .find(|r| matches!(r.id, RowId::Process(_)))
        .map(|r| (r.y + 1.0, r.y + r.height - 1.0))
        .expect("the process has a header row");
    select_rect(&mut page, (2.0, 5.0), process);
    let rect = page.app.rect_result.clone().unwrap();
    assert_eq!((rect.samples, rect.sampled_threads), (0, 0));
    assert_eq!(page.app.sample_sels.len(), 1);
    assert!(!page.app.sample_sels[0].from_rect);
}

#[test]
fn a_rectangle_on_an_opened_stream_is_reported_from_the_file() {
    let frame = |tid: u32, at_ns: u64| LiveEvent {
        kind: kind::FUNCTION_CALL,
        extra: perfr_live_event::extra::SAMPLED_FRAME,
        ..scope(100, tid, at_ns, 1_000_000, 7)
    };
    let mut events = Vec::new();
    for (tid, at_ns) in [(101, 2_500_000), (101, 3_500_000), (101, 7_500_000), (102, 3_000_000)] {
        events.push(sample(100, tid, at_ns));
        events.push(frame(tid, at_ns));
    }
    let mut page = Page::with(|app| app.apply_status(service_status(false)));
    page.app.accept_stream(capture_stream(status_frame(false, false), events));
    page.frames(3);
    assert_eq!(page.app.sampling.as_ref().map(|r| r.samples), Some(4), "the whole file to begin with");
    let (top, bottom) = track_band(&page, 101);
    select_rect(&mut page, (2.0, 5.0), (top + 1.0, bottom - 1.0));
    page.frames(2);
    let report = page.app.sampling.as_ref().expect("the file answers for the rectangle");
    assert_eq!(report.samples, 2, "thread 101's two samples inside the rectangle");
    assert_eq!(report.rows.iter().map(|r| (r.name.as_str(), r.self_count)).collect::<Vec<_>>(), vec![("work", 2)]);
}

/// A page holding a stream, with a time range selected and the Share
/// dialog at its confirm step over the held bytes.
fn share_confirm_app(stream_bytes: Vec<u8>) -> PerfrLiveApp {
    let mut app = static_app();
    app.accept_stream(stream_bytes);
    app.sample_sels = vec![TimeMeasure { start_ns: 5_000_000_000, stop_ns: 5_500_000_000, label_y: 0.0, sample_tid: None, from_rect: false }];
    app.share_open = true;
    app.share_ui = ShareUi::Confirm;
    app.share_draft = Some(ShareDraft::loaded());
    app
}

fn whole_stream() -> Vec<u8> {
    capture_stream(
        status_frame(false, false),
        (0..2_000).map(|i| scope(100, 101, 5_000_000_000 + i * 1_000_000, 500_000, 7)).collect(),
    )
}

#[test]
fn the_share_dialog_cuts_the_selected_range_once() {
    let mut app = share_confirm_app(whole_stream());
    app.refresh_share_range();
    let draft = app.share_draft.as_ref().unwrap();
    let range = draft.range.as_ref().expect("the selection is cut out of the stream");
    assert_eq!(range.span, (5_000_000_000, 5_500_000_000));
    assert!(!range.bytes.is_empty() && range.bytes.len() < app.held_stream.bytes().unwrap().len());
    assert!(!draft.range_unslicable);
}

#[test]
fn a_range_that_could_not_be_cut_is_not_cut_again_every_frame() {
    let mut cut_short = whole_stream();
    cut_short.truncate(cut_short.len() - 3);
    let mut app = share_confirm_app(cut_short);
    app.refresh_share_range();
    assert!(app.share_draft.as_ref().unwrap().range_unslicable);
    assert!(app.share_draft.as_ref().unwrap().range.is_none());
    // Whether the cut is tried again shows when it would now succeed.
    app.held_stream.loaded(whole_stream());
    app.refresh_share_range();
    assert!(
        app.share_draft.as_ref().unwrap().range.is_none(),
        "the same span was cut again on the next frame"
    );
    // Another span is another attempt.
    app.sample_sels[0].stop_ns = 5_600_000_000;
    app.refresh_share_range();
    assert!(app.share_draft.as_ref().unwrap().range.is_some());
}

/// A backend that writes down the name each upload was sent under.
#[derive(Clone, Default)]
struct UploadsNamed(std::sync::Arc<std::sync::Mutex<Vec<Option<String>>>>);

impl UploadsNamed {
    fn take(&self) -> Vec<Option<String>> {
        std::mem::take(&mut *self.0.lock().unwrap())
    }
}

impl crate::net::Backend for UploadsNamed {
    fn take(&self) -> crate::net::Inbox {
        crate::net::Inbox::default()
    }

    fn share_capture(
        &self,
        _gen: u64,
        _endpoint: String,
        _me_url: String,
        _token: Option<String>,
        name: Option<String>,
        _bytes: Vec<u8>,
    ) {
        self.0.lock().unwrap().push(name);
    }
}

fn signed_in() -> crate::share::ShareSession {
    crate::share::ShareSession::SignedIn(crate::share::ShareAccount {
        user: crate::share::ShareUser {
            id: "u1".into(),
            name: "Ada Lovelace".into(),
            handle: "ada".into(),
            avatar: String::new(),
        },
        quota: crate::share::ShareQuota {
            used_bytes: 0,
            limit_bytes: 1_000_000_000,
            max_capture_bytes: 50_000_000,
        },
    })
}

#[test]
fn share_opens_on_a_name_for_the_capture_and_uploads_under_the_one_typed() {
    let uploads = UploadsNamed::default();
    let mut app = static_app();
    app.net = Box::new(uploads.clone());
    app.accept_stream(whole_stream());
    app.open_share();
    assert!(matches!(app.share_ui, ShareUi::Confirm));
    // The process the file names. A test has no clock to add the time from.
    assert_eq!(app.share_name, "target");
    app.share_session = signed_in();

    // The reader's name is the one that goes, without the spaces around it.
    app.share_name = "  runs/first-try ".into();
    app.start_share_upload(false);
    assert_eq!(uploads.take(), [Some("runs/first-try".to_string())]);
    assert!(matches!(app.share_ui, ShareUi::Authorizing));

    // The website refuses it: the dialog is back at the confirm step, says
    // why, and still has the name to correct.
    app.apply_share_note(crate::share::ShareNoteKind::Failed(crate::share::share_failure(
        409,
        r#"{"error":"name_taken","name":"runs/first-try","handle":"ada"}"#,
    )));
    assert!(matches!(app.share_ui, ShareUi::Confirm));
    assert_eq!(app.share_name, "  runs/first-try ");
    let error = app.share_draft.as_ref().unwrap().error.clone().unwrap();
    assert!(error.contains("already have a capture named runs/first-try"), "{error}");
    // That was about the name that went. Another one in the field, and it
    // is no longer said; an error about something else would stay.
    app.share_draft.as_mut().unwrap().name_changed();
    assert!(app.share_draft.as_ref().unwrap().error.is_none());
    app.apply_share_note(crate::share::ShareNoteKind::Failed(crate::share::share_failure(429, "")));
    app.share_draft.as_mut().unwrap().name_changed();
    assert!(app.share_draft.as_ref().unwrap().error.is_some());

    // An empty field sends no name: the website names the capture.
    app.share_name.clear();
    app.start_share_upload(false);
    assert_eq!(uploads.take(), [None]);
}

#[test]
fn a_name_the_website_would_refuse_is_not_uploaded() {
    let uploads = UploadsNamed::default();
    let mut app = share_confirm_app(whole_stream());
    app.net = Box::new(uploads.clone());
    app.share_session = signed_in();
    app.share_name = "first try".into();
    app.start_share_upload(false);
    assert!(uploads.take().is_empty());
    assert!(matches!(app.share_ui, ShareUi::Confirm));
    assert!(app.share_draft.as_ref().unwrap().error.is_some());
    // And the dialog offers no upload to click while it stands.
    let view = app.share_confirm_view();
    assert!(!view.actions.iter().any(|a| matches!(a, crate::share::ShareAction::Upload | crate::share::ShareAction::Range { .. })));
}

#[test]
fn a_new_share_is_suggested_a_name_again_and_a_reopened_dialog_keeps_the_readers() {
    let mut app = static_app();
    app.accept_stream(whole_stream());
    app.open_share();
    app.share_name = "mine".into();
    // Closed and opened again before any upload: the same dialog.
    app.share_open = false;
    app.open_share();
    assert_eq!(app.share_name, "mine");
    // Shared: the next share is another capture's worth of naming.
    app.apply_share_note(crate::share::ShareNoteKind::Done(crate::share::ShareLink {
        id: "abc".into(),
        url: "https://perfr.dev/ada/mine".into(),
    }));
    app.share_open = false;
    app.open_share();
    assert_eq!(app.share_name, "target");
    // Another capture on screen: nothing of the old name is left.
    app.share_name = "mine".into();
    app.accept_stream(whole_stream());
    assert_eq!(app.share_name, "");
}

/// Not a check: what the Share dialog costs per frame while it shows a
/// range it could not cut. `cargo test --release -- --ignored --nocapture share_range_times`.
#[test]
#[ignore]
fn share_range_times() {
    let mut big = capture_stream(
        status_frame(false, false),
        (0..2_000_000u64).map(|i| scope(100, 101, 5_000_000_000 + i * 1_000, 500, 7)).collect(),
    );
    big.truncate(big.len() - 3);
    let size = big.len();
    let mut app = share_confirm_app(big);
    let start = std::time::Instant::now();
    for _ in 0..20 {
        app.refresh_share_range();
    }
    println!(
        "uncuttable range over a {:.0} MB stream: {:8.3} ms/frame",
        size as f64 / 1e6,
        start.elapsed().as_secs_f64() * 1000.0 / 20.0
    );
}

#[test]
fn a_saved_knob_that_is_not_a_number_falls_back_to_its_default() {
    let defaults = UiTweaks::default();
    // `NaN` parses as a float and passes through `clamp` unchanged: it
    // reached the font size of every report row.
    for text in [r#"{"report_font":NaN}"#, r#"{"report_font":nan,"report_row_gap":4}"#, r#"{"report_font":-NaN}"#] {
        let loaded = UiTweaks::from_json(text);
        assert_eq!(loaded.report_font, defaults.report_font, "{text}");
    }
    assert_eq!(UiTweaks::from_json(r#"{"report_font":nan,"report_row_gap":4}"#).report_row_gap, 4.0);
    // Infinities are numbers out of range, and clamp like any other.
    assert_eq!(UiTweaks::from_json(r#"{"report_font":inf}"#).report_font, 18.0);
    assert_eq!(UiTweaks::from_json(r#"{"report_indent":-inf}"#).report_indent, 0.0);
    for knob in ["report_row_gap", "report_col_gap", "report_font", "report_bar_w", "report_indent", "track_sort_every_s"] {
        let loaded = UiTweaks::from_json(&format!("{{\"{knob}\":NaN}}"));
        assert_eq!(loaded, defaults, "{knob}");
    }
}

/// The times of the ruler's long (major) ticks for a window, to the nearest unit.
fn major_ticks(t0: f64, t1: f64) -> Vec<i64> {
    let ctx = egui::Context::default();
    let ruler = Rect::from_min_size(Pos2::new(100.0, 40.0), Vec2::new(1000.0, 26.0));
    let input = RawInput { screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 800.0))), ..Default::default() };
    let out = ctx.run(input, |ctx| {
        egui::CentralPanel::default().show(ctx, |ui| paint_timebar(ui, ruler, t0, t1, 0.0));
    });
    fn lines(shape: &Shape, out: &mut Vec<[Pos2; 2]>) {
        match shape {
            Shape::Vec(shapes) => shapes.iter().for_each(|s| lines(s, out)),
            Shape::LineSegment { points, .. } => out.push(*points),
            _ => {}
        }
    }
    let mut found = Vec::new();
    for clipped in &out.shapes {
        lines(&clipped.shape, &mut found);
    }
    let span = t1 - t0;
    found
        .iter()
        .filter(|p| p[0].x == p[1].x && (p[1].y - p[0].y - 7.0).abs() < 0.01)
        .map(|p| (t0 + (p[0].x - ruler.left()) as f64 / ruler.width() as f64 * span).round() as i64)
        .collect()
}

#[test]
fn the_rulers_long_ticks_stay_on_round_times_left_of_zero() {
    // 1,000 units over 1,000 points: a tick every 10, a long one every 50.
    assert_eq!(major_ticks(0.0, 1000.0).iter().take(3).collect::<Vec<_>>(), [&0, &50, &100]);
    assert_eq!(major_ticks(20.0, 1020.0).iter().take(3).collect::<Vec<_>>(), [&50, &100, &150]);
    // A window that starts before zero, as a zoom out of an empty view gives.
    let ticks = major_ticks(-320.0, 680.0);
    assert!(ticks.contains(&0), "{ticks:?}");
    assert!(ticks.iter().all(|t| t % 50 == 0), "long ticks off the round times: {ticks:?}");
}

#[test]
fn the_shaders_clock_keeps_its_precision_after_a_day() {
    // The selection pulse is sin(2 pi t / period); what matters is that t
    // moves smoothly and stays in phase.
    let period = 1.2f32 as f64;
    assert!(
        perfr_live_render::INSTANCE_WGSL.contains("const PULSE_PERIOD: f32 = 1.2;"),
        "the wrap in shader_time is a whole number of the shader's pulse periods"
    );
    for now in [0.25f64, 59.9, 1_199.9, 1_200.3, 86_400.0 + 0.123, 30.0 * 86_400.0 + 0.456] {
        let phase = |t: f64| (t / period).fract();
        for step in 0..5 {
            let t = now + step as f64 / 120.0;
            let shader = shader_time(t) as f64;
            let off = (phase(shader) - phase(t)).abs();
            let off = off.min(1.0 - off);
            assert!(off < 1e-3, "at {t} s the pulse is {off} of a period out of phase");
        }
    }
}

#[test]
fn hovering_a_flame_bar_names_it_with_its_samples() {
    let mut page = Page::with(|app| {
        app.apply_status(service_status(false));
        app.apply_service_reports(None, Some(small_tree()));
        app.open_right_tab(ReportTab::Flame);
    });
    page.frames(3);
    let bar = page
        .labels()
        .iter()
        .find(|l| l.starts_with("flame:") && l.contains("leaf_a"))
        .and_then(|l| page.rect_of(l))
        .expect("the flame graph draws a bar for leaf_a");
    page.frame(vec![Event::PointerMoved(bar.center())]);
    page.frames(2);
    assert!(
        page.shows("leaf_a\n60 samples, 60.0% of the selection"),
        "no tooltip over the hovered bar: {:?}",
        page.texts
    );
}

/// A finished capture dense enough that the whole of it is drawn as pixel
/// columns: `threads` threads of back-to-back scopes far narrower than a pixel.
fn zoomed_out_page(threads: u32, scopes: u64) -> Page {
    let mut page = Page::with(|app| {
        app.apply_status(service_status(false));
        draw_as_with_a_gpu(app);
        let mut frames = vec![hello(), LiveFrame::CaptureStarted { pid: 100, start_ns: 1_000_000 }];
        for t in 0..threads {
            frames.push(LiveFrame::EventBatch {
                events: (0..scopes).map(|i| scope(100, 200 + t, 2_000_000 + i * 1_000, 900, 7 + (i % 5) as u32)).collect(),
            });
        }
        frames.push(LiveFrame::CaptureFinished);
        feed(app, &frames);
    });
    page.frames(4);
    // Fitted to its content: the capture fills the view, as when one is opened.
    page.key(Key::Home);
    page.frames(4);
    assert!(page.app.t1 - page.app.t0 < 100e6, "the view is the capture's few tens of ms: {} .. {}", page.app.t0, page.app.t1);
    assert_eq!(page.app.last_lod, perfr_live_render::TimelineLod::PixelColumns, "the capture is drawn as columns");
    page
}

#[test]
fn hovering_a_zoomed_out_view_moves_the_marks_and_rasterizes_nothing() {
    let mut page = zoomed_out_page(6, 40_000);
    let drawn = page.app.column_rasters;
    assert!(drawn > 0, "the view was rasterized to begin with");
    page.frames(5);
    assert_eq!(page.app.column_rasters, drawn, "a still view is not drawn again");
    // The pointer crosses the lanes: the scope under it changes on nearly
    // every frame, and each change used to rasterize the whole view.
    let mut hovered = std::collections::HashSet::new();
    for step in 0..40 {
        let at = Pos2::new(420.0 + step as f32 * 17.0, 150.0 + (step % 5) as f32 * 30.0);
        page.frame(vec![Event::PointerMoved(at)]);
        if let Some(pick) = page.app.hover {
            hovered.insert((pick.tid, pick.start_ns));
        }
    }
    assert!(hovered.len() > 4, "the pointer was over {} different scopes", hovered.len());
    assert_eq!(page.app.column_rasters, drawn, "hovering rasterized the view again");
    // What does change the picture still draws it: moving the view. (So
    // does a click: selecting a scope focuses its thread, and that dims the
    // columns of the others.)
    page.frame(vec![Event::PointerMoved(Pos2::new(700.0, 125.0)), key_event(Key::W, true)]);
    page.frames(3);
    page.frame(vec![key_event(Key::W, false)]);
    assert!(page.app.column_rasters > drawn, "a zoom was not drawn");
}

#[test]
fn the_level_of_detail_is_decided_once_for_a_view_that_holds_still() {
    let mut page = zoomed_out_page(4, 20_000);
    let memo = page.app.lod_memo.expect("decided");
    page.frames(5);
    assert_eq!(page.app.lod_memo, Some(memo), "the same window and events: the same answer, kept");
    // New events are a new question, whatever the window.
    feed(&mut page.app, &[LiveFrame::EventBatch { events: vec![scope(100, 200, 2_500_000, 4_000_000, 9)] }]);
    page.frames(2);
    let after = page.app.lod_memo.expect("decided again");
    assert_ne!(after.0, memo.0, "the index changed and the memo did not notice");
    assert_eq!(after.1, perfr_live_render::TimelineLod::Instanced, "a scope wide enough to be a box is in view now");
}

/// Not a check: what a frame costs over a large capture, still and under
/// each kind of input, at three zoom levels. The capture is a `.perfr.stream`
/// named by `PERFR_PROBE_STREAM`; `PERFR_PROBE_ONLY=<scenario>` with
/// `PERFR_PROBE_SECONDS=<n>` loops one scenario for a sampler to look at.
/// `cargo test --release -p perfr-viewer --lib -- --ignored --nocapture render_frame_times`.
#[test]
#[ignore]
fn render_frame_times() {
    let Some(path) = std::env::var_os("PERFR_PROBE_STREAM") else {
        println!("PERFR_PROBE_STREAM is not set");
        return;
    };
    let only = std::env::var("PERFR_PROBE_ONLY").ok();
    let seconds: f64 = std::env::var("PERFR_PROBE_SECONDS").ok().and_then(|s| s.parse().ok()).unwrap_or(0.0);
    let bytes = std::fs::read(&path).expect("the stream file");
    let load = std::time::Instant::now();
    let mut page = Page::with(|app| {
        app.static_capture = Some("capture.perfr.stream".into());
        draw_as_with_a_gpu(app);
    })
    .sized(1920.0, 1080.0);
    page.app.accept_stream(bytes);
    page.frames(10);
    println!(
        "loaded {} events on {} lanes in {:.0} ms; pid {}",
        page.app.index.event_count(),
        page.app.index.lane_count(),
        load.elapsed().as_secs_f64() * 1000.0,
        std::process::id()
    );
    let lanes = Pos2::new(1100.0, 420.0);
    let key = |key: Key, pressed: bool| Event::Key { key, physical_key: None, pressed, repeat: false, modifiers: Modifiers::NONE };

    // One scenario: `step(page, i)` is the input of frame `i`.
    let run = |page: &mut Page, name: &str, frames: usize, step: &mut dyn FnMut(&mut Page, usize)| {
        if only.as_deref().is_some_and(|o| o != name) {
            // Still drive the input, so the view is where the next scenario expects it.
            for i in 0..frames {
                step(page, i);
            }
            return;
        }
        let start = std::time::Instant::now();
        let mut done = 0usize;
        loop {
            for i in 0..frames {
                step(page, i);
            }
            done += frames;
            if start.elapsed().as_secs_f64() >= seconds {
                break;
            }
        }
        let ms = start.elapsed().as_secs_f64() * 1000.0 / done as f64;
        println!(
            "{name:<28} {ms:8.3} ms/frame   view {:>10.3} ms wide, {} frames",
            (page.app.t1 - page.app.t0) / 1e6,
            done
        );
    };
    let still = |page: &mut Page, _: usize| {
        page.frame(Vec::new());
    };
    let hover = |page: &mut Page, i: usize| {
        let x = 700.0 + ((i * 7) % 900) as f32;
        page.frame(vec![Event::PointerMoved(Pos2::new(x, 300.0 + (i % 200) as f32))]);
    };
    // A drag that goes back and forth, so a long run stays inside the capture.
    let pan = |page: &mut Page, i: usize| {
        let phase = i % 120;
        if phase == 0 {
            page.frame(vec![Event::PointerMoved(lanes), pointer_button(lanes, true)]);
        }
        let dx = if phase < 60 { phase as f32 } else { (120 - phase) as f32 } * 6.0;
        let at = Pos2::new(lanes.x - dx, lanes.y);
        if phase == 119 {
            page.frame(vec![Event::PointerMoved(at), pointer_button(at, false)]);
        } else {
            page.frame(vec![Event::PointerMoved(at)]);
        }
    };
    let scroll = |page: &mut Page, i: usize| {
        let dy = if (i / 40) % 2 == 0 { -30.0 } else { 30.0 };
        page.frame(vec![Event::PointerMoved(lanes), wheel(dy)]);
    };
    let zoom = |page: &mut Page, frames: usize, key_code: Key| {
        page.frame(vec![Event::PointerMoved(lanes), key(key_code, true)]);
        page.frames(frames);
        page.frame(vec![key(key_code, false)]);
        page.frames(2);
    };

    for level in ["whole", "mid", "deep"] {
        run(&mut page, &format!("{level}: still"), 120, &mut |p, i| still(p, i));
        run(&mut page, &format!("{level}: hover"), 120, &mut |p, i| hover(p, i));
        run(&mut page, &format!("{level}: pan drag"), 120, &mut |p, i| pan(p, i));
        run(&mut page, &format!("{level}: scroll tracks"), 80, &mut |p, i| scroll(p, i));
        if level != "deep" {
            let before = page.app.t1 - page.app.t0;
            let start = std::time::Instant::now();
            let frames = if level == "whole" { 45 } else { 60 };
            zoom(&mut page, frames, Key::W);
            println!(
                "{:<28} {:8.3} ms/frame   view {:.3} -> {:.3} ms",
                format!("{level}: zoom in (W held)"),
                start.elapsed().as_secs_f64() * 1000.0 / (frames + 4) as f64,
                before / 1e6,
                (page.app.t1 - page.app.t0) / 1e6
            );
        }
    }
    let start = std::time::Instant::now();
    zoom(&mut page, 120, Key::S);
    println!(
        "{:<28} {:8.3} ms/frame   view back to {:.3} ms",
        "zoom out (S held)",
        start.elapsed().as_secs_f64() * 1000.0 / 124.0,
        (page.app.t1 - page.app.t0) / 1e6
    );
}

#[test]
fn a_drag_down_the_flat_report_selects_every_row_it_crosses() {
    let mut page = Page::with(|app| {
        app.apply_status(service_status(false));
        app.sampling = Some(crate::net::SamplingReport {
            samples: 1_000,
            rows: (0..12u64)
                .map(|i| crate::net::SamplingRow {
                    name: format!("stage_{i:02}"),
                    module: "game".into(),
                    self_count: 100 - i,
                    inclusive_count: 200 - i,
                    self_percent: 10.0 - i as f32 * 0.5,
                    inclusive_percent: 20.0,
                    function_id: i + 1,
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        });
        app.open_right_tab(ReportTab::Flat);
    });
    page.frames(3);
    let row = |page: &Page, i: usize| page.rect_of(&format!("report:stage_{i:02}")).unwrap_or_else(|| panic!("row {i} is not drawn"));
    let first_top = row(&page, 0).top();
    let x = row(&page, 1).center().x;
    let (from, to) = (row(&page, 1).center().y, row(&page, 5).center().y);
    page.frame(vec![Event::PointerMoved(Pos2::new(x, from))]);
    page.frame(vec![pointer_button(Pos2::new(x, from), true)]);
    // Down a row at a time. The selection only grows, and the rows stay
    // where they are: the line of controls that comes with a selection used
    // to push them down under the pointer, which then left the range empty,
    // which took the line away again.
    let mut sizes = Vec::new();
    for step in 1..=16 {
        let y = from + (to - from) * step as f32 / 16.0;
        page.frame(vec![Event::PointerMoved(Pos2::new(x, y))]);
        sizes.push(page.app.report_selection.len());
        assert_eq!(row(&page, 0).top(), first_top, "the rows moved at step {step}: {sizes:?}");
    }
    page.frame(vec![pointer_button(Pos2::new(x, to), false)]);
    page.frames(2);
    assert!(sizes.windows(2).all(|w| w[1] >= w[0]), "the selection shrank on the way down: {sizes:?}");
    let mut selected: Vec<u64> = page.app.report_selection.iter().copied().collect();
    selected.sort();
    assert_eq!(selected, vec![2, 3, 4, 5, 6], "rows 1 to 5, whose function ids are 2 to 6: {sizes:?}");
}

#[test]
fn the_functions_list_scrolls_smoothly_and_a_drag_selects_what_it_crosses() {
    let mut page = functions_page(400);
    let name = |i: usize| format!("fn:engine::subsystem_{:03}::Component::update_stage_{i:06}", i % 311);
    let row = |page: &Page, i: usize| page.rect_of(&name(i)).unwrap_or_else(|| panic!("row {i} is not drawn: {:?}", page.labels()));

    // A drag from the third row to the eighth selects those six.
    let x = row(&page, 2).center().x;
    let (from, to) = (row(&page, 2).center().y, row(&page, 7).center().y);
    page.frame(vec![Event::PointerMoved(Pos2::new(x, from))]);
    page.frame(vec![pointer_button(Pos2::new(x, from), true)]);
    for step in 1..=10 {
        page.frame(vec![Event::PointerMoved(Pos2::new(x, from + (to - from) * step as f32 / 10.0))]);
    }
    page.frame(vec![pointer_button(Pos2::new(x, to), false)]);
    page.frames(2);
    let mut selected: Vec<u64> = page.app.report_selection.iter().copied().collect();
    selected.sort();
    assert_eq!(selected, vec![3, 4, 5, 6, 7, 8], "rows 2 to 7, whose function ids are 3 to 8");

    // Scrolled a few pixels at a time, a row only ever moves up. The rows
    // out of view were given the row height each and not the distance
    // between rows, so every time one more left the top the rest jumped
    // back down by the difference.
    let over = row(&page, 6).center();
    page.frame(vec![Event::PointerMoved(over)]);
    let mut tops = vec![row(&page, 9).top()];
    for _ in 0..24 {
        page.frame(vec![wheel(-4.0)]);
        page.frames(2);
        tops.push(row(&page, 9).top());
    }
    assert!(tops.windows(2).all(|w| w[1] <= w[0]), "row 9 moved back down while scrolling: {tops:?}");
    assert!(tops[0] - tops[tops.len() - 1] > 40.0, "the list scrolled: {tops:?}");
}

#[test]
fn what_the_address_names_is_shown_without_touching_a_capture() {
    // A link to this page can name a capture or a trace, and anyone can
    // write a link. Followed while the service records, it opens nothing
    // and stops nothing.
    let mut busy = app();
    busy.apply_status(service_status(true));
    busy.accept_stream_by_address(sampled_stream(3));
    busy.begin_trace_load_by_address(TraceLoad::from_bytes("t.json".into(), b"[]".to_vec()));
    assert_eq!(busy.stop_requests, 0, "no stop was sent");
    assert!(!busy.held_stream.is_local() && busy.trace_name.is_none(), "and nothing was opened");
    assert!(busy.notice.as_deref().is_some_and(|n| n.contains("capture is running")), "{:?}", busy.notice);

    // The same while this page's own Record is still starting.
    let mut starting = connected_app();
    starting.start_record();
    starting.accept_stream_by_address(sampled_stream(3));
    assert!(starting.recording && !starting.held_stream.is_local());

    // With nothing recording both are shown, and still nothing is sent:
    // before the first status arrives a page cannot know, and a stop sent
    // just in case is a stop.
    let mut fresh = app();
    fresh.accept_stream_by_address(sampled_stream(3));
    assert!(fresh.held_stream.is_local());
    assert_eq!(fresh.stop_requests, 0);
    let mut idle = connected_app();
    idle.begin_trace_load_by_address(TraceLoad::from_bytes("t.json".into(), b"[]".to_vec()));
    assert_eq!(idle.trace_name.as_deref(), Some("t.json"));
    assert_eq!(idle.stop_requests, 0);

    // A file the reader opened is theirs to stop a capture with.
    let mut reader = app();
    reader.apply_status(service_status(true));
    reader.accept_stream(sampled_stream(3));
    assert_eq!(reader.stop_requests, 1);
    assert!(reader.held_stream.is_local());
    reader.begin_trace_load(TraceLoad::from_bytes("t.json".into(), b"[]".to_vec()));
    assert_eq!(reader.stop_requests, 2);
}

/// A capture file as the service exports it, with `batches` event batches:
/// a scope of a millisecond in each, ten milliseconds apart.
fn batched_stream(batches: u64) -> Vec<u8> {
    let mut frames = vec![
        hello(),
        LiveFrame::InternedString { id: 7, text: "work".into() },
        LiveFrame::ProcessName { pid: 100, name: "target".into() },
        LiveFrame::ThreadName { pid: 100, tid: 101, name: "main".into() },
        status_frame(false, false),
    ];
    frames.extend((0..batches).map(|i| LiveFrame::EventBatch {
        events: vec![scope(100, 101, 5_000_000_000 + i * 10_000_000, 1_000_000, 7)],
    }));
    frames.push(LiveFrame::CaptureFinished);
    stream(&frames)
}

/// A page opened on a capture's address, before any of the file is down.
fn static_page() -> Page {
    Page::with(|app| *app = static_app())
}

/// Pieces as the backend deals them: each beside its download's number.
fn of(download: u64, pieces: Vec<crate::net::StreamPiece>) -> Vec<(u64, crate::net::StreamPiece)> {
    pieces.into_iter().map(|piece| (download, piece)).collect()
}

impl Page {
    /// What the backend delivers of the first capture file it was asked
    /// for, and the frame that takes it.
    fn deliver(&mut self, pieces: Vec<crate::net::StreamPiece>) {
        self.deliver_of(1, pieces);
    }

    /// The same of the download numbered `download`.
    fn deliver_of(&mut self, download: u64, pieces: Vec<crate::net::StreamPiece>) {
        self.app.accept_stream_pieces(of(download, pieces));
        self.frames(1);
    }

    /// How long the page said it can go before its next frame.
    fn next_frame_in(&mut self) -> std::time::Duration {
        self.frame(Vec::new()).viewport_output[&egui::ViewportId::ROOT].repaint_delay
    }
}

#[test]
fn a_capture_file_is_shown_as_it_arrives_and_is_whole_at_its_end() {
    use crate::net::StreamPiece::{Begin, Bytes, End};
    let file = batched_stream(40);
    // What a page that was handed the whole file shows.
    let mut whole = static_app();
    whole.accept_stream(file.clone());
    let whole_view = (whole.t0, whole.t1);

    // The first piece ends in the middle of a frame, as pieces do.
    let cut = file.len() / 2 + 3;
    let mut page = static_page();
    page.deliver(vec![Begin { total: Some(file.len() as u64) }, Bytes(file[..cut].to_vec())]);
    let events = page.app.index.event_count();
    assert!(events > 0 && events < 40, "{events} of 40 events are in with half the file down");
    assert!(page.app.stream_load.is_some());
    // The window is what there is so far: the file is seen filling in.
    let (first, edge) = page.app.content_span().expect("events have a span");
    assert_eq!((page.app.t0, page.app.t1), (first, edge));
    assert!(page.app.t1 < whole_view.1);
    assert!(!page.app.follow);
    assert!(!page.app.can_share(), "half a file is not the capture");
    let line = page.app.symbol_status_line();
    assert!(line.starts_with("Loading the capture: ") && line.ends_with(" MB"), "{line}");
    // The rest may arrive at any time, and until it does there is nothing
    // to draw: the page looks in again as an idle page does, and does not
    // run at the display's rate for as long as the server takes.
    page.frames(3);
    let wait = page.next_frame_in();
    assert!(page.app.stream_load.is_some());
    assert!(!wait.is_zero() && wait <= std::time::Duration::from_millis(100), "the next frame is {wait:?} away");
    // Pieces that have just come may have more right behind them.
    page.app.accept_stream_pieces(of(1, vec![Bytes(Vec::new())]));
    assert!(page.next_frame_in().is_zero());

    page.deliver(vec![Bytes(file[cut..].to_vec()), End]);
    assert!(page.app.stream_load.is_none());
    assert_eq!(page.app.index.event_count(), 40);
    assert_eq!((page.app.t0, page.app.t1), whole_view, "the view ends where a file read in one go leaves it");
    assert!(page.app.notice.is_none(), "{:?}", page.app.notice);
    assert!(page.app.can_share());
    assert_eq!(page.app.held_stream.bytes(), Some(&file), "Share posts the file as it was sent");
    assert_eq!(page.app.symbol_status_line(), "Saved capture");
    assert!(!page.app.wants_live_repaint());
}

#[test]
fn a_capture_file_arriving_a_byte_at_a_time_reads_the_same() {
    use crate::net::StreamPiece::{Begin, Bytes, End};
    let file = batched_stream(3);
    let mut app = static_app();
    app.accept_stream_pieces(of(1, vec![Begin { total: None }]));
    for byte in &file {
        app.accept_stream_pieces(of(1, vec![Bytes(vec![*byte])]));
        app.pump_stream_load();
    }
    app.accept_stream_pieces(of(1, vec![End]));
    app.pump_stream_load();
    assert_eq!(app.index.event_count(), 3);
    assert!(app.notice.is_none(), "{:?}", app.notice);
    assert_eq!(app.held_stream.bytes(), Some(&file));
    assert_eq!(app.thread_names.get(&(100, 101)).map(String::as_str), Some("main"));
}

#[test]
fn the_readers_window_is_kept_when_the_rest_of_the_file_arrives() {
    use crate::net::StreamPiece::{Begin, Bytes, End};
    let file = batched_stream(40);
    let cut = file.len() / 2;
    let mut page = static_page();
    page.deliver(vec![Begin { total: None }, Bytes(file[..cut].to_vec())]);
    let (first, _) = page.app.content_span().expect("events have a span");
    page.app.apply_zoom_window(first + 20_000_000.0, first + 30_000_000.0);
    let view = (page.app.t0, page.app.t1);
    page.frames(2);
    assert_eq!((page.app.t0, page.app.t1), view, "the window is the reader's while the file comes in");
    page.deliver(vec![Bytes(file[cut..].to_vec()), End]);
    assert_eq!(page.app.index.event_count(), 40);
    assert_eq!((page.app.t0, page.app.t1), view, "and when it is all in");
}

#[test]
fn a_replay_shows_a_capture_at_the_speed_it_was_recorded_until_the_reader_acts() {
    use crate::net::StreamPiece::{Begin, Bytes, End};
    // A second of capture, and all of it down before the first frame.
    let file = batched_stream(100);
    let replay = |speed: f64| {
        let mut page = Page::with(|app| {
            *app = static_app();
            app.replay_speed = Some(speed);
        });
        page.deliver(vec![Begin { total: Some(file.len() as u64) }, Bytes(file.clone()), End]);
        page
    };
    let mut page = replay(1.0);
    assert_eq!(page.app.index.event_count(), 1, "the first events start the clock");
    assert!(!page.app.can_share() && page.app.stream_load.is_some());
    assert_eq!(page.app.symbol_status_line(), "Replaying the capture");
    // Half a second on, about half of it is shown: a batch every 10 ms.
    page.frames(30);
    let events = page.app.index.event_count();
    assert!((48..=53).contains(&events), "{events} events after half a second of a one-second capture");
    // And the window follows the newest, as it does while recording.
    assert!(page.app.follow);
    let (_, edge) = page.app.content_span().expect("events have a span");
    assert!((page.app.t1 - edge).abs() < 15_000_000.0, "window ends at {} with the edge at {edge}", page.app.t1);
    // Twice the speed, twice as far.
    let mut fast = replay(2.0);
    fast.frames(30);
    assert!(fast.app.index.event_count() >= 2 * events - 6, "{} at twice the speed", fast.app.index.event_count());

    // A key: the reader is not made to sit through the rest. It is read
    // at once, under the window that was showing.
    let shown = (page.app.t0, page.app.t1);
    page.frame(vec![key_event(Key::Escape, true)]);
    page.frames(2);
    assert_eq!(page.app.index.event_count(), 100);
    assert!(page.app.stream_load.is_none() && !page.app.follow);
    assert!(page.app.can_share());
    let (first, last) = page.app.content_span().expect("events have a span");
    assert_eq!((page.app.t0, page.app.t1), shown, "the window does not jump out to the whole capture");
    assert!(page.app.t1 < last);

    // A hundred times slower, the batches are a second apart. Between two
    // of them nothing moves, and the page does not draw at the display's
    // rate for the hundred seconds the replay takes.
    let mut slow = replay(0.01);
    slow.frames(90);
    assert!(slow.app.stream_load.is_some() && slow.app.index.event_count() < 4);
    let wait = slow.next_frame_in();
    assert!(!wait.is_zero() && wait <= std::time::Duration::from_millis(100), "the next frame is {wait:?} away");

    // Left alone, it ends on its own, a second after it began. This
    // capture is shorter than the window a follow keeps, so what was being
    // followed was all of it, and that is where the window comes to rest.
    let mut page = replay(1.0);
    page.frames(55);
    assert!(page.app.stream_load.is_some(), "still replaying {:?}", page.app.index.event_count());
    page.frames(10);
    assert!(page.app.stream_load.is_none());
    page.frames(60);
    assert_eq!((page.app.t0, page.app.t1), (first, last));
    assert!(!page.app.follow);
}

#[test]
fn a_replay_ends_on_the_window_it_was_following_and_not_on_the_whole_capture() {
    use crate::net::StreamPiece::{Begin, Bytes, End};
    // Six seconds of capture, three times the window a follow keeps, played
    // in at four times its speed: a second and a half of the page's time.
    let file = batched_stream(600);
    let replay = || {
        let mut page = Page::with(|app| {
            *app = static_app();
            app.replay_speed = Some(4.0);
        });
        page.deliver(vec![Begin { total: Some(file.len() as u64) }, Bytes(file.clone()), End]);
        page
    };
    let step_limit = 0.2e9;
    // The two ends of the window ease to the follow's two seconds apart,
    // each on its own: within a hundredth of it while the window moves.
    let two_seconds = |page: &Page| (page.app.t1 - page.app.t0 - FOLLOW_NS).abs() < FOLLOW_NS / 100.0;
    let mut page = replay();
    page.frames(60);
    assert!(page.app.stream_load.is_some() && page.app.follow);
    assert!(two_seconds(&page), "the follow's two seconds: {}", page.app.t1 - page.app.t0);
    // From here to well after the last frame is in, one frame at a time:
    // the window is two seconds wide throughout and only ever moves on by
    // what a frame of the replay moves it. Fitting the capture at the end
    // made the last step one of four seconds, to a window of six.
    let mut ended_at = None;
    for frame in 0..150 {
        let before = (page.app.t0, page.app.t1);
        page.frames(1);
        let (t0, t1) = (page.app.t0, page.app.t1);
        assert!(two_seconds(&page), "frame {frame}: the window is {} ns wide", t1 - t0);
        assert!(t1 >= before.1 && t1 - before.1 < step_limit, "frame {frame}: the window went from {before:?} to {:?}", (t0, t1));
        if page.app.stream_load.is_none() && ended_at.is_none() {
            ended_at = Some(frame);
        }
    }
    let ended_at = ended_at.expect("the replay ends");
    assert!((20..40).contains(&ended_at), "the file was all in at frame {ended_at}");
    assert_eq!(page.app.index.event_count(), 600);
    // It came to rest on the capture's end, having gone the last of the
    // way there after the last frame, and the page is at rest with it.
    let (first, last) = page.app.content_span().expect("events have a span");
    assert_eq!((page.app.t0, page.app.t1), (last - FOLLOW_NS, last));
    assert!(!page.app.follow && !page.app.follow_to_rest);
    assert!(!page.app.wants_live_repaint() && !page.next_frame_in().is_zero());
    assert!(page.app.can_share());
    // Home is still how the whole capture is asked for.
    page.key(Key::Home);
    assert_eq!((page.app.t0, page.app.t1), (first, last));

    // Asked for while the replay runs, it is what the end shows: the
    // reader's last word on the window was the whole capture.
    let mut page = replay();
    page.frames(30);
    page.key(Key::Home);
    page.frames(3);
    assert_eq!(page.app.index.event_count(), 600);
    assert!(page.app.stream_load.is_none());
    assert_eq!((page.app.t0, page.app.t1), (first, last));

    // A click cuts the replay short: the rest is read under the window
    // that was showing, which stays as it was to the nanosecond.
    let mut page = replay();
    page.frames(60);
    let shown = (page.app.t0, page.app.t1);
    page.frame(vec![key_event(Key::Escape, true)]);
    page.frames(5);
    assert_eq!(page.app.index.event_count(), 600);
    assert!(page.app.stream_load.is_none() && !page.app.follow);
    assert_eq!((page.app.t0, page.app.t1), shown);
}

#[test]
fn a_replay_holds_a_frame_back_until_its_clock_reaches_the_events_before_it() {
    let mut replay = Replay { speed: 2.0, origin: None };
    // Names and the status are not what is replayed.
    assert!(!replay.holds_back(None, 10.0));
    assert!(replay.origin.is_none());
    // The first events are shown and start the clock, at their own start.
    assert!(replay.holds_back(Some((1e9, 1.5e9)), 10.0));
    assert_eq!(replay.origin, Some((10.0, 1e9)));
    // Half a second of capture at twice the speed is a quarter second.
    assert!(replay.holds_back(Some((1e9, 1.5e9)), 10.2));
    assert!(!replay.holds_back(Some((1e9, 1.5e9)), 10.25));
    // A start that moves back (an event that began before the first shown)
    // does not restart the clock.
    assert!(!replay.holds_back(Some((0.5e9, 1.5e9)), 10.3));
}

#[test]
fn a_capture_file_that_stops_arriving_shows_what_came_and_is_not_shared() {
    use crate::net::StreamPiece::{Begin, Bytes, Failed};
    let file = batched_stream(40);
    let mut page = static_page();
    page.deliver(vec![Begin { total: Some(file.len() as u64) }, Bytes(file[..file.len() / 2].to_vec())]);
    let events = page.app.index.event_count();
    page.deliver(vec![Failed("capture file: network error".into())]);
    assert!(page.app.stream_load.is_none());
    assert_eq!(page.app.index.event_count(), events, "what was read stays on screen");
    assert!(page.app.notice.as_deref().is_some_and(|n| n.contains("stopped arriving")), "{:?}", page.app.notice);
    assert!(page.app.held_stream.is_local() && !page.app.can_share(), "part of a file was offered to Share");
    assert!(!page.app.wants_live_repaint());

    // A file that never started arriving is the fetch's error, as before.
    let mut page = static_page();
    page.deliver(vec![Failed("capture file: missing.perfr.stream: 404".into())]);
    assert_eq!(page.app.error, "capture file: missing.perfr.stream: 404");
    assert_eq!(page.app.index.event_count(), 0);
}

#[test]
fn a_capture_file_that_ends_inside_a_frame_is_reported_when_it_ends() {
    use crate::net::StreamPiece::{Begin, Bytes, End};
    let file = batched_stream(4);
    let mut page = static_page();
    page.deliver(vec![Begin { total: None }, Bytes(file[..file.len() - 9].to_vec())]);
    assert!(page.app.notice.is_none(), "the rest may still be on its way: {:?}", page.app.notice);
    page.deliver(vec![End]);
    assert!(page.app.notice.as_deref().is_some_and(|n| n.contains("damaged")), "{:?}", page.app.notice);
    assert_eq!(page.app.index.event_count(), 3);
    assert!(page.app.stream_load.is_none());
}

#[test]
fn a_capture_file_saved_while_recording_does_not_record_while_it_arrives() {
    use crate::net::StreamPiece::{Begin, Bytes, End};
    let file = stream_saved_mid_capture(false);
    let mut page = static_page();
    page.deliver(vec![Begin { total: None }, Bytes(file[..file.len() - 4].to_vec())]);
    assert_eq!(page.app.index.event_count(), 1, "the status and the events are in");
    assert!(!page.app.status.capturing && !page.app.wants_live_repaint());
    page.deliver(vec![Bytes(file[file.len() - 4..].to_vec()), End]);
    assert!(!page.app.status.capturing && page.app.stream_load.is_none());
}

#[test]
fn a_capture_file_named_by_the_address_does_not_arrive_over_a_recording() {
    use crate::net::StreamPiece::{Begin, Bytes, End};
    let file = batched_stream(4);
    let mut busy = app();
    busy.apply_status(service_status(true));
    busy.accept_stream_pieces(of(1, vec![Begin { total: None }, Bytes(file.clone()), End]));
    busy.pump_stream_load();
    assert!(busy.stream_load.is_none() && !busy.held_stream.is_local(), "the file was opened over a capture");
    assert_eq!(busy.index.event_count(), 0);
    assert_eq!(busy.stop_requests, 0, "no stop was sent");
    assert_eq!(busy.dropped_capture_fetches, 1, "a file nobody will read went on downloading");
    assert!(busy.notice.as_deref().is_some_and(|n| n.contains("capture is running")), "{:?}", busy.notice);

    // A file the reader opens while another is still coming in takes its
    // place, and the rest of the first is not dealt into it.
    let mut page = static_page();
    page.deliver(vec![Begin { total: None }, Bytes(file[..file.len() / 2].to_vec())]);
    page.app.accept_stream(batched_stream(2));
    page.deliver(vec![Bytes(file[file.len() / 2..].to_vec()), End]);
    assert_eq!(page.app.index.event_count(), 2);
    assert!(page.app.notice.is_none(), "{:?}", page.app.notice);
    assert_eq!(page.app.held_stream.bytes(), Some(&batched_stream(2)));
}

#[test]
fn the_status_line_says_replaying_only_while_a_replay_runs() {
    let mut load = StreamLoad::new(1, Some(4_000_000), None);
    load.bytes = vec![0; 2_500_000];
    assert_eq!(load.progress_line(), "Loading the capture: 2.5 of 4.0 MB");
    // All of it down, and more than a frame can read: a file from the
    // cache. Nothing is being replayed.
    load.bytes = vec![0; 4_000_000];
    load.fed = 1_000_000;
    load.complete = true;
    assert_eq!(load.progress_line(), "Reading the capture: 1.0 of 4.0 MB");
    load.replay = Some(Replay { speed: 1.0, origin: None });
    assert_eq!(load.progress_line(), "Replaying the capture");
    // A length counted in compressed bytes is passed by what arrives.
    let mut load = StreamLoad::new(1, Some(1_000_000), None);
    load.bytes = vec![0; 2_500_000];
    assert_eq!(load.progress_line(), "Loading the capture: 2.5 MB");
}

#[test]
fn a_replay_says_when_the_frame_it_holds_back_is_due() {
    let mut replay = Replay { speed: 2.0, origin: None };
    assert_eq!(replay.due_in_s(Some((1e9, 1.5e9)), 10.0), None, "the clock has not started");
    assert!(replay.holds_back(Some((1e9, 1.5e9)), 10.0));
    // Half a second of capture at twice the speed: a quarter second.
    assert_eq!(replay.due_in_s(Some((1e9, 1.5e9)), 10.0), Some(0.25));
    assert_eq!(replay.due_in_s(Some((1e9, 1.5e9)), 10.2).map(|s| (s * 1000.0).round()), Some(50.0));
    assert_eq!(replay.due_in_s(Some((1e9, 1.5e9)), 11.0), Some(0.0), "overdue is now, not a time in the past");
}

#[test]
fn a_window_the_reader_chose_under_a_story_is_kept_when_the_file_is_all_in() {
    use crate::net::StreamPiece::{Begin, Bytes, End};
    let file = batched_stream(40);
    let cut = file.len() / 2;
    let mut page = static_page();
    page.app.story.load_demo();
    page.frames(2);
    page.deliver(vec![Begin { total: None }, Bytes(file[..cut].to_vec())]);
    page.frames(2);
    assert!(page.app.story.drives_camera());
    // The reader looks at something of their own choosing.
    let (first, _) = page.app.content_span().expect("events have a span");
    page.app.apply_zoom_window(first + 20_000_000.0, first + 30_000_000.0);
    let view = (page.app.t0, page.app.t1);
    page.frames(2);
    assert_eq!((page.app.t0, page.app.t1), view, "the window is the reader's while the file comes in");
    page.deliver(vec![Bytes(file[cut..].to_vec()), End]);
    page.frames(40);
    assert!(page.app.stream_load.is_none());
    assert_eq!(page.app.index.event_count(), 40);
    assert_eq!((page.app.t0, page.app.t1), view, "the story took the camera back at the file's last byte");

    // Left alone, the story has the camera to the end: the step is on the
    // whole capture, as it is over a file read in one go.
    let mut whole = static_page();
    whole.app.story.load_demo();
    whole.app.accept_stream(file.clone());
    whole.frames(40);
    let mut page = static_page();
    page.app.story.load_demo();
    page.frames(2);
    page.deliver(vec![Begin { total: None }, Bytes(file[..cut].to_vec())]);
    page.frames(2);
    page.deliver(vec![Bytes(file[cut..].to_vec()), End]);
    page.frames(40);
    assert_eq!((page.app.t0, page.app.t1), (whole.app.t0, whole.app.t1));
}

/// A capture with more tracks than fit, under a story that holds the
/// camera on its first step.
fn scrolling_page_under_a_story() -> Page {
    let mut page = many_thread_page(200);
    page.app.story.load_demo();
    page.frames(4);
    assert!(page.app.story.locks_layout(), "the story has the camera");
    assert!(page.app.vscroll_max > 0.0, "the lanes are taller than the view");
    assert_eq!(page.app.lane_scroll, 0.0, "the step is at the top of the lanes");
    page
}

fn over_the_lanes(page: &Page) -> Pos2 {
    Pos2::new(page.size.x - 80.0, page.size.y - 120.0)
}

#[test]
fn the_wheel_scrolls_the_lanes_under_a_story_and_they_stay() {
    let mut page = scrolling_page_under_a_story();
    let at = over_the_lanes(&page);
    page.frame(vec![Event::PointerMoved(at)]);
    page.frame(vec![wheel(-120.0)]);
    let scrolled = page.app.lane_scroll;
    assert!(scrolled > 0.0, "the wheel moved nothing");
    page.frames(30);
    assert!(page.app.lane_scroll >= scrolled, "the story put the lanes back: {scrolled} -> {}", page.app.lane_scroll);
    assert!(!page.app.story.locks_layout(), "the camera is the reader's after a scroll");

    // The story is still there: the next step takes the camera again.
    page.key(Key::CloseBracket);
    page.frames(2);
    assert!(page.app.story.locks_layout());
    assert!(page.texts.iter().any(|t| t.starts_with("2 / ")), "] is step 2: {:?}", page.texts);
}

#[test]
fn the_keys_scroll_the_lanes_under_a_story_and_they_stay() {
    let mut page = scrolling_page_under_a_story();
    page.key(Key::PageDown);
    let paged = page.app.lane_scroll;
    assert!(paged > 0.0, "Page Down moved nothing");
    page.frames(10);
    assert_eq!(page.app.lane_scroll, paged, "the story put the lanes back after Page Down");

    let mut page = scrolling_page_under_a_story();
    page.frame(vec![key_event(Key::ArrowDown, true)]);
    page.frames(10);
    page.frame(vec![key_event(Key::ArrowDown, false)]);
    let held = page.app.lane_scroll;
    assert!(held > 0.0, "holding Down moved nothing");
    page.frames(10);
    assert_eq!(page.app.lane_scroll, held, "the story put the lanes back after the Down key");
}

#[test]
fn the_scrollbar_scrolls_the_lanes_under_a_story_and_they_stay() {
    let mut page = scrolling_page_under_a_story();
    let grab = page.rect_of("lanes:scrollbar").expect("the scrollbar's handle").center();
    let to = grab + Vec2::new(0.0, 120.0);
    page.drag(grab, to);
    page.release(to);
    page.frames(2);
    let dragged = page.app.lane_scroll;
    assert!(dragged > 0.0, "the scrollbar moved nothing");
    page.frames(10);
    assert_eq!(page.app.lane_scroll, dragged, "the story put the lanes back after the scrollbar");
}

#[test]
fn a_fit_or_a_log_line_moves_the_window_under_a_story_and_it_stays() {
    // The demo's second step is a window on the middle of the capture.
    let mut page = scrolling_page_under_a_story();
    page.key(Key::CloseBracket);
    page.frames(120);
    let step = (page.app.t0, page.app.t1);
    let all = page.app.content_span().expect("events have a span");
    assert!(step.0 > all.0 && step.1 < all.1, "step 2 is inside the capture: {step:?} of {all:?}");

    // A double click on the ruler fits the capture.
    let ruler = page.rect_of("ruler").expect("the ruler");
    page.click(ruler.center());
    page.click(ruler.center());
    let fitted = (page.app.t0, page.app.t1);
    assert!(fitted.0 < step.0 && fitted.1 > step.1, "the double click fitted nothing: {fitted:?}");
    page.frames(10);
    assert_eq!((page.app.t0, page.app.t1), fitted, "the story took the window back after a fit");

    // A log line's time is centred, as a click on the line asks.
    let mut page = scrolling_page_under_a_story();
    page.key(Key::CloseBracket);
    page.frames(120);
    let step = (page.app.t0, page.app.t1);
    page.app.focus_log_time(all.0 as u64);
    let centred = (page.app.t0, page.app.t1);
    assert_ne!(centred, step);
    page.frames(10);
    assert_eq!((page.app.t0, page.app.t1), centred, "the story took the window back after a log line");
}

#[test]
fn a_story_with_no_steps_leaves_the_view_to_the_capture() {
    use crate::net::StreamPiece::{Begin, Bytes, End};
    let file = batched_stream(40);
    let mut page = static_page();
    page.app.story.load_demo();
    page.app.story.doc.as_mut().expect("the demo is a story").steps.clear();
    assert!(!page.app.story.drives_camera());
    page.deliver(vec![Begin { total: None }, Bytes(file[..file.len() / 2].to_vec())]);
    let so_far = page.app.content_span().expect("events have a span");
    assert_eq!((page.app.t0, page.app.t1), so_far, "nothing places the window, so it is the capture so far");
    page.deliver(vec![Bytes(file[file.len() / 2..].to_vec()), End]);
    let all = page.app.content_span().expect("events have a span");
    assert_eq!((page.app.t0, page.app.t1), all, "and the whole capture at its end");
}

#[test]
fn share_is_not_offered_a_file_that_is_no_longer_the_one_on_screen() {
    use crate::net::StreamPiece::{Begin, Bytes, End};
    let (mine, named) = (batched_stream(2), batched_stream(40));
    // The reader's own file is on screen, whole.
    let mut page = static_page();
    page.app.accept_stream(mine.clone());
    assert!(page.app.can_share());
    assert_eq!(page.app.dropped_capture_fetches, 1, "the file the address named can still arrive over it");
    // Another starts to arrive (a story names one).
    page.deliver_of(2, vec![Begin { total: None }, Bytes(named[..named.len() / 2].to_vec())]);
    assert!(page.app.held_stream.bytes().is_none(), "the first file is what Share would post under the second");
    assert!(!page.app.can_share());
    assert_eq!(page.app.share_tip(false), "The capture is still loading.");
    page.deliver_of(2, vec![Bytes(named[named.len() / 2..].to_vec()), End]);
    assert_eq!(page.app.held_stream.bytes(), Some(&named));
    assert!(page.app.can_share());
}

#[test]
fn a_second_file_that_is_not_there_leaves_the_first_arriving() {
    use crate::net::StreamPiece::{Begin, Bytes, End, Failed};
    let file = batched_stream(40);
    let cut = file.len() / 2;
    let mut page = static_page();
    page.deliver(vec![Begin { total: None }, Bytes(file[..cut].to_vec())]);
    // A second is asked for and its server says no.
    page.deliver_of(2, vec![Failed("capture file: other.perfr.stream: 404".into())]);
    assert!(page.app.stream_load.is_some(), "the file that was arriving was given up for one that is not there");
    assert_eq!(page.app.error, "capture file: other.perfr.stream: 404");
    page.deliver(vec![Bytes(file[cut..].to_vec()), End]);
    assert_eq!(page.app.index.event_count(), 40);
    assert_eq!(page.app.held_stream.bytes(), Some(&file));
    assert!(page.app.can_share());

    // One that is there takes the first's place when it is answered, and
    // what was still to come of the first is not dealt into it.
    let other = batched_stream(3);
    let mut page = static_page();
    page.deliver(vec![Begin { total: None }, Bytes(file[..cut].to_vec())]);
    page.deliver_of(2, vec![Begin { total: None }]);
    page.deliver(vec![Bytes(file[cut..].to_vec()), End]);
    assert!(page.app.stream_load.is_some());
    page.deliver_of(2, vec![Bytes(other.clone()), End]);
    assert_eq!(page.app.index.event_count(), 3);
    assert_eq!(page.app.held_stream.bytes(), Some(&other));
    assert!(page.app.notice.is_none(), "{:?}", page.app.notice);
}

#[test]
fn a_capture_file_with_a_frame_that_cannot_be_read_is_not_waited_for() {
    use crate::net::StreamPiece::{Begin, Bytes, End, Failed};
    let file = batched_stream(40);
    let cut = file.len() / 2;
    let whole_frames = {
        let mut page = static_page();
        page.deliver(vec![Begin { total: None }, Bytes(file[..cut].to_vec())]);
        (page.app.index.event_count(), page.app.stream_load.as_ref().expect("still arriving").fed)
    };
    // A header that no frame has, where the next frame should start.
    let damaged = [&file[..whole_frames.1], &[0xFF; 16][..]].concat();
    let mut page = static_page();
    page.deliver(vec![Begin { total: Some(file.len() as u64) }, Bytes(damaged)]);
    assert!(page.app.stream_load.is_none(), "the page waits for the rest of a file it cannot read");
    assert_eq!(page.app.dropped_capture_fetches, 1, "and goes on downloading it");
    assert_eq!(page.app.index.event_count(), whole_frames.0, "what was read before it stays");
    assert!(page.app.notice.as_deref().is_some_and(|n| n.contains("damaged")), "{:?}", page.app.notice);
    assert!(!page.app.can_share());
    assert_eq!(
        page.app.share_tip(false),
        "Only part of the capture arrived, so there is nothing to share. Reload the page to fetch it again."
    );
    page.frames(8);
    assert!(!page.next_frame_in().is_zero(), "a page with nothing more to read draws at the display's rate");
    // What was already on its way is not added, and its end is no news.
    let notice = page.app.notice.clone();
    page.app.error.clear();
    page.deliver(vec![Bytes(file[cut..].to_vec()), Failed("capture file: network error".into())]);
    assert_eq!(page.app.index.event_count(), whole_frames.0);
    assert_eq!((page.app.notice.clone(), page.app.error.as_str()), (notice, ""));
    page.deliver(vec![End]);
    assert_eq!(page.app.index.event_count(), whole_frames.0);
}

#[test]
fn a_download_the_reader_turned_away_from_is_stopped_and_its_end_is_not_an_error() {
    use crate::net::StreamPiece::{Begin, Bytes, Failed};
    let file = batched_stream(40);
    let mut page = static_page();
    page.deliver(vec![Begin { total: None }, Bytes(file[..file.len() / 2].to_vec())]);
    page.app.clear_everything();
    assert!(page.app.stream_load.is_none());
    assert_eq!(page.app.dropped_capture_fetches, 1, "the file went on downloading behind an empty page");
    page.deliver(vec![Failed("capture file: network error".into())]);
    assert_eq!(page.app.index.event_count(), 0);
    assert!(page.app.error.is_empty() && page.app.notice.is_none(), "{:?} {:?}", page.app.error, page.app.notice);
    assert_eq!(page.app.share_tip(false), "The capture is still loading.");
}

#[test]
fn a_file_is_read_only_for_as_long_as_it_is_the_capture() {
    use crate::net::StreamPiece::{Begin, Bytes, End};
    let file = batched_stream(40);
    let cut = file.len() / 2;
    let mut app = static_app();
    app.accept_stream_pieces(of(1, vec![Begin { total: None }, Bytes(file[..cut].to_vec())]));
    app.pump_stream_load();
    let events = app.index.event_count();
    // Something takes the capture's place and says so to the held stream
    // alone, which is where "a file is being read" is kept.
    app.held_stream.trace_opened();
    app.accept_stream_pieces(of(1, vec![Bytes(file[cut..].to_vec()), End]));
    app.pump_stream_load();
    assert!(app.stream_load.is_none());
    assert_eq!(app.index.event_count(), events, "the file's frames were added to what replaced it");
    assert_eq!(app.dropped_capture_fetches, 1);
}

/// A view goes instanced for one wide scope, and the scopes far under a
/// pixel then share an instance per pixel column, drawn as the longest of
/// them. One of the others, selected, still has to show as selected.
#[test]
fn a_selected_scope_that_shares_its_columns_instance_is_drawn_selected_on_its_own() {
    let scope = |start_ns: u64, duration_ns: u64, depth: u8| LiveEvent {
        start_ns,
        duration_ns,
        tid: 101,
        pid: 100,
        kind: perfr_live_event::kind::API_SCOPE,
        depth,
        extra: 0,
        _pad: 0,
        name_id: 7,
    };
    // A second-long scope, and under it 20,000 of 10 us, 50 us apart.
    let mut events = vec![scope(1_000, 1_000_000_000, 0)];
    events.extend((0..20_000u64).map(|i| scope(1_000 + i * 50_000, 10_000, 1)));
    let hidden = events[4_321];
    let mut page = Page::new();
    page.app.has_gpu = true;
    page.app.ingest(&capture_stream(status_frame(false, false), events)).expect("the stream decodes");
    page.frame(vec![]);
    page.frame(vec![]);
    let listed = page.app.last_instances.len();
    assert!(listed > 100 && listed < 5_000, "one instance a column, not one a scope: {listed}");
    let pick = ScopePick::from_event(hidden);
    assert!(!page.app.last_instances.iter().any(|i| pick.matches_instance(i)), "the scope has no instance of its own");

    page.app.selected = Some(pick);
    page.frame(vec![]);
    let own: Vec<&ScopeInstance> = page.app.last_instances.iter().filter(|i| pick.matches_instance(i)).collect();
    assert_eq!(own.len(), 1, "the selected scope got an instance");
    assert_eq!(own[0].flags, FLAG_SELECTED);
    // And it stays the one: a frame later it is not added again.
    page.frame(vec![]);
    assert_eq!(page.app.last_instances.iter().filter(|i| pick.matches_instance(i)).count(), 1);
}

// The viewer's own page: `Host::viewer()`, no service behind it and no
// sharing. `perfr-client` is the same page over a host that has both.

/// The viewer's page with a capture the reader opened.
fn loaded_viewer_app() -> PerfrLiveApp {
    let mut app = viewer_app();
    app.accept_stream(capture_stream(
        status_frame(false, false),
        vec![scope(100, 101, 5_000_000_000, 1_000_000, 7), scope(100, 101, 6_000_000_000, 1_000_000, 7)],
    ));
    app
}

#[test]
fn the_viewers_page_has_no_service_and_does_not_share() {
    let viewer = loaded_viewer_app();
    assert!(viewer.index.event_count() > 0, "the capture it was given is on screen");
    assert!(!viewer.has_service());
    assert!(!viewer.can_share());
    assert!(viewer.share_state().is_none(), "no Share button anywhere");
    // The same capture on the client's page.
    let mut client = app();
    client.accept_stream(capture_stream(status_frame(false, false), vec![scope(100, 101, 5_000_000_000, 1_000_000, 7)]));
    assert!(client.has_service());
    assert!(client.can_share());
}

#[test]
fn the_viewers_page_does_not_start_a_capture() {
    for start in [PerfrLiveApp::start_record, PerfrLiveApp::start_demo_path, PerfrLiveApp::start_bench] {
        let mut app = loaded_viewer_app();
        let view = (app.t0, app.t1);
        start(&mut app);
        assert!(!app.recording, "nothing answers a start, so nothing ever ends it");
        assert_eq!((app.t0, app.t1), view);
        assert!(!app.wants_live_repaint());
    }
}

#[test]
fn the_viewers_bar_opens_files_and_has_nothing_to_record() {
    let mut page = Page::viewer();
    page.frames(3);
    assert!(page.shows("Open"), "a page with nothing loaded offers to open a file: {:?}", page.texts);
    assert!(page.shows("No capture"), "{:?}", page.texts);
    assert!(!page.texts.iter().any(|t| t.contains("Record") || t.contains("process")), "{:?}", page.texts);
    assert!(page.rect_of("Record").is_none(), "{:?}", page.labels());
    assert!(page.rect_of("Share").is_none(), "{:?}", page.labels());
    let more = page.rect_of("More").expect("the bar keeps More");
    page.click(more.center());
    page.frames(2);
    let labels = page.labels();
    assert!(labels.iter().any(|l| l == "Report"), "the More menu is open: {labels:?}");
    for absent in ["Presets", "Benchmark", "Share"] {
        assert!(!labels.iter().any(|l| l == absent), "{absent} is offered with no service: {labels:?}");
    }
    assert!(!page.shows("Demo"), "{:?}", page.texts);
    // The client's bar, for contrast, records.
    let mut client = Page::new();
    client.frames(3);
    assert!(client.rect_of("Record").is_some(), "{:?}", client.labels());
}

#[test]
fn a_viewer_opened_on_a_capture_address_shows_that_capture_and_no_open_button() {
    let mut page = Page::viewer();
    page.app.static_capture = Some("capture.perfr.stream".into());
    page.frames(3);
    assert!(!page.shows("Open"), "{:?}", page.texts);
    assert!(page.rect_of("Record").is_none());
}

#[test]
fn the_viewers_report_has_no_functions_tab() {
    let open_report = |page: &mut Page| {
        page.app.report_open = true;
        page.app.report_collapsed = false;
        page.frames(3);
    };
    let mut viewer = Page::viewer();
    viewer.app.accept_stream(capture_stream(status_frame(false, false), vec![scope(100, 101, 5_000_000_000, 1_000_000, 7)]));
    open_report(&mut viewer);
    assert!(viewer.shows("Flat"), "the report is open: {:?}", viewer.texts);
    assert!(!viewer.shows("Functions"), "Functions lists what a service indexed: {:?}", viewer.texts);
    assert!(!viewer.shows("Compare"), "comparing is the service's work: {:?}", viewer.texts);
    let mut saved = Page::with(|app| *app = loaded_static_app());
    open_report(&mut saved);
    assert!(saved.shows("Flat") && !saved.shows("Functions") && !saved.shows("Compare"));
    let mut client = Page::new();
    open_report(&mut client);
    assert!(client.shows("Functions"), "{:?}", client.texts);
    assert!(client.shows("Compare"), "{:?}", client.texts);
}

#[test]
fn the_viewers_inspector_has_no_process_ring_or_service_status() {
    let inspect = |page: &mut Page| {
        page.app.open_right_tab(ReportTab::Inspector);
        page.frames(3);
    };
    let mut viewer = Page::viewer();
    inspect(&mut viewer);
    assert!(viewer.shows("VIEWER"), "the inspector is open: {:?}", viewer.texts);
    for absent in ["PROCESS", "RING / SPILL", "Waiting for /api/status…"] {
        assert!(!viewer.shows(absent), "{absent} is shown with no service");
    }
    let mut client = Page::new();
    inspect(&mut client);
    for present in ["PROCESS", "RING / SPILL", "Waiting for /api/status…"] {
        assert!(client.shows(present), "{present} is missing from the client: {:?}", client.texts);
    }
}

#[test]
fn the_viewer_says_why_it_cannot_open_a_capture_bundle() {
    let mut page = Page::viewer();
    page.drop_file("capture.perfr.zip", b"PK\x03\x04");
    assert!(page.app.error.contains("opened by the perfr service"), "{:?}", page.app.error);
    assert!(!page.app.import_pending, "nothing will ever answer the import");
    // A stream file is the viewer's own to open.
    let mut page = Page::viewer();
    page.drop_file(
        "capture.perfr.stream",
        &capture_stream(status_frame(false, false), vec![scope(100, 101, 5_000_000_000, 1_000_000, 7)]),
    );
    assert!(page.app.error.is_empty(), "{:?}", page.app.error);
    assert!(page.app.index.event_count() > 0);
}

#[test]
#[cfg(not(target_arch = "wasm32"))]
fn native_paths_and_path_only_drops_load_the_same_capture() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../web/demo/sample.perfr.stream");
    let mut viewer = viewer_app();
    viewer.open_path(&path);
    assert!(viewer.error.is_empty(), "{}", viewer.error);
    assert!(viewer.index.event_count() > 0);

    // Winit supplies a path, without the browser's name or bytes.
    let mut page = Page::viewer();
    page.run(RawInput {
        dropped_files: vec![egui::DroppedFile {
            path: Some(path),
            ..Default::default()
        }],
        ..Default::default()
    });
    assert!(page.app.error.is_empty(), "{}", page.app.error);
    assert_eq!(page.app.index.event_count(), viewer.index.event_count());
}

#[test]
#[cfg(not(target_arch = "wasm32"))]
fn native_open_reports_missing_files_and_unsupported_bundles() {
    let mut viewer = viewer_app();
    let missing = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("does-not-exist.perfr.stream");
    viewer.open_path(&missing);
    assert!(viewer.error.contains("does-not-exist.perfr.stream"));
    assert_eq!(viewer.index.event_count(), 0);

    viewer.open_path(std::path::Path::new("capture.perfr.zip"));
    assert!(viewer.error.contains("opened by the perfr service"), "{}", viewer.error);
    assert!(!viewer.import_pending);
}

/// A connected page in the middle of a capture: scopes of 1 ms back to back
/// on three threads from `1 s`, `per_thread` on each, as the socket brought
/// them.
fn capturing_page(per_thread: u64) -> Page {
    let mut page = Page::with(|app| {
        app.apply_status(service_status(true));
        feed(app, &[hello(), LiveFrame::CaptureStarted { pid: 100, start_ns: 1_000_000_000 }]);
        for tid in [101, 102, 103] {
            let events = (0..per_thread).map(|i| scope(100, tid, 1_000_000_000 + i * 1_000_000, 1_000_000, 7)).collect();
            feed(app, &[LiveFrame::EventBatch { events }]);
        }
        app.apply_status(StatusJson { capture_start_ns: 1_000_000_000, events_live: 3 * per_thread, ..service_status(true) });
    });
    page.frames(2);
    assert_eq!(page.app.index.event_count() as u64, 3 * per_thread);
    page
}

/// The status of [`capturing_page`]'s service after its ring dropped what
/// ended before `cut_ns`.
fn ring_dropped(cut_ns: u64, capturing: bool) -> StatusJson {
    StatusJson { capture_start_ns: 1_000_000_000, evicted_before_ns: cut_ns, dropped: 1, events_live: 1, ..service_status(capturing) }
}

#[test]
fn the_page_drops_what_the_services_ring_dropped() {
    let mut page = capturing_page(1_000);
    let held_end = |page: &Page| page.app.index.lanes().flat_map(|(_, l)| l.events().iter().map(|e| e.end_ns())).min().unwrap();
    // A second of capture held, and the ring says the first 2% went: not
    // worth a walk of the lanes while the capture runs.
    page.app.apply_status(ring_dropped(1_020_000_000, true));
    page.frames(3);
    assert_eq!(page.app.index.event_count(), 3_000);
    // A fifth of it: dropped, on every lane, and the timeline begins
    // there. The scope that ends at the cut itself did not end before it.
    page.app.apply_status(ring_dropped(1_200_000_000, true));
    page.frames(3);
    assert_eq!(page.app.index.event_count(), 3 * 801);
    assert_eq!(held_end(&page), 1_200_000_000);
    assert_eq!(page.app.eviction, Eviction { done_ns: 1_200_000_000, pass: None });
    assert_eq!(page.app.content_span().map(|(a, _)| a), Some(1_199_000_000.0));
    // Twenty milliseconds more is again too little, until the capture ends:
    // what is on screen is then what a save holds.
    page.app.apply_status(ring_dropped(1_220_000_000, true));
    page.frames(3);
    assert_eq!(page.app.index.event_count(), 3 * 801);
    page.app.apply_status(ring_dropped(1_220_000_000, false));
    page.frames(3);
    assert_eq!(page.app.index.event_count(), 3 * 781);
    assert_eq!(held_end(&page), 1_220_000_000);
}

#[test]
fn a_pass_over_many_lanes_is_spread_over_frames_and_ends_where_one_pass_would() {
    let mut page = Page::with(|app| {
        app.apply_status(service_status(true));
        feed(app, &[hello(), LiveFrame::CaptureStarted { pid: 100, start_ns: 1_000_000_000 }]);
        // More events than one frame visits, on lanes of 100 000.
        for tid in 0..24u32 {
            let events = (0..100_000u64).map(|i| scope(100, 200 + tid, 1_000_000_000 + i * 10_000, 10_000, 7)).collect();
            feed(app, &[LiveFrame::EventBatch { events }]);
        }
    });
    page.frames(1);
    assert_eq!(page.app.index.event_count(), 2_400_000);
    page.app.apply_status(ring_dropped(1_500_000_000, true));
    page.frames(1);
    let after_one = page.app.index.event_count();
    assert!(page.app.eviction.pass.is_some(), "one frame was enough for {} events", 2_400_000 - after_one);
    assert!(after_one < 2_400_000 && after_one > 24 * 50_001, "{after_one}");
    page.frames(4);
    assert_eq!(page.app.index.event_count(), 24 * 50_001);
    assert_eq!(page.app.eviction, Eviction { done_ns: 1_500_000_000, pass: None });
}

#[test]
fn what_one_ring_dropped_says_nothing_about_the_next_capture_or_a_file() {
    let mut page = capturing_page(1_000);
    page.app.apply_status(ring_dropped(1_500_000_000, true));
    page.frames(3);
    assert_eq!(page.app.index.event_count(), 3 * 501);
    // The service opens a capture stored earlier, whose times are before
    // that cut. The last status is still the old ring's.
    feed(&mut page.app, &[
        hello(),
        LiveFrame::CaptureStarted { pid: 100, start_ns: 1_000_000 },
        LiveFrame::EventBatch { events: (0..500).map(|i| scope(100, 101, 1_000_000 + i * 1_000, 1_000, 7)).collect() },
    ]);
    assert_eq!(page.app.eviction, Eviction::default());
    assert_eq!(page.app.status.evicted_before_ns, 0);
    page.frames(5);
    assert_eq!(page.app.index.event_count(), 500);

    // A file on the page is not the service's capture, whatever its ring says.
    let mut page = Page::with(|app| {
        app.apply_status(service_status(false));
        app.accept_stream(capture_stream(status_frame(false, false), (0..500).map(|i| scope(100, 101, 5_000 + i * 1_000, 1_000, 7)).collect()));
    });
    page.app.apply_status(ring_dropped(u64::MAX, false));
    page.frames(5);
    assert_eq!(page.app.index.event_count(), 500);
}

#[test]
fn the_size_of_the_capture_as_a_stream_is_beside_the_timer() {
    let mut page = capturing_page(100);
    assert!(page.text_rect("12.4 MB").is_none());
    page.app.apply_status(StatusJson {
        capture_start_ns: 1_000_000_000,
        events_live: 300,
        stream_bytes: 12_440_000,
        ring_bytes: 500_000_000,
        ..service_status(true)
    });
    page.frames(2);
    let size = page.text_rect("12.4 MB").expect("the size is on the bar");
    let timer = page.rect_of("Timer").expect("the timer is on the bar");
    assert!(size.left() >= timer.right() && size.left() - timer.right() < 60.0, "timer {timer:?}, size {size:?}");
    assert_eq!(size.center().y.round(), timer.center().y.round());
    assert_eq!(page.app.capture_size(), Some(CaptureSize { bytes: 12_440_000, ring_bytes: 500_000_000, full: false }));
    // At the ring's size it stays there, and says the ring is full.
    page.app.apply_status(StatusJson {
        capture_start_ns: 1_000_000_000,
        events_live: 300,
        stream_bytes: 499_950_000,
        ring_bytes: 500_000_000,
        evicted_before_ns: 1_000_000_001,
        ..service_status(true)
    });
    page.frames(2);
    assert!(page.text_rect("499.9 MB").is_some() || page.text_rect("500.0 MB").is_some());
    assert!(page.app.capture_size().unwrap().full);
    // Stopped, it is still what a save would weigh.
    page.app.apply_status(StatusJson { events_live: 300, stream_bytes: 499_950_000, ring_bytes: 500_000_000, ..service_status(false) });
    page.frames(2);
    assert!(page.app.capture_size().is_some());
    // Nothing captured, nothing to weigh; and a file on screen is not the
    // service's capture.
    page.app.apply_status(StatusJson { events_live: 0, stream_bytes: 150, ..service_status(false) });
    assert_eq!(page.app.capture_size(), None);
    let mut app = loaded_static_app();
    app.status = StatusJson { events_live: 300, stream_bytes: 12_440_000, ..service_status(false) };
    assert_eq!(app.capture_size(), None);
}

#[test]
fn the_ring_size_is_typed_in_megabytes_and_kept_for_the_next_start() {
    let mut page = inspector_page();
    page.app.server_settings = Some(serde_json::json!({ "auto_unhook": true, "ring_buffer_bytes": 500_000_000u64 }));
    page.app.apply_status(StatusJson { ring_bytes: 500_000_000, ..service_status(false) });
    page.frames(2);
    assert_eq!(page.app.ring_mb, "500");
    assert!(page.text_rect("500").is_some(), "the ring size in megabytes is in its box");
    // As typed in the box.
    page.app.ring_mb = "250".into();
    page.app.config_edited = true;
    page.frames(1);
    let typed_bytes = 250_000_000u64;
    let apply = page.rect_of("Apply").expect("the Inspector has Apply");
    page.click(apply.center());
    let saved = page.app.server_settings.as_ref().unwrap();
    assert_eq!(saved["ring_buffer_bytes"], typed_bytes, "the size is saved with the other settings");
    assert_eq!(saved["auto_unhook"], true);
    assert!(!page.app.config_edited);
    // Something that is not a size is said, and not sent.
    page.app.ring_mb = "lots".into();
    page.app.config_edited = true;
    page.frames(1);
    let apply = page.rect_of("Apply").expect("the Inspector has Apply");
    page.click(apply.center());
    assert!(page.app.error.contains("megabytes"), "{:?}", page.app.error);
    assert_eq!(page.app.server_settings.as_ref().unwrap()["ring_buffer_bytes"], typed_bytes);
}

#[test]
fn one_lane_holds_no_more_than_its_limit_however_much_room_the_page_has() {
    let mut page = capturing_page(10_000);
    // One thread goes on alone: 30 000 events in its lane, 50 000 held.
    let events = (10_000..30_000u64).map(|i| scope(100, 101, 1_000_000_000 + i * 1_000_000, 1_000_000, 7)).collect();
    feed(&mut page.app, &[LiveFrame::EventBatch { events }]);
    page.frames(4);
    assert_eq!(page.app.index.event_count(), 50_000, "inside the page's limit nothing goes");
    page.app.lane_event_cap = 20_000;
    page.frames(4);
    // Nine tenths of the limit are left in it, the newest.
    let (largest, first_end, latest_end) = page.app.index.largest_lane().unwrap();
    assert_eq!(largest, 18_000);
    assert_eq!(latest_end, 1_000_000_000 + 30_000 * 1_000_000);
    assert_eq!(first_end, 1_000_000_000 + 12_001 * 1_000_000);
    // What goes is what ended before a time, on every lane, so the timeline
    // begins at one time: the threads that stopped at 10 s have nothing left.
    assert_eq!(page.app.index.event_count(), 18_000);
    page.frames(6);
    assert_eq!(page.app.index.event_count(), 18_000);
}

#[test]
fn a_page_holds_no_more_events_than_it_has_room_for_whatever_the_ring_holds() {
    let mut page = capturing_page(10_000);
    assert_eq!(page.app.index.event_count(), 30_000);
    // The ring has dropped nothing; the page's own limit is two thirds of
    // what it was sent.
    page.app.page_event_cap = 20_000;
    page.frames(4);
    let held = page.app.index.event_count();
    assert!((17_000..=19_000).contains(&held), "nine tenths of the limit, give or take the estimate: {held}");
    assert!(page.app.eviction.done_ns > page.app.status.evicted_before_ns);
    // The newest are the ones kept.
    let last = page.app.index.lanes().flat_map(|(_, l)| l.events().iter().map(|e| e.end_ns())).max().unwrap();
    assert_eq!(last, 1_000_000_000 + 10_000 * 1_000_000);
    // Inside the limit nothing more goes, however long it stays there.
    page.frames(6);
    assert_eq!(page.app.index.event_count(), held);
    // More arrives and takes it over again.
    let events = (10_000..13_000u64).map(|i| scope(100, 101, 1_000_000_000 + i * 1_000_000, 1_000_000, 7)).collect();
    feed(&mut page.app, &[LiveFrame::EventBatch { events }]);
    assert!(page.app.index.event_count() > 20_000);
    page.frames(4);
    assert!(page.app.index.event_count() <= 20_000);
    // A ring that drops further than that is followed as before: only the
    // thread that went on past 12.5 s has anything left.
    page.app.apply_status(ring_dropped(12_500_000_000, false));
    page.frames(4);
    assert_eq!(page.app.index.event_count(), 1_501);
}

/// A capture with the health track and two processes, the health track's
/// rows first. `target` is the pid the capture says it is of, 0 for none.
fn health_capture(target: u32, health_name: &str) -> Vec<LiveFrame> {
    use perfr_live_event::health;
    let lane = health::lane_by_id(health::lane::CPU).unwrap();
    let mut events = vec![LiveEvent::from_value(1_000_000_000, health::PID, lane.group, lane.id, 1.0)];
    events.extend((0..64u64).map(|i| scope(100, 1, 1_000_000_000 + i * 1_000_000, 500_000, 7)));
    events.push(scope(200, 2, 1_000_000_000, 500_000, 7));
    vec![
        hello(),
        LiveFrame::CaptureStarted { pid: target, start_ns: 1_000_000_000 },
        LiveFrame::ProcessName { pid: health::PID, name: health_name.into() },
        LiveFrame::ProcessName { pid: 100, name: "game".into() },
        LiveFrame::ProcessName { pid: 200, name: "helper".into() },
        LiveFrame::InternedString { id: lane.id, text: lane.name.into() },
        LiveFrame::InternedString { id: 7, text: "work".into() },
        LiveFrame::EventBatch { events },
    ]
}

/// The process headers on the rail, top to bottom.
fn process_headers(page: &Page) -> Vec<u32> {
    use perfr_live_event::health;
    let mut tops: Vec<(f32, u32)> = [health::PID, 100, 200]
        .into_iter()
        .filter_map(|pid| page.rect_of(&format!("row:process:{pid}")).map(|r| (r.top(), pid)))
        .collect();
    tops.sort_by(|a, b| a.0.total_cmp(&b.0));
    tops.into_iter().map(|(_, pid)| pid).collect()
}

#[test]
fn the_health_track_is_under_the_target_and_under_the_leading_process_of_a_file() {
    use perfr_live_event::health;
    // The quieter process is the target: the health track is under it.
    let mut page = Page::with(|app| {
        app.apply_status(service_status(true));
        feed(app, &health_capture(200, health::PROCESS_NAME));
    });
    page.frames(3);
    assert_eq!(process_headers(&page), [200, health::PID, 100]);
    // A page with no service behind it, reading a stream that has its
    // start frame: the target that frame names is all there is to go by.
    let mut page = Page::with(|app| feed(app, &health_capture(200, health::PROCESS_NAME)));
    page.frames(3);
    assert_eq!(process_headers(&page), [200, health::PID, 100]);
    // A capture that names no target: under the process that leads the
    // rail, not above it.
    let mut page = Page::with(|app| feed(app, &health_capture(0, health::PROCESS_NAME)));
    page.frames(3);
    assert_eq!(process_headers(&page), [100, health::PID, 200]);
    // The process picked here is not in the capture on screen: the
    // capture's own target leads, with the health track under it.
    let mut page = Page::with(|app| {
        app.apply_status(service_status(true));
        app.selected_pid = Some(4242);
        feed(app, &health_capture(200, health::PROCESS_NAME));
    });
    page.frames(3);
    assert_eq!(process_headers(&page), [200, health::PID, 100]);
}

#[test]
fn a_capture_from_before_the_health_track_was_renamed_shows_the_name_it_has_now() {
    use perfr_live_event::health;
    let mut page = Page::with(|app| feed(app, &health_capture(100, health::FORMER_PROCESS_NAME)));
    page.frames(3);
    assert_eq!(page.app.process_display_name(health::PID), "Node Health");
    assert_eq!(page.app.process_display_name(100), "game");
    // What was written against the old name still finds the track.
    let asked = page.app.process_asked_names(health::PID);
    assert_eq!(asked.lines().collect::<Vec<_>>(), ["Node Health", "machine health"]);
    assert_eq!(page.app.process_asked_names(100), "game");
}

#[test]
fn the_triangle_of_a_health_group_folds_its_graphs() {
    use perfr_live_event::health;
    let mut page = Page::with(|app| {
        app.apply_status(service_status(true));
        let mut frames = vec![
            hello(),
            LiveFrame::ProcessName { pid: health::PID, name: health::PROCESS_NAME.into() },
            LiveFrame::CaptureStarted { pid: 100, start_ns: 1_000_000_000 },
        ];
        for (tid, name) in health::GROUPS {
            frames.push(LiveFrame::ThreadName { pid: health::PID, tid: *tid, name: (*name).into() });
        }
        let lanes = [health::lane::CPU, health::lane::CPU_PRESSURE, health::lane::MEMORY_USED, health::lane::DISK_READ];
        let mut events = Vec::new();
        for id in lanes {
            let lane = health::lane_by_id(id).unwrap();
            frames.push(LiveFrame::InternedString { id: lane.id, text: lane.name.into() });
            for i in 0..4u64 {
                events.push(LiveEvent::from_value(1_000_000_000 + i * 500_000_000, health::PID, lane.group, lane.id, i as f32));
            }
        }
        frames.push(LiveFrame::EventBatch { events });
        feed(app, &frames);
    });
    page.frames(3);
    // How many graphs each group shows on the rail.
    let graphs = |page: &Page| {
        [health::group::CPU, health::group::MEMORY, health::group::IO].map(|group| {
            let label = format!("row:lane:{}:{group}:{}", health::PID, perfr_live_event::kind::VALUE);
            let rects: Vec<serde_json::Value> = serde_json::from_str(&page.app.ui_readout).unwrap();
            rects.iter().filter(|r| r[0].as_str() == Some(label.as_str())).count()
        })
    };
    let header = |page: &Page, group: u32| page.rect_of(&format!("row:thread:{}:{group}", health::PID)).expect("the group has a header");
    let triangle = |page: &Page, group: u32| {
        page.rect_of(&format!("fold:thread:{}:{group}", health::PID)).expect("the group has a triangle").center()
    };
    assert_eq!(graphs(&page), [2, 1, 1]);
    let memory_y = header(&page, health::group::MEMORY).top();

    // cpu: its two graphs go, and memory moves up under it.
    let at = triangle(&page, health::group::CPU);
    page.click(at);
    page.frames(2);
    assert_eq!(graphs(&page), [0, 1, 1]);
    assert!(header(&page, health::group::MEMORY).top() < memory_y);
    // io too, and memory is as it was.
    let at = triangle(&page, health::group::IO);
    page.click(at);
    page.frames(2);
    assert_eq!(graphs(&page), [0, 1, 0]);
    // Open again: the graphs are back.
    let at = triangle(&page, health::group::CPU);
    page.click(at);
    page.frames(2);
    assert_eq!(graphs(&page), [2, 1, 0]);
    assert_eq!(header(&page, health::group::MEMORY).top(), memory_y);
}

#[test]
fn the_bar_keeps_more_and_the_fullscreen_button_at_its_right_end_on_every_page() {
    // A capture running on a service's page, with a size beside the timer.
    fn capturing_with_size() -> Page {
        let mut page = capturing_page(100);
        page.app.apply_status(StatusJson {
            capture_start_ns: 1_000_000_000,
            events_live: 300,
            stream_bytes: 123_400_000,
            ring_bytes: 500_000_000,
            ..service_status(true)
        });
        page
    }
    let kinds: [(&str, fn() -> Page); 5] = [
        ("the viewer's own page", Page::viewer),
        ("a service's page", Page::new),
        ("a page opened on a capture's address", || Page::with(|app| *app = loaded_static_app())),
        ("a capture running", || capturing_page(100)),
        ("a capture running, with its size", capturing_with_size),
    ];
    for (kind, make) in kinds {
        // From the narrowest page that has the wide bar.
        for width in [841.0, 900.0, 1000.0, 1280.0, 1920.0] {
            let mut page = make().sized(width, 800.0);
            page.frames(3);
            assert!(!page.app.was_narrow);
            let at = format!("{kind}, {width} wide");
            let more = page.rect_of("More").unwrap_or_else(|| panic!("More: {at}"));
            let full = page.rect_of("Fullscreen").unwrap_or_else(|| panic!("the fullscreen button: {at}"));
            // Both whole and on the page, the button last.
            assert!(more.left() > 0.0 && more.right() < full.left(), "{at}: More {more:?}, fullscreen {full:?}");
            assert!(full.width() >= 28.0 && full.right() <= width, "{at}: fullscreen {full:?}");
            assert!(width - full.right() < 16.0, "{at}: the button is at the edge: {full:?}");
            assert_eq!(more.center().y, full.center().y, "{at}");
            // The timer and the size are left of More, in that order.
            let timer = page.rect_of("Timer");
            let size = page.rect_of("Size");
            if let Some(timer) = timer {
                assert!(timer.right() <= more.left(), "{at}: timer {timer:?}, More {more:?}");
            }
            if let Some(size) = size {
                let timer = timer.unwrap_or_else(|| panic!("a size without a timer: {at}"));
                assert!(timer.right() <= size.left() && size.right() <= more.left(), "{at}: {timer:?} {size:?} {more:?}");
            }
            assert_eq!(size.is_some(), kind.ends_with("with its size"), "{at}");
            // With room to spare the status line ends where they begin.
            if width >= 1280.0 {
                let status = page.rect_of("Symbols").unwrap_or_else(|| panic!("the status line: {at}"));
                let first = size.or(timer).unwrap_or(more);
                assert!(status.width() > 100.0 && status.right() <= first.left(), "{at}: status {status:?}, then {first:?}");
            }
            // The button works where it is.
            assert!(!page.app.fullscreen);
            page.click(full.center());
            assert!(page.app.fullscreen, "{at}: a click on the button did nothing");
        }
    }
}

#[test]
fn a_page_with_no_service_to_ask_keeps_no_room_for_a_capture_size() {
    // The status line of a page opened on a capture's address runs up to
    // the timer's slot, as the viewer's own does: the two bars end alike.
    let end = |mut page: Page| {
        page.frames(3);
        (page.rect_of("Symbols").expect("the status line").right(), page.rect_of("More").expect("More").left())
    };
    let viewer = end(Page::viewer());
    let on_address = end(Page::with(|app| *app = loaded_static_app()));
    assert!((viewer.0 - on_address.0).abs() <= 1.0 && viewer.1 == on_address.1, "{viewer:?}, {on_address:?}");
    // A service's page keeps the slot, empty, before its first capture.
    let service = end(Page::new());
    assert_eq!(service.1, viewer.1);
    assert!(service.0 < viewer.0 - 50.0, "service {service:?}, viewer {viewer:?}");
}

#[test]
fn a_capture_shared_with_deflated_batches_opens_like_any_other() {
    use perfr_live_protocol::{encode_event_batch_with, encode_frame, WireFormat};
    let events: Vec<LiveEvent> =
        (0..5_000u64).map(|i| scope(100, 101, 5_000_000_000 + i * 1_000_000, 900_000 + (i * 7919) % 50_000, 7)).collect();
    let mut sizes = Vec::new();
    for wire in [WireFormat::Packed, WireFormat::Deflate] {
        let mut bytes = stream(&[
            hello(),
            LiveFrame::InternedString { id: 7, text: "work".into() },
            LiveFrame::ProcessName { pid: 100, name: "target".into() },
            LiveFrame::ThreadName { pid: 100, tid: 101, name: "main".into() },
            status_frame(false, false),
        ]);
        for batch in events.chunks(2_048) {
            bytes.extend_from_slice(&encode_event_batch_with(batch, wire));
        }
        bytes.extend_from_slice(&encode_frame(&LiveFrame::CaptureFinished));
        sizes.push(bytes.len());
        // The page a share's address opens.
        let mut app = static_app();
        app.accept_stream(bytes);
        assert!(app.error.is_empty(), "{wire:?}: {}", app.error);
        assert_eq!(app.index.event_count(), 5_000, "{wire:?}");
        assert_eq!(app.content_span(), Some((5_000_000_000.0, events.last().unwrap().end_ns() as f64)), "{wire:?}");
        assert!(app.can_share(), "{wire:?}");
    }
    assert!(sizes[1] < sizes[0], "deflated {} packed {}", sizes[1], sizes[0]);
}

/// Puts the default colour scheme back when a test that switched it ends,
/// passed or not: the scheme is the process's, and the next test's too.
struct DefaultSchemeAfter;

impl Drop for DefaultSchemeAfter {
    fn drop(&mut self) {
        perfr_live_event::theme::restore_default();
    }
}

/// The colours of what the timeline last collected, in order.
fn instance_colours(page: &Page) -> Vec<u32> {
    page.app.last_instances.iter().map(|i| i.color).collect()
}

#[test]
fn a_new_colour_scheme_is_drawn_at_once_on_a_view_that_holds_still() {
    let _scheme = crate::theme::scheme_lock();
    let _restore = DefaultSchemeAfter;
    // Scopes drawn one by one.
    let mut page = two_name_page();
    assert_eq!(page.app.last_lod, perfr_live_render::TimelineLod::Instanced);
    page.frames(3);
    assert_eq!(upload_mode_of(&page), "Skip", "a still view is kept");
    let view = (page.app.t0, page.app.t1);
    let nord = instance_colours(&page);
    assert!(!nord.is_empty());

    let ctx = page.ctx.clone();
    page.app.set_color_scheme("dracula", &ctx);
    page.frames(1);
    assert_eq!(upload_mode_of(&page), "Full", "the scheme changed and the timeline was kept as it was");
    let dracula = instance_colours(&page);
    assert_eq!(dracula.len(), nord.len());
    assert_ne!(dracula, nord, "the scopes are still in the old scheme's colours");
    assert_eq!((page.app.t0, page.app.t1), view, "nothing else moved");
    // Drawn once: the view is kept again from the next frame.
    page.frames(2);
    assert_eq!(upload_mode_of(&page), "Skip");
    assert_eq!(instance_colours(&page), dracula);
    // They are the colours a page that started in that scheme collects.
    let fresh = two_name_page();
    assert_eq!(instance_colours(&fresh), dracula);

    // And back.
    page.app.set_color_scheme("nord", &ctx);
    page.frames(1);
    assert_eq!(upload_mode_of(&page), "Full");
    assert_eq!(instance_colours(&page), nord);
}

#[test]
fn a_new_colour_scheme_rasterizes_a_zoomed_out_view_again() {
    let _scheme = crate::theme::scheme_lock();
    let _restore = DefaultSchemeAfter;
    let mut page = zoomed_out_page(6, 40_000);
    page.frames(3);
    let drawn = page.app.column_rasters;
    page.frames(3);
    assert_eq!(page.app.column_rasters, drawn, "a still view is not drawn again");

    let ctx = page.ctx.clone();
    page.app.set_color_scheme("dracula", &ctx);
    page.frames(1);
    assert_eq!(page.app.column_rasters, drawn + 1, "the columns are still the old scheme's");
    page.frames(3);
    assert_eq!(page.app.column_rasters, drawn + 1, "and they are drawn once");
}

/// A capture of `game` (100) with three named threads and a busier fourth,
/// and of `helper` (200). `tail` goes after the events.
fn ordered_capture(tail: Vec<LiveFrame>) -> Vec<LiveFrame> {
    let mut events: Vec<LiveEvent> = [101, 102, 103].iter().map(|t| scope(100, *t, 1_000_000_000, 500_000, 7)).collect();
    events.extend((0..32u64).map(|i| scope(100, 104, 1_000_000_000 + i * 1_000_000, 500_000, 7)));
    events.push(scope(200, 2, 1_000_000_000, 500_000, 7));
    let mut frames = vec![
        hello(),
        LiveFrame::CaptureStarted { pid: 100, start_ns: 1_000_000_000 },
        LiveFrame::ProcessName { pid: 100, name: "game".into() },
        LiveFrame::ProcessName { pid: 200, name: "helper".into() },
        LiveFrame::ThreadName { pid: 100, tid: 101, name: "main".into() },
        LiveFrame::ThreadName { pid: 100, tid: 102, name: "render".into() },
        LiveFrame::ThreadName { pid: 100, tid: 103, name: "audio".into() },
        LiveFrame::ThreadName { pid: 100, tid: 104, name: "worker".into() },
        LiveFrame::ThreadName { pid: 200, tid: 2, name: "main".into() },
        LiveFrame::InternedString { id: 7, text: "work".into() },
        LiveFrame::EventBatch { events },
    ];
    frames.extend(tail);
    frames
}

/// The rows named `row:<kind>:<ids>` for each of `ids`, top to bottom.
fn rows_in_order(page: &Page, kind: &str, ids: &[&str]) -> Vec<String> {
    let mut tops: Vec<(f32, String)> =
        ids.iter().filter_map(|id| page.rect_of(&format!("row:{kind}:{id}")).map(|r| (r.top(), id.to_string()))).collect();
    tops.sort_by(|a, b| a.0.total_cmp(&b.0));
    tops.into_iter().map(|(_, id)| id).collect()
}

fn game_threads(page: &Page) -> Vec<String> {
    rows_in_order(page, "thread", &["100:101", "100:102", "100:103", "100:104"])
}

#[test]
fn a_capture_that_carries_its_track_order_opens_in_it() {
    // As it comes: the target first, its busiest thread on top.
    let mut plain = Page::viewer();
    feed(&mut plain.app, &ordered_capture(vec![LiveFrame::CaptureFinished]));
    plain.frames(3);
    plain.time += 2.0;
    plain.frames(3);
    assert_eq!(rows_in_order(&plain, "process", &["100", "200"]), ["100", "200"]);
    assert_eq!(game_threads(&plain)[0], "100:104");

    // The same file with the order it was saved in: the other process
    // first, and the threads as they were arranged. No service is needed.
    let order = "[@200]\n@2\n[@100]\n@103\n@101\n@104\n@102\n";
    let mut page = Page::viewer();
    feed(&mut page.app, &ordered_capture(vec![LiveFrame::TrackOrder { text: order.into() }, LiveFrame::CaptureFinished]));
    page.frames(3);
    assert_eq!(rows_in_order(&page, "process", &["100", "200"]), ["200", "100"]);
    assert_eq!(game_threads(&page), ["100:103", "100:101", "100:104", "100:102"]);
    // The sort by work, a second on, leaves it alone.
    page.time += 2.0;
    page.frames(3);
    assert_eq!(game_threads(&page), ["100:103", "100:101", "100:104", "100:102"]);
    // What a share of this capture would carry is that order.
    assert_eq!(page.app.exact_track_order(), order);

    // A track moved by hand moves, stays, and is in what is shared next.
    page.app.tracks.place(TrackKey::Thread(crate::tracks::ThreadId { pid: 100, tid: 102 }), 100, 0);
    page.frames(3);
    page.time += 2.0;
    page.frames(3);
    assert_eq!(game_threads(&page), ["100:102", "100:103", "100:101", "100:104"]);
    assert_eq!(page.app.exact_track_order(), "[@200]\n@2\n[@100]\n@102\n@103\n@101\n@104\n");

    // Another capture opened on the same page does not inherit it.
    feed(&mut page.app, &ordered_capture(vec![LiveFrame::CaptureFinished]));
    page.frames(3);
    page.time += 2.0;
    page.frames(3);
    assert_eq!(rows_in_order(&page, "process", &["100", "200"]), ["100", "200"]);
    assert_eq!(game_threads(&page)[0], "100:104");
}

#[test]
fn the_order_remembered_for_the_target_is_asked_for_applied_and_kept_up() {
    let asked = crate::net::OrdersAsked::default();
    let mut page = Page::on(asked.host(), |app| {
        app.apply_status(service_status(true));
        feed(app, &ordered_capture(Vec::new()));
    });
    page.frames(3);
    // The target has a name: its order is asked for, once.
    assert_eq!(asked.take(), ["get game"]);
    page.time += 2.0;
    page.frames(3);
    assert!(asked.take().is_empty());
    assert_eq!(game_threads(&page)[0], "100:104", "nothing remembered: the busiest thread leads");

    // The service keeps one: the threads it names lead, in its order, and
    // what it does not name comes after.
    page.app.arranging.adopt_remembered("game", Some("[game]\nrender\nmain\n".into()), Some("/cfg/perfr/track-order/game.txt".into()));
    page.frames(3);
    page.time += 2.0;
    page.frames(3);
    assert_eq!(game_threads(&page), ["100:102", "100:101", "100:104", "100:103"]);
    assert!(asked.take().is_empty(), "applying an order writes nothing, and a running capture's order is not sent");

    // A track moved by hand: the file is written again, from the rail.
    page.app.tracks.place(TrackKey::Thread(crate::tracks::ThreadId { pid: 100, tid: 103 }), 100, 0);
    page.frames(3);
    let written = asked.take();
    assert_eq!(written.len(), 1, "{written:?}");
    let lines: Vec<&str> = written[0].lines().filter(|l| !l.starts_with('#')).collect();
    assert_eq!(lines, ["keep game", "[game]", "audio", "render", "main", "worker", "[helper]", "main"]);
    assert_eq!(game_threads(&page), ["100:103", "100:102", "100:101", "100:104"]);

    // Turned off, the service is told to forget it, and the rail goes back
    // to following the work.
    page.app.remember_track_order(false);
    assert_eq!(asked.take(), ["forget game"]);
    page.frames(3);
    page.time += 2.0;
    page.frames(3);
    assert_eq!(game_threads(&page)[0], "100:104");
    // Turned on, the rail as it stands is what is kept.
    page.app.remember_track_order(true);
    let written = asked.take();
    assert!(written.len() == 1 && written[0].starts_with("keep game\n# perfr track order for game\n"), "{written:?}");
    let top = game_threads(&page);
    page.time += 2.0;
    page.frames(3);
    assert_eq!(game_threads(&page), top, "what was on screen when it was turned on stays");

    // The capture stops: the service is told the order it is shown in.
    page.app.apply_status(service_status(false));
    page.time += 2.0;
    page.frames(3);
    let sent = asked.take();
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert!(sent[0].starts_with("capture\n[@100]\n@"), "{sent:?}");
    // And not again while nothing moves.
    page.time += 2.0;
    page.frames(3);
    assert!(asked.take().is_empty());
    // A save names that order, and sends nothing it has already sent.
    let tag = page.app.send_capture_order();
    assert_eq!(tag, perfr_live_protocol::track_order_tag(&page.app.exact_track_order()));
    assert!(asked.take().is_empty());
}

#[test]
fn the_remember_option_is_on_the_targets_header_and_says_where_the_file_is() {
    let asked = crate::net::OrdersAsked::default();
    let mut page = Page::on(asked.host(), |app| {
        app.apply_status(service_status(false));
        feed(app, &ordered_capture(vec![LiveFrame::CaptureFinished]));
    });
    page.frames(3);
    page.app.arranging.adopt_remembered("game", None, Some("/cfg/perfr/track-order/game.txt".into()));
    let header = page.rect_of("row:process:100").expect("the target's header");
    let at = Pos2::new(header.left() + 120.0, header.center().y);
    page.frame(vec![Event::PointerMoved(at)]);
    page.frame(vec![Event::PointerButton { pos: at, button: PointerButton::Secondary, pressed: true, modifiers: Default::default() }]);
    page.frame(vec![Event::PointerButton { pos: at, button: PointerButton::Secondary, pressed: false, modifiers: Default::default() }]);
    page.frames(2);
    let item = page.rect_of("remember-track-order").expect("the option in the header's menu");
    assert!(page.texts.iter().any(|t| t.contains("Remember track order for game")), "{:?}", page.texts);
    asked.take();
    page.click(item.left_center() + Vec2::new(8.0, 0.0));
    page.frames(2);
    let written = asked.take();
    assert!(written.iter().any(|w| w.starts_with("keep game\n")), "{written:?}");
    assert!(page.app.arranging.remembered.is_some());
    // The other process's header has no such menu: the order is the target's.
    let other = page.rect_of("row:process:200").expect("the other header");
    assert!(other.top() > header.top());
}

/// A slice of thread `tid` of `pid` on core 0.
fn slice(pid: u32, tid: u32, start_ns: u64) -> LiveEvent {
    LiveEvent { kind: kind::SCHEDULING_SLICE, name_id: tid, ..scope(pid, tid, start_ns, 400_000, 0) }
}

/// A saved capture of `game` (100) on a machine where `helper` (200) ran
/// too: a scope and a scheduler slice of each. `start` is the file's start
/// frame, which names the target; a file saved before files had one has
/// none.
fn two_process_file(start: Option<LiveFrame>) -> Vec<u8> {
    let mut frames = vec![hello()];
    frames.extend(start);
    frames.extend([
        LiveFrame::InternedString { id: 7, text: "work".into() },
        LiveFrame::ProcessName { pid: 100, name: "game".into() },
        LiveFrame::ProcessName { pid: 200, name: "helper".into() },
        LiveFrame::ThreadName { pid: 100, tid: 101, name: "main".into() },
        LiveFrame::ThreadName { pid: 200, tid: 2, name: "main".into() },
        status_frame(false, false),
        LiveFrame::EventBatch {
            events: vec![
                scope(100, 101, 1_000_000_000, 500_000, 7),
                slice(100, 101, 1_000_000_000),
                scope(200, 2, 1_001_000_000, 500_000, 7),
                slice(200, 2, 1_001_000_000),
            ],
        },
        LiveFrame::CaptureFinished,
    ]);
    stream(&frames)
}

fn game_file() -> Vec<u8> {
    two_process_file(Some(LiveFrame::CaptureStarted { pid: 100, start_ns: 1_000_000_000 }))
}

/// Which of the game's and the helper's scheduler slices are in colour.
fn slices_in_colour(app: &PerfrLiveApp) -> (bool, bool) {
    let focus = app.thread_focus();
    (focus.active_on_scheduler(100, 101), focus.active_on_scheduler(200, 2))
}

#[test]
fn the_scheduler_of_a_capture_file_colours_the_target_the_file_names() {
    // The viewer's own page: nobody to ask what the capture is of.
    let mut page = Page::viewer();
    page.drop_file("game.perfr.stream", &game_file());
    page.frames(3);
    assert_eq!(page.app.index.event_count(), 4);
    assert_eq!(page.app.thread_focus(), ThreadFocus { selected: None, target_pid: Some(100) });
    assert_eq!(slices_in_colour(&page.app), (true, false), "nothing selected: the target's slices only");
    // The thread tracks keep their colours, the helper's too.
    assert!(page.app.thread_focus().active_on_track(200, 2));
    // The rail knows the target as well.
    assert_eq!(page.app.tracks.order_hints.target, Some(100));

    // A thread selected: its slices. Escape: the target's again.
    page.app.selected_thread = Some((200, 2));
    page.frames(2);
    assert_eq!(slices_in_colour(&page.app), (false, true));
    page.key(Key::Escape);
    assert_eq!(page.app.selected_thread, None);
    assert_eq!(slices_in_colour(&page.app), (true, false), "Escape gives the scheduler back to the target");

    // A file that names no target, opened next, does not inherit this one's.
    page.drop_file("old.perfr.stream", &two_process_file(None));
    page.frames(3);
    assert_eq!(page.app.thread_focus(), ThreadFocus::default());
    assert_eq!(slices_in_colour(&page.app), (true, true));
    // Nor does one that says it has none.
    page.drop_file("game.perfr.stream", &game_file());
    page.frames(3);
    assert_eq!(slices_in_colour(&page.app), (true, false));
    page.drop_file("machine.perfr.stream", &two_process_file(Some(LiveFrame::CaptureStarted { pid: 0, start_ns: 1_000_000_000 })));
    page.frames(3);
    assert_eq!(slices_in_colour(&page.app), (true, true));
}

#[test]
fn a_capture_file_on_a_services_page_is_coloured_by_its_own_target() {
    // The service's capture is of another process, picked in the bar.
    let mut page = Page::with(|app| {
        app.apply_status(StatusJson { target_pid: 200, ..service_status(false) });
        app.selected_pid = Some(200);
    });
    page.frames(2);
    page.drop_file("game.perfr.stream", &game_file());
    page.frames(3);
    assert_eq!(slices_in_colour(&page.app), (true, false), "the file's target, not the process picked");
    assert_eq!(page.app.tracks.order_hints.target, Some(100));
    // The file's target is not picked for the service: its pid is of the
    // machine the file was saved on.
    assert_eq!(page.app.selected_pid, Some(200));
    // A status answer changes nothing while the file is on screen.
    page.app.apply_status(StatusJson { target_pid: 200, ..service_status(false) });
    page.frames(2);
    assert_eq!(slices_in_colour(&page.app), (true, false));

    // With nothing picked, the file's target still is not.
    let mut page = Page::with(|app| app.apply_status(service_status(false)));
    page.frames(2);
    page.drop_file("game.perfr.stream", &game_file());
    page.frames(3);
    assert_eq!(page.app.selected_pid, None);
    assert_eq!(slices_in_colour(&page.app), (true, false));

    // A file saved before files named their target: the process picked, as before.
    let mut page = Page::with(|app| {
        app.apply_status(service_status(false));
        app.selected_pid = Some(100);
    });
    page.frames(2);
    page.drop_file("old.perfr.stream", &two_process_file(None));
    page.frames(3);
    assert_eq!(slices_in_colour(&page.app), (true, false));

    // The service's own capture taking the screen again: the process picked.
    page.drop_file("game.perfr.stream", &game_file());
    page.frames(3);
    page.app.selected_pid = Some(200);
    page.app.apply_frame(LiveFrame::CaptureStarted { pid: 200, start_ns: 2_000_000_000 });
    page.frames(2);
    assert_eq!(page.app.thread_focus().target_pid, Some(200));
}

/// A saved capture with a slice on each of two cores, and what `cores`
/// says they are.
fn two_core_file(cores: Vec<perfr_live_event::CoreInfo>) -> Vec<u8> {
    let mut frames = vec![
        hello(),
        LiveFrame::CaptureStarted { pid: 100, start_ns: 1_000_000_000 },
        LiveFrame::ProcessName { pid: 100, name: "game".into() },
        LiveFrame::ThreadName { pid: 100, tid: 101, name: "main".into() },
    ];
    if !cores.is_empty() {
        frames.push(LiveFrame::CpuCores { cores });
    }
    frames.extend([
        LiveFrame::EventBatch {
            events: vec![slice(100, 101, 1_000_000_000), LiveEvent { extra: 1, ..slice(100, 101, 1_001_000_000) }],
        },
        LiveFrame::CaptureFinished,
    ]);
    stream(&frames)
}

fn hybrid_pair() -> Vec<perfr_live_event::CoreInfo> {
    use perfr_live_event::{core_kind, CoreInfo};
    vec![
        CoreInfo { cpu: 0, kind: core_kind::PERFORMANCE, max_freq_khz: 5_800_000, l3_kb: 36_864 },
        CoreInfo { cpu: 1, kind: core_kind::EFFICIENCY, max_freq_khz: 4_300_000, l3_kb: 36_864 },
    ]
}

#[test]
fn the_scheduler_lanes_of_a_capture_are_marked_with_what_its_cores_are() {
    // The viewer's own page: the file is all there is to say it.
    let mut page = Page::viewer();
    page.drop_file("game.perfr.stream", &two_core_file(hybrid_pair()));
    page.frames(3);
    let fast = page.rect_of("coremark:0:P:5.8").expect("core 0 is marked a performance core");
    let slow = page.rect_of("coremark:1:E:4.3").expect("core 1 is marked an efficiency core");
    assert!(page.shows("P") && page.shows("E") && page.shows("5.8") && page.shows("4.3"), "{:?}", page.texts);
    // One column, after the label and clear of the percentage at the right.
    assert_eq!(fast.left(), slow.left());
    let label = page.text_rect("Core 1").expect("the lane's label");
    let percent = page.texts.iter().position(|t| t.ends_with('%')).map(|i| page.text_rects[i]).expect("a utilization");
    assert!(label.right() < slow.left() && slow.right() < percent.left(), "{label:?} {slow:?} {percent:?}");
    assert!(slow.top() > fast.top(), "each on its own lane");

    // A slice on that lane says what the core under it is.
    draw_as_with_a_gpu(&mut page.app);
    let over = (300..1200)
        .step_by(20)
        .map(|x| Pos2::new(x as f32, fast.center().y))
        .find(|at| {
            page.frame(vec![Event::PointerMoved(*at)]);
            page.frames(2);
            page.app.hover.is_some_and(|h| h.kind == kind::SCHEDULING_SLICE)
        })
        .expect("a slice of core 0 under the pointer");
    assert!(
        page.shows("Core: 0 (Performance core, up to 5.80 GHz, 36 MB L3)"),
        "at {over:?}: {:?}",
        page.texts.iter().filter(|t| t.contains("Core")).collect::<Vec<_>>()
    );

    // A capture that does not say, opened next, is not marked with the
    // last one's cores.
    page.drop_file("plain.perfr.stream", &two_core_file(Vec::new()));
    page.frames(3);
    assert!(page.text_rect("Core 1").is_some());
    assert!(!page.app.ui_readout.contains("coremark:"), "{}", page.app.ui_readout);
    assert!(!page.shows("P") && !page.shows("5.8"));
}

#[test]
fn a_rail_too_narrow_for_a_cores_mark_keeps_its_percentage_clear() {
    // A phone's width: the rail has room for the label and the percentage.
    let mut page = Page::viewer().sized(390.0, 800.0);
    page.drop_file("game.perfr.stream", &two_core_file(hybrid_pair()));
    page.frames(3);
    let label = page.text_rect("Core 1").expect("the lane's label");
    let percents: Vec<Rect> =
        page.texts.iter().zip(&page.text_rects).filter(|(t, _)| t.ends_with('%')).map(|(_, r)| *r).collect();
    assert!(!percents.is_empty());
    for (text, rect) in page.texts.iter().zip(&page.text_rects) {
        if ["P", "E", "5.8", "4.3"].contains(&text.as_str()) {
            assert!(rect.left() > label.left(), "{text} at {rect:?}");
            assert!(percents.iter().all(|p| !p.intersects(*rect)), "{text} at {rect:?} is under a percentage");
        }
    }
}

/// Four threads, two physical cores, two NUMA nodes, one frequency. The
/// lanes still name the frequency, the threads of a core, and the power mode.
fn topology_file() -> Vec<u8> {
    use perfr_live_event::topology::{CpufreqPolicy, CpuTopology, LogicalCpu, NumaNode, PowerState};
    let cpu = |cpu, numa, core, thread| LogicalCpu {
        cpu,
        socket: Some(0),
        numa: Some(numa),
        core_id: Some(core),
        thread: Some(thread),
        max_freq_khz: 4_600_000,
        base_freq_khz: 3_200_000,
        cur_freq_khz: 3_200_000,
        l3_kb: 12_288,
        l1d_kb: 32,
        l1i_kb: 32,
        l2_kb: 256,
        ..LogicalCpu::default()
    };
    let topology = CpuTopology {
        model: "Intel(R) Core(TM) i7-8700 CPU @ 3.20GHz".into(),
        vendor: "GenuineIntel".into(),
        sockets: 1,
        physical_cores: 2,
        threads: 4,
        smt: Some(true),
        cache_line_bytes: 64,
        nps: 2,
        nps_source: "derived".into(),
        os: "Linux".into(),
        hostname: "fixture".into(),
        numa: vec![
            NumaNode { id: 0, cpus: vec![0, 1], mem_bytes: 8 << 30 },
            NumaNode { id: 1, cpus: vec![2, 3], mem_bytes: 8 << 30 },
        ],
        cpus: vec![cpu(0, 0, 0, 0), cpu(1, 0, 0, 1), cpu(2, 1, 1, 0), cpu(3, 1, 1, 1)],
        caches: vec![perfr_live_event::topology::CacheInstance {
            level: 3,
            kind: "unified".into(),
            size_kb: 12_288,
            ways: 12,
            line: 64,
            cpus: vec![0, 1, 2, 3],
        }],
        power: PowerState {
            policies: vec![CpufreqPolicy {
                driver: "intel_pstate".into(),
                governor: "powersave".into(),
                epp: "balance_performance".into(),
                scaling_min_khz: 800_000,
                scaling_max_khz: 4_600_000,
                ..CpufreqPolicy::default()
            }],
            pstate: "intel_pstate".into(),
            pstate_status: "active".into(),
            turbo: Some(true),
            turbo_source: "no_turbo".into(),
            platform_profile: "balanced".into(),
            ..PowerState::default()
        },
        ..CpuTopology::default()
    };
    let mut frames = vec![
        hello(),
        LiveFrame::CaptureStarted { pid: 100, start_ns: 1_000_000_000 },
        LiveFrame::ProcessName { pid: 100, name: "game".into() },
        LiveFrame::ThreadName { pid: 100, tid: 101, name: "main".into() },
        LiveFrame::CpuTopology { topology: Box::new(topology) },
    ];
    let events: Vec<_> = (0..4).map(|core| LiveEvent { extra: core, ..slice(100, 101, 1_000_000_000 + u64::from(core) * 1_000) }).collect();
    frames.push(LiveFrame::EventBatch { events });
    frames.push(LiveFrame::CaptureFinished);
    stream(&frames)
}

#[test]
fn the_scheduler_shows_frequency_smt_numa_and_the_power_mode() {
    let mut page = Page::viewer();
    page.drop_file("topo.perfr.stream", &topology_file());
    page.frames(3);
    // The core and the thread of it, each in a column of its own.
    for text in ["C0", "C1", "T0", "T1"] {
        assert_eq!(page.texts.iter().filter(|t| *t == text).count(), 2, "{text} on two lanes: {:?}", page.texts);
    }
    let threads: Vec<Rect> = (0..4).map(|cpu| page.rect_of(&format!("corethread:{cpu}")).expect("a thread on each lane")).collect();
    assert!(threads.iter().all(|thread| thread.left() == threads[0].left()), "the threads line up: {threads:?}");
    assert!(page.shows("3.2–4.6"), "frequency stays when every core matches");
    assert!(page.shows("powersave · boost on · balanced · NPS2"), "header: {:?}", page.texts);
    assert!(page.rect_of("numa:0").is_some() && page.rect_of("numa:1").is_some(), "numa readout: {}", page.app.ui_readout);
    // The two threads of a core are bracketed: one bracket from the first
    // lane's top to the second's bottom, and the next core's under it.
    let pair = |label: &str| page.rect_of(label).unwrap_or_else(|| panic!("{label}: {}", page.app.ui_readout));
    assert!(pair("corepair:0:First").bottom() >= pair("corepair:1:Last").top(), "one line across the two lanes");
    assert!(pair("corepair:1:Last").bottom() < pair("corepair:2:First").top());
    // Nothing on a lane but its label, its frequency and its load: the one
    // reading of the current frequency is in the tooltip, in words.
    assert!(!page.labels().iter().any(|label| label.starts_with("corefreq")));
    let header = page.rect_of("row:scheduler").expect("scheduler row");
    page.click(Pos2::new(header.center().x, header.center().y));
    page.frames(2);
    assert!(page.shows("socket 0"), "diagram: {:?}", page.texts.iter().filter(|t| t.contains("socket") || t.contains("node") || t.contains("CPU")).collect::<Vec<_>>());
    assert!(page.texts.iter().any(|t| t.contains("cache line 64")));
    assert!(page.texts.iter().any(|t| t.contains("node 0")));
}

#[test]
fn the_scheduler_still_folds_at_its_triangle_and_opens_the_diagram_beside_it() {
    let mut page = Page::viewer();
    page.drop_file("topo.perfr.stream", &topology_file());
    page.frames(3);
    assert!(page.shows("C0"));
    let fold = page.rect_of("sched-fold").expect("the fold triangle");
    page.click(fold.center());
    page.frames(2);
    assert!(!page.shows("C0"), "the click on the triangle folds the track");
    assert!(!page.shows("socket 0"), "and does not open the diagram");
    let fold = page.rect_of("sched-fold").expect("the fold triangle");
    page.click(fold.center());
    page.frames(2);
    assert!(page.shows("C0"), "and unfolds it");
    assert!(!page.shows("socket 0"));
    // The label beside it opens the diagram and folds nothing.
    let label = page.text_rect("Scheduler (4 cores)").expect("the header's label");
    page.click(label.center());
    page.frames(2);
    assert!(page.shows("socket 0"));
    assert!(page.rect_of("corethread:0").is_some(), "the lanes are still there");
}

#[test]
fn a_lanes_tooltip_is_a_table_of_its_core_and_a_click_copies_it() {
    let mut page = Page::viewer();
    page.drop_file("topo.perfr.stream", &topology_file());
    page.frames(3);
    let lane = page.rect_of("corethread:2").expect("the lane of CPU 2").center();
    page.frame(vec![Event::PointerMoved(lane)]);
    page.frames(2);
    assert!(page.rect_of("coretip:2:shown").is_some(), "{}", page.app.ui_readout);
    // The title, the headings, a label and its value each on their own.
    for text in ["CPU 2", "CACHES", "FREQUENCY", "POWER", "MACHINE", "Physical core", "1, thread 0", "Placement", "socket 0 · NUMA node 1", "Driver", "intel_pstate (active)", "Governor", "powersave", "click to copy"] {
        assert!(page.shows(text), "{text:?} is not in the tooltip: {:?}", page.texts);
    }
    assert!(page.shows("L3") && page.shows("12 MB · 12-way · shared by 0-3"));
    assert!(page.shows("3.20 GHz (one reading, not a trace)"));
    // The lane's own policy, said once, and not a line per CPU.
    assert_eq!(page.texts.iter().filter(|t| t.contains("powersave")).count(), 2, "the tooltip and the scheduler's power line");
    // A click copies the same words.
    page.frame(vec![pointer_button(lane, true)]);
    let out = page.frame(vec![pointer_button(lane, false)]);
    let copied: Vec<&str> = out
        .platform_output
        .commands
        .iter()
        .filter_map(|command| match command {
            egui::OutputCommand::CopyText(text) => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(copied.len(), 1, "{:?}", out.platform_output.commands);
    assert!(copied[0].starts_with("CPU 2\n  Physical core: 1, thread 0\n  Placement: socket 0 · NUMA node 1\nCaches\n  L3: 12 MB · 12-way · shared by 0-3\n"), "{}", copied[0]);
    assert!(
        copied[0].contains("\nPower\n  Driver: intel_pstate (active)\n  Governor: powersave\n  EPP: balance_performance\n  Scaling: 0.8–4.6 GHz\n  Boost: on (no_turbo)\n  Platform profile: balanced\nMachine\n"),
        "{}",
        copied[0]
    );
    page.frames(2);
    assert!(page.rect_of("coretip:2:copied").is_some(), "{}", page.app.ui_readout);
    assert!(page.shows("copied to the clipboard") && !page.shows("click to copy"));
    // And the note goes back after a moment.
    page.frames(120);
    assert!(page.shows("click to copy"));
}

#[test]
fn a_slice_says_which_lane_it_is_on_in_one_line() {
    let mut page = Page::viewer();
    page.drop_file("topo.perfr.stream", &topology_file());
    page.frames(3);
    let lane = page.rect_of("corethread:3").expect("the lane of CPU 3");
    draw_as_with_a_gpu(&mut page.app);
    let over = (300..1200)
        .step_by(20)
        .map(|x| Pos2::new(x as f32, lane.center().y))
        .find(|at| {
            page.frame(vec![Event::PointerMoved(*at)]);
            page.frames(2);
            page.app.hover.is_some_and(|h| h.kind == kind::SCHEDULING_SLICE)
        })
        .expect("a slice of CPU 3 under the pointer");
    assert!(page.shows("CPU Core activity"), "at {over:?}: {:?}", page.texts);
    assert!(page.shows("Core: 3 (C1 · T1, up to 4.60 GHz, 12 MB L3)"), "{:?}", page.texts.iter().filter(|t| t.contains("Core")).collect::<Vec<_>>());
    assert!(!page.shows("MACHINE"), "the rest is on the lane, not on every slice");
}

/// A connected page whose service has listed three processes.
fn picker_page() -> Page {
    let process = |pid: u32, name: &str, cpu: f32| crate::net::ProcessJson {
        pid,
        name: name.into(),
        cpu,
        path: format!("/usr/bin/{name}"),
    };
    let mut page = Page::with(|app| {
        app.apply_status(service_status(false));
        app.apply_process_list(vec![process(100, "python", 30.0), process(200, "sim", 20.0), process(300, "other", 10.0)]);
    });
    page.frames(2);
    page
}

fn click_on(page: &mut Page, label: &str) {
    let at = page.rect_of(label).unwrap_or_else(|| panic!("{label} is not on screen: {:?}", page.labels())).center();
    page.click(at);
}

fn picked(page: &Page) -> (Option<u32>, Vec<u32>) {
    (page.app.selected_pid, page.app.also_pids.clone())
}

#[test]
fn the_process_picker_ticks_several_processes_and_the_capture_is_asked_for_all_of_them() {
    let mut page = picker_page();
    click_on(&mut page, "Process");
    click_on(&mut page, "process:100");
    assert_eq!(picked(&page), (Some(100), vec![]));
    assert!(page.rect_of("process:200").is_none(), "a row is the answer, and the list closes on it");

    // A box adds a process and leaves the list open for the next.
    click_on(&mut page, "Process");
    click_on(&mut page, "process-tick:300");
    assert_eq!(picked(&page), (Some(100), vec![300]));
    assert!(page.rect_of("process-tick:200").is_some(), "the list closed on a box");
    // So does a row with Ctrl held.
    let at = page.rect_of("process:200").unwrap().center();
    page.frame_with(vec![Event::PointerMoved(at)], Modifiers::CTRL);
    page.frame_with(vec![pointer_button(at, true)], Modifiers::CTRL);
    page.frame_with(vec![pointer_button(at, false)], Modifiers::CTRL);
    page.frame(Vec::new());
    assert_eq!(picked(&page), (Some(100), vec![300, 200]));
    for pid in [100, 200, 300] {
        assert!(page.rect_of(&format!("ticked-process:{pid}")).is_some(), "{pid} is not shown ticked");
    }
    // The button says how many go with the selected one, and the list
    // which of the ticked that is.
    assert!(page.shows("100  python  +2"), "{:?}", page.texts);
    assert!(page.shows("30.0%  100  python  · selected"), "{:?}", page.texts);

    // The capture is asked for all three, the selected one first.
    let request = page.app.capture_start(100);
    assert_eq!((request.pid, request.also_pids.clone(), request.sample_children), (100, vec![300, 200], true));
    let body: serde_json::Value = serde_json::from_str(&crate::net::capture_start_body(&request)).unwrap();
    assert_eq!(body["pids"], serde_json::json!([100, 300, 200]));
    // A capture with no target has no other processes either.
    assert!(page.app.capture_start(0).also_pids.is_empty());

    // The row of a ticked process makes it the selected one, and nothing
    // leaves the capture.
    click_on(&mut page, "process:200");
    assert_eq!(picked(&page), (Some(200), vec![300, 100]));
    // Its box takes the selected one out: the first of the others is next.
    click_on(&mut page, "Process");
    click_on(&mut page, "process-tick:200");
    assert_eq!(picked(&page), (Some(300), vec![100]));
    // And the row of a process that is not ticked is that process alone.
    click_on(&mut page, "process:200");
    assert_eq!(picked(&page), (Some(200), vec![]));
}

#[test]
fn the_ticked_processes_lead_the_picker_whatever_the_cpu_order_is() {
    let mut page = picker_page();
    page.app.selected_pid = Some(300);
    page.app.also_pids = vec![200];
    click_on(&mut page, "Process");
    let top = |page: &Page, pid: u32| page.rect_of(&format!("process:{pid}")).expect("a row").top();
    // By CPU alone it would be 100, 200, 300.
    assert!(top(&page, 200) < top(&page, 100) && top(&page, 300) < top(&page, 100));
    assert!(top(&page, 200) < top(&page, 300), "the ticked keep the list's order among themselves");
}

#[test]
fn a_capture_of_several_processes_started_elsewhere_ticks_them_all() {
    let mut app = connected_app();
    app.apply_status(StatusJson { target_pid: 100, target_pids: vec![100, 200, 300], ..service_status(true) });
    assert_eq!((app.selected_pid, app.also_pids.clone()), (Some(100), vec![200, 300]));
    // What was picked here stays as it is.
    let mut app = connected_app();
    app.selected_pid = Some(7);
    app.also_pids = vec![8];
    app.apply_status(StatusJson { target_pid: 100, target_pids: vec![100, 200], ..service_status(true) });
    assert_eq!((app.selected_pid, app.also_pids.clone()), (Some(7), vec![8]));
}

#[test]
fn the_children_switch_is_sent_with_the_capture() {
    let mut app = connected_app();
    assert!(app.capture_start(100).sample_children, "children are sampled unless switched off");
    app.opt_children = false;
    assert!(!app.capture_start(100).sample_children);
}

/// A comparison as the service answers it: the solver slower, its caller
/// with it, a scope slower per call, and a function that did not change.
fn compared() -> perfr_diff::Diff {
    use perfr_diff::{Diff, FunctionRow, Method, Metric, Outcome, Quantile, ScopeRow, Side, SpanKind, TreeNode, Verdict};
    let metric = |base: f64, new: f64, verdict: Verdict| Metric {
        base,
        new,
        delta: new - base,
        delta_ci: None,
        change: Some(new / base - 1.0),
        change_ci: Some((new / base - 1.05, new / base - 0.95)),
        p: Some(0.0001),
        q: Some(if verdict == Verdict::Unchanged { 0.8 } else { 0.0004 }),
        verdict,
    };
    let side = |name: &str, samples: u64| Side {
        captures: vec![name.to_string()],
        seconds: 4.0,
        samples,
        sample_period_ns: Some(1_000_000),
        spans: 500,
    };
    let function = |name: &str, own: Metric, inclusive: Metric| FunctionRow {
        name: name.to_string(),
        module: "game".to_string(),
        self_samples: (own.base as u64 * 4, own.new as u64 * 4),
        inclusive_samples: (inclusive.base as u64 * 4, inclusive.new as u64 * 4),
        self_time: own,
        inclusive,
    };
    let node = |name: &str, inclusive: Metric, children: Vec<TreeNode>| TreeNode {
        name: name.to_string(),
        module: String::new(),
        samples: (inclusive.base as u64 * 4, inclusive.new as u64 * 4),
        inclusive,
        children,
    };
    let slow = Verdict::Regressed;
    let solve = metric(250.0, 350.0, slow);
    let all = metric(550.0, 650.0, slow);
    Diff {
        base: side("before.perfr.zip", 2200),
        new: side("this capture", 2600),
        method: Method {
            per: "second".to_string(),
            function_unit: "ms".to_string(),
            cpu_unit: "cores".to_string(),
            confidence: 0.95,
            threshold: 0.05,
            min_share: 0.005,
            units: "batches".to_string(),
            notes: vec!["Each capture is cut into batches in time.".to_string()],
        },
        outcome: Outcome { regressed: 3, improved: 0, tested: 4 },
        cpu: Some(metric(0.55, 0.65, slow)),
        functions: vec![
            function("solve", solve, solve),
            function("draw", metric(300.0, 301.0, Verdict::Unchanged), metric(300.0, 301.0, Verdict::Unchanged)),
            function("main", Metric::default(), all),
        ],
        functions_omitted: 0,
        scopes: vec![ScopeRow {
            name: "physics".to_string(),
            kind: SpanKind::Scope,
            calls: (250, 250),
            mean: metric(5e6, 6e6, slow),
            median: Quantile { base: 5e6, new: 6e6, change: Some(0.2), change_ci: Some((0.18, 0.22)) },
            p95: Quantile { base: 6e6, new: 7e6, change: Some(0.17), change_ci: Some((0.1, 0.2)) },
            total: metric(312.0, 375.0, slow),
        }],
        scopes_omitted: 0,
        tree: Some(node("all samples", all, vec![node("main", all, vec![node("solve", solve, vec![])])])),
    }
}

fn compare_page() -> Page {
    let mut page = Page::with(|app| {
        app.apply_status(service_status(false));
        app.open_right_tab(ReportTab::Compare);
    });
    page.frames(3);
    page
}

#[test]
fn the_compare_tab_sends_the_baseline_and_draws_the_verdicts_it_is_answered() {
    let mut page = compare_page();
    let readout: serde_json::Value = serde_json::from_str(&page.app.sel_readout).expect("__perfr_sel is JSON");
    assert_eq!(readout["tab"], "Compare");
    assert!(page.shows("No baseline yet."), "{:?}", page.texts);
    assert!(page.app.compare.asked.is_empty());

    let baseline = compare::Baseline::Bytes(std::sync::Arc::new(b"PK".to_vec()));
    page.app.set_baseline("before run.perfr.zip".to_string(), baseline);
    assert_eq!(page.app.compare.asked, ["name=before%20run.perfr.zip&per=second"]);
    page.frames(2);
    assert!(page.shows("Comparing…") && page.shows("before run.perfr.zip"), "{:?}", page.texts);

    page.app.apply_compare(Ok(compared()));
    page.frames(2);
    assert!(!page.shows("Comparing…"));
    assert!(page.shows("REGRESSED: 3 rows slower, of 4 tested."), "{:?}", page.texts);
    assert!(page.shows("base: before.perfr.zip, 4.00 s, 2,200 samples, 500 spans"), "{:?}", page.texts);
    // The solver's row: its time in both, the change, the interval, q.
    let solve = page.rect_of("compare:function:solve").expect("the function that got slower has a row");
    for cell in ["250.00 ms", "350.00 ms", "+40.0%", "[+35.0%, +45.0%]", "<0.001", "solve", "game"] {
        assert!(page.shows(cell), "{cell} in {:?}", page.texts);
    }
    // What did not change is left out until asked for; a caller is listed
    // for what it calls; the scope and the place in the tree are there.
    assert!(page.rect_of("compare:function:draw").is_none());
    let main = page.rect_of("compare:function:main").expect("the caller has a row");
    assert!(main.top() > solve.top());
    assert!(page.shows("Functions, with what they call (CPU time per s)"), "{:?}", page.texts);
    assert!(page.rect_of("compare:scope:physics").is_some() && page.shows("5.00 ms") && page.shows("250 calls"));
    assert!(page.rect_of("compare:tree:solve").unwrap().top() > page.rect_of("compare:tree:main").unwrap().top());
    assert!(page.shows("+100.00 ms"), "the tree says by how much: {:?}", page.texts);

    click_on(&mut page, "Changed only");
    page.frames(2);
    assert!(page.rect_of("compare:function:draw").is_some(), "{:?}", page.labels());
    assert!(page.app.compare.asked.len() == 1, "showing more rows asks nothing");

    // The filter of the panel narrows the rows.
    page.app.report_filter = "sol".to_string();
    page.frames(2);
    assert!(page.rect_of("compare:function:solve").is_some() && page.rect_of("compare:function:draw").is_none());
    assert!(page.rect_of("compare:scope:physics").is_none());
}

#[test]
fn counting_another_way_or_the_other_way_round_asks_the_service_again() {
    let mut page = compare_page();
    page.app.set_baseline("before.perfr.zip".to_string(), compare::Baseline::Bytes(std::sync::Arc::new(Vec::new())));
    page.app.apply_compare(Ok(compared()));
    page.frames(2);

    click_on(&mut page, "per frame");
    assert_eq!(page.app.compare.asked.last().unwrap(), "name=before.perfr.zip&per=frame");
    assert!(page.app.compare.pending);
    // The capture has no frames: the service says so, and what was on
    // screen answered another question.
    page.app.apply_compare(Err("400: this capture: no scope or frame named \"frame\" to count against".to_string()));
    page.frames(2);
    assert!(page.shows("400: this capture: no scope or frame named \"frame\" to count against"), "{:?}", page.texts);
    assert!(page.rect_of("compare:function:solve").is_none() && !page.shows("Comparing…"));
    // The same unit again asks nothing.
    click_on(&mut page, "per frame");
    assert_eq!(page.app.compare.asked.len(), 2);

    click_on(&mut page, "shares");
    click_on(&mut page, "This capture is the base");
    assert_eq!(page.app.compare.asked.last().unwrap(), "name=before.perfr.zip&per=sample&current=base");
    click_on(&mut page, "Compare again");
    assert_eq!(page.app.compare.asked.len(), 5);
    page.app.apply_compare(Ok(compared()));
    page.frames(2);
    assert!(page.rect_of("compare:function:solve").is_some() && page.app.compare.error.is_empty());
}

#[test]
fn a_function_of_the_comparison_opens_this_captures_report_on_it() {
    let mut page = compare_page();
    page.app.apply_compare(Ok(compared()));
    page.frames(2);
    click_on(&mut page, "compare:function:solve");
    page.frames(2);
    assert_eq!(page.app.report_tab, ReportTab::Flat);
    assert_eq!(page.app.report_filter, "solve");
    // The comparison is still there to come back to.
    click_on(&mut page, "Compare");
    page.frames(2);
    assert!(page.rect_of("compare:function:solve").is_some());
}

/// A report as the service gives it for a Python program: a native frame,
/// and two Python functions, one with a name longer than the column.
fn python_report() -> crate::net::SamplingReport {
    let json = r#"{"samples":100,"functions":[
        {"name":"step (train.py:12)","module":"train.py","self":40,"inclusive":60,"self_percent":40.0,"inclusive_percent":60.0,"function_id":0,"language":"python"},
        {"name":"memcpy","module":"libc.so.6","self":30,"inclusive":30,"self_percent":30.0,"inclusive_percent":30.0,"function_id":7},
        {"name":"a_function_with_a_name_that_goes_on_well_past_the_width_of_the_column_it_is_shown_in_and_then_some_more (models/transformer/blocks.py:1204)","module":"blocks.py","self":20,"inclusive":20,"self_percent":20.0,"inclusive_percent":20.0,"function_id":0,"language":"python"},
        {"name":"looks_like (python.py:3)","module":"app","self":10,"inclusive":10,"self_percent":10.0,"inclusive_percent":10.0,"function_id":9}
    ]}"#;
    crate::net::parse_sampling_report_json(json).unwrap()
}

#[test]
fn a_python_function_has_a_small_tag_after_its_name_in_the_flat_report() {
    let report = python_report();
    assert_eq!(report.rows[0].language, "python");
    assert_eq!(report.rows[1].language, "");
    let mut page = Page::with(|app| {
        app.apply_status(service_status(false));
        app.sampling = Some(report);
        app.open_right_tab(ReportTab::Flat);
    });
    page.frames(3);
    assert!(page.shows("py"), "{:?}", page.texts);
    let name = page.rect_of("report:step (train.py:12)").expect("the row is drawn");
    let tag = page.rect_of("language:step (train.py:12)").expect("a Python function is tagged");
    // After the name, on its row, inside the name's column.
    assert!(tag.left() > name.left() + 40.0 && tag.right() <= name.right() + 0.5, "{tag:?} in {name:?}");
    assert!((tag.center().y - name.center().y).abs() < 1.0);
    // Native code has none, and neither has a native function that is
    // only named the way a Python one is: the tag is what the service
    // said of the frame, not a reading of its name.
    assert!(page.rect_of("report:memcpy").is_some() && page.rect_of("language:memcpy").is_none());
    assert!(page.rect_of("report:looks_like (python.py:3)").is_some());
    assert!(page.rect_of("language:looks_like (python.py:3)").is_none());
    // A name too long for the column is cut short of the tag, not over it.
    let long = "a_function_with_a_name_that_goes_on_well_past_the_width_of_the_column_it_is_shown_in_and_then_some_more (models/transformer/blocks.py:1204)";
    let (name, tag) = (page.rect_of(&format!("report:{long}")).unwrap(), page.rect_of(&format!("language:{long}")).unwrap());
    assert!(tag.right() <= name.right() + 0.5 && tag.left() > name.center().x, "{tag:?} in {name:?}");
    assert!(!page.shows(long), "the name was cut");
}

#[test]
fn a_python_function_is_tagged_in_the_call_trees_too() {
    let json = r#"{"mode":"top_down","samples":100,"roots":[{"kind":"thread","name":"Thread 7","inclusive":100,"inclusive_percent":100.0,"of_parent_percent":100.0,"children":[
        {"kind":"function","name":"_PyEval_EvalFrameDefault","module":"python3.12","address":4096,"function_id":3,"inclusive":100,"inclusive_percent":100.0,"of_parent_percent":100.0,"children":[
            {"kind":"function","name":"step (train.py:12)","module":"train.py","address":0,"function_id":0,"language":"python","inclusive":90,"exclusive":90,"inclusive_percent":90.0,"of_parent_percent":90.0,"children":[]}
        ]}
    ]}]}"#;
    let tree = crate::net::parse_sampling_tree_json(json).unwrap();
    assert_eq!(tree.roots[0].children[0].children[0].language, "python");
    assert_eq!(tree.roots[0].children[0].language, "");
    let mut page = Page::with(|app| {
        app.apply_status(service_status(false));
        app.apply_service_reports(None, Some(tree));
        app.open_right_tab(ReportTab::TopDown);
    });
    page.frames(3);
    let name = page.rect_of("tree:step (train.py:12)").expect("the tree is open down to it");
    let tag = page.rect_of("language:step (train.py:12)").expect("a Python function is tagged");
    assert!(tag.left() >= name.right() && tag.left() - name.right() < 16.0, "{tag:?} after {name:?}");
    assert!(page.rect_of("tree:_PyEval_EvalFrameDefault").is_some());
    assert!(page.rect_of("language:_PyEval_EvalFrameDefault").is_none());
    assert!(page.rect_of("language:Thread 7").is_none());
}
