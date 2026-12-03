//! `nuc mcp`'s grep replayed against built-in Grep's own results: each fixture in `tests/fixtures`
//! holds a folder of plain files and the tool_result text a Claude Code version gave for each call
//! on it. The same files are laid out in a view, with the same modification-time order.

use super::scenarios::{Fixture, Kind};
use super::{ok, NUC};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

pub struct Replay {
    pub fixture: &'static str,
    /// Files the view gets as its own edits, not from the server.
    pub local: &'static [&'static str],
    /// Landed first, so a local file of the same path is a modification.
    pub base: &'static [(&'static str, &'static [u8])],
    /// Calls `nuc mcp` cannot answer as Grep did.
    pub skip: fn(&Value) -> bool,
    /// A file never read, whose placeholder (ProjFS) must stay one.
    pub watched: &'static str,
}

pub const CLAUDE_2_1_319: Replay = Replay {
    fixture: include_str!("../fixtures/claude_grep.json"),
    local: &["alpha.txt", "dash.txt", "uni.txt"],
    base: &[("alpha.txt", b"old alpha\n"), ("uni.txt", b"old\n")],
    skip: |_| false,
    watched: "beta.md",
};

pub const CLAUDE_2_1_321: Replay = Replay {
    fixture: include_str!("../fixtures/claude_grep_2.1.321.json"),
    local: &["multi/m.txt", "latin1/l1.txt"],
    base: &[],
    // Equal modification times there; files land in a view one after another.
    skip: |input| input["path"] == "tie2",
    watched: "p/a.txt",
};

/// `nuc mcp` running in `cwd`, spoken to over its stdio.
pub struct Mcp {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next: u64,
}

impl Mcp {
    pub fn start(home: &Path, cwd: &Path, server: Option<&str>) -> Mcp {
        let mut cmd = Command::new(NUC);
        cmd.arg("mcp").current_dir(cwd).env("NUC_HOME", home).env_remove("NUC_SERVER").env_remove("NUC_FAILPOINT");
        if let Some(server) = server {
            cmd.env("NUC_SERVER", server);
        }
        let mut child = cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::inherit()).spawn().unwrap();
        let stdin = child.stdin.take().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        Mcp { child, stdin, stdout, next: 1 }
    }

    pub fn send(&mut self, message: &Value) {
        writeln!(self.stdin, "{message}").unwrap();
        self.stdin.flush().unwrap();
    }

    pub fn send_raw(&mut self, line: &str) {
        writeln!(self.stdin, "{line}").unwrap();
        self.stdin.flush().unwrap();
    }

    pub fn read(&mut self) -> Value {
        let mut line = String::new();
        assert!(self.stdout.read_line(&mut line).unwrap() > 0, "nuc mcp closed its output");
        serde_json::from_str(&line).unwrap_or_else(|e| panic!("not JSON ({e}): {line:?}"))
    }

    /// Sends a request and returns the whole response.
    pub fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.next;
        self.next += 1;
        self.send(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        let reply = self.read();
        assert_eq!(reply["id"], id, "{reply}");
        reply
    }

    /// The legacy handshake, as Claude Code 2.1.319 opens a stdio server.
    pub fn initialize(&mut self) -> Value {
        let reply = self.request("initialize", json!({"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "test", "version": "0"}}));
        self.send(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));
        reply
    }

    /// (text, isError) of a grep call.
    pub fn grep(&mut self, arguments: &Value) -> (String, bool) {
        let reply = self.request("tools/call", json!({"name": "grep", "arguments": arguments}));
        let result = &reply["result"];
        assert_eq!(result["content"].as_array().map(Vec::len), Some(1), "{reply}");
        (result["content"][0]["text"].as_str().unwrap().to_string(), result["isError"].as_bool().unwrap())
    }

    /// Closes stdin and waits: the server exits when its input ends.
    pub fn finish(self) {
        let Mcp { mut child, stdin, .. } = self;
        drop(stdin);
        let status = child.wait().unwrap();
        assert!(status.success(), "nuc mcp exited {status:?}");
    }
}

fn b64(s: &str) -> Vec<u8> {
    const ABC: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = Vec::new();
    let (mut acc, mut bits) = (0u32, 0);
    for c in s.bytes().filter(|&c| c != b'=') {
        acc = (acc << 6) | ABC.iter().position(|&a| a == c).unwrap() as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
            acc &= (1 << bits) - 1;
        }
    }
    out
}

