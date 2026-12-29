// Copyright (c) 2026 The perfr Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! `cpp/perfr.cpp` is the producer a second time, in C++ source, for a
//! program that can neither load `libperfr` nor link `libperfr_api.a`.
//!
//! Two producers are two places for the segment layout to be written down,
//! and the service only ever learns that they disagree by drawing nothing.
//! So this reads what the C++ one writes with the reader the service uses,
//! record by record. A probe (`cpp/tests/probe.cpp`) makes the calls in a
//! process of its own; this is the service. They take turns over a pipe,
//! because a producer writes nothing until a reader says it is capturing.
//!
//! `CXX` picks the compiler (default `c++`) and `PERFR_CPP_TEST_FLAGS` adds
//! to its flags, which is how the probe is run under a sanitizer.

#![cfg(target_os = "linux")]

use perfr_scope_ring::event::{flags, kind, level};
use perfr_scope_ring::merge::{drain, Cursors};
use perfr_scope_ring::ring::{layout_size, MAGIC};
use perfr_scope_ring::shm::{now_monotonic_ns, segment_directory, shm_file_name};
use perfr_scope_ring::text::{Completeness, TextAssembler};
use perfr_scope_ring::{
    ring_for_thread, segment_version, ScopeEvent, ScopeRingReader, DEFAULT_RING_COUNT,
    DEFAULT_SLOTS_PER_RING, INLINE_TEXT, MAX_NAME_BYTES, VERSION,
};
use std::io::{BufRead, BufReader, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::OnceLock;

/// Compiles the probe with `perfr.cpp`. `None` when there is no C++ compiler
/// to ask, which skips the test; a compiler that runs and fails is a failure.
fn build(name: &str, extra: &[&str]) -> Option<PathBuf> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let out = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
    let compiler = std::env::var("CXX").unwrap_or_else(|_| "c++".to_string());
    let mut command = Command::new(&compiler);
    command.args([
        "-std=c++11",
        "-O2",
        "-g",
        "-Wall",
        "-Wextra",
        "-Werror",
        "-pedantic",
        "-pthread",
    ]);
    command
        .arg("-DPERFR_STATIC")
        .arg("-I")
        .arg(root.join("include"));
    if let Ok(more) = std::env::var("PERFR_CPP_TEST_FLAGS") {
        command.args(more.split_whitespace());
    }
    command.args(extra);
    command
        .arg(root.join("cpp/tests/probe.cpp"))
        .arg(root.join("cpp/perfr.cpp"))
        .arg("-o")
        .arg(&out);
    match command.output() {
        Err(error) => {
            eprintln!("skipped: {compiler} did not run ({error})");
            None
        }
        Ok(output) => {
            assert!(
                output.status.success(),
                "cpp/perfr.cpp did not compile:\n{}",
                String::from_utf8_lossy(&output.stderr)
            );
            Some(out)
        }
    }
}

/// The probe, built once however many tests ask.
fn probe_binary() -> Option<&'static Path> {
    static BUILT: OnceLock<Option<PathBuf>> = OnceLock::new();
    BUILT
        .get_or_init(|| build("perfr-cpp-probe", &[]))
        .as_deref()
}

/// A running probe, and the pipe the two sides take turns over.
struct Probe {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

impl Probe {
    fn start(binary: &Path, arguments: &[&str]) -> Probe {
        let mut child = Command::new(binary)
            .args(arguments)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("the probe starts");
        let stdin = child.stdin.take().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        Probe {
            child,
            stdin,
            stdout,
        }
    }

    /// The probe's next line, which must begin with `word`: its fields.
    fn told(&mut self, word: &str) -> Vec<String> {
        let mut line = String::new();
        self.stdout.read_line(&mut line).expect("the probe's pipe");
        let fields: Vec<String> = line.split_whitespace().map(str::to_string).collect();
        assert_eq!(
            fields.first().map(String::as_str),
            Some(word),
            "the probe said {line:?}"
        );
        fields
    }

