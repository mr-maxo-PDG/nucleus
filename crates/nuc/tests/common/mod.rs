#![allow(dead_code)]

pub mod claude_grep;
pub mod scenarios;

use nucleus_server::client::Client;
use nucleus_server::store::{FileChange, LandRequest, Store};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::Arc;

pub const NUC: &str = env!("CARGO_BIN_EXE_nuc");

/// A nucleus-server on a temporary log, served from a thread of the test process.
pub struct TestServer {
    pub addr: String,
    pub dir: tempfile::TempDir,
    shutdown: Option<tokio::sync::oneshot::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl TestServer {
    pub fn start() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let (addr_tx, addr_rx) = std::sync::mpsc::channel();
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let thread = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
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
        Self { addr, dir, shutdown: Some(tx), thread: Some(thread) }
    }

    pub fn client(&self) -> Client {
        Client::new(&self.addr)
    }

    /// Where the server keeps `sha`'s stored frame.
    pub fn blob(&self, sha: &str) -> PathBuf {
        self.dir.path().join("files").join(&sha[..2]).join(sha)
    }

    /// Lands `files` (path, Some(bytes) or None to remove) built on `built_on`.
    pub fn land(&self, built_on: i64, files: &[(&str, Option<&[u8]>)]) -> i64 {
        let c = self.client();
        let files = files
            .iter()
            .map(|(path, bytes)| match bytes {
                Some(bytes) => FileChange::put(*path, c.put_file(bytes).unwrap(), false),
                None => FileChange::remove(*path),
            })
            .collect();
        let req = LandRequest { built_on, author: "other".into(), why: "w".into(), files, request_id: None, require_latest: false };
        c.land(&req).unwrap().unwrap().number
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

pub fn nuc(home: &Path, cwd: &Path, server: Option<&str>, args: &[&str]) -> Output {
    nuc_env(home, cwd, server, args, &[])
}

/// As `nuc`, with `env` added; a daemon it starts inherits it.
pub fn nuc_env(home: &Path, cwd: &Path, server: Option<&str>, args: &[&str], env: &[(&str, &str)]) -> Output {
    let mut cmd = Command::new(NUC);
    cmd.current_dir(cwd)
        .env("NUC_HOME", home)
        .env_remove("NUC_SERVER")
        .env_remove("NUC_FAILPOINT")
        .env("NUC_AUTHOR", "tester")
        .env("NUC_LOG_NOTIFICATIONS", "1");
    if let Some(server) = server {
        cmd.env("NUC_SERVER", server);
    }
    cmd.envs(env.iter().copied());
    cmd.args(args).output().unwrap()
}

pub fn ok(out: &Output) -> String {
    assert!(
        out.status.success(),
        "exit {:?}\nstdout: {}\nstderr: {}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

pub fn json(out: &Output) -> serde_json::Value {
    serde_json::from_str(&ok(out)).unwrap()
}

pub fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

/// Every object file in a cache home.
pub fn objects(home: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Ok(shards) = std::fs::read_dir(home.join("objects")) {
        for shard in shards.flatten() {
            for object in std::fs::read_dir(shard.path()).unwrap().flatten() {
                out.push(object.path());
            }
        }
    }
    out
}
