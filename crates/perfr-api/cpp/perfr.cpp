// Copyright (c) 2026 The perfr Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

// perfr manual instrumentation as one C++ source file.
//
//     c++ -std=c++11 -DPERFR_STATIC -Iinclude app.cpp cpp/perfr.cpp -pthread
//
// perfr.h on its own loads libperfr at run time, and with PERFR_STATIC it
// declares the calls as externs for libperfr_api.a to define. Either way the
// producer comes from a library built somewhere else. This file is the same
// producer in source, for a program that can load nothing and link nothing
// it did not compile: a fully static executable on a libc with no dlopen, a
// toolchain that takes sources only, a build that will not carry a Rust
// archive. Define PERFR_STATIC for the whole program, include perfr.h as
// usual, and compile this file with the rest. The calls do not change.
//
// WHAT IT GIVES UP
//
// The header's dynamic mode keeps the ring protocol out of the application:
// the library beside the service always matches the service. This file puts
// the protocol into the application, as libperfr_api.a does. The service
// refuses a segment written at another layout version, so a program built
// with an old copy of this file shows no manual scopes under a service that
// has moved on, and is otherwise unharmed. Take the file from the same
// release as the service you run.
//
// WHAT IT IS A PORT OF
//
// crates/perfr-api/src/lib.rs (the calls, the per-thread state, the handles)
// over crates/perfr-scope-ring (the segment, the rings, the write path). The
// Rust is the specification: the comments there say why each step is what it
// is, and the ones here say only where this file follows them. A change to
// the layout or to the write path there is a change to make here, and
// crates/perfr-api/tests/cpp_source.rs is what notices if it was not made:
// it reads what this file writes with the service's own reader.
//
// PLATFORMS
//
// Linux. Anywhere else every call compiles to a no-op and perfr_init()
// returns -ENOSYS, so one build recipe serves a program that is ported
// further than this file is. The header's dynamic mode covers macOS and
// Windows.
//
// REQUIREMENTS
//
// C++11, and nothing from the C++ library but <atomic>. No exceptions and no
// RTTI. The calls allocate nothing; perfr_init() allocates one small block
// for each segment it makes. -pthread for pthread_atfork on a glibc older
// than 2.34.

#ifndef PERFR_STATIC
#define PERFR_STATIC 1
#endif
#include "perfr.h"

#include <atomic>
#include <cerrno>
#include <cstddef>
#include <cstdint>
#include <cstring>

#if defined(__linux__) && !defined(PERFR_CPP_INERT)
#define PERFR_CPP_LINUX_ 1
#include <cstdio>
#include <cstdlib>
#include <fcntl.h>
#include <pthread.h>
#include <sched.h>
#include <signal.h>
#include <sys/file.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/types.h>
#include <time.h>
#include <unistd.h>
#endif

#ifdef PERFR_CPP_LINUX_

extern "C" {

// What an injected hook calls so that its scopes go through this copy of the
// API, into this segment: perfr-api's DynamicApiV1. The service never reads
// it; the agent, which runs inside this process, does. Declared here so that
// its members are pointers to C functions.
struct perfr_dynamic_api_v1 {
  uint64_t version;
  perfr_scope (*start)(const char* name, size_t name_len);
  void (*stop)(perfr_scope scope);
};

} // extern "C"