    /// Ends this side's turn.
    fn go(&mut self) {
        self.stdin.write_all(b"\n").expect("the probe's pipe");
        self.stdin.flush().expect("the probe's pipe");
    }

    /// Lets the probe return from `main`, and waits for it.
    fn finish(mut self) {
        self.go();
        let status = self.child.wait().expect("the probe exits");
        assert!(status.success(), "the probe failed: {status}");
    }
}

fn field<T: std::str::FromStr>(fields: &[String], index: usize) -> T
where
    T::Err: std::fmt::Debug,
{
    fields[index]
        .parse()
        .unwrap_or_else(|error| panic!("field {index} of {fields:?}: {error:?}"))
}

fn segment_file(pid: u32) -> PathBuf {
    segment_directory().join(shm_file_name(pid))
}

/// Every record in the segment, ring after ring, and how many were lost.
fn drain_all(reader: &ScopeRingReader) -> (Vec<ScopeEvent>, u64) {
    let rings = reader.rings();
    let mut cursors = Cursors::for_rings(rings.ring_count());
    let pass = drain(rings, &mut cursors, now_monotonic_ns());
    (
        pass.slices
            .into_iter()
            .flat_map(|slice| slice.events)
            .collect(),
        pass.dropped,
    )
}

fn total_claims(reader: &ScopeRingReader) -> u64 {
    (0..reader.rings().ring_count())
        .map(|ring| reader.rings().write_cursor(ring))
        .sum()
}

/// Walks a thread's records in the order it wrote them.
struct Records<'a> {
    events: std::slice::Iter<'a, ScopeEvent>,
    tid: u32,
}

impl Records<'_> {
    fn next(&mut self, what: &str) -> ScopeEvent {
        let event = *self
            .events
            .next()
            .unwrap_or_else(|| panic!("the segment ends before {what}"));
        assert_eq!(event.tid, self.tid, "{what}: recorded under another thread");
        event
    }

    /// A record of `kind` with `name`, which may run on into continuations:
    /// the head, checked chunk by chunk and not through the assembler, so
    /// that this says what is in the segment and not what a reader made of it.
    fn named(&mut self, kind: u8, flag_bits: u8, name: &[u8]) -> ScopeEvent {
        let what = String::from_utf8_lossy(&name[..name.len().min(40)]).into_owned();
        let cut = name.len() > MAX_NAME_BYTES;
        let carried = &name[..name.len().min(MAX_NAME_BYTES)];
        let head = self.next(&what);
        assert_eq!(head.kind, kind, "{what}: kind");
        let first = carried.len().min(INLINE_TEXT);
        let mut rest = &carried[first..];
        let mut expected = flag_bits;
        if !rest.is_empty() {
            expected |= flags::MORE_TEXT;
        } else if cut {
            expected |= flags::CUT;
        }
        assert_eq!(head.flags, expected, "{what}: flags");
        assert_eq!(head.depth, 0, "{what}: a head has no chain position");
        assert_eq!(head.text_bytes(), &carried[..first], "{what}: inline text");
        assert!(
            head.text[first..].iter().all(|&byte| byte == 0),
            "{what}: bytes past the name are zero"
        );
        let mut position = 1u32;
        while !rest.is_empty() {
            let chunk = self.next(&what);
            let take = rest.len().min(INLINE_TEXT);
            assert_eq!(chunk.kind, kind::TEXT, "{what}: continuation {position}");
            assert_eq!(u32::from(chunk.depth), position, "{what}: chain position");
            assert_eq!(
                chunk.scope_id, head.scope_id,
                "{what}: a continuation shares its head's key"
            );
            assert_eq!(
                chunk.timestamp_ns, head.timestamp_ns,
                "{what}: and its timestamp"
            );
            assert_eq!(
                chunk.text_bytes(),
                &rest[..take],
                "{what}: continuation {position} text"
            );
            rest = &rest[take..];
            let expected = if !rest.is_empty() {
                flags::MORE_TEXT
            } else if cut {
                flags::CUT
            } else {
                0
            };
            assert_eq!(
                chunk.flags, expected,
                "{what}: continuation {position} flags"
            );
            position += 1;
        }
        head
    }

    fn stop(&mut self, handle: u64) -> ScopeEvent {
        let event = self.next("a stop");
        assert_eq!(
            (event.kind, event.scope_id),
            (kind::SCOPE_STOP, handle),
            "a stop of {handle:#x}"
        );
        assert_eq!(
            (event.flags, event.text_len, event.depth),
            (0, 0, 0),
            "a stop carries nothing else"
        );
        event
    }

    /// A scope from start to stop, and its handle.
    fn scope(&mut self, flag_bits: u8, name: &[u8]) -> u64 {
        let start = self.named(kind::SCOPE_START, flag_bits, name);
        self.stop(start.scope_id);
        start.scope_id
    }

    fn end(&mut self) {
        assert!(
            self.events.next().is_none(),
            "the segment holds more than was recorded"
        );
    }
}

