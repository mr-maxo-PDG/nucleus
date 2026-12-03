//! `nuc cat-file --batch`: git cat-file's batch output, checked byte for byte against git, and
//! never read through a view's folder.

mod common;

use common::scenarios::{Fixture, Kind};
use common::{objects, TestServer, NUC};
use nucleus_server::store::{sha256_hex, FileChange, LandRequest};
use std::collections::{BTreeSet, HashMap};
use std::io::{Read, Write};
use std::path::Path;
use std::process::{Child, Command, Output, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

fn command(home: &Path, cwd: &Path, server: &str, args: &[&str]) -> Command {
    let mut cmd = Command::new(NUC);
    cmd.current_dir(cwd)
        .env("NUC_HOME", home)
        .env("NUC_SERVER", server)
        .env_remove("NUC_FAILPOINT")
        .env("NUC_AUTHOR", "tester")
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    cmd
}

fn run(home: &Path, cwd: &Path, server: &str, args: &[&str], input: &[u8]) -> Output {
    let mut child = command(home, cwd, server, args).spawn().unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let input = input.to_vec();
    let feed = std::thread::spawn(move || {
        let _ = stdin.write_all(&input);
    });
    let out = child.wait_with_output().unwrap();
    feed.join().unwrap();
    out
}

fn ok(out: &Output) -> Vec<u8> {
    assert!(out.status.success(), "exit {:?}\nstderr: {}", out.status, String::from_utf8_lossy(&out.stderr));
    out.stdout.clone()
}

fn lines(names: &[&str]) -> Vec<u8> {
    names.iter().flat_map(|n| format!("{n}\n").into_bytes()).collect()
}

fn blob(bytes: &[u8]) -> Vec<u8> {
    let mut out = format!("{} blob {}\n", sha256_hex(bytes), bytes.len()).into_bytes();
    out.extend_from_slice(bytes);
    out.push(b'\n');
    out
}

fn check(bytes: &[u8]) -> Vec<u8> {
    format!("{} blob {}\n", sha256_hex(bytes), bytes.len()).into_bytes()
}

fn missing(name: &str) -> Vec<u8> {
    format!("{name} missing\n").into_bytes()
}

fn show(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// Lands `files` (path, bytes or None to remove, executable) on `built_on`.
fn land(server: &TestServer, built_on: i64, files: &[(&str, Option<&[u8]>, bool)]) -> i64 {
    let c = server.client();
    let files = files
        .iter()
        .map(|(path, bytes, exec)| match bytes {
            Some(bytes) => FileChange::put(*path, c.put_file(bytes).unwrap(), *exec),
            None => FileChange::remove(*path),
        })
        .collect();
    let req = LandRequest { built_on, author: "a".into(), why: "w".into(), files, request_id: None, require_latest: false };
    c.land(&req).unwrap().unwrap().number
}

// ---- the oracle: real git ----

fn git(repo: &Path, args: &[&str], input: &[u8]) -> Output {
    let mut child = Command::new("git")
        .current_dir(repo)
        .args(["-c", "core.autocrlf=false", "-c", "core.safecrlf=false"])
        .args(args)
        .env("GIT_AUTHOR_NAME", "a")
        .env("GIT_AUTHOR_EMAIL", "a@a")
        .env("GIT_COMMITTER_NAME", "a")
        .env("GIT_COMMITTER_EMAIL", "a@a")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("git is on PATH");
    let mut stdin = child.stdin.take().unwrap();
    let input = input.to_vec();
    let feed = std::thread::spawn(move || {
        let _ = stdin.write_all(&input);
    });
    let out = child.wait_with_output().unwrap();
    feed.join().unwrap();
    out
}

fn git_ok(repo: &Path, args: &[&str], input: &[u8]) -> String {
    let out = git(repo, args, input);
    assert!(out.status.success(), "git {args:?}: {}", show(&out.stderr));
    show(&out.stdout).trim().to_string()
}

/// A commit holding exactly `files` (path, bytes, executable).
fn commit(repo: &Path, files: &[(&str, &[u8], bool)], parent: Option<&str>) -> String {
    git_ok(repo, &["read-tree", "--empty"], b"");
    for (path, bytes, exec) in files {
        let oid = git_ok(repo, &["hash-object", "-w", "--no-filters", "--stdin"], bytes);
        let mode = if *exec { "100755" } else { "100644" };
        git_ok(repo, &["update-index", "--add", "--cacheinfo", &format!("{mode},{oid},{path}")], b"");
    }
    let tree = git_ok(repo, &["write-tree"], b"");
    let mut args = vec!["commit-tree", tree.as_str(), "-m", "m"];
    if let Some(parent) = parent {
        args.extend(["-p", parent]);
    }
    git_ok(repo, &args, b"")
}

/// Each name as git reads it from its line: a CR before the newline goes, and a NUL ends it.
/// `tail` is true when the last line has no newline.
fn as_read<'a>(pairs: &[(&'a str, &'a str)], tail: bool) -> Vec<(&'a str, &'a str)> {
    let read = |name: &'a str, newline: bool| {
        let name = if newline { name.strip_suffix('\r').unwrap_or(name) } else { name };
        name.split('\0').next().unwrap()
    };
    let last = pairs.len().saturating_sub(1);
    pairs.iter().enumerate().map(|(i, (g, n))| (read(g, !tail || i < last), read(n, !tail || i < last))).collect()
}

