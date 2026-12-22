//! The daemon must go idle when Docker refuses a deletion.
//!
//! A scripted Docker engine on a Unix socket stands in for the real one, so
//! these tests need no daemon and can hold a build-cache record that no prune
//! ever deletes.
#![cfg(unix)]

use serde_json::Value;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const EMPTY_CACHE_PRUNE: &str =
    r#"{"Type":"builder","Action":"prune","Actor":{"ID":"","Attributes":{"reclaimed":"0"}}}"#;
const CONTAINER_DIE: &str =
    r#"{"Type":"container","Action":"die","Actor":{"ID":"app","Attributes":{}}}"#;

/// Longer than the 500 ms event debounce, so a wrongly woken pass is visible.
const SETTLE: Duration = Duration::from_millis(1_500);

static NEXT_ROOT_ID: AtomicU64 = AtomicU64::new(0);

#[derive(Default)]
struct EngineState {
    prunes: AtomicUsize,
    subscribers: Mutex<Vec<UnixStream>>,
}

impl EngineState {
    fn emit(&self, event: &str) {
        let chunk = format!("{:x}\r\n{event}\n\r\n", event.len() + 1);
        self.subscribers
            .lock()
            .expect("lock event subscribers")
            .retain_mut(|stream| stream.write_all(chunk.as_bytes()).is_ok());
    }

    fn subscribed(&self) -> bool {
        !self
            .subscribers
            .lock()
            .expect("lock event subscribers")
            .is_empty()
    }
}

fn serve_connection(mut stream: UnixStream, state: &EngineState) {
    let mut reader = BufReader::new(stream.try_clone().expect("clone engine stream"));
    let mut request = String::new();
    if reader.read_line(&mut request).unwrap_or(0) == 0 {
        return;
    }
    let mut body_length = 0;
    loop {
        let mut header = String::new();
        if reader.read_line(&mut header).unwrap_or(0) == 0 || header == "\r\n" {
            break;
        }
        if let Some(value) = header.to_ascii_lowercase().strip_prefix("content-length:") {
            body_length = value.trim().parse().expect("numeric content length");
        }
    }
    let mut request_body = vec![0; body_length];
    reader
        .read_exact(&mut request_body)
        .expect("read request body");

    if request.contains("/events") {
        stream
            .write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n",
            )
            .expect("open event stream");
        state
            .subscribers
            .lock()
            .expect("lock event subscribers")
            .push(stream);
        return;
    }

    let body = if request.contains("/build/prune") {
        state.prunes.fetch_add(1, Ordering::SeqCst);
        state.emit(EMPTY_CACHE_PRUNE);
        r#"{"CachesDeleted":null,"SpaceReclaimed":0}"#
    } else if request.contains("/system/df") {
        r#"{"BuildCacheUsage":{"Items":[{"ID":"undeletable","Type":"regular","Description":"stuck","InUse":false,"Shared":false,"Size":10,"CreatedAt":"2020-01-01T00:00:00Z","LastUsedAt":"2020-01-01T00:00:00Z","UsageCount":1}]}}"#
    } else if request.contains("/volumes") {
        r#"{"Volumes":[],"Warnings":[]}"#
    } else {
        "[]"
    };
    let _ = write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
}

struct Fixture {
    root: PathBuf,
    state: Arc<EngineState>,
    child: Child,
}

impl Fixture {
    fn start() -> Self {
        Self::start_with(&[])
    }