#[test]
fn every_call_writes_the_record_the_rust_producer_would() {
    let Some(binary) = probe_binary() else { return };
    let mut probe = Probe::start(binary, &["records"]);
    let said = probe.told("pid");
    let (pid, tid): (u32, u32) = (field(&said, 1), field(&said, 3));
    assert_eq!(pid, probe.child.id());

    // "init <first> <second> before <handle> available <0|1> descriptor <0|1>"
    let said = probe.told("init");
    assert_eq!(
        (said[1].as_str(), said[2].as_str()),
        ("0", "0"),
        "perfr_init succeeds, and again"
    );
    assert_eq!(
        said[4], "0",
        "a scope before perfr_init has the zero handle"
    );
    assert_eq!(said[6], "1", "perfr_available() in a static build");
    let publishes_descriptor = said[8] == "1";
    let said = probe.told("quiet");
    assert_eq!(
        (said[1].as_str(), said[2].as_str()),
        ("0", "0"),
        "no handle while nobody captures"
    );

    // The segment, as a service finds it.
    let file = segment_file(pid);
    let meta = std::fs::metadata(&file).expect("the segment is in the shared-memory directory");
    assert_eq!(meta.mode() & 0o777, 0o600, "only its user may open it");
    assert_eq!(
        meta.len() as usize,
        layout_size(DEFAULT_RING_COUNT, DEFAULT_SLOTS_PER_RING),
        "the default budget"
    );
    assert_eq!(segment_version(pid), Some(VERSION));
    let header = std::fs::read(&file).unwrap();
    let word = |at: usize| u32::from_ne_bytes(header[at..at + 4].try_into().unwrap());
    assert_eq!(u64::from_ne_bytes(header[0..8].try_into().unwrap()), MAGIC);
    assert_eq!(
        [
            word(8),
            word(12),
            word(16),
            word(20),
            word(24),
            word(32),
            word(36)
        ],
        [
            VERSION,
            DEFAULT_RING_COUNT as u32,
            DEFAULT_SLOTS_PER_RING as u32,
            56,
            pid,
            2,
            0
        ],
        "version, rings, slots, record size, pid, api version, superseded"
    );
    let reader = ScopeRingReader::open(pid).expect("the service's reader accepts the segment");
    assert!(reader.writer_alive(), "the producer holds its lease");
    // An injected agent is told where this copy of the API is, except by a
    // build whose function pointers are not addresses it could call.
    assert_eq!(reader.api_descriptor() != 0, publishes_descriptor);
    if reader.capturing_readers() != 0 {
        // Some perfr on this machine is capturing right now, and has been
        // handed the records this test is about to count.
        eprintln!("skipped: another reader is capturing pid {pid}");
        return;
    }
    assert_eq!(
        total_claims(&reader),
        0,
        "nothing is written while nobody captures"
    );

    reader.set_capturing(true);
    let before = now_monotonic_ns();
    probe.go();
    let said = probe.told("handles");
    let after = now_monotonic_ns();
    let (outer, marker, job, hooked): (u64, u64, u64, u64) = (
        field(&said, 1),
        field(&said, 2),
        field(&said, 3),
        field(&said, 4),
    );
    // The first thread to record, counting from one, and its first handles.
    let handle = |counter: u64| (1 << 32) | counter;
    assert_eq!(
        [outer, marker, job, hooked],
        [handle(1), handle(2), handle(3), handle(6)]
    );

    let (events, dropped) = drain_all(&reader);
    assert_eq!(dropped, 0);
    assert_eq!(
        events.len() as u64,
        total_claims(&reader),
        "every claim was committed"
    );
    let ring = ring_for_thread(u64::from(tid), reader.rings().ring_count());
    assert_eq!(
        reader.rings().write_cursor(ring),
        events.len() as u64,
        "one thread writes one ring"
    );
    let mut records = Records {
        events: events.iter(),
        tid,
    };

    assert_eq!(
        records.named(kind::SCOPE_START, 0, b"outer").scope_id,
        outer
    );
    assert_eq!(records.named(kind::INSTANT, 0, b"marker").scope_id, marker);
    assert_eq!(
        records
            .named(kind::SCOPE_START, flags::ASYNC, b"job")
            .scope_id,
        job
    );
    let link = records.next("the link");
    assert_eq!(
        (link.kind, link.scope_id, link.text_len),
        (kind::LINK, marker, 8)
    );
    assert_eq!(
        u64::from_le_bytes(link.text[..8].try_into().unwrap()),
        job,
        "the target handle"
    );
    let value = records.named(kind::VALUE, 0, b"hp");
    assert_eq!(value.value(), Some(42.5));
    records.stop(job);
    records.stop(outer);

    // A span carries the times it was given, not the clock.
    let replayed = records.named(kind::SCOPE_START, 0, b"replayed");
    assert_eq!((replayed.scope_id, replayed.timestamp_ns), (handle(4), 111));
    assert_eq!(records.stop(handle(4)).timestamp_ns, 222);
    let gpu = records.named(kind::SCOPE_START, flags::ASYNC, b"gpu");
    assert_eq!((gpu.scope_id, gpu.timestamp_ns), (handle(5), 333));
    assert_eq!(records.stop(handle(5)).timestamp_ns, 444);

    assert_eq!(records.scope(flags::DYNAMIC, b"hooked"), hooked);
    let warn = records.named(kind::LOG, level::to_flags(level::WARN), b"careful");
    assert_eq!(
        (warn.scope_id, level::from_flags(warn.flags)),
        (handle(7), level::WARN)
    );
    let fatal = records.named(kind::LOG, level::to_flags(level::FATAL), b"past fatal");
    assert_eq!(
        level::from_flags(fatal.flags),
        level::FATAL,
        "a level past fatal is fatal"
    );
    assert_eq!(records.named(kind::FRAME, 0, b"").scope_id, handle(9));
    assert_eq!(
        records.named(kind::FRAME, 0, b"physics").scope_id,
        handle(10)
    );
    assert_eq!(records.scope(0, b"raii"), handle(11));

    // Names around the edges of a record.
    assert_eq!(records.scope(0, b""), handle(12));
    assert_eq!(
        records.scope(0, b""),
        handle(13),
        "a null name is an empty one, whatever its length"
    );
    records.scope(0, &[b'a'; 32]);
    records.scope(0, &[b'b'; 33]);
    records.scope(0, &[b'L'; 100]);
    records.scope(0, &[b'm'; MAX_NAME_BYTES]);
    records.scope(0, &[b'x'; MAX_NAME_BYTES + 1]);
    assert_eq!(records.scope(0, b"raw\0\xff!"), handle(19));
    let long_value = records.named(kind::VALUE, 0, &[b'V'; 40]);
    assert_eq!(long_value.value(), Some(-1.5));
    records.end();

    // Every timestamp that was not supplied is the clock the service uses.
    for event in events
        .iter()
        .filter(|e| ![111, 222, 333, 444].contains(&e.timestamp_ns))
    {
        assert!(
            (before..=after).contains(&event.timestamp_ns),
            "CLOCK_MONOTONIC, read between the two turns"
        );
    }

    // And what the service's own assembler makes of the names.
    let mut assembler = TextAssembler::new();
    let names: Vec<(String, Completeness)> =
        events.iter().filter_map(|e| assembler.accept(e)).collect();
    assert!(names.contains(&("L".repeat(100), Completeness::Complete)));
    assert!(names.contains(&("m".repeat(MAX_NAME_BYTES), Completeness::Complete)));
    assert!(
        names.contains(&("x".repeat(MAX_NAME_BYTES), Completeness::Truncated)),
        "a cut name says so"
    );
    assert!(names.contains(&("V".repeat(40), Completeness::Complete)));

    probe.finish();
    assert!(
        !file.exists(),
        "a process that returns from main takes its segment with it"
    );
}

