// Copyright (c) 2026 The perfr Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Real publisher, server and client. Only the child processes see the
//! test token and cache. All requests stay on loopback.

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

const TOKEN: &str = "test-token";
const ELF: &str = "buildid/c870ded0d308310ae63e33d73fc2cdf451f7a08f/debuginfo";
const PDB: &str = "dllmain.pdb/AFD69A4F7F394E5088FC34477BD0BAE31/dllmain.pdb";

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../perfr-object/testdata")
        .join(name)
}

fn perfr(dir: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_perfr"));
    cmd.current_dir(dir)
        .env_remove("PERFR_SYMBOL_SERVER")
        .env_remove("PERFR_SYMBOL_PATH")
        .env("PERFR_SYMBOL_TOKEN", TOKEN)
        .env("PERFR_SYMBOL_CACHE", dir.join("cache"))
        .env("DEBUGINFOD_CACHE_PATH", dir.join("debuginfod"))
        .env("PERFR_LOG_DIR", dir)
        .env("PERFR_STATE_DIR", dir);
    cmd
}

fn success(cmd: &mut Command) -> String {
    let output = cmd.output().unwrap();
    assert!(output.status.success(), "{output:?}");
    String::from_utf8(output.stdout).unwrap()
}

fn failure(output: Output, expected: &str) {
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    let message = String::from_utf8(output.stderr).unwrap();
    assert!(message.contains(expected), "{message}");
    assert!(!message.contains(TOKEN), "{message}");
}

struct Running(Child);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn serve(root: &Path) -> (Running, String) {
    let mut child = Running(
        perfr(root)
            .args(["symbols", "serve", "--store", "store", "--port", "0"])
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut line = String::new();
    BufReader::new(child.0.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    let url = line
        .trim()
        .strip_prefix("Serving symbols at ")
        .expect("listen URL");
    assert!(url.starts_with("http://127.0.0.1:"));
    (child, url.into())
}

fn fetch(root: &Path, url: &str) -> Command {
    let mut cmd = perfr(root);
    cmd.env("PERFR_SYMBOL_SERVER", url)
        .args(["symbols", "fetch"]);
    cmd
}

#[test]
fn publish_fetch_and_reuse_both_release_layouts_offline() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut publish = perfr(root);
    publish
        .args(["symbols", "add", "--store", "store"])
        .arg(fixture("hello_world_elf.debug"))
        .arg(fixture("dllmain.pdb"));
    success(&mut publish);
    success(&mut publish);
    let store = root.join("store");
    let cache = root.join("cache");
    let (server, url) = serve(root);
    let binary = fixture("hello_world_elf_with_debug_info");
    let mut get = fetch(root, &url);
    get.arg(&binary).arg(fixture("dllmain.dll"));
    failure(
        fetch(root, &url)
            .env_remove("PERFR_SYMBOL_TOKEN")
            .arg(&binary)
            .output()
            .unwrap(),
        "HTTP 401",
    );
    failure(
        fetch(root, &url)
            .arg(fixture("hello_world_elf"))
            .output()
            .unwrap(),
        "HTTP 404",
    );
    failure(
        fetch(root, &url)
            .arg(fixture("hello_world_elf_no_build_id"))
            .output()
            .unwrap(),
        "build ID",
    );
    success(&mut get);
    for key in [ELF, PDB] {
        assert_eq!(
            fs::read(store.join(key)).unwrap(),
            fs::read(cache.join(key)).unwrap()
        );
    }
    // Reuse requires an identity match. Repair the cache with the server up.
    fs::copy(fixture("hello_world_elf"), cache.join(ELF)).unwrap();
    success(&mut get);
    assert_eq!(
        fs::read(cache.join(ELF)).unwrap(),
        fs::read(store.join(ELF)).unwrap()
    );
    drop(server);
    success(&mut get);
    // Same build ID, different contents: never replace a published artifact.
    failure(
        perfr(root)
            .args(["symbols", "add", "--store", "store"])
            .arg(binary)
            .output()
            .unwrap(),
        "different symbols already published",
    );
    assert_eq!(
        fs::read(store.join(ELF)).unwrap(),
        fs::read(fixture("hello_world_elf.debug")).unwrap()
    );
}

#[test]
fn server_requires_a_token_and_only_serves_symbol_keys() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    success(
        perfr(root)
            .args(["symbols", "add", "--store", "store"])
            .arg(fixture("hello_world_elf.debug")),
    );
    failure(
        perfr(root)
            .env_remove("PERFR_SYMBOL_TOKEN")
            .args(["symbols", "serve", "--store", "store"])
            .output()
            .unwrap(),
        "PERFR_SYMBOL_TOKEN",
    );
    let (_server, url) = serve(root);
    let request = |method: &str, key: &str, token: &str| {
        let mut stream = TcpStream::connect(url.strip_prefix("http://").unwrap()).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        write!(stream, "{method} /{key} HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {token}\r\nConnection: close\r\n\r\n").unwrap();
        let mut data = Vec::new();
        stream.read_to_end(&mut data).unwrap();
        String::from_utf8_lossy(&data).into_owned()
    };
    assert!(request("GET", ELF, "wrong").starts_with("HTTP/1.1 401"));
    assert!(request("PUT", ELF, TOKEN).starts_with("HTTP/1.1 405"));
    let head = request("HEAD", ELF, TOKEN);
    assert!(
        head.starts_with("HTTP/1.1 200") && head.ends_with("\r\n\r\n"),
        "{head}"
    );
    for key in [
        "api/status",
        "buildid/%2e%2e/debuginfo",
        "buildid/aabb/secret",
        "buildid/aa%2fbb/debuginfo",
    ] {
        assert!(
            request("GET", key, TOKEN).starts_with("HTTP/1.1 404"),
            "{key}"
        );
    }
    #[cfg(unix)]
    {
        let file = root.join("store").join(ELF);
        fs::remove_file(&file).unwrap();
        std::os::unix::fs::symlink(fixture("hello_world_elf.debug"), file).unwrap();
        assert!(request("GET", ELF, TOKEN).starts_with("HTTP/1.1 404"));
    }
}

