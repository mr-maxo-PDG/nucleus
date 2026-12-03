use nucleus_server::client::Client;
use nucleus_server::proof::Server;
use nucleus_server::store::{sha256_hex, FileChange, LandRequest, Refusal, RevertRequest};
use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_nucleus-server");

fn start() -> (tempfile::TempDir, Server, Client) {
    let dir = tempfile::tempdir().unwrap();
    let server = Server::start(Path::new(BIN), dir.path()).unwrap();
    let client = Client::new(&server.addr);
    (dir, server, client)
}

// A server that wrongly starts never exits, so this fails on a timeout instead of hanging.
fn serve_must_exit(data: &Path, bind: &str) -> String {
    let mut child = Command::new(BIN)
        .args(["serve", "--bind", bind, "--data"])
        .arg(data)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if Instant::now() > deadline {
            child.kill().unwrap();
            panic!("the server started when it should have refused");
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    assert!(!status.success());
    let mut stderr = String::new();
    child.stderr.take().unwrap().read_to_string(&mut stderr).unwrap();
    stderr
}

fn land(client: &Client, built_on: i64, path: &str, bytes: &[u8]) -> Result<i64, Refusal> {
    let sha256 = client.put_file(bytes).unwrap();
    let req = LandRequest {
        built_on,
        author: "a".into(),
        why: "w".into(),
        files: vec![FileChange { path: path.into(), sha256: Some(sha256), executable: false, union_merged_from: None }],
        request_id: None,
        require_latest: false,
    };
    client.land(&req).unwrap().map(|l| l.number)
}

#[test]
fn land_read_refuse_revert_release_over_http() {
    let (_d, _s, c) = start();
    assert_eq!(c.latest().unwrap(), 0);
    assert_eq!(land(&c, 0, "dir/a.txt", b"one"), Ok(1));
    assert_eq!(land(&c, 1, "dir/a.txt", b"two"), Ok(2));

    assert_eq!(c.read("dir/a.txt", Some(1)).unwrap().unwrap(), b"one");
    assert_eq!(c.read("dir/a.txt", None).unwrap().unwrap(), b"two");
    assert!(matches!(c.read("dir/a.txt", Some(0)).unwrap(), Err(Refusal::NotFound { .. })));
    assert!(matches!(c.read("../secret", None).unwrap(), Err(Refusal::Invalid { .. })));

    let Err(Refusal::Moved { moved, latest }) = land(&c, 1, "dir/a.txt", b"late") else {
        panic!("expected a refusal");
    };
    assert_eq!((moved[0].number, latest), (2, 2));

    let undo = RevertRequest { number: 2, author: "a".into(), why: "bad".into(), request_id: None };
    assert_eq!(c.revert(&undo).unwrap().unwrap().number, 3);
    assert_eq!(c.read("dir/a.txt", None).unwrap().unwrap(), b"one");

    assert_eq!(c.tree(3).unwrap().unwrap().len(), 1);
    assert_eq!(c.line(3).unwrap().unwrap().reverts, Some(2));
    assert_eq!(c.log(1, 10).unwrap().len(), 2);

    c.mark_release("first", 3, "owner").unwrap().unwrap();
    let changelog = c.changelog("first").unwrap().unwrap();
    assert_eq!(changelog.lines.len(), 3);
}

#[test]
fn a_file_larger_than_the_json_limit_round_trips() {
    let (_d, _s, c) = start();
    let big = vec![7u8; 80 * 1024 * 1024];
    assert_eq!(land(&c, 0, "big.bin", &big), Ok(1));
    assert_eq!(c.read("big.bin", None).unwrap().unwrap(), big);
}

#[test]
fn an_upload_under_the_wrong_fingerprint_is_refused() {
    let (_d, _s, c) = start();
    let sha = sha256_hex(b"claimed");
    assert!(matches!(c.put_file_as(&sha, b"actual").unwrap(), Err(Refusal::Invalid { .. })));
    assert!(matches!(c.put_file_as("not-a-sha", b"x").unwrap(), Err(Refusal::Invalid { .. })));
}

#[test]
fn the_server_refuses_to_bind_beyond_loopback() {
    let dir = tempfile::tempdir().unwrap();
    let stderr = serve_must_exit(dir.path(), "0.0.0.0:0");
    assert!(stderr.contains("loopback"), "{stderr}");
}

#[test]
fn a_mistyped_key_over_http_is_refused_and_lands_nothing() {
    let (_d, s, c) = start();
    let sha = c.put_file(b"x").unwrap();
    let agent: ureq::Agent =
        ureq::Agent::config_builder().http_status_as_error(false).proxy(None).build().into();
    let res = agent
        .post(format!("http://{}/v0/land", s.addr))
        .content_type("application/json")
        .send(format!(
            r#"{{"built_on":0,"author":"a","why":"w","files":[{{"path":"a","sha":"{sha}"}}]}}"#
        ))
        .unwrap();
    assert_eq!(res.status(), 422);
    assert_eq!(c.latest().unwrap(), 0);
}

#[test]
fn starting_clears_abandoned_uploads() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("tmp")).unwrap();
    let abandoned = dir.path().join("tmp").join("abandoned");
    std::fs::write(&abandoned, "half an upload").unwrap();
    let _server = Server::start(Path::new(BIN), dir.path()).unwrap();
    assert!(!abandoned.exists());
}