/// The name worker `worker` gives its scope number `sequence`: forty bytes,
/// so a head and one continuation.
fn worker_name(worker: usize, sequence: usize) -> String {
    format!("w{worker:02}:{sequence:010}:{}", ".".repeat(25))
}

/// Checks one thread's records against what the probe's worker wrote, and
/// returns how many scopes arrived whole: a start, its continuation and its
/// stop, one after the other. `complete` says nothing was lost, so every
/// scope is whole and the sequence has no gaps. Otherwise a lap may have
/// taken the front of a scope, and a producer that found its slot still held
/// by a writer a lap behind may have given a record up from the middle.
fn check_worker(events: &[ScopeEvent], tid: u32, complete: bool) -> usize {
    let mine: Vec<&ScopeEvent> = events.iter().filter(|e| e.tid == tid).collect();
    let mut worker = None;
    let mut last_sequence = None;
    let mut whole = 0;
    let mut at = 0;
    while at < mine.len() {
        let head = mine[at];
        at += 1;
        match head.kind {
            kind::SCOPE_START => {}
            kind::TEXT => {
                assert!(
                    !complete,
                    "a continuation with no start before it, and nothing was lost"
                );
                assert_eq!(
                    (head.depth, head.text_bytes()),
                    (1, &worker_name(0, 0).as_bytes()[INLINE_TEXT..])
                );
                continue;
            }
            kind::SCOPE_STOP => {
                assert!(
                    !complete,
                    "a stop with no start before it, and nothing was lost"
                );
                assert_eq!((head.flags, head.text_len), (0, 0));
                continue;
            }
            other => panic!("a kind no worker writes: {other}"),
        }
        let text =
            std::str::from_utf8(head.text_bytes()).expect("a head is whole, or it is not there");
        assert_eq!(text.len(), INLINE_TEXT);
        let (index, sequence): (usize, usize) =
            (text[1..3].parse().unwrap(), text[4..14].parse().unwrap());
        assert_eq!(
            *worker.get_or_insert(index),
            index,
            "two workers' records under one thread id"
        );
        assert!(
            last_sequence.is_none_or(|last| sequence > last),
            "a thread's scopes arrive in its order"
        );
        if complete {
            assert_eq!(
                sequence,
                last_sequence.map_or(0, |last: usize| last + 1),
                "nothing is missing"
            );
        }
        last_sequence = Some(sequence);
        let name = worker_name(index, sequence);
        assert_eq!(text, &name[..INLINE_TEXT]);
        assert_eq!(head.flags, flags::MORE_TEXT);
        let follows = |offset: usize, kind: u8| {
            mine.get(at + offset)
                .is_some_and(|next| next.kind == kind && next.scope_id == head.scope_id)
        };
        if follows(0, kind::TEXT) && follows(1, kind::SCOPE_STOP) {
            let (tail, stop) = (mine[at], mine[at + 1]);
            assert_eq!(tail.depth, 1);
            assert_eq!(
                tail.text_bytes(),
                &name.as_bytes()[INLINE_TEXT..],
                "the rest of the same name"
            );
            assert!(stop.timestamp_ns >= head.timestamp_ns);
            whole += 1;
            at += 2;
        } else {
            assert!(
                !complete,
                "scope {sequence} of worker {index} is not whole, and nothing was lost"
            );
        }
    }
    whole
}