/// What nuc must print for git's output over the same names: each blob with its sha256 in
/// place of git's object id. A tree or commit, which Nucleus has no object for, is `missing`.
/// `ids` maps git's ids to sha256; `--batch` fills it and `--batch-check` reads it.
fn expected(git_out: &[u8], pairs: &[(&str, &str)], tail: bool, contents: bool, ids: &mut HashMap<String, String>) -> (Vec<u8>, Vec<String>) {
    let (mut out, mut kinds, mut at) = (Vec::new(), Vec::new(), 0);
    for (git_name, nuc_name) in as_read(pairs, tail) {
        let end = at + git_out[at..].iter().position(|&b| b == b'\n').expect("a header line");
        let header = show(&git_out[at..end]);
        at = end + 1;
        if header == format!("{git_name} missing") {
            out.extend(missing(nuc_name));
            kinds.push("missing".to_string());
            continue;
        }
        let parts: Vec<&str> = header.split(' ').collect();
        assert_eq!(parts.len(), 3, "git's header for {git_name:?}: {header:?}");
        let (oid, kind, size) = (parts[0], parts[1], parts[2].parse::<usize>().unwrap());
        kinds.push(kind.to_string());
        let body = contents.then(|| {
            let body = git_out[at..at + size].to_vec();
            assert_eq!(git_out[at + size], b'\n');
            at += size + 1;
            body
        });
        if kind != "blob" {
            out.extend(missing(nuc_name));
            continue;
        }
        let sha = match &body {
            Some(body) => {
                ids.insert(oid.to_string(), sha256_hex(body));
                sha256_hex(body)
            }
            None => ids[oid].clone(),
        };
        out.extend(format!("{sha} blob {size}\n").into_bytes());
        if let Some(body) = body {
            out.extend(body);
            out.push(b'\n');
        }
    }
    assert_eq!(at, git_out.len(), "git printed more than the names asked for");
    (out, kinds)
}

