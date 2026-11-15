// Copyright (c) 2026 The perfr Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Open / drop a Chrome Trace Event Format file, a Perfetto proto file or a
//! Linux `perf.data` into the live viewer.
//!
//! Parsing is incremental: the UI pumps a budget of events each frame so the
//! first scopes paint before the file is finished. Bytes are never turned into
//! a `Vec<serde_json::Value>`.

use std::sync::mpsc::{self, Receiver, TryRecvError};

use perfr_live_chrome::{ChromeIngestor, ChromeStream, Format};
use perfr_live_event::LiveEvent;

const PUMP_BUDGET: usize = 48_000;
/// Cap compressed/raw bytes drained per frame so a multi-GB gzip is inflated
/// into the scanner incrementally instead of all at once.
const INPUT_BUDGET: usize = 2 << 20;

pub enum ByteMsg {
    Chunk(Vec<u8>),
    Eof,
    Error(String),
}

pub struct TraceLoad {
    pub name: String,
    pub size_hint: Option<u64>,
    pub stream: ChromeStream,
    pub ingestor: ChromeIngestor,
    pub eof: bool,
    pub finished: bool,
    pub rx: Receiver<ByteMsg>,
    pub first_paint: bool,
}

impl TraceLoad {
    pub fn new(name: String, size_hint: Option<u64>, rx: Receiver<ByteMsg>) -> Self {
        Self {
            name,
            size_hint,
            stream: ChromeStream::default(),
            ingestor: ChromeIngestor::default(),
            eof: false,
            finished: false,
            rx,
            first_paint: false,
        }
    }

    pub fn from_bytes(name: String, bytes: Vec<u8>) -> Self {
        let (tx, rx) = mpsc::channel();
        let n = bytes.len() as u64;
        let _ = tx.send(ByteMsg::Chunk(bytes));
        let _ = tx.send(ByteMsg::Eof);
        Self::new(name, Some(n), rx)
    }

    /// The `path` shown for a loaded trace's processes: what kind of file
    /// they came from.
    pub fn source_label(&self) -> &'static str {
        match self.stream.format() {
            Format::Perfetto => "perfetto-trace",
            Format::PerfData => "perf.data",
            _ => "chrome-trace",
        }
    }

    pub fn progress_line(&self) -> String {
        let ev = self.stream.events_seen;
        let dec = self.stream.bytes_decoded;
        let inn = self.stream.bytes_in;
        match self.size_hint {
            Some(total) if total > 0 => format!(
                "Loading {}  {} / {}  {} events",
                self.name,
                crate::util::fmt_bytes(inn),
                crate::util::fmt_bytes(total),
                fmt_int(ev)
            ),
            _ => format!(
                "Loading {}  {} in / {} decoded  {} events",
                self.name,
                crate::util::fmt_bytes(inn),
                crate::util::fmt_bytes(dec),
                fmt_int(ev)
            ),
        }
    }

    /// Drain incoming bytes and emit up to one budget of LiveEvents.
    pub fn pump(&mut self) -> Result<Vec<LiveEvent>, String> {
        if self.finished {
            return Ok(Vec::new());
        }
        let mut took = 0usize;
        loop {
            match self.rx.try_recv() {
                Ok(ByteMsg::Chunk(b)) => {
                    took += b.len();
                    self.stream.push(&b);
                    if took >= INPUT_BUDGET {
                        break;
                    }
                }
                Ok(ByteMsg::Eof) => {
                    self.eof = true;
                    self.stream.finish_input();
                }
                Ok(ByteMsg::Error(e)) => return Err(e),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    self.eof = true;
                    self.stream.finish_input();
                    break;
                }
            }
        }
        if let Some(e) = self.stream.error() {
            return Err(e.to_string());
        }
        let mut out = self.stream.pump(&mut self.ingestor, PUMP_BUDGET);
        if self.eof && self.stream.pending_bytes() == 0 {
            let more = self.stream.pump(&mut self.ingestor, PUMP_BUDGET);
            if more.is_empty() {
                let end = out
                    .iter()
                    .map(|e| e.end_ns())
                    .max()
                    .or_else(|| self.ingestor.content_time_bounds().map(|(_, b)| b))
                    .unwrap_or(1);
                out.extend(self.ingestor.finish(end.max(1)));
                self.finished = true;
            } else {
                out.extend(more);
            }
        }
        Ok(out)
    }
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