#[test]
fn threads_sharing_rings_keep_their_order_and_lose_nothing() {
    let Some(binary) = probe_binary() else { return };
    // More threads than rings, so rings are shared, and few enough records
    // that all of them fit one ring even if every thread hashed to it.
    let (threads, count) = (32usize, 340usize);
    assert!(threads * count * 3 <= DEFAULT_SLOTS_PER_RING);
    let mut probe = Probe::start(
        binary,
        &["threads", &threads.to_string(), &count.to_string()],
    );
    let said = probe.told("pid");
    let pid: u32 = field(&said, 1);
    assert_eq!(said[3], "0");
    let reader = ScopeRingReader::open(pid).unwrap();
    reader.set_capturing(true);
    probe.go();
    let said = probe.told("done");
    let tids: Vec<u32> = (1..said.len()).map(|index| field(&said, index)).collect();
    assert_eq!(tids.len(), threads);

    let (events, dropped) = drain_all(&reader);
    assert_eq!(dropped, 0);
    assert_eq!(
        events.len(),
        threads * count * 3,
        "a start, a continuation and a stop for every scope"
    );
    let rings_used = (0..reader.rings().ring_count())
        .filter(|&ring| reader.rings().write_cursor(ring) != 0)
        .count();
    assert!(rings_used < threads, "threads shared rings");
    for &tid in &tids {
        assert_eq!(check_worker(&events, tid, true), count);
    }
    // Handles are distinct across threads: the top half is the thread.
    let mut handles: Vec<u64> = events
        .iter()
        .filter(|e| e.kind == kind::SCOPE_START)
        .map(|e| e.scope_id)
        .collect();
    handles.sort_unstable();
    handles.dedup();
    assert_eq!(handles.len(), threads * count);
    probe.finish();
}

