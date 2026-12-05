//! `opngw dev` end to end (opngw ADR-0124): the sample application of `tests/dev/app` (an isolate
//! with KV, SQLite, a Durable Object class and cron; a Go API built by the go preset consuming a
//! queue; a Node API with its own dev command that is also a class host) and the Workers project
//! of `tests/dev/worker`, through the local gateway.
//!
//! The full run needs workerd, Node and Go: `OPNGW_TEST_WORKERD=<workerd binary>` (or
//! `OPNGW_TEST_DEV=download`, which lets `opngw dev` fetch the pinned release); the Workers
//! project also needs npm (`OPNGW_TEST_DEV_WRANGLER=1`). Without them only the exit codes are
//! checked.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_opngw");

fn temp(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("opngw-dev-it-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn copy(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), target).unwrap();
        }
    }
}

fn fixture(name: &str) -> PathBuf {
    let dir = temp(name);
    copy(
        &Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/dev")
            .join(name),
        &dir,
    );
    dir
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// One HTTP/1.0 request: status and body.
fn request(
    port: u16,
    method: &str,
    host: &str,
    path: &str,
    body: Option<(&str, &str)>,
) -> Option<(u16, String)> {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).ok()?;
    stream.set_read_timeout(Some(Duration::from_mins(2))).ok()?;
    let (kind, data) = body.unwrap_or(("text/plain", ""));
    write!(
        stream,
        "{method} {path} HTTP/1.0\r\nhost: {host}\r\ncontent-type: {kind}\r\ncontent-length: {}\r\n\r\n{data}",
        data.len()
    )
    .ok()?;
    let mut out = String::new();
    stream.read_to_string(&mut out).ok()?;
    let (head, body) = out.split_once("\r\n\r\n")?;
    let status = head.split_whitespace().nth(1)?.parse().ok()?;
    Some((status, body.to_owned()))
}

fn get(port: u16, path: &str) -> (u16, String) {
    request(port, "GET", "devtest.localhost", path, None).unwrap_or((0, String::new()))
}