#[test]
fn a_second_server_on_the_same_log_is_refused_and_touches_nothing() {
    let (dir, _server, c) = start();
    let in_progress = dir.path().join("tmp").join("in-progress");
    std::fs::write(&in_progress, "uploading").unwrap();
    let stderr = serve_must_exit(dir.path(), "127.0.0.1:0");
    assert!(stderr.contains("already using"), "{stderr}");
    assert!(in_progress.exists());
    assert_eq!(c.latest().unwrap(), 0);
}

#[test]
fn a_killed_server_can_restart_on_its_log() {
    let dir = tempfile::tempdir().unwrap();
    let mut first = Server::start(Path::new(BIN), dir.path()).unwrap();
    assert_eq!(land(&Client::new(&first.addr), 0, "a", b"x"), Ok(1));
    first.kill().unwrap();
    let second = Server::start(Path::new(BIN), dir.path()).unwrap();
    assert_eq!(Client::new(&second.addr).latest().unwrap(), 1);
}

#[test]
fn verifying_a_mistyped_folder_fails_and_creates_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("mistyped");
    let out = Command::new(BIN).args(["verify", "--data"]).arg(&missing).output().unwrap();
    assert!(!out.status.success());
    assert!(!missing.exists());
}

#[test]
fn the_executable_bit_travels_over_http() {
    let (_d, _s, c) = start();
    let sha = c.put_file(b"#!/bin/sh\n").unwrap();
    let req = LandRequest {
        built_on: 0,
        author: "a".into(),
        why: "w".into(),
        files: vec![FileChange::put("run.sh", sha, true)],
        request_id: None,
        require_latest: false,
    };
    assert_eq!(c.land(&req).unwrap().unwrap().number, 1);
    let read = c.read_file("run.sh", None).unwrap().unwrap();
    assert_eq!((read.bytes.as_slice(), read.executable, read.number), (&b"#!/bin/sh\n"[..], true, 1));
    assert!(c.tree(1).unwrap().unwrap()[0].executable);
    assert!(c.line(1).unwrap().unwrap().files[0].executable);
    assert_eq!(land(&c, 1, "plain.txt", b"x"), Ok(2));
    assert!(!c.read_file("plain.txt", None).unwrap().unwrap().executable);
}

#[test]
fn damaged_contents_fail_the_read_instead_of_returning_wrong_bytes() {
    let (dir, _s, c) = start();
    assert_eq!(land(&c, 0, "a.txt", b"original contents"), Ok(1));
    let sha = sha256_hex(b"original contents");
    let blob = dir.path().join("files").join(&sha[..2]).join(&sha);
    let mut bytes = std::fs::read(&blob).unwrap();
    bytes[0] ^= 0xff;
    std::fs::write(&blob, bytes).unwrap();
    assert!(c.read("a.txt", None).is_err());
}