#[test]
fn a_lapped_ring_is_counted_and_what_is_left_is_whole() {
    let Some(binary) = probe_binary() else { return };
    let (threads, count) = (4usize, 40_000usize);
    let mut probe = Probe::start(
        binary,
        &["threads", &threads.to_string(), &count.to_string()],
    );
    let said = probe.told("pid");
    let pid: u32 = field(&said, 1);
    let reader = ScopeRingReader::open(pid).unwrap();
    reader.set_capturing(true);
    // A reader that has read nothing: every slot the producer comes round
    // to is one it has not read, and the producer counts it.
    reader.publish_read_cursors(&vec![0; reader.rings().ring_count()]);
    probe.go();
    let said = probe.told("done");
    let tids: Vec<u32> = (1..said.len()).map(|index| field(&said, index)).collect();

    let capacity = reader.rings().slots_per_ring() as u64;
    let claims = total_claims(&reader);
    assert_eq!(
        claims,
        (threads * count * 3) as u64,
        "a claim for every record, kept or not"
    );
    let lapped: u64 = (0..reader.rings().ring_count())
        .map(|ring| reader.rings().write_cursor(ring).saturating_sub(capacity))
        .sum();
    assert!(lapped > 0, "the rings went round");
    let (events, dropped) = drain_all(&reader);
    assert_eq!(
        events.len() as u64 + dropped,
        claims,
        "read or counted as lost, every one"
    );
    assert!(dropped >= lapped);

    // The producer's own account of what it overwrote, by thread and kind.
    let tallies = reader.rings().snapshot_drops();
    let counted: u64 = tallies.iter().map(|tally| u64::from(tally.count)).sum();
    assert!(
        counted >= lapped,
        "the drop table has {counted} of {lapped} overwritten records"
    );
    for tally in &tallies {
        assert!(
            tally.tid == 0 || tids.contains(&tally.tid),
            "a loss under a thread that wrote nothing"
        );
        assert!(
            matches!(
                tally.kind,
                kind::SCOPE_START | kind::SCOPE_STOP | kind::TEXT | 0xFF
            ),
            "a loss of a kind nobody wrote: {}",
            tally.kind
        );
    }
    let whole: usize = tids
        .iter()
        .map(|&tid| check_worker(&events, tid, false))
        .sum();
    assert!(whole > 0);
    probe.finish();
}

