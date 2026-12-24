// Copyright (c) 2026 The perfr Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! One client per background index build or explicit fetch command.

use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::{self, Read, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use axum::http::Uri;
use tempfile::NamedTempFile;

use super::store::Key;

// Split debug files for large games can exceed a gigabyte.
const MAX_BYTES: u64 = 4 << 30;

/// Per index, exposed without the server URL, local paths or credentials.
#[derive(Default, Clone, Copy, serde::Serialize)]
pub(crate) struct Stats {
    cache_hits: usize,
    downloaded: usize,
    not_found: usize,
    errors: usize,
    skipped: usize,
}

pub(crate) struct Client {
    server: String,
    token: Option<String>,
    cache: PathBuf,
    stats: Mutex<Stats>,
    started: Instant,
    // The same build can appear at several paths. Serialize it and bound
    // the number of simultaneous transfers across all the symbol workers.
    slots: [Mutex<()>; 6],
}

impl Client {
    pub(super) fn from_env() -> Result<Option<Self>, String> {
        let server = match std::env::var("PERFR_SYMBOL_SERVER") {
            Err(std::env::VarError::NotPresent) => return Ok(None),
            Ok(value) if value.is_empty() => return Ok(None),
            Ok(value) if valid_server(&value) => value.trim_end_matches('/').to_owned(),
            _ => return Err("PERFR_SYMBOL_SERVER must be an HTTPS base URL or loopback HTTP URL without credentials, query or fragment".into()),
        };
        Ok(Some(Self {
            server,
            token: super::token()?,
            cache: super::cache_root().ok_or("set PERFR_SYMBOL_CACHE to a writable directory")?,
            stats: Mutex::default(),
            started: Instant::now(),
            slots: Default::default(),
        }))
    }

    pub fn for_index() -> Option<Self> {
        if cfg!(target_os = "macos") {
            return None;
        }
        Self::from_env().unwrap_or_else(|error| {
            log::warn!("symbol server disabled: {error}");
            None
        })
    }

    pub fn stats(&self) -> Stats {
        *self.stats.lock().unwrap()
    }

    pub(super) fn fetch(&self, key: &Key) -> Result<PathBuf, String> {
        self.resolve(key, None)?
            .ok_or_else(|| format!("no symbols for {} (HTTP 404)", key.relative()))
    }

    pub(super) fn lookup(&self, key: &Key, module: &str) -> Option<PathBuf> {
        self.resolve(key, Some(module)).unwrap_or_else(|error| {
            let mut stats = self.stats.lock().unwrap();
            stats.errors += 1;
            if stats.errors == 1 {
                log::warn!(
                    "symbol server: {error}. Using local symbols for the rest of this index"
                );
            }
            None
        })
    }

    fn resolve(&self, key: &Key, module: Option<&str>) -> Result<Option<PathBuf>, String> {
        let mut hash = DefaultHasher::new();
        key.hash(&mut hash);
        let slot = &self.slots[hash.finish() as usize % self.slots.len()];
        let _guard = slot.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(path) = key.existing(&self.cache) {
            self.stats.lock().unwrap().cache_hits += 1;
            return Ok(Some(path));
        }
        // Bound the whole index, even with hundreds of modules. An explicit
        // fetch has a longer, per-file timeout for large artifacts.
        let timeout = if module.is_some() {
            let remaining = Duration::from_secs(20)
                .saturating_sub(self.started.elapsed())
                .as_secs();
            let mut stats = self.stats.lock().unwrap();
            if remaining == 0 || stats.errors != 0 {
                stats.skipped += 1;
                return Ok(None);
            }
            remaining
        } else {
            120
        };
        std::fs::create_dir_all(&self.cache).map_err(|e| e.to_string())?;
        let mut temp = NamedTempFile::new_in(&self.cache).map_err(|e| e.to_string())?;
        let url = format!("{}/{}", self.server, key.relative().replace(' ', "%20"));
        if !download(&url, self.token.as_deref(), &mut temp, timeout)? {
            self.stats.lock().unwrap().not_found += 1;
            return Ok(None);
        }
        key.verify(temp.path())?;
        // Even a reader holding a mapping of a corrupt previous entry
        // can finish using it. No live file is ever truncated in place.
        let dest = key.path(&self.cache, true).map_err(|e| e.to_string())?;
        temp.persist(&dest).map_err(|e| e.to_string())?;
        #[cfg(any(target_os = "linux", target_os = "windows"))]
        if let Some(module) = module {
            crate::symbolize::symbols_arrived(module);
        }
        self.stats.lock().unwrap().downloaded += 1;
        log::info!("cached symbols for {}", key.relative());
        Ok(Some(dest))
    }
}

fn valid_server(value: &str) -> bool {
    if value.contains(['@', '?', '#', '\\', '%']) {
        return false;
    }
    let Ok(uri) = value.parse::<Uri>() else {
        return false;
    };
    let Some(host) = uri.host().filter(|s| !s.is_empty()) else {
        return false;
    };
    match uri.scheme_str() {
        Some("https") => true,
        Some("http") => matches!(host, "127.0.0.1" | "[::1]" | "localhost"),
        _ => false,
    }
}

/// Use the system curl and its CA configuration, as share and update do.
/// No curlrc, URL expansion or redirects. The token goes through stdin.
/// stdout is just the file, stderr just the final HTTP status.
fn download(
    url: &str,
    token: Option<&str>,
    temp: &mut NamedTempFile,
    timeout: u64,
) -> Result<bool, String> {
    let mut cmd = Command::new("curl");
    cmd.args([
        "--disable",
        "--silent",
        "--fail",
        "--globoff",
        "--proto",
        "=https,http",
        "--connect-timeout",
        "3",
        "--max-time",
        &timeout.to_string(),
        "--max-filesize",
        &MAX_BYTES.to_string(),
        "--write-out",
        "%{stderr}%{http_code}",
    ])
    .env_remove("PERFR_SYMBOL_TOKEN")
    .stdin(Stdio::null())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());
    if url
        .split_once(':')
        .is_some_and(|(scheme, _)| scheme.eq_ignore_ascii_case("http"))
    {
        cmd.args(["--noproxy", "*"]);
    }
    if token.is_some() {
        cmd.args(["--header", "@-"]).stdin(Stdio::piped());
    }
    let mut child = cmd
        .arg("--url")
        .arg(url)
        .spawn()
        .map_err(|e| format!("cannot start curl: {e}"))?;
    if let (Some(mut input), Some(token)) = (child.stdin.take(), token) {
        // An early exit closes stdin. Report the curl status below.
        let _ = writeln!(input, "Authorization: Bearer {token}");
    }
    // Bound even a chunked response without a Content-Length on older curl.
    let copied = io::copy(&mut child.stdout.take().unwrap().take(MAX_BYTES + 1), temp);
    if !matches!(copied, Ok(n) if n <= MAX_BYTES) {
        let _ = child.kill();
    }
    let output = child.wait_with_output().map_err(|e| e.to_string())?;
    if copied.map_err(|e| e.to_string())? > MAX_BYTES || output.status.code() == Some(63) {
        return Err("symbol download exceeds 4 GiB".into());
    }
    let status = String::from_utf8_lossy(&output.stderr);
    match status.trim() {
        "200" if output.status.success() => Ok(true),
        "404" => Ok(false),
        code if code.len() == 3
            && code != "000"
            && code != "200"
            && code.bytes().all(|b| b.is_ascii_digit()) =>
        {
            Err(format!("HTTP {code}"))
        }
        _ => Err(format!("download failed (curl {})", output.status)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_explicit_base_url_with_a_trusted_transport_is_accepted() {
        for url in [
            "https://symbols.example.org/team",
            "http://127.0.0.1:44768/",
            "http://[::1]",
            "http://localhost",
        ] {
            assert!(valid_server(url), "{url}");
        }
        for url in [
            "",
            "/tmp/debug",
            "file:///tmp/debug",
            "http://localhost.example.org",
            "http://127.0.0.1@other",
            "https://user:password@example.org",
            "https://bad/#fragment",
            "https://bad/?token",
            "http://example.org",
            "https://bad/\r\nheader",
        ] {
            assert!(!valid_server(url), "{url}");
        }
    }
}