/// Every extension a file picker or a drop may hand us. Perfetto
/// traces are `.pftrace` / `.perfetto-trace` (`_trace`) / `.pb`; the format
/// itself is sniffed from the bytes, so a `.gz` of either is fine. What
/// `perf record` writes is `perf.data`, and `perf.data.old` once the next
/// recording has taken the name.
pub const TRACE_EXTENSIONS: &[&str] = &[
    "json",
    "json.gz",
    "gz",
    "zip",
    "pftrace",
    "pftrace.gz",
    "perfetto-trace",
    "perfetto_trace",
    "perfetto-trace.gz",
    "perfetto_trace.gz",
    "pb",
    "pb.gz",
    "data",
    "data.old",
    "data.gz",
];

pub fn is_trace_name(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    n.is_empty() || is_perf_data_name(name) || TRACE_EXTENSIONS.iter().any(|ext| n.ends_with(&format!(".{ext}")))
}

/// A name `perf record` gives its file, or one it was renamed to that
/// still says what it is: `perf.data`, `perf.data.old`, `perf.data.2026…`,
/// `server.data`. Whether the file is one is read from its first bytes;
/// the name only decides who is asked to read it (see the app's
/// `opens_perf_data`). Not a compressed one (`perf.data.gz`): the service
/// takes the file as `perf record` wrote it, and the page inflates.
pub fn is_perf_data_name(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    let file = n.rsplit(['/', '\\']).next().unwrap_or(&n);
    if [".gz", ".zip"].iter().any(|ext| file.ends_with(ext)) {
        return false;
    }
    file.starts_with("perf.data") || [".data", ".data.old"].iter().any(|ext| file.ends_with(ext))
}

/// Shared File from the hidden `<input>` or a window-level drop (WASM).
#[cfg(target_arch = "wasm32")]
pub type PendingFile = std::sync::Arc<std::sync::Mutex<Option<web_sys::File>>>;

// A browser `File` is not `Send`. The `Arc` is shared between the page and
// the event handlers the browser calls back, all on the page's one thread.
#[cfg(target_arch = "wasm32")]
#[allow(clippy::arc_with_non_send_sync)]
pub fn new_pending_file() -> PendingFile {
    std::sync::Arc::new(std::sync::Mutex::new(None))
}

/// Open a file picker. WASM streams the File; native reads the path in a thread.
#[cfg(target_arch = "wasm32")]
pub fn start_open_dialog(pending: &PendingFile) -> Option<TraceLoad> {
    let accept: Vec<String> = TRACE_EXTENSIONS.iter().map(|e| format!(".{e}")).collect();
    wasm_open_dialog(pending, &format!("{},.perfr.stream,.orbit.stream,application/json", accept.join(",")));
    None
}

/// A picker for the capture another is compared with: a `.perfr.zip`. The
/// file lands in `pending`, which is not the slot Open fills.
#[cfg(target_arch = "wasm32")]
pub fn start_baseline_dialog(pending: &PendingFile) {
    wasm_open_dialog(pending, ".zip,application/zip");
}

#[cfg(not(target_arch = "wasm32"))]
pub fn start_baseline_dialog() -> Option<std::path::PathBuf> {
    rfd::FileDialog::new().add_filter("perfr capture", &["perfr.zip"]).pick_file()
}

#[cfg(not(target_arch = "wasm32"))]
pub fn start_open_dialog() -> Option<std::path::PathBuf> {
    rfd::FileDialog::new()
        .add_filter("perfr capture", &["perfr.stream", "orbit.stream", "perfr.zip"])
        .add_filter("Chrome / Perfetto trace, perf.data", TRACE_EXTENSIONS)
        .add_filter("perfr story", &["perfr.story", "story.json"])
        .pick_file()
}