#[test]
fn a_stored_read_returns_the_frame_the_server_keeps() {
    let (dir, _s, c) = start();
    let bytes = b"stored as a zstd frame".repeat(100);
    let sha = c.put_file(&bytes).unwrap();
    let on_disk = std::fs::read(dir.path().join("files").join(&sha[..2]).join(&sha)).unwrap();
    let stored = c.get_stored(&sha).unwrap().unwrap();
    assert_eq!(stored, on_disk);
    assert!(stored.len() < bytes.len());
    assert_eq!(zstd::decode_all(stored.as_slice()).unwrap(), bytes);
    assert_eq!(c.get_file(&sha).unwrap().unwrap(), bytes);

    let absent = sha256_hex(b"never uploaded");
    assert!(matches!(c.get_stored(&absent).unwrap(), Err(Refusal::NotFound { .. })));
    assert!(matches!(c.get_file(&absent).unwrap(), Err(Refusal::NotFound { .. })));
    assert!(matches!(c.get_stored("not-a-sha").unwrap(), Err(Refusal::Invalid { .. })));
}

#[test]
fn tree_entries_carry_the_uncompressed_size_recorded_at_upload() {
    let (dir, _s, c) = start();
    let bytes = vec![b'z'; 123_456];
    assert_eq!(land(&c, 0, "dir/z.bin", &bytes), Ok(1));
    assert_eq!(land(&c, 1, "empty", b""), Ok(2));
    let conn = rusqlite::Connection::open(dir.path().join("log.sqlite3")).unwrap();
    let recorded: i64 = conn
        .query_row("SELECT size FROM blob_sizes WHERE sha256=?1", [sha256_hex(&bytes)], |r| r.get(0))
        .unwrap();
    assert_eq!(recorded, 123_456);
    let sizes: Vec<(String, u64)> = c.tree(2).unwrap().unwrap().into_iter().map(|e| (e.path, e.size)).collect();
    assert_eq!(sizes, [("dir/z.bin".to_string(), 123_456), ("empty".into(), 0)]);
}

#[test]
fn a_landing_that_requires_the_latest_line_is_refused_over_http_naming_it() {
    let (_d, s, c) = start();
    assert_eq!(land(&c, 0, "a.txt", b"one"), Ok(1));
    let sha256 = c.put_file(b"two").unwrap();
    let req = LandRequest {
        built_on: 0,
        author: "a".into(),
        why: "w".into(),
        files: vec![FileChange::put("b.txt", sha256, false)],
        request_id: None,
        require_latest: true,
    };
    assert_eq!(c.land(&req).unwrap(), Err(Refusal::NotLatest { latest: 1 }));
    let agent: ureq::Agent =
        ureq::Agent::config_builder().http_status_as_error(false).proxy(None).build().into();
    let res = agent
        .post(format!("http://{}/v0/land", s.addr))
        .content_type("application/json")
        .send(serde_json::to_string(&req).unwrap())
        .unwrap();
    assert_eq!(res.status(), 409);
    assert_eq!(c.land(&LandRequest { built_on: 1, ..req }).unwrap().unwrap().number, 2);
}

#[test]
fn a_log_with_one_writer_refuses_every_other_write() {
    let dir = tempfile::tempdir().unwrap();
    let server = Server::start_with(Path::new(BIN), dir.path(), &["--writer", "nucleus-bridge:"]).unwrap();
    let c = Client::new(&server.addr);
    let sha = c.put_file(b"hello").unwrap();
    let land = |request_id: Option<&str>| LandRequest {
        built_on: 0,
        author: "a".into(),
        why: "w".into(),
        files: vec![FileChange::put("a.txt", sha.clone(), false)],
        request_id: request_id.map(String::from),
        require_latest: false,
    };
    assert!(matches!(c.land(&land(None)).unwrap(), Err(Refusal::Invalid { .. })));
    assert!(matches!(c.land(&land(Some("someone-else"))).unwrap(), Err(Refusal::Invalid { .. })));
    assert_eq!(c.latest().unwrap(), 0);
    let landed = c.land(&land(Some("nucleus-bridge:abc"))).unwrap().unwrap();
    assert_eq!(landed.number, 1);
    let revert = RevertRequest { number: 1, author: "a".into(), why: "w".into(), request_id: None };
    assert!(matches!(c.revert(&revert).unwrap(), Err(Refusal::Invalid { .. })));
    assert!(matches!(c.mark_release("r", 1, "a").unwrap(), Err(Refusal::Invalid { .. })));
    assert_eq!(c.latest().unwrap(), 1);
}
