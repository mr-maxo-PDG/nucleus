//! `run` leaves `<git-dir>/nucleus-bridge.status.json` after every pass and before it exits.

use nucleus_server::client::Client;
use nucleus_server::store::{FileChange, LandRequest, Store};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_nucleus-bridge");

struct TestServer {
    addr: String,
    _dir: tempfile::TempDir,
    shutdown: Option<tokio::sync::oneshot::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl TestServer {
    fn start() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let (addr_tx, addr_rx) = std::sync::mpsc::channel();
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let thread = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
            runtime.block_on(async move {
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                addr_tx.send(listener.local_addr().unwrap().to_string()).unwrap();
                axum::serve(listener, nucleus_server::http::router(store))
                    .with_graceful_shutdown(async move {
                        let _ = rx.await;
                    })
                    .await
                    .unwrap();
            });
        });
        let addr = addr_rx.recv().unwrap();
        Self { addr, _dir: dir, shutdown: Some(tx), thread: Some(thread) }
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn git(args: &[&str]) -> String {
    let out = Command::new("git")
        .args(["-c", "user.name=Dev", "-c", "user.email=dev@example.com", "-c", "init.defaultBranch=main"])
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

/// A bridge `run`, killed when dropped.
struct Running(Child);

impl Running {
    fn start(git_dir: &Path, remote: &Path, server: &str) -> Self {
        let child = Command::new(BIN)
            .arg("run")
            .arg("--git-dir")
            .arg(git_dir)
            .arg("--remote")
            .arg(remote)
            .args(["--server", server, "--every", "1"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        Self(child)
    }

    fn exit_code(&mut self) -> Option<i32> {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            if let Some(status) = self.0.try_wait().unwrap() {
                return status.code();
            }
            assert!(Instant::now() < deadline, "the bridge never exited");
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn status(git_dir: &Path) -> Option<Value> {
    serde_json::from_slice(&std::fs::read(git_dir.join("nucleus-bridge.status.json")).ok()?).ok()
}

fn await_status(git_dir: &Path, what: &str, done: impl Fn(&Value) -> bool) -> Value {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        if let Some(s) = status(git_dir).filter(|s| done(s)) {
            return s;
        }
        assert!(Instant::now() < deadline, "never {what}: {:?}", status(git_dir));
        std::thread::sleep(Duration::from_millis(50));
    }
}

struct Repos {
    _dir: tempfile::TempDir,
    github: PathBuf,
    work: PathBuf,
    bridge: PathBuf,
}

impl Repos {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let (github, work, bridge) = (dir.path().join("github.git"), dir.path().join("work"), dir.path().join("bridge.git"));
        for bare in [&github, &bridge] {
            git(&["init", "--quiet", "--bare", bare.to_str().unwrap()]);
        }
        git(&["init", "--quiet", work.to_str().unwrap()]);
        Self { _dir: dir, github, work, bridge }
    }

    /// Commits README.md as `text` in the work tree and pushes it to GitHub's main.
    fn push_readme(&self, text: &str) -> String {
        std::fs::write(self.work.join("README.md"), text).unwrap();
        let work = self.work.to_str().unwrap();
        git(&["-C", work, "add", "README.md"]);
        git(&["-C", work, "commit", "--quiet", "-m", text.trim()]);
        git(&["-C", work, "push", "--quiet", self.github.to_str().unwrap(), "HEAD:refs/heads/main"]);
        git(&["-C", work, "rev-parse", "HEAD"])
    }
}

#[test]
fn run_records_failing_ok_and_a_stop() {
    let server = TestServer::start();
    let repos = Repos::new();
    let mut run = Running::start(&repos.bridge, &repos.github, &server.addr);

    let first = await_status(&repos.bridge, "failing", |s| s["state"] == "failing");
    assert!(first["error"].as_str().unwrap().contains("fetch"), "{first}");
    let later = await_status(&repos.bridge, "written by a later pass", |s| s["updated"] != first["updated"]);
    assert_eq!((&later["state"], &later["since"], &later["error"]), (&first["state"], &first["since"], &first["error"]));

    let seed = repos.push_readme("hello\n");
    let ok = await_status(&repos.bridge, "ok", |s| s["state"] == "ok");
    assert!(ok["since"].as_u64() > first["since"].as_u64() && ok["error"].is_null(), "{ok}");
    drop(run);

    let client = Client::new(&server.addr);
    let sha = client.put_file(b"nucleus\n").unwrap();
    let files = vec![FileChange::put("README.md", sha, false)];
    let req = LandRequest { built_on: client.latest().unwrap(), author: "agent-7".into(), why: "native".into(), files, request_id: None, require_latest: false };
    client.land(&req).unwrap().unwrap();
    repos.push_readme("github\n");

    run = Running::start(&repos.bridge, &repos.github, &server.addr);
    assert_eq!(run.exit_code(), Some(2));
    let stopped = status(&repos.bridge).unwrap();
    assert_eq!(stopped["state"], "stopped", "{stopped}");
    assert_eq!(stopped["commit"], seed.as_str());
    assert!(stopped["reason"].as_str().unwrap().contains("someone else wrote to the log"), "{stopped}");
    assert!(stopped["error"].as_str().unwrap().starts_with(&format!("stopped at {seed}")), "{stopped}");
}

#[test]
fn run_records_a_failure_to_open() {
    let server = TestServer::start();
    let dir = tempfile::tempdir().unwrap();
    let mut run = Running::start(dir.path(), &dir.path().join("nowhere.git"), &server.addr);
    assert_eq!(run.exit_code(), Some(1));
    let s = status(dir.path()).unwrap();
    assert_eq!(s["state"], "failing", "{s}");
    assert!(s["error"].as_str().is_some_and(|e| !e.is_empty()), "{s}");

    // As systemd restarts it: the same failure is the same run.
    let mut again = Running::start(dir.path(), &dir.path().join("nowhere.git"), &server.addr);
    assert_eq!(again.exit_code(), Some(1));
    let t = status(dir.path()).unwrap();
    assert!(t["since"] == s["since"] && t["updated"] != s["updated"], "{s} then {t}");
}