#[cfg(not(target_arch = "wasm32"))]
pub fn spawn_path_read(name: String, path: std::path::PathBuf, size: Option<u64>) -> TraceLoad {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || match std::fs::File::open(&path) {
        Ok(mut f) => {
            use std::io::Read;
            let mut buf = vec![0u8; 1 << 20];
            loop {
                match f.read(&mut buf) {
                    Ok(0) => {
                        let _ = tx.send(ByteMsg::Eof);
                        break;
                    }
                    Ok(n) => {
                        if tx.send(ByteMsg::Chunk(buf[..n].to_vec())).is_err() {
                            break;
                        }
                    }
                    Err(e) => {
                        let _ = tx.send(ByteMsg::Error(e.to_string()));
                        break;
                    }
                }
            }
        }
        Err(e) => {
            let _ = tx.send(ByteMsg::Error(e.to_string()));
        }
    });
    TraceLoad::new(name, size, rx)
}

#[cfg(target_arch = "wasm32")]
fn wasm_open_dialog(pending: &PendingFile, accept: &str) {
    use wasm_bindgen::JsCast;
    use web_sys::HtmlInputElement;
    let Some(window) = web_sys::window() else {
        return;
    };
    let Some(document) = window.document() else {
        return;
    };
    let Ok(el) = document.create_element("input") else {
        return;
    };
    let Ok(input) = el.dyn_into::<HtmlInputElement>() else {
        return;
    };
    input.set_type("file");
    input.set_accept(accept);
    let pending = pending.clone();
    let input_clone = input.clone();
    let onchange = wasm_bindgen::closure::Closure::wrap(Box::new(move || {
        let Some(files) = input_clone.files() else {
            return;
        };
        let Some(file) = files.get(0) else {
            return;
        };
        if let Ok(mut g) = pending.lock() {
            *g = Some(file);
        }
    }) as Box<dyn FnMut()>);
    input.set_onchange(Some(onchange.as_ref().unchecked_ref()));
    onchange.forget();
    input.click();
}

#[cfg(target_arch = "wasm32")]
async fn pump_readable_stream(
    reader: web_sys::ReadableStreamDefaultReader,
    tx: mpsc::Sender<ByteMsg>,
) {
    use js_sys::Uint8Array;
    use wasm_bindgen::JsCast;
    use wasm_bindgen_futures::JsFuture;
    loop {
        let Ok(result) = JsFuture::from(reader.read()).await else {
            let _ = tx.send(ByteMsg::Error("read chunk".into()));
            break;
        };
        let Ok(obj) = result.dyn_into::<js_sys::Object>() else {
            break;
        };
        let done = js_sys::Reflect::get(&obj, &wasm_bindgen::JsValue::from_str("done"))
            .ok()
            .and_then(|v| v.as_bool())
            .unwrap_or(true);
        if done {
            let _ = tx.send(ByteMsg::Eof);
            break;
        }
        let Ok(value) = js_sys::Reflect::get(&obj, &wasm_bindgen::JsValue::from_str("value"))
        else {
            break;
        };
        let arr = Uint8Array::new(&value);
        let mut buf = vec![0u8; arr.length() as usize];
        arr.copy_to(&mut buf);
        if tx.send(ByteMsg::Chunk(buf)).is_err() {
            break;
        }
        let _ = JsFuture::from(js_sys::Promise::resolve(&wasm_bindgen::JsValue::UNDEFINED)).await;
    }
}

#[cfg(target_arch = "wasm32")]
fn spawn_wasm_file(file: web_sys::File, tx: mpsc::Sender<ByteMsg>) {
    wasm_bindgen_futures::spawn_local(async move {
        use wasm_bindgen::JsCast;
        use web_sys::ReadableStreamDefaultReader;
        let stream = file.stream();
        let Ok(reader) = stream
            .get_reader()
            .dyn_into::<ReadableStreamDefaultReader>()
        else {
            let _ = tx.send(ByteMsg::Error("readable stream".into()));
            return;
        };
        pump_readable_stream(reader, tx).await;
    });
}

#[cfg(target_arch = "wasm32")]
pub fn start_wasm_file(file: web_sys::File) -> TraceLoad {
    let name = file.name();
    let size = Some(file.size() as u64);
    let (tx, rx) = mpsc::channel();
    spawn_wasm_file(file, tx);
    TraceLoad::new(name, size, rx)
}