#[test]
fn batch_output_matches_git_byte_for_byte() {
    let bin: Vec<u8> = (0..=255u8).cycle().take(3000).collect();
    let one: Vec<(&str, &[u8], bool)> = vec![
        ("text.txt", b"hello\nworld\n", false),
        ("crlf.txt", b"a\r\nb\r\n", false),
        ("has-nul.txt", b"before\0after\n", false),
        ("bin.dat", &bin, false),
        ("empty.txt", b"", false),
        ("d\u{ed}r/\u{f1}ame with space.txt", "unicode \u{2713}\n".as_bytes(), false),
        ("a/b/c/deep.txt", b"deep\n", false),
        ("run.sh", b"#!/bin/sh\necho hi\n", true),
        ("deleted.txt", b"going\n", false),
    ];
    let mut two: Vec<(&str, &[u8], bool)> = one.iter().filter(|f| f.0 != "deleted.txt" && f.0 != "text.txt").cloned().collect();
    two.extend([("text.txt", &b"hello\nagain\n"[..], false), ("new.txt", b"new\n", false)]);

    let repo = tempfile::tempdir().unwrap();
    git_ok(repo.path(), &["init", "-q", "--object-format=sha1", "."], b"");
    let first = commit(repo.path(), &one, None);
    let second = commit(repo.path(), &two, Some(&first));
    git_ok(repo.path(), &["update-ref", "HEAD", &second], b"");

    let server = TestServer::start();
    let files: Vec<(&str, Option<&[u8]>, bool)> = one.iter().map(|(p, b, x)| (*p, Some(*b), *x)).collect();
    assert_eq!(land(&server, 0, &files), 1);
    let changes = [("text.txt", Some(&b"hello\nagain\n"[..]), false), ("new.txt", Some(b"new\n"), false), ("deleted.txt", None, false)];
    assert_eq!(land(&server, 1, &changes), 2);

    let bin_sha1 = git_ok(repo.path(), &["rev-parse", "HEAD:bin.dat"], b"");
    let bin_sha256 = sha256_hex(&bin);
    let (bin_sha1_upper, bin_sha256_upper) = (bin_sha1.to_uppercase(), bin_sha256.to_uppercase());
    let (absent1, absent256) = ("ab".repeat(20), "ab".repeat(32));
    let pairs: Vec<(&str, &str)> = vec![
        ("HEAD:text.txt", "HEAD:text.txt"),
        ("HEAD:crlf.txt", "HEAD:crlf.txt"),
        ("HEAD:has-nul.txt", "HEAD:has-nul.txt"),
        ("HEAD:bin.dat", "HEAD:bin.dat"),
        ("HEAD:empty.txt", "HEAD:empty.txt"),
        ("HEAD:d\u{ed}r/\u{f1}ame with space.txt", "HEAD:d\u{ed}r/\u{f1}ame with space.txt"),
        ("HEAD:a/b/c/deep.txt", "HEAD:a/b/c/deep.txt"),
        ("HEAD:run.sh", "HEAD:run.sh"),
        ("HEAD:new.txt", "HEAD:new.txt"),
        ("HEAD:deleted.txt", "HEAD:deleted.txt"),
        ("HEAD~1:deleted.txt", "1:deleted.txt"),
        ("HEAD~1:text.txt", "1:text.txt"),
        ("HEAD~1:new.txt", "1:new.txt"),
        ("HEAD:text.txt", "2:text.txt"),
        ("HEAD~9:text.txt", "9:text.txt"),
        ("HEAD:nope.txt", "HEAD:nope.txt"),
        ("HEAD:a", "HEAD:a"),
        ("HEAD:a/b/", "HEAD:a/b/"),
        ("HEAD:", "HEAD:"),
        ("HEAD", "HEAD"),
        ("HEAD:Text.txt", "HEAD:Text.txt"),
        ("HEAD:text.txt/", "HEAD:text.txt/"),
        ("HEAD:a//b/c/deep.txt", "HEAD:a//b/c/deep.txt"),
        ("HEAD:./a/./b/c/deep.txt", "HEAD:./a/./b/c/deep.txt"),
        ("HEAD:crlf.txt\r", "HEAD:crlf.txt\r"),
        (&bin_sha1, &bin_sha256),
        (&bin_sha1_upper, &bin_sha256_upper),
        (&absent1, &absent256),
        ("", ""),
        ("nonsense", "nonsense"),
        (" HEAD:text.txt", " HEAD:text.txt"),
        ("HEAD:text.txt ", "HEAD:text.txt "),
        ("HEAD:empty.txt", "HEAD:empty.txt"),
        ("HEAD:./text.txt/", "HEAD:./text.txt/"),
        ("HEAD:text.txt\0zzz", "HEAD:text.txt\0zzz"),
        ("HEAD:nope\0zz", "HEAD:nope\0zz"),
        ("HEAD:text.txt\0a\0b", "HEAD:text.txt\0a\0b"),
        ("HEAD:nope\0a\0b", "HEAD:nope\0a\0b"),
    ];
    let git_names: Vec<&str> = pairs.iter().map(|p| p.0).collect();
    let nuc_names: Vec<&str> = pairs.iter().map(|p| p.1).collect();
    let (home, cwd) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let mut ids = HashMap::new();

    let git_batch = git(repo.path(), &["cat-file", "--batch"], &lines(&git_names));
    assert!(git_batch.status.success(), "{}", show(&git_batch.stderr));
    let (want, kinds) = expected(&git_batch.stdout, &pairs, false, true, &mut ids);
    // Pins the fixture: what git itself found for each name.
    let b = "blob";
    let m = "missing";
    #[rustfmt::skip]
    let git_kinds = [b, b, b, b, b, b, b, b, b, m, b, b, m, b, m, m, "tree", "tree", "tree", "commit", m, m, m, b, b, b, b, m, m, m, m, m, b, m, b, m, b, m];
    assert_eq!(kinds, git_kinds);
    let given = run(home.path(), cwd.path(), &server.addr, &["cat-file", "--batch"], &lines(&nuc_names));
    assert_eq!(show(&ok(&given)), show(&want));
    assert_eq!(given.stdout, want);

    for (git_args, nuc_args, contents) in [
        (vec!["cat-file", "--batch-check"], vec!["cat-file", "--batch-check"], false),
        (vec!["cat-file", "--batch", "--buffer"], vec!["cat-file", "--batch", "--buffer"], true),
        (vec!["cat-file", "--batch-check", "--buffer"], vec!["cat-file", "--batch-check", "--buffer"], false),
    ] {
        let git_out = git(repo.path(), &git_args, &lines(&git_names));
        assert!(git_out.status.success(), "{}", show(&git_out.stderr));
        let (want, _) = expected(&git_out.stdout, &pairs, false, contents, &mut ids);
        let given = run(home.path(), cwd.path(), &server.addr, &nuc_args, &lines(&nuc_names));
        assert_eq!(show(&ok(&given)), show(&want), "{nuc_args:?}");
        assert_eq!(given.stdout, want, "{nuc_args:?}");
    }

    // A last line with no newline keeps a CR, which git strips only together with the newline.
    for (tail, kind) in [("HEAD:crlf.txt\r", m), ("HEAD:crlf.txt", b)] {
        let pairs = [("HEAD:text.txt", "HEAD:text.txt"), (tail, tail)];
        let input = [lines(&[pairs[0].0]), tail.as_bytes().to_vec()].concat();
        for (args, contents) in [(["cat-file", "--batch"], true), (["cat-file", "--batch-check"], false)] {
            let git_out = git(repo.path(), &args, &input);
            assert!(git_out.status.success(), "{}", show(&git_out.stderr));
            let (want, kinds) = expected(&git_out.stdout, &pairs, true, contents, &mut ids);
            assert_eq!(kinds, [b, kind], "{tail:?}");
            let given = run(home.path(), cwd.path(), &server.addr, &args, &input);
            assert_eq!(show(&ok(&given)), show(&want), "{tail:?} {args:?}");
        }
    }

    // A ./ path climbing out of the root ends git with an error after what it printed.
    let pairs = [("HEAD:text.txt", "HEAD:text.txt"), ("HEAD:../x", "HEAD:../x"), ("HEAD:text.txt", "HEAD:text.txt")];
    let names: Vec<&str> = pairs.iter().map(|p| p.0).collect();
    let git_out = git(repo.path(), &["cat-file", "--batch"], &lines(&names));
    assert!(!git_out.status.success());
    let (want, _) = expected(&git_out.stdout, &pairs[..1], false, true, &mut ids);
    let given = run(home.path(), cwd.path(), &server.addr, &["cat-file", "--batch"], &lines(&names));
    assert!(!given.status.success(), "{}", show(&given.stdout));
    assert!(show(&given.stderr).contains("outside the repository"), "{}", show(&given.stderr));
    assert_eq!(show(&given.stdout), show(&want));
}