#[test]
fn a_forked_child_starts_inert_and_is_instrumented_again_by_init() {
    let Some(binary) = probe_binary() else { return };
    let mut probe = Probe::start(binary, &["fork"]);
    let said = probe.told("pid");
    let parent: u32 = field(&said, 1);
    let parent_reader = ScopeRingReader::open(parent).unwrap();
    parent_reader.set_capturing(true);
    probe.go();
    let said = probe.told("parent");
    let in_parent: u64 = field(&said, 1);
    assert_ne!(in_parent, 0);
    let written = total_claims(&parent_reader);
    assert_eq!(written, 1);
    probe.go();

    // "child <pid> before <handle> init <status> tid <tid>"
    let said = probe.told("child");
    let (child, before, status, tid): (u32, u64, i32, u32) = (
        field(&said, 1),
        field(&said, 3),
        field(&said, 5),
        field(&said, 7),
    );
    assert_ne!(child, parent);
    assert_eq!(before, 0, "the child wrote into its parent's segment");
    assert_eq!(status, 0, "perfr_init in the child");
    assert_eq!(
        tid, child,
        "the child's only thread has the child's pid as its id"
    );
    assert_eq!(
        total_claims(&parent_reader),
        written,
        "the child wrote into its parent's rings"
    );
    // A lock on a file lasts as long as anything refers to the open file,
    // and a mapping does: while the child maps its parent's segment the
    // parent's lease is held by a process that may outlive it.
    let maps = std::fs::read_to_string(format!("/proc/{child}/maps")).unwrap();
    assert!(
        !maps.contains(&shm_file_name(parent)),
        "the child still maps its parent's segment"
    );
    assert!(
        maps.contains(&shm_file_name(child)),
        "the child has a segment of its own"
    );
    let child_reader = ScopeRingReader::open(child).expect("the child's segment opens");
    child_reader.set_capturing(true);
    probe.go();

    let said = probe.told("child-wrote");
    let in_child: u64 = field(&said, 1);
    // The second thread of the program to record, as the handles count them.
    assert_eq!(in_child, (2 << 32) | 1);
    let (events, _) = drain_all(&child_reader);
    let mut records = Records {
        events: events.iter(),
        tid: child,
    };
    assert_eq!(records.scope(0, b"in the child"), in_child);
    records.end();
    probe.go();

    let said = probe.told("parent-done");
    assert_eq!(said[1], "0", "the child's exit status");
    assert!(
        !segment_file(child).exists(),
        "the child's segment went with it"
    );
    assert!(
        segment_file(parent).exists(),
        "the child's exit removed its parent's segment"
    );
    assert!(parent_reader.writer_alive());
    let (events, _) = drain_all(&parent_reader);
    let mut records = Records {
        events: events.iter(),
        tid: parent,
    };
    assert_eq!(records.scope(0, b"in the parent"), in_parent);
    records.end();
    probe.finish();
    assert!(!segment_file(parent).exists());
}