/// Install window-level drop so the browser does not navigate away, and so we
/// can stream `File` objects instead of waiting for egui to buffer them.
#[cfg(target_arch = "wasm32")]
pub fn install_window_drop(pending: std::sync::Arc<std::sync::Mutex<Option<web_sys::File>>>) {
    use wasm_bindgen::JsCast;
    use web_sys::DragEvent;
    let Some(window) = web_sys::window() else {
        return;
    };
    let Some(document) = window.document() else {
        return;
    };
    let prevent = wasm_bindgen::closure::Closure::wrap(Box::new(|e: web_sys::Event| {
        e.prevent_default();
    }) as Box<dyn FnMut(_)>);
    let _ = document.add_event_listener_with_callback("dragover", prevent.as_ref().unchecked_ref());
    prevent.forget();
    let pending2 = pending.clone();
    let drop = wasm_bindgen::closure::Closure::wrap(Box::new(move |e: web_sys::Event| {
        e.prevent_default();
        let Ok(de) = e.dyn_into::<DragEvent>() else {
            return;
        };
        let Some(dt) = de.data_transfer() else {
            return;
        };
        let Some(files) = dt.files() else {
            return;
        };
        if let Some(file) = files.get(0) {
            if let Ok(mut g) = pending2.lock() {
                *g = Some(file);
            }
        }
    }) as Box<dyn FnMut(_)>);
    let _ = document.add_event_listener_with_callback("drop", drop.as_ref().unchecked_ref());
    drop.forget();
}

/// Same-origin `?trace=/path.json` so a drop/Open session can be linked.
/// Rejects absolute URLs and `..` — fetch stays on this origin.
///
/// The address of a page is written by whoever links to it, another
/// site's page included, so what it names is fetched from this origin
/// only, and by the browser's own rule rather than this file's reading of
/// the path (`mode: same-origin`, redirects refused): `/\evil.example/x`
/// passed every test here and is another site's URL to `fetch`. The file
/// goes into a slot of its own, for the app to treat as what it is: a
/// trace someone else chose, to draw and nothing more.
#[cfg(target_arch = "wasm32")]
pub fn install_query_trace(pending: PendingFile) {
    use wasm_bindgen::JsCast;
    use wasm_bindgen_futures::JsFuture;
    let Some(window) = web_sys::window() else {
        return;
    };
    let Ok(search) = window.location().search() else {
        return;
    };
    let Some(path) = same_origin_trace_path(&search) else {
        return;
    };
    wasm_bindgen_futures::spawn_local(async move {
        let Some(window) = web_sys::window() else {
            return;
        };
        let init = web_sys::RequestInit::new();
        init.set_mode(web_sys::RequestMode::SameOrigin);
        init.set_redirect(web_sys::RequestRedirect::Error);
        let fetch = match JsFuture::from(window.fetch_with_str_and_init(&path, &init)).await {
            Ok(v) => v,
            Err(_) => return,
        };
        let Ok(resp) = fetch.dyn_into::<web_sys::Response>() else {
            return;
        };
        if !resp.ok() {
            return;
        }
        let Ok(blob_p) = resp.blob() else {
            return;
        };
        let Ok(blob_v) = JsFuture::from(blob_p).await else {
            return;
        };
        let Ok(blob) = blob_v.dyn_into::<web_sys::Blob>() else {
            return;
        };
        let name = path.rsplit('/').next().unwrap_or("trace.json");
        let parts = js_sys::Array::new();
        parts.push(&blob);
        let Ok(file) = web_sys::File::new_with_blob_sequence(&parts, name) else {
            return;
        };
        if let Ok(mut g) = pending.lock() {
            *g = Some(file);
        }
    });
}