/// Lands the fixture's files oldest first, one line per modification time, syncing the view
/// after each so the files arrive (and are timestamped) in that order; local files are
/// written into the view at their turn instead. Returns the view's root.
fn lay_out(f: &Fixture, fixture: &Value, replay: &Replay) -> std::path::PathBuf {
    let mut by_time: BTreeMap<i64, Vec<(String, Vec<u8>)>> = BTreeMap::new();
    for file in fixture["files"].as_array().unwrap() {
        let path = file["path"].as_str().unwrap().to_string();
        by_time.entry(file["mtime_offset"].as_i64().unwrap()).or_default().push((path, b64(file["base64"].as_str().unwrap())));
    }
    let base: Vec<(&str, Option<&[u8]>)> = replay.base.iter().map(|(p, b)| (*p, Some(*b))).collect();
    let mut line = if base.is_empty() { 0 } else { f.server.land(0, &base) };
    let root = f.view("v", None);
    for (_, group) in by_time {
        std::thread::sleep(std::time::Duration::from_millis(30));
        let (local, landed): (Vec<_>, Vec<_>) = group.into_iter().partition(|(p, _)| replay.local.contains(&p.as_str()));
        if !landed.is_empty() {
            let files: Vec<(&str, Option<&[u8]>)> = landed.iter().map(|(p, b)| (p.as_str(), Some(b.as_slice()))).collect();
            line = f.server.land(line, &files);
            ok(&f.nuc(&root, &["sync"]));
        }
        for (path, bytes) in local {
            std::fs::create_dir_all(root.join(&path).parent().unwrap()).unwrap();
            std::fs::write(root.join(&path), bytes).unwrap();
        }
    }
    root
}

/// How many of the files, as `shown`, a content or count text has lines from.
fn sources(text: &str, shown: &[String]) -> usize {
    let mut seen = std::collections::BTreeSet::new();
    for line in text.lines() {
        if let Some(s) = shown.iter().filter(|s| line.starts_with(&format!("{s}:")) || line.starts_with(&format!("{s}-"))).max_by_key(|s| s.len()) {
            seen.insert(s.clone());
        }
    }
    seen.len()
}

/// Splits a text into its body lines and the note after a blank line.
fn body_and_note(text: &str) -> (Vec<&str>, &str) {
    match text.split_once("\n\n") {
        Some((body, note)) => (body.lines().collect(), note),
        None if text.starts_with("No entries at this offset. ") => (vec![], text),
        None => (text.lines().collect(), ""),
    }
}