/// Polls until `check` holds (or panics after `patience`).
fn until(what: &str, patience: Duration, mut check: impl FnMut() -> bool) {
    let deadline = Instant::now() + patience;
    while Instant::now() < deadline {
        if check() {
            return;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    panic!("timed out waiting for {what}");
}

/// A running `opngw dev`: dropping it (also on a panic) stops it, kills every process group it
/// started (`<state>/processes`) and removes the project's copy.
struct Dev {
    child: Child,
    dir: PathBuf,
}

#[cfg(unix)]
fn kill_group(pgid: u32, signal: &str) {
    let _ = Command::new("kill")
        .args([format!("-{signal}"), format!("-{pgid}")])
        .stderr(Stdio::null())
        .status();
}

impl Drop for Dev {
    fn drop(&mut self) {
        #[cfg(unix)]
        {
            let pid = self.child.id();
            kill_group(pid, "TERM");
            let deadline = Instant::now() + Duration::from_secs(20);
            while Instant::now() < deadline && matches!(self.child.try_wait(), Ok(None)) {
                std::thread::sleep(Duration::from_millis(100));
            }
            kill_group(pid, "KILL");
            let listed =
                std::fs::read_to_string(self.dir.join(".opngw/dev/processes")).unwrap_or_default();
            for pgid in listed.lines().filter_map(|l| l.trim().parse::<u32>().ok()) {
                kill_group(pgid, "KILL");
            }
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn workerd_args() -> Option<Vec<String>> {
    if let Ok(path) = std::env::var("OPNGW_TEST_WORKERD") {
        return Some(vec!["--workerd".into(), path]);
    }
    (std::env::var("OPNGW_TEST_DEV").as_deref() == Ok("download")).then(Vec::new)
}

fn start(dir: &Path, port: u16, extra: &[String]) -> Dev {
    let log = std::fs::File::create(dir.join("dev.log")).unwrap();
    // Descriptors this test inherited (a build host's lock on fd 9) stay out of opngw dev and
    // everything it starts; opngw dev runs in a process group of its own.
    let mut command = Command::new("sh");
    command
        .arg("-c")
        .arg("for fd in 3 4 5 6 7 8 9; do eval \"exec $fd>&-\"; done; exec \"$@\"")
        .arg("sh")
        .arg(BIN)
        .arg("--cwd")
        .arg(dir)
        .args(["dev", "--json", "--port", &port.to_string()])
        .args(extra)
        .stdin(Stdio::null())
        .stdout(log.try_clone().unwrap())
        .stderr(log);
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut command, 0);
    Dev {
        child: command.spawn().unwrap(),
        dir: dir.to_owned(),
    }
}

fn log(dir: &Path) -> String {
    std::fs::read_to_string(dir.join("dev.log")).unwrap_or_default()
}

/// All components ready (`GET /__opngw`).
fn ready(port: u16, dir: &Path, patience: Duration) {
    let deadline = Instant::now() + patience;
    loop {
        if let Some((200, body)) = request(port, "GET", "localhost", "/__opngw", None) {
            let v: serde_json::Value = serde_json::from_str(&body).unwrap();
            let states: Vec<&str> = v["components"]
                .as_object()
                .unwrap()
                .values()
                .map(|c| c["state"].as_str().unwrap_or_default())
                .collect();
            assert!(
                !states.contains(&"failed"),
                "a component failed: {body}\n{}",
                log(dir)
            );
            if states.iter().all(|s| *s == "ready") {
                return;
            }
        }
        assert!(
            Instant::now() < deadline,
            "not ready in time:\n{}",
            log(dir)
        );
        std::thread::sleep(Duration::from_millis(500));
    }
}

#[cfg(unix)]
fn terminate(dev: &mut Dev) -> i32 {
    let pid = dev.child.id().to_string();
    Command::new("kill").args(["-TERM", &pid]).status().unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if let Some(status) = dev.child.try_wait().unwrap() {
            return status.code().unwrap_or(-1);
        }
        assert!(Instant::now() < deadline, "opngw dev did not stop");
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn exit_codes_are_like_wranglers() {
    let empty = temp("empty");
    let out = Command::new(BIN)
        .arg("--cwd")
        .arg(&empty)
        .args(["dev", "--port", &free_port().to_string()])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("no opngw.yaml"),
        "{out:?}"
    );
    let usage = Command::new(BIN)
        .args(["dev", "--port", "x"])
        .output()
        .unwrap();
    assert_eq!(usage.status.code(), Some(2));
    let invalid = temp("invalid");
    std::fs::write(
        invalid.join("opngw.yaml"),
        "version: 1\nname: x\ncomponents: {}\nnonsense: 1\n",
    )
    .unwrap();
    let out = Command::new(BIN)
        .arg("--cwd")
        .arg(&invalid)
        .args(["dev", "--port", &free_port().to_string()])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let _ = std::fs::remove_dir_all(empty);
    let _ = std::fs::remove_dir_all(invalid);
}

#[cfg(unix)]
#[test]
#[allow(clippy::too_many_lines)]
fn an_application_runs_without_docker() {
    let Some(workerd) = workerd_args() else {
        eprintln!("skipped: set OPNGW_TEST_WORKERD (or OPNGW_TEST_DEV=download)");
        return;
    };
    let dir = fixture("app");
    let port = free_port();
    let mut dev = start(&dir, port, &workerd);
    ready(port, &dir, Duration::from_mins(10));

    // The isolate: bindings in env, Durable Objects in workerd and in a class host.
    assert_eq!(get(port, "/"), (200, r#"{"edge":true}"#.into()));
    assert_eq!(get(port, "/kv"), (200, "world".into()));
    assert_eq!(get(port, "/db"), (200, r#"{"c":1}"#.into()));
    assert_eq!(get(port, "/counter"), (200, r#"{"n":1}"#.into()));
    assert_eq!(get(port, "/counter"), (200, r#"{"n":2}"#.into()));
    assert_eq!(
        get(port, "/room"),
        (200, r#"{"n":1}"#.into()),
        "{}",
        log(&dir)
    );
    assert_eq!(get(port, "/room"), (200, r#"{"n":2}"#.into()));

    // The Go API (preset go) and the Node API (dev command, secret from .dev.vars), by prefix.
    assert_eq!(get(port, "/go"), (200, "hello from goapi".into()));
    assert_eq!(get(port, "/go/kv"), (200, "gopher".into()));
    assert_eq!(
        get(port, "/node"),
        (200, "hello from node, from-dev-vars".into())
    );
    // <component>.localhost reaches a component directly.
    assert_eq!(
        request(port, "GET", "goapi.localhost", "/go", None).map(|r| r.1),
        Some("hello from goapi".into())
    );

    // Email is captured, never sent.
    let (status, sent) = get(port, "/node/mail");
    assert_eq!(status, 202, "{sent}");
    let (_, index) = request(port, "GET", "localhost", "/__email", None).unwrap();
    assert!(index.contains("Hello from dev"), "{index}");
    let eml = std::fs::read_dir(dir.join(".opngw/dev/email/mail"))
        .unwrap()
        .count();
    assert_eq!(eml, 1);

    // Cron through /__scheduled.
    let (status, fired) = request(
        port,
        "GET",
        "localhost",
        "/__scheduled?cron=*/30+*+*+*+*",
        None,
    )
    .unwrap();
    assert_eq!(status, 200, "{fired}");
    assert_eq!(get(port, "/cron"), (200, "*/30 * * * *".into()));

    // A queue: sent by the isolate, consumed by the Go API; and pushed with /__queues.
    assert_eq!(get(port, "/enqueue"), (200, "sent".into()));
    until("the queue's consumer", Duration::from_secs(30), || {
        get(port, "/queued").1 == r#"{"hello":"queue"}"#
    });
    let pushed = request(
        port,
        "POST",
        "localhost",
        "/__queues/jobs",
        Some(("application/json", r#"{"pushed":true}"#)),
    )
    .unwrap();
    assert_eq!(pushed.0, 200, "{}", pushed.1);
    until("the pushed message", Duration::from_secs(30), || {
        get(port, "/queued").1 == r#"{"pushed":true}"#
    });

    // Live reload: the isolate's bundle is rebuilt, the Node API restarted.
    let index = dir.join("edge/index.js");
    let text = std::fs::read_to_string(&index).unwrap();
    std::fs::write(
        &index,
        text.replace("{ edge: true }", "{ edge: \"reloaded\" }"),
    )
    .unwrap();
    until("the reloaded isolate", Duration::from_mins(1), || {
        get(port, "/").1 == r#"{"edge":"reloaded"}"#
    });
    // The Durable Object's storage survived the restart.
    assert_eq!(get(port, "/counter"), (200, r#"{"n":3}"#.into()));
    let server = dir.join("nodeapi/server.js");
    let text = std::fs::read_to_string(&server).unwrap();
    std::fs::write(
        &server,
        text.replace("hello from node", "hello again from node"),
    )
    .unwrap();
    until("the restarted process", Duration::from_mins(1), || {
        get(port, "/node").1 == "hello again from node, from-dev-vars"
    });

    assert_eq!(terminate(&mut dev), 0, "{}", log(&dir));
    let events = log(&dir);
    assert!(
        events
            .lines()
            .any(|l| l.contains(r#""event":"ready""#) && l.contains(r#""url""#))
    );
    assert!(events.lines().any(|l| l.contains(r#""event":"stopped""#)));
    let _ = std::fs::remove_dir_all(dir);
}

#[cfg(unix)]
#[test]
fn a_workers_project_runs_from_its_wrangler_file() {
    let (Some(workerd), Ok("1")) = (
        workerd_args(),
        std::env::var("OPNGW_TEST_DEV_WRANGLER").as_deref(),
    ) else {
        eprintln!("skipped: set OPNGW_TEST_WORKERD and OPNGW_TEST_DEV_WRANGLER=1 (needs npm)");
        return;
    };
    let dir = fixture("worker");
    let port = free_port();
    let mut dev = start(&dir, port, &workerd);
    ready(port, &dir, Duration::from_mins(15));
    let hello = request(port, "GET", "localhost", "/", None).unwrap();
    assert_eq!(
        hello,
        (200, "hello from a Workers project".into()),
        "{}",
        log(&dir)
    );
    let (status, _) = request(
        port,
        "GET",
        "localhost",
        "/__scheduled?cron=0+*+*+*+*",
        None,
    )
    .unwrap();
    assert_eq!(status, 200, "{}", log(&dir));
    assert_eq!(
        request(port, "GET", "localhost", "/cron", None).unwrap(),
        (200, "0 * * * *".into())
    );
    assert_eq!(terminate(&mut dev), 0);
}