    fn start_with(extra: &[&str]) -> Self {
        // Unix socket paths have a short limit, so the directory name is terse.
        let root = std::env::temp_dir().join(format!(
            "dm-idle-{}-{}",
            std::process::id(),
            NEXT_ROOT_ID.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&root).expect("create idle test directory");
        let config = root.join("c.toml");
        fs::write(
            &config,
            "[rules.build_cache]\nolder_than = '1s'\nallow_unscoped = true\n",
        )
        .expect("write idle test config");

        let socket = root.join("d.sock");
        let listener = UnixListener::bind(&socket).expect("bind scripted engine");
        let state = Arc::new(EngineState::default());
        let engine = state.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let engine = engine.clone();
                std::thread::spawn(move || serve_connection(stream, &engine));
            }
        });

        let child = Command::new(env!("CARGO_BIN_EXE_docker_maid"))
            .arg("--config")
            .arg(&config)
            .args(["--json", "daemon", "--apply", "--interval", "10m"])
            .args(extra)
            .current_dir(&root)
            .env("DOCKER_HOST", format!("unix://{}", socket.display()))
            .env("XDG_STATE_HOME", root.join("state"))
            .stdout(fs::File::create(root.join("out")).expect("create daemon stdout"))
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn daemon against scripted engine");
        let fixture = Self { root, state, child };
        fixture.wait_for("the startup pass and event stream", || {
            fixture.summaries().len() == 1 && fixture.state.subscribed()
        });
        fixture
    }

    fn events(&self, kind: &str) -> Vec<Value> {
        ["out", "log"]
            .iter()
            .flat_map(|name| read_ndjson(&self.root.join(name)))
            .filter(|event| event["event"] == kind)
            .collect()
    }

    fn summaries(&self) -> Vec<Value> {
        self.events("pass_summary")
    }

    fn triggers(&self) -> Vec<String> {
        self.events("pass_started")
            .iter()
            .map(|event| event["trigger"].as_str().unwrap_or_default().to_owned())
            .collect()
    }

    fn prunes(&self) -> usize {
        self.state.prunes.load(Ordering::SeqCst)
    }

    fn wait_for(&self, what: &str, mut ready: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !ready() {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {what}; triggers so far: {:?}",
                self.triggers()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = fs::remove_dir_all(&self.root);
    }
}

/// Parse complete lines only; the daemon may be mid-write.
fn read_ndjson(path: &Path) -> Vec<Value> {
    let source = fs::read_to_string(path).unwrap_or_default();
    source
        .split_inclusive('\n')
        .filter(|line| line.ends_with('\n'))
        .map(|line| serde_json::from_str(line).expect("valid daemon NDJSON"))
        .collect()
}

#[test]
fn an_undeletable_cache_record_leaves_the_daemon_idle() {
    let daemon = Fixture::start();
    assert_eq!(daemon.prunes(), 1, "the startup pass tries the record once");

    // Emitted again here so the test does not depend on the event stream
    // having connected before the startup pass pruned.
    daemon.state.emit(EMPTY_CACHE_PRUNE);
    std::thread::sleep(SETTLE);

    assert_eq!(daemon.triggers(), ["startup"]);
    assert_eq!(daemon.prunes(), 1);
}

#[test]
fn healthcheck_exec_events_do_not_wake_a_pass() {
    let daemon = Fixture::start();

    for action in [
        "exec_create: /bin/true",
        "exec_start: /bin/true",
        "exec_die",
    ] {
        daemon.state.emit(&format!(
            r#"{{"Type":"container","Action":"{action}","Actor":{{"ID":"app","Attributes":{{}}}}}}"#
        ));
    }
    std::thread::sleep(SETTLE);

    assert_eq!(daemon.triggers(), ["startup"]);
}

#[test]
fn a_container_stopping_wakes_a_pass_that_does_not_retry_the_refused_record() {
    let daemon = Fixture::start();

    daemon.state.emit(CONTAINER_DIE);
    daemon.wait_for("the event-woken pass", || daemon.summaries().len() == 2);
    std::thread::sleep(SETTLE);

    assert_eq!(daemon.triggers(), ["startup", "event"]);
    assert_eq!(daemon.prunes(), 1, "Docker already refused this record");
}

#[test]
fn a_log_file_takes_all_daemon_output() {
    let daemon = Fixture::start_with(&["--log-file", "log"]);

    let stdout = fs::read_to_string(daemon.root.join("out")).expect("read daemon stdout");
    let log = fs::read_to_string(daemon.root.join("log")).expect("read daemon log");
    assert!(stdout.is_empty(), "{stdout}");
    assert!(log.contains("daemon_started"), "{log}");
    assert!(log.contains("authorized_unscoped"), "{log}");
}

#[test]
fn a_log_file_is_refused_outside_the_daemon() {
    let output = Command::new(env!("CARGO_BIN_EXE_docker_maid"))
        .args(["--log-file", "/definitely/missing/log", "plan"])
        .output()
        .expect("run plan with a log file");

    assert_eq!(output.status.code(), Some(64));
    assert!(String::from_utf8_lossy(&output.stderr).contains("--log-file"));
}