pub fn mcp_grep_answers_as_claude_codes_grep(kind: Kind, replay: &Replay) {
    let fixture: Value = serde_json::from_str(replay.fixture).unwrap();
    let f = Fixture::new(kind);
    let root = lay_out(&f, &fixture, replay);
    let never_read: Vec<String> = fixture["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|file| file["path"].as_str().unwrap().to_string())
        .filter(|p| !replay.local.contains(&p.as_str()))
        .collect();
    let watched = replay.watched.to_string();
    if kind == Kind::Platform {
        // A placeholder before any call, so the check below is of a placeholder staying one.
        std::fs::metadata(root.join(&watched)).unwrap();
        assert!(placeholders(&root, &never_read).contains(&watched));
    }

    let captured_root = fixture["root"].as_str().unwrap();
    let captured_windows = captured_root.replace('/', "\\");
    let root_text = root.display().to_string();
    let file_paths: Vec<String> = fixture["files"].as_array().unwrap().iter().map(|x| x["path"].as_str().unwrap().replace('/', "\\")).collect();
    let mut servers: BTreeMap<String, Mcp> = BTreeMap::new();
    let (mut exact, mut unordered, mut skipped) = (0, 0, 0);
    let cases = fixture["cases"].as_array().unwrap();
    for case in cases {
        let input = &case["input"];
        if (replay.skip)(input) {
            skipped += 1;
            continue;
        }
        let cwd = case["cwd"].as_str().unwrap().to_string();
        let mcp = servers.entry(cwd.clone()).or_insert_with(|| {
            let mut m = Mcp::start(f.home.path(), &root.join(&cwd), Some(&f.server.addr));
            m.initialize();
            m
        });
        let mut args = input.clone();
        for (_, v) in args.as_object_mut().unwrap().iter_mut() {
            if let Some(s) = v.as_str() {
                *v = json!(s.replace(captured_root, &root_text));
            }
        }
        let (got, is_error) = mcp.grep(&args);
        let want = case["output"].as_str().unwrap().replace(&captured_windows, &root_text);
        let label = format!("{} in {cwd:?}\nwant: {want:?}\ngot:  {got:?}", case["input"]);
        assert_eq!(is_error, case["is_error"].as_bool().unwrap(), "{label}");
        // Paths as Grep shows them from this cwd: relative inside it, absolute outside.
        let prefix = if cwd.is_empty() { String::new() } else { format!("{cwd}\\") };
        let shown: Vec<String> = file_paths
            .iter()
            .map(|p| match p.strip_prefix(&prefix) {
                Some(rel) => rel.to_string(),
                None => format!("{root_text}\\{p}"),
            })
            .collect();
        let mode = input["output_mode"].as_str().unwrap_or("files_with_matches");
        if mode == "files_with_matches" || sources(&want, &shown) <= 1 {
            assert_eq!(got, want, "{label}");
            exact += 1;
            continue;
        }
        // Grep's order across files here is whatever order ripgrep's threads finished in.
        let ((mut gb, gn), (mut wb, wn)) = (body_and_note(&got), body_and_note(&want));
        assert_eq!(gn, wn, "{label}");
        if want.contains("pagination = ") {
            assert_eq!(gb.len(), wb.len(), "{label}");
        } else {
            gb.sort();
            wb.sort();
            assert_eq!(gb, wb, "{label}");
        }
        unordered += 1;
    }
    for (_, m) in servers {
        m.finish();
    }
    assert_eq!(exact + unordered + skipped, cases.len());
    assert_eq!(skipped, cases.iter().filter(|c| (replay.skip)(&c["input"])).count());
    assert!(unordered > 0 && exact > unordered, "{exact} exact, {unordered} unordered");
    if kind == Kind::Platform {
        let still: Vec<String> = placeholders(&root, &never_read);
        assert!(still.contains(&watched), "a call hydrated a placeholder");
        let fetched: Vec<&String> = never_read.iter().filter(|p| !still.contains(p) && on_disk(&root, p)).collect();
        assert!(fetched.is_empty(), "calls fetched files the view never changed: {fetched:?}");
    }
}

#[cfg(windows)]
fn placeholders(root: &Path, paths: &[String]) -> Vec<String> {
    use windows_sys::Win32::Storage::ProjectedFileSystem::PRJ_FILE_STATE_PLACEHOLDER;
    paths.iter().filter(|p| nuc::view::projfs::on_disk(root, p).unwrap() == Some(PRJ_FILE_STATE_PLACEHOLDER)).cloned().collect()
}

#[cfg(windows)]
fn on_disk(root: &Path, rel: &str) -> bool {
    nuc::view::projfs::on_disk(root, rel).unwrap().is_some()
}

#[cfg(not(windows))]
fn placeholders(_root: &Path, _paths: &[String]) -> Vec<String> {
    unreachable!("the platform backend is Windows-only")
}

#[cfg(not(windows))]
fn on_disk(_root: &Path, _rel: &str) -> bool {
    unreachable!("the platform backend is Windows-only")
}