// Everything below has internal linkage, and sits in a namespace of its own
// so that a unity build, which compiles this file in one translation unit
// with the program's, finds none of these names at global scope.
namespace perfr {
namespace producer {
namespace {

// ---------------------------------------------------------------- layout --
// A segment, byte for byte: perfr-scope-ring's ring.rs, event.rs and meta.rs.
// The control page comes first, alone, and the service maps it writable:
//
//     0     Header                      one cache line
//     64    reader leases               64 pids
//     512   published read cursors      32 of them, each stored as read + 1
//     768   drop table                  32 cells, 40 bytes apart
//     page  one RingHeader per ring     a cache line each
//     ...   the slots, ring after ring  a cache line each

const uint64_t kMagic = 0x4F524249545F5347ull; // "ORBIT_SG" in a hex dump
const uint32_t kLayoutVersion = 2;
const uint32_t kApiVersion = 2;
const size_t kCacheLine = 64;

// The default segment: sixteen rings in 32 MiB, 32768 slots a ring. ring.rs
// has the measurements behind both numbers.
const uint32_t kRingCount = 16;
const uint32_t kSlotsPerRing = 32768;

const size_t kReaderLeasesOffset = 64;
const size_t kReaderSlots = 64;
const size_t kReadCursorOffset = 512;
const size_t kReadCursorSlots = 32;
const size_t kDropTableOffset = 768;
const size_t kDropCells = 32;
const size_t kDropCellStride = 40;
const size_t kDropKindSlots = 8;
const uint8_t kDropKindUnknown = 0xFF;

// What the reader checks before it reads a segment another process wrote.
const uint32_t kMaxRings = 128;

const uint8_t kScopeStart = 0;
const uint8_t kScopeStop = 1;
const uint8_t kInstant = 2;
const uint8_t kValue = 3;
const uint8_t kText = 4;
const uint8_t kLink = 5;
const uint8_t kLog = 6;
const uint8_t kFrame = 7;

const uint8_t kMoreText = 1 << 0;
const uint8_t kCut = 1 << 1;
const uint8_t kAsync = 1 << 2;
const uint8_t kDynamic = 1 << 3;
const uint8_t kLogLevelShift = 4;
const uint8_t kLogLevelFatal = 5;

const size_t kInlineText = 32;
// A continuation's position rides in `depth`, a byte: the head and at most
// 255 continuations. Past that a name is cut, and the cut is marked.
const size_t kMaxNameBytes = kInlineText * 256;

// Set in a slot's stamp from the moment a producer takes the slot until it
// commits.
const uint64_t kWriting = 1ull << 63;
// How many claims a ring hands out between looks at whether its readers are
// still alive.
const uint64_t kReapEvery = 1ull << 16;

struct Header {
  std::atomic<uint64_t> magic;
  uint32_t version;
  uint32_t ring_count;
  uint32_t slots_per_ring;
  uint32_t event_size;
  uint32_t pid;
  std::atomic<uint32_t> capturing;
  uint32_t api_version;
  std::atomic<uint32_t> superseded;
  std::atomic<uint64_t> api_descriptor;
  uint32_t pad[4];
};

struct RingHeader {
  std::atomic<uint64_t> write_cursor;
  std::atomic<uint64_t> abandoned;
  uint64_t pad[6];
};

struct Event {
  uint64_t timestamp_ns;
  uint64_t scope_id;
  uint32_t tid;
  uint8_t kind;
  uint8_t depth;
  uint8_t flags;
  uint8_t text_len;
  uint8_t text[kInlineText];
};

const size_t kEventWords = sizeof(Event) / sizeof(uint64_t);

// The record is seven words, stored and loaded one relaxed atomic at a time.
// That is an ordinary move on x86-64 and on aarch64, and it is the one way
// C++ lets two threads touch the same bytes: a producer about to lap a slot
// reads the record in it (note_overwrite) while the thread a lap behind may
// still be storing it. The stamp says afterwards whether the copy is whole.
struct Slot {
  std::atomic<uint64_t> seq;
  std::atomic<uint64_t> words[kEventWords];
};

struct DropCell {
  std::atomic<uint32_t> tid;
  std::atomic<uint32_t> counts[kDropKindSlots];
};

static_assert(sizeof(std::atomic<uint64_t>) == 8 && sizeof(std::atomic<uint32_t>) == 4,
              "the segment is shared with another process: an atomic must be its bare integer");
static_assert(sizeof(Header) == kCacheLine, "the header is one cache line");
static_assert(sizeof(RingHeader) == kCacheLine, "a ring's control block is one cache line");
static_assert(sizeof(Event) == 56 && alignof(Event) == 8, "the record is 56 bytes");
static_assert(sizeof(Slot) == kCacheLine, "a stamp and a record are one cache line");
static_assert(sizeof(DropCell) <= kDropCellStride, "a drop cell fits its stride");
static_assert(kReadCursorOffset >= kReaderLeasesOffset + kReaderSlots * 4, "leases end before the cursors");
static_assert(kDropTableOffset >= kReadCursorOffset + kReadCursorSlots * 8, "cursors end before the drops");
static_assert(kDropTableOffset + kDropCells * kDropCellStride <= 4096, "the tables fit the smallest page");
static_assert((kSlotsPerRing & (kSlotsPerRing - 1)) == 0, "a claim's slot is one AND");

// ----------------------------------------------------------------- state --

// One per segment this process has made, and never freed: a thread that is
// inside a call when the process shuts down or starts again goes on using
// the one it loaded.
struct Segment {
  uint8_t* base;
  RingHeader* rings;
  Slot* slots;
  size_t len;
  int fd;
  uint32_t pid;
  char path[48];
  Segment* retired;
};

std::atomic<Segment*> g_segment(nullptr);
// The segments this process records into no more, newest first. Nothing
// reads the list. It is what keeps them reachable, so that a leak checker
// run over the program reports what the program leaked and not this.
std::atomic<Segment*> g_retired(nullptr);
// A flag and not a mutex: the child of a fork has to be able to take it, and
// a mutex some other thread held at the fork stays locked there for ever.
std::atomic<bool> g_init_busy(false);
std::atomic<bool> g_handlers(false);
std::atomic<bool> g_unlinked(false);
std::atomic<uint32_t> g_thread_instances(0);

struct ThreadState {
  uint32_t tid; // zero until the thread's first record
  uint32_t ring;
  uint32_t instance;
  uint32_t counter;
};

thread_local ThreadState t_thread = {0, 0, 0, 0};

inline Header* header_of(const Segment* segment) { return reinterpret_cast<Header*>(segment->base); }

// Only ever called by one thread at a time: under the init lock, or in the
// child of a fork.
inline void retire(Segment* segment) {
  segment->retired = g_retired.load(std::memory_order_relaxed);
  g_retired.store(segment, std::memory_order_release);
}

inline uint64_t clock_ns() {
  struct timespec ts;
  clock_gettime(CLOCK_MONOTONIC, &ts);
  return static_cast<uint64_t>(ts.tv_sec) * 1000000000ull + static_cast<uint64_t>(ts.tv_nsec);
}

// The gate every call passes first: the segment, but only while a service is
// draining it. A pointer load and a relaxed load when nobody is.
inline Segment* active_segment() {
  Segment* segment = g_segment.load(std::memory_order_acquire);
  if (!segment) return nullptr;
  return header_of(segment)->capturing.load(std::memory_order_relaxed) != 0 ? segment : nullptr;
}

// The thread id is mixed before the remainder is taken: ids are handed out
// in runs, and a plain modulo would crowd neighbours onto neighbouring rings.
inline uint32_t ring_for_thread(uint64_t tid, uint32_t ring_count) {
  uint64_t mixed = (tid * 0x9E3779B97F4A7C15ull) >> 32;
  return static_cast<uint32_t>(mixed % (ring_count ? ring_count : 1));
}

void init_thread(ThreadState* thread, uint32_t ring_count) {
  // The one system call, paid once per thread and not once per scope.
  uint64_t tid = static_cast<uint64_t>(syscall(SYS_gettid));
  thread->tid = static_cast<uint32_t>(tid);
  thread->ring = ring_for_thread(tid, ring_count);
  // The top half of the thread's handles. Not the thread id, which the
  // system gives out again once its thread has exited.
  thread->instance = g_thread_instances.fetch_add(1, std::memory_order_relaxed) + 1;
  thread->counter = 0;
}

inline ThreadState* thread_state() {
  ThreadState* thread = &t_thread;
  if (thread->tid == 0) init_thread(thread, kRingCount);
  return thread;
}

// Zero is "no event", so the counter starts at one. Stored back at once,
// before anything is pushed: a signal handler that records a scope while its
// thread is inside a call must not be handed the handle that call is using.
inline perfr_scope next_handle(ThreadState* thread) {
  uint32_t counter = thread->counter + 1;
  if (counter == 0) counter = 1;
  thread->counter = counter;
  return (static_cast<uint64_t>(thread->instance) << 32) | counter;
}

// ------------------------------------------------------------ write path --

inline Slot* slot_of(const Segment* segment, uint32_t ring, uint64_t claim) {
  return segment->slots + static_cast<size_t>(ring) * kSlotsPerRing + (claim & (kSlotsPerRing - 1));
}

inline bool published_read(const Segment* segment, uint32_t ring, uint64_t* read) {
  if (ring >= kReadCursorSlots) return false;
  const std::atomic<uint64_t>* cursor =
      reinterpret_cast<const std::atomic<uint64_t>*>(segment->base + kReadCursorOffset) + ring;
  uint64_t stored = cursor->load(std::memory_order_acquire);
  if (stored == 0) return false;
  *read = stored - 1;
  return true;
}

inline DropCell* drop_cell(const Segment* segment, size_t index) {
  return reinterpret_cast<DropCell*>(segment->base + kDropTableOffset + index * kDropCellStride);
}

DropCell* drop_cell_for(const Segment* segment, uint32_t tid) {
  size_t start = tid % (kDropCells - 1);
  for (size_t step = 0; step < kDropCells - 1; ++step) {
    DropCell* cell = drop_cell(segment, (start + step) % (kDropCells - 1));
    uint32_t current = cell->tid.load(std::memory_order_acquire);
    if (current == tid) return cell;
    if (current == 0) {
      uint32_t expected = 0;
      if (cell->tid.compare_exchange_strong(expected, tid, std::memory_order_acq_rel, std::memory_order_acquire))
        return cell;
    }
    if (cell->tid.load(std::memory_order_acquire) == tid) return cell;
  }
  // The directory is full. The last cell mixes every thread that did not
  // fit, still split by kind, so the loss is not silent.
  DropCell* overflow = drop_cell(segment, kDropCells - 1);
  overflow->tid.store(UINT32_MAX, std::memory_order_relaxed);
  return overflow;
}

// Adds one lost record of (tid, kind) to the table the consumer breaks its
// own loss down by.
void note_drop(const Segment* segment, uint32_t tid, uint8_t kind) {
  DropCell* cell = drop_cell_for(segment, tid == 0 ? UINT32_MAX : tid);
  size_t index = kind < kDropKindSlots - 1 ? kind : kDropKindSlots - 1;
  cell->counts[index].fetch_add(1, std::memory_order_relaxed);
}

// The record in a slot whose stamp says `claim`, before the copy and after.
bool copy_if_stamped(const Segment* segment, uint32_t ring, uint64_t claim, Event* out) {
  const Slot* slot = slot_of(segment, ring, claim);
  if (slot->seq.load(std::memory_order_acquire) != claim + 1) return false;
  uint64_t words[kEventWords];
  for (size_t i = 0; i < kEventWords; ++i) words[i] = slot->words[i].load(std::memory_order_relaxed);
  if (slot->seq.load(std::memory_order_acquire) != claim + 1) return false;
  std::memcpy(out, words, sizeof words);
  return true;
}

// Counts the record about to be overwritten, as what it was, if this claim
// laps the consumer.
inline void note_overwrite(const Segment* segment, uint32_t ring, uint64_t claim) {
  uint64_t read;
  if (!published_read(segment, ring, &read)) return;
  if (claim < read || claim - read < kSlotsPerRing) return;
  Event old;
  if (copy_if_stamped(segment, ring, claim - kSlotsPerRing, &old))
    note_drop(segment, old.tid, old.kind);
  else
    note_drop(segment, 0, kDropKindUnknown);
}

// Only ESRCH proves a process gone. One this user may not signal is alive.
bool process_alive(uint32_t pid) {
  if (pid == 0 || pid > 0x7fffffffu) return false;
  return kill(static_cast<pid_t>(pid), 0) == 0 || errno != ESRCH;
}

// Takes one reader's count out of `capturing`, never below zero.
void drop_count(std::atomic<uint32_t>* capturing) {
  uint32_t count = capturing->load(std::memory_order_relaxed);
  while (count != 0 &&
         !capturing->compare_exchange_weak(count, count - 1, std::memory_order_release, std::memory_order_relaxed)) {
  }
}

// Takes back the count of every reader that has died. A service killed in
// the middle of a capture cannot return its own, and this process would go
// on recording for it at full cost.
void free_dead_readers(const Segment* segment) {
  Header* header = header_of(segment);
  if (header->capturing.load(std::memory_order_relaxed) == 0) return;
  std::atomic<uint32_t>* pids = reinterpret_cast<std::atomic<uint32_t>*>(segment->base + kReaderLeasesOffset);
  int saved = errno;
  for (size_t i = 0; i < kReaderSlots; ++i) {
    uint32_t holder = pids[i].load(std::memory_order_acquire);
    if (holder != 0 && !process_alive(holder) &&
        pids[i].compare_exchange_strong(holder, 0, std::memory_order_acq_rel, std::memory_order_relaxed))
      drop_count(&header->capturing);
  }
  errno = saved;
}

// Gives up a claim whose slot an earlier claim is still writing. The reader
// would wait for this claim; `abandoned` tells it not to.
void abandon(const Segment* segment, uint32_t ring, uint64_t claim, uint32_t tid, uint8_t kind) {
  uint64_t read;
  if (published_read(segment, ring, &read)) note_drop(segment, tid, kind);
  std::atomic<uint64_t>* abandoned = &segment->rings[ring].abandoned;
  uint64_t seen = abandoned->load(std::memory_order_relaxed);
  while (seen < claim + 1 &&
         !abandoned->compare_exchange_weak(seen, claim + 1, std::memory_order_seq_cst, std::memory_order_relaxed)) {
  }
}

// Makes the slot of `claim` this producer's to write, or says it is not to
// be written. A stamp only ever moves to a later claim, and a stamp with
// kWriting set is changed by nobody but the producer that set it: so one
// producer at a time stores into a slot, and none into one a later claim has
// had. ring.rs has the cases.
inline bool take_slot(const Segment* segment, Slot* slot, uint32_t ring, uint64_t claim, uint32_t tid,
                      uint8_t kind) {
  uint64_t mine = claim + 1;
  uint64_t seen = slot->seq.load(std::memory_order_relaxed);
  for (;;) {
    if ((seen & ~kWriting) >= mine) return false; // lapped before it wrote
    if (seen & kWriting) {
      abandon(segment, ring, claim, tid, kind);
      return false;
    }
    // seq_cst for the same reason as the claim: on aarch64 it is what
    // orders the exchange ahead of the record's plain stores.
    if (slot->seq.compare_exchange_weak(seen, mine | kWriting, std::memory_order_seq_cst,
                                        std::memory_order_relaxed))
      return true;
  }
}

// Appends one record. Never blocks and never fails: one atomic bump for the
// claim, one compare-exchange to take the slot, seven stores, one release
// store. A full ring overwrites its oldest slot, which the consumer detects.
inline void push(const Segment* segment, uint32_t ring, const Event& event) {
  if (ring >= kRingCount) ring = kRingCount - 1;
  // The strongest ordering, for the reader this claim laps: it goes by the
  // cursor to tell that its slot has been handed on, and has to see the bump
  // no later than anything done to the slot.
  uint64_t claim = segment->rings[ring].write_cursor.fetch_add(1, std::memory_order_seq_cst);
  if ((claim & (kReapEvery - 1)) == kReapEvery - 1) free_dead_readers(segment);
  note_overwrite(segment, ring, claim);
  Slot* slot = slot_of(segment, ring, claim);
  if (!take_slot(segment, slot, ring, claim, event.tid, event.kind)) return;
  uint64_t words[kEventWords];
  std::memcpy(words, &event, sizeof words);
  for (size_t i = 0; i < kEventWords; ++i) slot->words[i].store(words[i], std::memory_order_relaxed);
  slot->seq.store(claim + 1, std::memory_order_release);
}

// Writes `head` with as much of the name as fits, and the rest as kText
// records that share its (tid, scope_id) and carry their position in
// `depth`, counting from one.
inline void push_named(const Segment* segment, const ThreadState* thread, Event* head, const char* name,
                       size_t name_len) {
  if (!name) name_len = 0;
  bool cut = name_len > kMaxNameBytes;
  if (cut) name_len = kMaxNameBytes;
  size_t first = name_len < kInlineText ? name_len : kInlineText;
  if (first) std::memcpy(head->text, name, first);
  head->text_len = static_cast<uint8_t>(first);
  size_t rest = name_len - first;
  if (rest)
    head->flags |= kMoreText;
  else if (cut)
    head->flags |= kCut;
  push(segment, thread->ring, *head);
  const char* at = name + first;
  for (uint32_t index = 1; rest; ++index) {
    size_t take = rest < kInlineText ? rest : kInlineText;
    Event chunk = Event();
    chunk.timestamp_ns = head->timestamp_ns;
    chunk.scope_id = head->scope_id;
    chunk.tid = head->tid;
    chunk.kind = kText;
    chunk.depth = static_cast<uint8_t>(index);
    chunk.text_len = static_cast<uint8_t>(take);
    std::memcpy(chunk.text, at, take);
    at += take;
    rest -= take;
    if (rest)
      chunk.flags = kMoreText;
    else if (cut)
      chunk.flags = kCut;
    push(segment, thread->ring, chunk);
  }
}

// The clock is read here, behind the gate, and not by the caller on its way
// in: it is most of what a scope costs.
inline perfr_scope start_at(uint8_t flags, const char* name, size_t name_len, const uint64_t* timestamp_ns) {
  Segment* segment = active_segment();
  if (!segment) return 0;
  uint64_t now = timestamp_ns ? *timestamp_ns : clock_ns();
  ThreadState* thread = thread_state();
  perfr_scope handle = next_handle(thread);
  Event head = Event();
  head.timestamp_ns = now;
  head.scope_id = handle;
  head.tid = thread->tid;
  head.kind = kScopeStart;
  head.flags = flags;
  push_named(segment, thread, &head, name, name_len);
  return handle;
}

inline void stop_at(perfr_scope handle, const uint64_t* timestamp_ns) {
  if (handle == 0) return;
  Segment* segment = active_segment();
  if (!segment) return;
  uint64_t now = timestamp_ns ? *timestamp_ns : clock_ns();
  ThreadState* thread = thread_state();
  Event event = Event();
  event.timestamp_ns = now;
  event.scope_id = handle;
  event.tid = thread->tid;
  event.kind = kScopeStop;
  push(segment, thread->ring, event);
}

// A record that is a name and a time: an instant, a value, a log line, a
// frame mark.
inline perfr_scope named_event(uint8_t kind, uint8_t flags, const uint64_t* scope_id, const char* name,
                               size_t name_len) {
  Segment* segment = active_segment();
  if (!segment) return 0;
  ThreadState* thread = thread_state();
  Event head = Event();
  head.scope_id = scope_id ? *scope_id : next_handle(thread);
  head.timestamp_ns = clock_ns();
  head.tid = thread->tid;
  head.kind = kind;
  head.flags = flags;
  push_named(segment, thread, &head, name, name_len);
  return head.scope_id;
}

// ----------------------------------------------------------- the segment --

struct InitLock {
  InitLock() {
    bool expected = false;
    while (!g_init_busy.compare_exchange_weak(expected, true, std::memory_order_acquire,
                                              std::memory_order_relaxed)) {
      expected = false;
      sched_yield();
    }
  }
  ~InitLock() { g_init_busy.store(false, std::memory_order_release); }
};

// Whether this process has a segment a service can find by its name.
inline bool findable() {
  return g_segment.load(std::memory_order_acquire) != nullptr && !g_unlinked.load(std::memory_order_acquire);
}

// Linux keeps POSIX shared memory in a tmpfs at this path, and the service
// lists it to find instrumented processes. Opened by its path: that is what
// shm_open does, and it leaves librt out of the link on an old glibc.
void segment_path(char* out, size_t cap, uint32_t pid) {
  std::snprintf(out, cap, "/dev/shm/perfr-scopes-%u", static_cast<unsigned>(pid));
}

size_t control_bytes() {
  long page = sysconf(_SC_PAGESIZE);
  return page > static_cast<long>(kCacheLine) ? static_cast<size_t>(page) : kCacheLine;
}

// Whether a segment file owned by `file_uid` is one to believe. The
// directory is world-writable and the name is a pid anyone can see.
bool owner_is_trusted(uid_t file_uid, uint32_t pid) {
  uid_t me = geteuid();
  if (file_uid == me) return true;
  if (me != 0) return false;
  char proc[32];
  std::snprintf(proc, sizeof proc, "/proc/%u", static_cast<unsigned>(pid));
  struct stat owner;
  return stat(proc, &owner) == 0 && owner.st_uid == file_uid;
}

// Whether some copy of the API in this process already has a live segment
// under this pid's name, with an address an injected agent may be calling
// through. Replacing it would unlink the instance in use: the producer an
// agent brought with it, when the application's own call to perfr_init()
// comes after the agent was attached.
bool another_instance_is_live(const char* path, uint32_t pid) {
  int fd = open(path, O_RDWR | O_NOFOLLOW | O_CLOEXEC);
  if (fd < 0) return false;
  bool live = false;
  struct stat info;
  if (fstat(fd, &info) == 0 && owner_is_trusted(info.st_uid, pid) &&
      info.st_size >= static_cast<off_t>(sizeof(Header))) {
    size_t len = static_cast<size_t>(info.st_size);
    void* base = mmap(nullptr, len, PROT_READ, MAP_SHARED, fd, 0);
    if (base != MAP_FAILED) {
      const Header* header = static_cast<const Header*>(base);
      uint64_t rings = header->ring_count;
      uint64_t slots = header->slots_per_ring;
      bool valid = header->magic.load(std::memory_order_acquire) == kMagic && header->pid == pid &&
                   header->version == kLayoutVersion && header->event_size == sizeof(Event) && rings != 0 &&
                   rings <= kMaxRings && slots >= 2 && (slots & (slots - 1)) == 0 &&
                   control_bytes() + rings * kCacheLine + rings * slots * kCacheLine <= len;
      if (valid) {
        // The writer's lease is an exclusive lock it holds until it exits.
        // A shared one is refused while it does, and granted beside any
        // number of readers asking the same question.
        bool held;
        if (flock(fd, LOCK_SH | LOCK_NB) == 0) {
          flock(fd, LOCK_UN);
          held = false;
        } else {
          held = errno == EWOULDBLOCK;
        }
        live = held && header->api_descriptor.load(std::memory_order_acquire) != 0;
      }
      munmap(base, len);
    }
  }
  close(fd);
  return live;
}

// Creates, or replaces, this process's segment. Zero, or the errno.
int create_segment(Segment** out) {
  Segment* segment = static_cast<Segment*>(std::malloc(sizeof(Segment)));
  if (!segment) return ENOMEM;
  size_t control = control_bytes();
  size_t len = control + kRingCount * kCacheLine + static_cast<size_t>(kRingCount) * kSlotsPerRing * kCacheLine;
  uint32_t pid = static_cast<uint32_t>(getpid());
  segment_path(segment->path, sizeof segment->path, pid);

  unlink(segment->path); // a stale segment from a recycled pid
  int fd = open(segment->path, O_CREAT | O_RDWR | O_EXCL | O_NOFOLLOW | O_CLOEXEC, 0600);
  if (fd < 0) {
    int error = errno;
    std::free(segment);
    return error;
  }
  // The file is all zero without our help: O_EXCL means this call created
  // it, empty, and ftruncate extends a file with bytes that read as zero.
  // tmpfs does it with a hole, which costs nothing until a page is written,
  // so only the header is stored.
  void* base = MAP_FAILED;
  int error = 0;
  if (ftruncate(fd, static_cast<off_t>(len)) != 0) {
    error = errno;
  } else if ((base = mmap(nullptr, len, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0)) == MAP_FAILED) {
    error = errno;
  } else if (flock(fd, LOCK_EX | LOCK_NB) != 0) {
    // The producer's lease, kept until exit. The descriptor is close-on-exec.
    error = errno;
    munmap(base, len);
  }
  if (error) {
    close(fd);
    unlink(segment->path);
    std::free(segment);
    return error;
  }

  segment->base = static_cast<uint8_t*>(base);
  segment->rings = reinterpret_cast<RingHeader*>(segment->base + control);
  segment->slots = reinterpret_cast<Slot*>(segment->base + control + kRingCount * kCacheLine);
  segment->len = len;
  segment->fd = fd;
  segment->pid = pid;
  segment->retired = nullptr;

  Header* header = header_of(segment);
  header->version = kLayoutVersion;
  header->ring_count = kRingCount;
  header->slots_per_ring = kSlotsPerRing;
  header->event_size = sizeof(Event);
  header->pid = pid;
  header->api_version = kApiVersion;
  // Magic last, and with release ordering: a consumer that sees the magic
  // must see a fully written header behind it.
  header->magic.store(kMagic, std::memory_order_release);
  *out = segment;
  return 0;
}

// Runs in the child of a fork, on its one thread. The child inherits the
// parent's segment, mapped and looking ready, and must not write to it: its
// records would appear under the parent's pid. So it starts as a process
// that has never called perfr_init(), and is given a segment of its own when
// it does. Only what a child of a threaded process may do: stores, a
// munmap and a close.
void after_fork() {
  Segment* segment = g_segment.exchange(nullptr, std::memory_order_acq_rel);
  if (segment) {
    // Either one holds the parent's lease for as long as it stays here.
    munmap(segment->base, segment->len);
    close(segment->fd);
    retire(segment);
  }
  g_unlinked.store(false, std::memory_order_release);
  g_init_busy.store(false, std::memory_order_release);
  // The forking thread has a new id, and its counter belongs to handles
  // that were given out in the parent.
  t_thread.tid = 0;
}

// Removes the segment's name when the process returns from main or calls
// exit. One that is killed leaves its segment to the sweep a service runs.
// The pid is compared so that a child made some other way than fork cannot
// remove the name its parent is found by.
void unlink_at_exit() {
  Segment* segment = g_segment.load(std::memory_order_acquire);
  if (segment && segment->pid == static_cast<uint32_t>(getpid())) unlink(segment->path);
}

// A compiler whose function pointers are not code addresses has nothing an
// injected agent could call: the descriptor stays zero, and an agent that
// finds a live segment without one leaves the process alone.
#if defined(__FTLC__) && !defined(PERFR_CPP_NO_DYNAMIC_API)
#define PERFR_CPP_NO_DYNAMIC_API 1
#endif

#ifndef PERFR_CPP_NO_DYNAMIC_API
const perfr_dynamic_api_v1 g_dynamic_api = {1, ::perfr_start_dynamic, ::perfr_stop};
#endif

int init() {
  if (findable()) return 0;
  InitLock lock;
  if (findable()) return 0;
  if (!g_handlers.load(std::memory_order_relaxed)) {
    int error = pthread_atfork(nullptr, nullptr, after_fork);
    if (error != 0) return -(error < 0 ? -error : error);
    // A refusal (the table is full) leaves the segment to the service's sweep.
    atexit(unlink_at_exit);
    g_handlers.store(true, std::memory_order_relaxed);
  }
  char path[48];
  uint32_t pid = static_cast<uint32_t>(getpid());
  segment_path(path, sizeof path, pid);
  if (another_instance_is_live(path, pid)) return -EALREADY;
  Segment* segment = nullptr;
  int error = create_segment(&segment);
  if (error != 0) return -(error < 0 ? -error : error);
  Segment* replaced = g_segment.exchange(segment, std::memory_order_acq_rel);
#ifndef PERFR_CPP_NO_DYNAMIC_API
  header_of(segment)->api_descriptor.store(
      static_cast<uint64_t>(reinterpret_cast<uintptr_t>(&g_dynamic_api)), std::memory_order_release);
#endif
  g_unlinked.store(false, std::memory_order_release);
  if (replaced) {
    // After a shutdown and a second init. Last, so a reader that sees the
    // mark finds the new segment under the name. The old one stays mapped
    // for any thread still inside a call; only its descriptor goes.
    header_of(replaced)->superseded.store(1, std::memory_order_release);
    close(replaced->fd);
    retire(replaced);
  }
  return 0;
}

void shutdown() {
  // Under the lock, so it cannot remove the name of a segment an init on
  // another thread is in the middle of making.
  InitLock lock;
  Segment* segment = g_segment.load(std::memory_order_acquire);
  if (segment) {
    unlink(segment->path);
    g_unlinked.store(true, std::memory_order_release);
  }
}

void link(perfr_scope from, perfr_scope to) {
  if (from == 0 || to == 0) return;
  Segment* segment = active_segment();
  if (!segment) return;
  ThreadState* thread = thread_state();
  Event event = Event();
  event.timestamp_ns = clock_ns();
  event.scope_id = from;
  event.tid = thread->tid;
  event.kind = kLink;
  event.text_len = 8;
  // The target handle, least significant byte first.
  for (int i = 0; i < 8; ++i) event.text[i] = static_cast<uint8_t>(to >> (8 * i));
  push(segment, thread->ring, event);
}

void value(const char* name, size_t name_len, double v) {
  // The record's handle field carries the bits of the double.
  uint64_t bits;
  std::memcpy(&bits, &v, sizeof bits);
  named_event(kValue, 0, &bits, name, name_len);
}

void log(uint8_t level, const char* message, size_t message_len) {
  if (level > kLogLevelFatal) level = kLogLevelFatal;
  named_event(kLog, static_cast<uint8_t>(level << kLogLevelShift), nullptr, message, message_len);
}

} // namespace
} // namespace producer
} // namespace perfr