#[cfg(any(target_arch = "wasm32", test))]
fn same_origin_trace_path(search: &str) -> Option<String> {
    let q = search.strip_prefix('?').unwrap_or(search);
    for part in q.split('&') {
        let Some((k, v)) = part.split_once('=') else {
            continue;
        };
        if k != "trace" {
            continue;
        }
        // `+` for a space, as a form would write it: this reader always
        // took it that way.
        let decoded = crate::util::percent_decode(&v.replace('+', " "));
        if !decoded.starts_with('/') || decoded.starts_with("//") {
            return None;
        }
        if decoded.contains("://") || decoded.split('/').any(|s| s == "..") {
            return None;
        }
        // A URL parser reads `\` as `/` and drops tabs and line breaks,
        // so `/\host/x` and `/<tab>/host/x` are `//host/x`: another site.
        // A query or a fragment has no place in a file's path either, and
        // with one `/api/status?x=.json` passed for a trace.
        if decoded.chars().any(|c| c.is_control() || matches!(c, '\\' | '?' | '#')) {
            return None;
        }
        // The service's API is not a trace, and a capture is opened by the
        // reader (a drop, the Open dialog), never by a link.
        let lower = decoded.to_ascii_lowercase();
        if lower.starts_with("/api/") || lower.ends_with(".perfr.zip") || lower.ends_with(".perfr.stream") {
            return None;
        }
        if is_trace_name(&decoded) {
            return Some(decoded);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_trace_is_same_origin_only() {
        assert_eq!(
            same_origin_trace_path("?trace=/traces/a.json"),
            Some("/traces/a.json".into())
        );
        assert_eq!(
            same_origin_trace_path("?trace=%2Ftraces%2Ffoo.json.gz"),
            Some("/traces/foo.json.gz".into())
        );
        // A name outside ASCII arrives as the escaped bytes of its UTF-8.
        assert_eq!(
            same_origin_trace_path("?trace=/traces/caf%C3%A9+au+lait.json"),
            Some("/traces/café au lait.json".into())
        );
        assert!(same_origin_trace_path("?trace=https://evil/x.json").is_none());
        assert!(same_origin_trace_path("?trace=//evil/x.json").is_none());
        assert!(same_origin_trace_path("?trace=/traces/../secret.json").is_none());
        assert!(same_origin_trace_path("?trace=/tmp/x.txt").is_none());
        // What a URL parser turns into another site's address.
        assert!(same_origin_trace_path("?trace=/%5Cevil.example/x.json").is_none());
        assert!(same_origin_trace_path("?trace=/%09/evil.example/x.json").is_none());
        assert!(same_origin_trace_path("?trace=/%0A/evil.example/x.json").is_none());
        // The service's own API dressed as a trace, and a capture.
        assert!(same_origin_trace_path("?trace=/api/status%3Fx%3D.json").is_none());
        assert!(same_origin_trace_path("?trace=/api/capture/export%3Fformat%3Dbundle%26x%3D.perfr.zip").is_none());
        assert!(same_origin_trace_path("?trace=/api/x.json").is_none());
        assert!(same_origin_trace_path("?trace=/traces/x.json%23y.json").is_none());
        assert!(same_origin_trace_path("?trace=/captures/week.perfr.zip").is_none());
        assert!(same_origin_trace_path("?trace=/captures/week.PERFR.ZIP").is_none());
        assert_eq!(
            same_origin_trace_path("?trace=/traces/scroll.pftrace"),
            Some("/traces/scroll.pftrace".into())
        );
    }

    #[test]
    fn perfetto_names_are_traces() {
        for n in ["a.pftrace", "A.PFTRACE", "b.perfetto-trace", "c.perfetto_trace.gz", "d.pb", "e.pb.gz"] {
            assert!(is_trace_name(n), "{n}");
        }
        assert!(!is_trace_name("notes.txt"));
        // `.perfr.zip` is a zip too; the app asks `is_bundle_name` first.
        assert!(is_trace_name("x.zip"));
    }

    #[test]
    fn what_perf_record_writes_is_a_trace_by_any_of_its_names() {
        for n in ["perf.data", "perf.data.old", "PERF.DATA", "perf.data.2026-11-14", "/tmp/run/perf.data", "server.data", "server.data.old", "run.data.gz"] {
            assert!(is_trace_name(n), "{n}");
        }
        for n in ["perf.data", "perf.data.old", "/tmp/run/perf.data", "server.data"] {
            assert!(is_perf_data_name(n), "{n}");
        }
        // A page reads a gzip of one itself: the service takes the file
        // as `perf record` wrote it.
        for n in ["run.data.gz", "perf.data.gz", "perf.data.old.gz", "perf.data.zip"] {
            assert!(!is_perf_data_name(n), "{n}");
            assert!(is_trace_name(n), "{n}");
        }
        assert!(!is_perf_data_name("trace.json"));
        assert!(!is_perf_data_name("database.txt"));
        assert!(!is_trace_name("perf.txt"));
    }

}
