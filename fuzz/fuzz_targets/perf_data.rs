// Copyright (c) 2026 The perfr Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.
//! What `perf record` writes, read the way a page reads one that is
//! dropped on it: the header, the attributes, the records put back in time
//! order, the address spaces and the switch records.
//!
//! The entry point is `chrome_trace`'s, which tells the formats apart by
//! their first bytes. An input that does not begin with `PERFILE2` is that
//! target's to read, so it is skipped here and the time goes to this
//! parser.
#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    if !data.starts_with(b"PERFILE2") {
        return;
    }
    let _ = perfr_live_chrome::ingest_collect(data);
});