#[test]
fn invalid_or_incomplete_transfers_leave_no_cache_entry() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let binary = fixture("hello_world_elf_with_debug_info");
    let wrong = fs::read(fixture("hello_world_elf")).unwrap();
    let valid = fs::read(fixture("hello_world_elf.debug")).unwrap();
    for (status, body, length, error) in [
        ("200 OK", &wrong, wrong.len(), "do not match"),
        ("200 OK", &valid, valid.len() + 1, "download failed"),
        ("302 Found", &valid, valid.len(), "HTTP 302"),
    ] {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/prefix/", listener.local_addr().unwrap());
        let client = fetch(root, &url)
            .arg(&binary)
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        listener.set_nonblocking(true).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut stream = loop {
            match listener.accept() {
                Ok((stream, _)) => break stream,
                Err(e)
                    if e.kind() == std::io::ErrorKind::WouldBlock && Instant::now() < deadline =>
                {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(e) => panic!("fetch never connected to the test server: {e}"),
            }
        };
        stream.set_nonblocking(false).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut reader = BufReader::new(&stream);
        let mut request = String::new();
        while !request.ends_with("\r\n\r\n") {
            assert_ne!(reader.read_line(&mut request).unwrap(), 0);
        }
        assert!(request.starts_with(&format!("GET /prefix/{ELF} HTTP/1.1")));
        write!(stream, "HTTP/1.1 {status}\r\nContent-Length: {length}\r\nLocation: /other\r\nConnection: close\r\n\r\n").unwrap();
        stream.write_all(body).unwrap();
        drop(stream);
        drop(listener);
        failure(client.wait_with_output().unwrap(), error);
        assert_eq!(fs::read_dir(root.join("cache")).unwrap().count(), 0);
    }
}

/// A real process, just as the viewer sees it. The only copy of the
/// function's name and line table left on disk is on the other listener.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
fn background_index_finds_private_functions_and_disassembly_reuses_the_cache() {
    let exe = std::env::current_exe().unwrap();
    let dir = tempfile::tempdir_in(exe.parent().unwrap()).unwrap();
    let root = dir.path();
    fs::write(root.join("example.c"), "#include <unistd.h>\nstatic void private_example(void) { sleep(60); }\nint main(void) { private_example(); }\n").unwrap();
    success(Command::new("cc").current_dir(root).args([
        "-g",
        "-O0",
        "-Wl,--build-id=sha1",
        "example.c",
        "-o",
        "app",
    ]));
    success(Command::new("objcopy").current_dir(root).args([
        "--only-keep-debug",
        "app",
        "app.debug",
    ]));
    success(
        Command::new("strip")
            .current_dir(root)
            .args(["--strip-all", "app"]),
    );
    success(perfr(root).args(["symbols", "add", "--store", "store", "app.debug"]));
    fs::remove_file(root.join("app.debug")).unwrap();
    let target = Running(Command::new(root.join("app")).spawn().unwrap());
    let pid = target.0.id();
    let (server, url) = serve(root);
    let addr = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    let _viewer = Running(
        perfr(root)
            .env("PERFR_SYMBOL_SERVER", url)
            .args([
                "serve",
                "--no-preflight",
                "--port",
                &addr.port().to_string(),
            ])
            .stdout(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let deadline = Instant::now() + Duration::from_secs(15);
    while TcpStream::connect(addr).is_err() {
        assert!(Instant::now() < deadline, "service never started");
        std::thread::sleep(Duration::from_millis(20));
    }
    let api = |path: &str| {
        let mut cmd = Command::new("curl");
        cmd.args(["-q", "-fsS", "--noproxy", "*", "--max-time", "5"])
            .arg(format!("http://{addr}/api/{path}"));
        cmd
    };
    let get = |path: &str| -> serde_json::Value {
        serde_json::from_str(&success(&mut api(path))).unwrap()
    };
    success(api("symbols/load").args([
        "-H",
        "Content-Type: application/json",
        "-d",
        &format!(r#"{{"pid":{pid}}}"#),
    ]));
    loop {
        let status = get(&format!("symbols/status?pid={pid}"));
        if status["status"] == "ready" {
            assert_eq!(status["symbol_server"]["downloaded"], 1, "{status}");
            assert_eq!(status["symbol_server"]["errors"], 0, "{status}");
            break;
        }
        assert!(
            status["status"] == "loading" && Instant::now() < deadline,
            "{status}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    drop(server);
    let hits = get(&format!("functions/search?pid={pid}&q=private_example"));
    let hit = &hits["functions"][0];
    assert_eq!(hit["name"], "private_example", "{hits}");
    let code = get(&format!(
        "code/disassembly?pid={pid}&function_id={}",
        hit["function_id"]
    ));
    assert!(
        code["lines"].as_array().unwrap().iter().any(|row| {
            row["file"]
                .as_str()
                .is_some_and(|f| f.ends_with("example.c"))
                && row["line"] == 2
        }),
        "{code}"
    );
}