// ---- streaming ----

/// Collects a child's stdout on a thread so reads can wait with a deadline.
struct Pipe(mpsc::Receiver<Vec<u8>>, Vec<u8>);

impl Pipe {
    fn new(child: &mut Child) -> Pipe {
        let mut stdout = child.stdout.take().unwrap();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let mut buf = [0u8; 65536];
            while let Ok(n) = stdout.read(&mut buf) {
                if n == 0 || tx.send(buf[..n].to_vec()).is_err() {
                    return;
                }
            }
        });
        Pipe(rx, Vec::new())
    }

    /// The next `len` bytes, or what arrived before `wait` ran out.
    fn take(&mut self, len: usize, wait: Duration) -> Vec<u8> {
        let deadline = Instant::now() + wait;
        while self.1.len() < len {
            let left = deadline.saturating_duration_since(Instant::now());
            match self.0.recv_timeout(left) {
                Ok(chunk) => self.1.extend(chunk),
                Err(_) => break,
            }
        }
        let n = len.min(self.1.len());
        self.1.drain(..n).collect()
    }
}

#[test]
fn without_buffer_each_answer_comes_before_the_next_name() {
    let server = TestServer::start();
    let files: Vec<(String, Vec<u8>)> = (0..3).map(|i| (format!("f{i}.txt"), format!("file {i}\n").into_bytes())).collect();
    let refs: Vec<(&str, Option<&[u8]>, bool)> = files.iter().map(|(p, b)| (p.as_str(), Some(b.as_slice()), false)).collect();
    land(&server, 0, &refs);
    let (home, cwd) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());

    let mut child = command(home.path(), cwd.path(), &server.addr, &["cat-file", "--batch"]).spawn().unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut pipe = Pipe::new(&mut child);
    for (path, bytes) in &files {
        writeln!(stdin, "HEAD:{path}").unwrap();
        stdin.flush().unwrap();
        let want = blob(bytes);
        assert_eq!(show(&pipe.take(want.len(), Duration::from_secs(60))), show(&want), "the answer for {path} never came");
    }
    writeln!(stdin, "HEAD:none").unwrap();
    stdin.flush().unwrap();
    let want = missing("HEAD:none");
    assert_eq!(pipe.take(want.len(), Duration::from_secs(60)), want);
    drop(stdin);
    assert!(child.wait().unwrap().success());

    let mut child = command(home.path(), cwd.path(), &server.addr, &["cat-file", "--batch", "--buffer"]).spawn().unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut pipe = Pipe::new(&mut child);
    writeln!(stdin, "HEAD:f0.txt").unwrap();
    stdin.flush().unwrap();
    assert_eq!(pipe.take(1, Duration::from_secs(3)), b"", "--buffer flushed before the input ended");
    drop(stdin);
    let want = blob(&files[0].1);
    assert_eq!(show(&pipe.take(want.len() + 1, Duration::from_secs(60))), show(&want));
    assert!(child.wait().unwrap().success());
}