#[test]
fn init_after_shutdown_makes_a_new_segment_and_marks_the_old_one() {
    let Some(binary) = probe_binary() else { return };
    let mut probe = Probe::start(binary, &["reinit"]);
    let said = probe.told("pid");
    let pid: u32 = field(&said, 1);
    let file = segment_file(pid);
    let first = ScopeRingReader::open(pid).unwrap();
    let first_inode = std::fs::metadata(&file).unwrap().ino();
    first.set_capturing(true);
    probe.go();

    probe.told("shutdown");
    assert!(!file.exists(), "perfr_shutdown removes the name");
    assert!(!first.superseded());
    probe.go();

    let said = probe.told("init");
    assert_eq!(said[1], "0");
    assert_ne!(
        std::fs::metadata(&file)
            .expect("a segment under the name again")
            .ino(),
        first_inode
    );
    assert!(
        first.superseded(),
        "a capture still reading the old segment is told to look again"
    );
    let second = ScopeRingReader::open(pid).unwrap();
    second.set_capturing(true);
    probe.go();

    probe.told("done");
    let (events, _) = drain_all(&first);
    let mut records = Records {
        events: events.iter(),
        tid: pid,
    };
    assert_eq!(records.scope(0, b"first"), (1 << 32) | 1);
    // Shut down is not switched off: the segment is written while a reader
    // that already has it goes on capturing.
    assert_eq!(records.scope(0, b"after shutdown"), (1 << 32) | 2);
    records.end();
    let (events, _) = drain_all(&second);
    let mut records = Records {
        events: events.iter(),
        tid: pid,
    };
    assert_eq!(records.scope(0, b"second"), (1 << 32) | 3);
    records.end();
    probe.finish();
    assert!(!file.exists());
}

#[test]
fn a_live_segment_of_another_copy_of_the_api_is_not_replaced() {
    let Some(binary) = probe_binary() else { return };
    let mut probe = Probe::start(binary, &["already"]);
    let said = probe.told("pid");
    let pid: u32 = field(&said, 1);

    // What an injected agent that brought its own producer leaves under the
    // process's name: a valid segment, an address in it, and the lease held.
    let path = segment_file(pid);
    let other = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)
        .unwrap();
    other
        .set_len(layout_size(DEFAULT_RING_COUNT, DEFAULT_SLOTS_PER_RING) as u64)
        .unwrap();
    let mut header = [0u8; 64];
    header[0..8].copy_from_slice(&MAGIC.to_ne_bytes());
    for (at, word) in [
        (8, VERSION),
        (12, DEFAULT_RING_COUNT as u32),
        (16, DEFAULT_SLOTS_PER_RING as u32),
        (20, 56),
        (24, pid),
        (32, 2),
    ] {
        header[at..at + 4].copy_from_slice(&word.to_ne_bytes());
    }
    header[40..48].copy_from_slice(&0x1234u64.to_ne_bytes());
    std::os::unix::fs::FileExt::write_all_at(&other, &header, 0).unwrap();
    // SAFETY: a lock on a descriptor this test owns.
    assert_eq!(
        unsafe { libc::flock(other.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
        0
    );
    let inode = std::fs::metadata(&path).unwrap().ino();
    probe.go();

    let said = probe.told("init");
    assert_eq!(
        field::<i32>(&said, 1),
        -libc::EALREADY,
        "the instance in use is left alone"
    );
    assert_eq!(said[3], "0", "and this copy records nothing");
    assert_eq!(
        std::fs::metadata(&path).unwrap().ino(),
        inode,
        "the other copy's segment was replaced"
    );

    // The same file with nobody holding it is what a dead process with this
    // pid left behind, and that is replaced.
    drop(other);
    probe.go();
    let said = probe.told("init");
    assert_eq!(said[1], "0");
    assert_ne!(std::fs::metadata(&path).unwrap().ino(), inode);
    let reader = ScopeRingReader::open(pid).expect("a segment of the probe's own");
    assert!(reader.writer_alive());
    assert_ne!(reader.api_descriptor(), 0x1234);
    probe.finish();
    assert!(!path.exists());
}

#[test]
fn where_there_is_no_producer_every_call_is_a_no_op_and_init_says_so() {
    // What the file compiles to off Linux, built here by asking for it.
    let Some(binary) = build("perfr-cpp-probe-inert", &["-DPERFR_CPP_INERT"]) else {
        return;
    };
    let mut probe = Probe::start(&binary, &["inert"]);
    // "pid <pid> init <status> handles <a> <b> <c> now <ns>"
    let said = probe.told("pid");
    let pid: u32 = field(&said, 1);
    assert_eq!(field::<i32>(&said, 3), -libc::ENOSYS);
    assert_eq!(&said[5..8], ["0", "0", "0"]);
    assert_eq!(said[9], "0");
    assert!(!segment_file(pid).exists());
    probe.finish();
}