// ---------------------------------------------------------------- the API --
// What each call does is documented in perfr.h, on its dynamic-mode twin.

extern "C" {

int perfr_init(void) { return perfr::producer::init(); }

void perfr_shutdown(void) { perfr::producer::shutdown(); }

perfr_scope perfr_start(const char* name, size_t name_len) {
  return perfr::producer::start_at(0, name, name_len, nullptr);
}

perfr_scope perfr_start_dynamic(const char* name, size_t name_len) {
  return perfr::producer::start_at(perfr::producer::kDynamic, name, name_len, nullptr);
}

perfr_scope perfr_start_async(const char* name, size_t name_len) {
  return perfr::producer::start_at(perfr::producer::kAsync, name, name_len, nullptr);
}

void perfr_stop(perfr_scope scope) { perfr::producer::stop_at(scope, nullptr); }

perfr_scope perfr_instant(const char* name, size_t name_len) {
  return perfr::producer::named_event(perfr::producer::kInstant, 0, nullptr, name, name_len);
}

void perfr_link(perfr_scope from, perfr_scope to) { perfr::producer::link(from, to); }

void perfr_value(const char* name, size_t name_len, double value) {
  perfr::producer::value(name, name_len, value);
}

uint64_t perfr_now_ns(void) { return perfr::producer::clock_ns(); }

void perfr_span(const char* name, size_t name_len, uint64_t start_ns, uint64_t end_ns) {
  perfr::producer::stop_at(perfr::producer::start_at(0, name, name_len, &start_ns), &end_ns);
}

void perfr_span_async(const char* name, size_t name_len, uint64_t start_ns, uint64_t end_ns) {
  perfr::producer::stop_at(
      perfr::producer::start_at(perfr::producer::kAsync, name, name_len, &start_ns), &end_ns);
}

void perfr_log(uint8_t level, const char* message, size_t message_len) {
  perfr::producer::log(level, message, message_len);
}

void perfr_frame_mark(const char* name, size_t name_len) {
  // A handle only so a long name's continuations have a key to share.
  perfr::producer::named_event(perfr::producer::kFrame, 0, nullptr, name, name_len);
}

} // extern "C"

#else // PERFR_CPP_LINUX_

// No producer for this platform: every call is a no-op, and perfr_init()
// says why.

extern "C" {

int perfr_init(void) { return -ENOSYS; }
void perfr_shutdown(void) {}
perfr_scope perfr_start(const char*, size_t) { return 0; }
perfr_scope perfr_start_dynamic(const char*, size_t) { return 0; }
perfr_scope perfr_start_async(const char*, size_t) { return 0; }
void perfr_stop(perfr_scope) {}
perfr_scope perfr_instant(const char*, size_t) { return 0; }
void perfr_link(perfr_scope, perfr_scope) {}
void perfr_value(const char*, size_t, double) {}
uint64_t perfr_now_ns(void) { return 0; }
void perfr_span(const char*, size_t, uint64_t, uint64_t) {}
void perfr_span_async(const char*, size_t, uint64_t, uint64_t) {}
void perfr_log(uint8_t, const char*, size_t) {}
void perfr_frame_mark(const char*, size_t) {}

} // extern "C"

#endif // PERFR_CPP_LINUX_