// ---- the cache ----

#[test]
fn misses_are_fetched_into_the_cache_and_hits_need_no_server() {
    let mut server = Some(TestServer::start());
    let files: Vec<(String, Vec<u8>)> = (0..64).map(|i| (format!("d{}/f{i}.txt", i % 7), format!("contents {i}\n").repeat(i % 5 + 1).into_bytes())).collect();
    let refs: Vec<(&str, Option<&[u8]>, bool)> = files.iter().map(|(p, b)| (p.as_str(), Some(b.as_slice()), false)).collect();
    land(server.as_ref().unwrap(), 0, &refs);
    let addr = server.as_ref().unwrap().addr.clone();
    let (home, cwd) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let names: Vec<String> = files.iter().map(|(p, _)| format!("1:{p}")).collect();
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    let want: Vec<u8> = files.iter().flat_map(|(_, b)| blob(b)).collect();

    assert!(objects(home.path()).is_empty());
    let cold = run(home.path(), cwd.path(), &addr, &["cat-file", "--batch"], &lines(&names));
    assert_eq!(ok(&cold), want);
    let distinct: BTreeSet<String> = files.iter().map(|(_, b)| sha256_hex(b)).collect();
    let cached: BTreeSet<String> = objects(home.path()).iter().map(|p| p.file_name().unwrap().to_string_lossy().into_owned()).collect();
    assert_eq!(cached, distinct);

    drop(server.take());
    let warm = run(home.path(), cwd.path(), &addr, &["cat-file", "--batch"], &lines(&names));
    assert_eq!(ok(&warm), want, "a line's tree and blobs in the cache need no server");
    let sha = sha256_hex(&files[3].1);
    let warm = run(home.path(), cwd.path(), &addr, &["cat-file", "--batch-check"], &lines(&[&sha]));
    assert_eq!(ok(&warm), check(&files[3].1));
}

