// Copyright (c) 2026 The perfr Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

// What crates/perfr-api/tests/cpp_source.rs runs against ../perfr.cpp. It
// makes the calls; the test, in another process, is the service: it opens the
// segment with perfr's own reader and checks every record. The two take turns
// over a pipe, a line at a time, because a producer writes nothing until a
// reader says it is capturing.
//
//     probe records              every call, on one thread
//     probe threads <n> <count>  n threads, count scopes each
//     probe fork                 a forked child, before and after its own init
//     probe reinit               init, shutdown, init
//     probe already              init while another copy of the API holds the name
//     probe inert                built with -DPERFR_CPP_INERT: nothing happens
//     probe cost <count>         nanoseconds a scope, for the README

#include "perfr.h"

#include <cinttypes>
#include <cstdarg>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <string>
#include <thread>
#include <vector>

#include <sys/syscall.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

namespace {

// Says one line to the test.
void say(const char* format, ...) __attribute__((format(printf, 1, 2)));
void say(const char* format, ...) {
  va_list arguments;
  va_start(arguments, format);
  std::vprintf(format, arguments);
  va_end(arguments);
  std::putchar('\n');
  std::fflush(stdout);
}

// Waits for the test's turn to end. The pipe closing means the test is gone.
void wait_for_test() {
  char line[64];
  if (!std::fgets(line, sizeof line, stdin)) std::_Exit(3);
}

unsigned thread_id() { return static_cast<unsigned>(syscall(SYS_gettid)); }

perfr_scope start(const std::string& name) { return perfr_start(name.data(), name.size()); }

int records() {
  say("pid %d tid %u", static_cast<int>(getpid()), thread_id());

  // Before perfr_init(): no segment, and every call does nothing.
  perfr_scope before = perfr_start(PERFR_LIT("before init"));
  perfr_stop(before);
  perfr_log(PERFR_LOG_INFO, PERFR_LIT("before init"));
  int status = perfr_init();
  int again = perfr_init();
  // perfr.cpp publishes no address for an injected agent where a function
  // pointer is not one, and where it was asked not to.
#if defined(__FTLC__) || defined(PERFR_CPP_NO_DYNAMIC_API)
  const int descriptor = 0;
#else
  const int descriptor = 1;
#endif
  say("init %d %d before %" PRIu64 " available %d descriptor %d", status, again, before, perfr_available(),
      descriptor);

  // A segment, and nobody capturing: still nothing is written.
  perfr_scope quiet = perfr_start(PERFR_LIT("not capturing"));
  perfr_stop(quiet);
  perfr_scope quiet_instant = perfr_instant(PERFR_LIT("not capturing"));
  PERFR_VALUE("not capturing", 1.0);
  PERFR_LOG(PERFR_LOG_ERROR, "not capturing");
  PERFR_FRAME_MARK();
  perfr_span(PERFR_LIT("not capturing"), 1, 2);
  say("quiet %" PRIu64 " %" PRIu64, quiet, quiet_instant);
  wait_for_test();

  perfr_scope outer = perfr_start(PERFR_LIT("outer"));
  perfr_scope marker = perfr_instant(PERFR_LIT("marker"));
  perfr_scope job = perfr_start_async(PERFR_LIT("job"));
  perfr_link(marker, job);
  perfr_value(PERFR_LIT("hp"), 42.5);
  perfr_stop(job);
  perfr_stop(outer);

  // The zero handle is inert everywhere.
  perfr_stop(0);
  perfr_link(0, outer);
  perfr_link(outer, 0);

  perfr_span(PERFR_LIT("replayed"), 111, 222);
  perfr_span_async(PERFR_LIT("gpu"), 333, 444);
  perfr_scope hooked = perfr_start_dynamic(PERFR_LIT("hooked"));
  perfr_stop(hooked);
  perfr_log(PERFR_LOG_WARN, PERFR_LIT("careful"));
  perfr_log(200, PERFR_LIT("past fatal"));
  PERFR_FRAME_MARK();
  PERFR_FRAME_MARK_NAMED("physics");
  { PERFR_SCOPE("raii"); }

  // Names around the edges of a record: 32 bytes ride in it, the rest
  // continue, and past 8192 the name is cut and says so.
  perfr_stop(start(std::string()));
  perfr_stop(perfr_start(nullptr, 5));
  perfr_stop(start(std::string(32, 'a')));
  perfr_stop(start(std::string(33, 'b')));
  perfr_stop(start(std::string(100, 'L')));
  perfr_stop(start(std::string(8192, 'm')));
  perfr_stop(start(std::string(8193, 'x')));
  // Bytes, not text: a NUL and a byte that is not UTF-8 travel as they are.
  const char raw[] = {'r', 'a', 'w', '\0', '\xff', '!'};
  perfr_stop(perfr_start(raw, sizeof raw));
  std::string long_value(40, 'V');
  perfr_value(long_value.data(), long_value.size(), -1.5);

  say("handles %" PRIu64 " %" PRIu64 " %" PRIu64 " %" PRIu64, outer, marker, job, hooked);
  wait_for_test();
  // Returning from main is what removes the segment's name.
  return 0;
}

int threads(int thread_count, int count) {
  int status = perfr_init();
  say("pid %d init %d", static_cast<int>(getpid()), status);
  wait_for_test();
  std::vector<unsigned> ids(static_cast<size_t>(thread_count));
  std::vector<std::thread> workers;
  for (int worker = 0; worker < thread_count; ++worker) {
    workers.emplace_back([worker, count, &ids] {
      ids[static_cast<size_t>(worker)] = thread_id();
      char name[64];
      for (int sequence = 0; sequence < count; ++sequence) {
        // Forty bytes: a head and one continuation, so a record of one
        // thread can be told from a record of another in both.
        int length = std::snprintf(name, sizeof name, "w%02d:%010d:.........................", worker, sequence);
        perfr_scope scope = perfr_start(name, static_cast<size_t>(length));
        perfr_stop(scope);
      }
    });
  }
  for (std::thread& worker : workers) worker.join();
  std::string line = "done";
  for (unsigned id : ids) line += " " + std::to_string(id);
  say("%s", line.c_str());
  wait_for_test();
  return 0;
}

int fork_child() {
  int status = perfr_init();
  say("pid %d init %d", static_cast<int>(getpid()), status);
  wait_for_test();
  perfr_scope in_parent = perfr_start(PERFR_LIT("in the parent"));
  say("parent %" PRIu64, in_parent);
  wait_for_test();

  pid_t child = fork();
  if (child < 0) return 4;
  if (child == 0) {
    // The parent's rings are mapped here too, with a reader capturing them:
    // nothing may go into them from this side.
    perfr_scope before = perfr_start(PERFR_LIT("in the child, before init"));
    int child_status = perfr_init();
    say("child %d before %" PRIu64 " init %d tid %u", static_cast<int>(getpid()), before, child_status,
        thread_id());
    wait_for_test();
    perfr_scope in_child = perfr_start(PERFR_LIT("in the child"));
    perfr_stop(in_child);
    say("child-wrote %" PRIu64, in_child);
    wait_for_test();
    // exit, not _exit: the handler that removes a segment at exit runs, and
    // must take the child's and leave the parent's.
    std::exit(0);
  }
  int child_exit = 0;
  waitpid(child, &child_exit, 0);
  perfr_stop(in_parent);
  say("parent-done %d", WIFEXITED(child_exit) ? WEXITSTATUS(child_exit) : -1);
  wait_for_test();
  return 0;
}

int reinit() {
  int status = perfr_init();
  say("pid %d init %d", static_cast<int>(getpid()), status);
  wait_for_test();
  perfr_stop(perfr_start(PERFR_LIT("first")));
  perfr_shutdown();
  perfr_shutdown();
  say("shutdown");
  wait_for_test();
  // The name is gone and the segment is not: a capture still reading it
  // goes on getting records.
  perfr_stop(perfr_start(PERFR_LIT("after shutdown")));
  status = perfr_init();
  say("init %d", status);
  wait_for_test();
  perfr_stop(perfr_start(PERFR_LIT("second")));
  say("done");
  wait_for_test();
  return 0;
}

int already() {
  say("pid %d", static_cast<int>(getpid()));
  wait_for_test();
  int status = perfr_init();
  perfr_scope scope = perfr_start(PERFR_LIT("no segment of ours"));
  say("init %d start %" PRIu64, status, scope);
  wait_for_test();
  status = perfr_init();
  say("init %d", status);
  wait_for_test();
  return 0;
}

int inert() {
  int status = perfr_init();
  perfr_scope scope = perfr_start(PERFR_LIT("nothing"));
  perfr_stop(scope);
  perfr_scope instant = perfr_instant(PERFR_LIT("nothing"));
  perfr_link(scope, instant);
  PERFR_VALUE("nothing", 1.0);
  PERFR_LOG(PERFR_LOG_INFO, "nothing");
  PERFR_FRAME_MARK();
  perfr_span(PERFR_LIT("nothing"), 1, 2);
  perfr_span_async(PERFR_LIT("nothing"), 1, 2);
  perfr_scope dynamic = perfr_start_dynamic(PERFR_LIT("nothing"));
  perfr_shutdown();
  say("pid %d init %d handles %" PRIu64 " %" PRIu64 " %" PRIu64 " now %" PRIu64, static_cast<int>(getpid()),
      status, scope, instant, dynamic, perfr_now_ns());
  wait_for_test();
  return 0;
}

uint64_t monotonic_ns() {
  struct timespec ts;
  clock_gettime(CLOCK_MONOTONIC, &ts);
  return static_cast<uint64_t>(ts.tv_sec) * 1000000000ull + static_cast<uint64_t>(ts.tv_nsec);
}

// The cost of one PERFR_SCOPE, start and stop, in nanoseconds: the best of
// seven rounds.
double scope_cost(int count) {
  double best = 1e30;
  for (int round = 0; round < 7; ++round) {
    uint64_t began = monotonic_ns();
    for (int i = 0; i < count; ++i) {
      PERFR_SCOPE("cost");
    }
    double each = static_cast<double>(monotonic_ns() - began) / count;
    if (each < best) best = each;
  }
  return best;
}

int cost(int count) {
  double uninitialised = scope_cost(count);
  int status = perfr_init();
  double idle = scope_cost(count);
  say("pid %d init %d", static_cast<int>(getpid()), status);
  wait_for_test();
  double capturing = scope_cost(count);
  say("cost before-init %.2f idle %.2f capturing %.2f", uninitialised, idle, capturing);
  wait_for_test();
  return 0;
}

} // namespace

int main(int argc, char** argv) {
  // A test that has gone away, or gone wrong, must not leave this behind.
  alarm(120);
  std::string scenario = argc > 1 ? argv[1] : "";
  if (scenario == "records") return records();
  if (scenario == "threads" && argc > 3) return threads(std::atoi(argv[2]), std::atoi(argv[3]));
  if (scenario == "fork") return fork_child();
  if (scenario == "reinit") return reinit();
  if (scenario == "already") return already();
  if (scenario == "inert") return inert();
  if (scenario == "cost" && argc > 2) return cost(std::atoi(argv[2]));
  std::fprintf(stderr, "usage: probe records|threads <n> <count>|fork|reinit|already|inert|cost <count>\n");
  return 2;
}