/// The most memory the child has committed at once.
#[cfg(windows)]
fn peak_committed(child: &Child) -> usize {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
    let mut counters: PROCESS_MEMORY_COUNTERS = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
    assert_ne!(unsafe { GetProcessMemoryInfo(child.as_raw_handle(), &mut counters, size) }, 0);
    counters.PeakPagefileUsage
}

#[cfg(windows)]
#[test]
fn bare_shas_are_held_within_the_byte_budget() {
    let server = TestServer::start();
    // Just under 8 MiB, so a decoded copy's allocation is no larger than its length.
    let bytes: Vec<u8> = b"budget ".iter().cycle().take((8 << 20) - 4096).copied().collect();
    land(&server, 0, &[("big.bin", Some(&bytes), false)]);
    let (home, cwd) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let sha = sha256_hex(&bytes);
    let copies = 40;
    let mut child = command(home.path(), cwd.path(), &server.addr, &["cat-file", "--batch"]).spawn().unwrap();
    child.stdin.take().unwrap().write_all(&lines(&vec![sha.as_str(); copies])).unwrap();

    // Nothing reads stdout yet, so every copy fetched past the one being written is held.
    let limit = 160 << 20;
    let deadline = Instant::now() + Duration::from_secs(4);
    let mut peak = 0;
    while Instant::now() < deadline && peak <= limit {
        std::thread::sleep(Duration::from_millis(100));
        peak = peak_committed(&child);
    }
    assert!(peak <= limit, "{} MiB committed for {copies} copies of {} MiB", peak >> 20, bytes.len() >> 20);
    assert_eq!(objects(home.path()).len(), 1, "the copies were never fetched");

    let mut stdout = child.stdout.take().unwrap();
    let one = blob(&bytes);
    let mut got = vec![0; one.len()];
    for i in 0..copies {
        stdout.read_exact(&mut got).unwrap();
        assert!(got == one, "copy {i}");
    }
    assert_eq!(stdout.read(&mut [0u8; 1]).unwrap(), 0);
    assert!(child.wait().unwrap().success());
}

/// Cold, distinct and incompressible, so every probe's stored frame is as large as its blob and
/// 16 workers measure them at once while the budget is already full of fetched copies.
#[cfg(windows)]
#[test]
fn cold_bare_shas_hold_no_stored_frames() {
    let server = TestServer::start();
    let mut state = 0x9e37_79b9_7f4a_7c15_u64;
    let mut noise = |len: usize| -> Vec<u8> {
        (0..len / 8)
            .flat_map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                state.to_le_bytes()
            })
            .collect()
    };
    let blobs: Vec<Vec<u8>> = (0..24).map(|_| noise((8 << 20) - 4096)).collect();
    let files: Vec<(String, &[u8])> = blobs.iter().enumerate().map(|(i, b)| (format!("n{i}.bin"), b.as_slice())).collect();
    land(&server, 0, &files.iter().map(|(p, b)| (p.as_str(), Some(*b), false)).collect::<Vec<_>>());
    let shas: Vec<String> = blobs.iter().map(|b| sha256_hex(b)).collect();
    let names = lines(&shas.iter().map(String::as_str).collect::<Vec<_>>());

    // --batch-check holds no budget, so what it commits is the probes' alone.
    let (home, cwd) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let mut child = command(home.path(), cwd.path(), &server.addr, &["cat-file", "--batch-check"]).spawn().unwrap();
    child.stdin.take().unwrap().write_all(&names).unwrap();
    let mut checked = Vec::new();
    child.stdout.take().unwrap().read_to_end(&mut checked).unwrap();
    assert!(child.wait().unwrap().success());
    let want: Vec<u8> = blobs.iter().flat_map(|b| check(b)).collect();
    assert_eq!(show(&checked), show(&want));
    let probes = peak_committed(&child);
    assert!(probes <= 64 << 20, "{} MiB committed by --batch-check probes of {} cold blobs", probes >> 20, blobs.len());

    let (home, cwd) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let mut child = command(home.path(), cwd.path(), &server.addr, &["cat-file", "--batch"]).spawn().unwrap();
    child.stdin.take().unwrap().write_all(&names).unwrap();

    let limit = 160 << 20;
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut peak = 0;
    while Instant::now() < deadline && peak <= limit && objects(home.path()).len() < blobs.len() {
        std::thread::sleep(Duration::from_millis(100));
        peak = peak_committed(&child);
    }
    peak = peak.max(peak_committed(&child));
    assert!(peak <= limit, "{} MiB committed for {} cold blobs of {} MiB", peak >> 20, blobs.len(), blobs[0].len() >> 20);
    assert_eq!(objects(home.path()).len(), blobs.len(), "the probes never finished");

    let mut stdout = child.stdout.take().unwrap();
    for (i, b) in blobs.iter().enumerate() {
        let one = blob(b);
        let mut got = vec![0; one.len()];
        stdout.read_exact(&mut got).unwrap();
        assert!(got == one, "blob {i}");
    }
    assert_eq!(stdout.read(&mut [0u8; 1]).unwrap(), 0);
    assert!(child.wait().unwrap().success());
}

#[test]
fn a_server_dying_mid_stream_is_an_error_not_a_short_answer() {
    let mut server = Some(TestServer::start());
    land(server.as_ref().unwrap(), 0, &[("a.txt", Some(b"a\n"), false), ("b.txt", Some(b"b\n"), false)]);
    let addr = server.as_ref().unwrap().addr.clone();
    let (home, cwd) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let mut child = command(home.path(), cwd.path(), &addr, &["cat-file", "--batch"]).spawn().unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut pipe = Pipe::new(&mut child);
    writeln!(stdin, "HEAD:a.txt").unwrap();
    stdin.flush().unwrap();
    let want = blob(b"a\n");
    assert_eq!(pipe.take(want.len(), Duration::from_secs(60)), want);

    drop(server.take());
    writeln!(stdin, "HEAD:b.txt").unwrap();
    writeln!(stdin, "HEAD:a.txt").unwrap();
    drop(stdin);
    let mut stderr = String::new();
    child.stderr.take().unwrap().read_to_string(&mut stderr).unwrap();
    let status = child.wait().unwrap();
    assert!(!status.success(), "exit {status:?}");
    assert_eq!(show(&pipe.take(1 << 20, Duration::from_secs(5))), "", "printed after the failed fetch");
    assert!(stderr.contains(&sha256_hex(b"b\n")), "{stderr}");
}

// ---- views ----

/// Every file, nested in folders, and the names to ask for them.
fn tree_files() -> Vec<(String, Vec<u8>)> {
    let mut files: Vec<(String, Vec<u8>)> = (0..40)
        .map(|i| (format!("top{}/mid{}/f{i}.txt", i % 4, i % 3), format!("line {i}\r\nmore\n").into_bytes()))
        .collect();
    files.push(("root.bin".into(), (0..=255u8).collect()));
    files.push(("empty".into(), Vec::new()));
    files
}

fn land_tree(f: &Fixture, files: &[(String, Vec<u8>)]) -> i64 {
    let refs: Vec<(&str, Option<&[u8]>, bool)> = files.iter().map(|(p, b)| (p.as_str(), Some(b.as_slice()), false)).collect();
    land(&f.server, 0, &refs)
}

fn batch_in(f: &Fixture, cwd: &Path, args: &[&str], names: &[&str]) -> Vec<u8> {
    let mut all = vec!["cat-file"];
    all.extend(args);
    ok(&run(f.home.path(), cwd, &f.server.addr, &all, &lines(names)))
}

fn every_name(files: &[(String, Vec<u8>)]) -> (Vec<String>, Vec<u8>) {
    let names = files.iter().map(|(p, _)| format!("HEAD:{p}")).collect();
    (names, files.iter().flat_map(|(_, b)| blob(b)).collect())
}

/// Each tracked path and every folder above it.
fn paths_and_folders(files: &[(String, Vec<u8>)]) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for (path, _) in files {
        let mut at = path.as_str();
        out.insert(at.to_string());
        while let Some((parent, _)) = at.rsplit_once('/') {
            out.insert(parent.to_string());
            at = parent;
        }
    }
    out
}

/// What the view has recorded ProjFS placing.
fn placed(f: &Fixture) -> Vec<String> {
    let db = rusqlite::Connection::open(f.home.path().join("views/views.sqlite")).unwrap();
    let mut stmt = db.prepare("SELECT path FROM placed ORDER BY path").unwrap();
    stmt.query_map([], |r| r.get(0)).unwrap().map(|r| r.unwrap()).collect()
}

#[cfg(windows)]
#[test]
fn projfs_batch_over_every_file_places_nothing_in_the_view() {
    let f = Fixture::new(Kind::Platform);
    let files = tree_files();
    land_tree(&f, &files);
    let root = f.view("v", None);
    let (names, want) = every_name(&files);
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    assert_eq!(show(&batch_in(&f, &root, &["--batch"], &names)), show(&want));
    let checked: Vec<u8> = files.iter().flat_map(|(_, b)| check(b)).collect();
    assert_eq!(batch_in(&f, &root, &["--batch-check", "--buffer"], &names), checked);
    for path in paths_and_folders(&files) {
        assert_eq!(nuc::view::projfs::on_disk(&root, &path).unwrap(), None, "{path} is on disk");
    }
    assert_eq!(placed(&f), Vec::<String>::new());
}

#[test]
fn plain_batch_over_every_file_opens_no_file_in_the_view() {
    let f = Fixture::new(Kind::Plain);
    let files = tree_files();
    land_tree(&f, &files);
    let root = f.view("v", None);
    let (names, want) = every_name(&files);
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    // Held so that no other open of them can succeed.
    let _held: Vec<_> = files.iter().map(|(p, _)| hold(&root.join(p))).collect();
    assert_eq!(show(&batch_in(&f, &root, &["--batch"], &names)), show(&want));
    let sub = root.join("top1");
    assert_eq!(batch_in(&f, &sub, &["--batch"], &["HEAD:./mid1/f1.txt", "HEAD:../root.bin", "HEAD:top1/mid1/f1.txt"]), [
        blob(&files[1].1),
        blob(&files[40].1),
        blob(&files[1].1),
    ]
    .concat());
}

#[cfg(windows)]
fn hold(path: &Path) -> std::fs::File {
    use std::os::windows::fs::OpenOptionsExt;
    std::fs::File::options().read(true).share_mode(0).open(path).unwrap()
}

#[cfg(unix)]
fn hold(path: &Path) -> std::fs::File {
    use std::os::unix::fs::PermissionsExt;
    let file = std::fs::File::open(path).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0)).unwrap();
    file
}

/// HEAD is the view's base: its committed state, not what the view holds now.
fn head_is_the_base_not_the_edits(kind: Kind) {
    let f = Fixture::new(kind);
    land(&f.server, 0, &[
        ("edited.txt", Some(b"base\n"), false),
        ("deleted.txt", Some(b"gone here\n"), false),
        ("upstream.txt", Some(b"one\n"), false),
    ]);
    let root = f.view("v", None);
    std::fs::write(root.join("edited.txt"), b"edited here\n").unwrap();
    std::fs::remove_file(root.join("deleted.txt")).unwrap();
    std::fs::write(root.join("added.txt"), b"added here\n").unwrap();
    land(&f.server, 1, &[("upstream.txt", Some(b"two\n"), false)]);
    let names = ["HEAD:edited.txt", "HEAD:deleted.txt", "HEAD:added.txt", "HEAD:upstream.txt", "2:upstream.txt", "1:edited.txt"];
    let want = [blob(b"base\n"), blob(b"gone here\n"), missing("HEAD:added.txt"), blob(b"one\n"), blob(b"two\n"), blob(b"base\n")].concat();
    assert_eq!(show(&batch_in(&f, &root, &["--batch"], &names)), show(&want));
    assert_eq!(std::fs::read(root.join("edited.txt")).unwrap(), b"edited here\n");
    let out = batch_in(&f, f.work.path(), &["--batch"], &["HEAD:upstream.txt"]);
    assert_eq!(out, blob(b"two\n"), "outside a view, HEAD is the latest line");
}

#[test]
fn plain_head_is_the_base_not_the_edits() {
    head_is_the_base_not_the_edits(Kind::Plain)
}

#[cfg(windows)]
#[test]
fn projfs_head_is_the_base_not_the_edits() {
    head_is_the_base_not_the_edits(Kind::Platform)
}
