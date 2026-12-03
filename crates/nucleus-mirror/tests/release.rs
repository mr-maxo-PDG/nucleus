mod common;

use common::{bare, git, git_raw, TestServer};
use nucleus_mirror::release::{self, Check, Problem, Refused, Released, Request, Target, BUILT};
use nucleus_mirror::Stop;
use nucleus_server::client::Client;
use nucleus_server::store::{FileChange, LandRequest};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::Command;

const BIN: &str = env!("CARGO_BIN_EXE_nucleus-mirror");
const PREFIX: &str = "Dev/Tools/Example/";
const AUTHOR: &str = "Pat Example // Example Works <pat@example.com>";
/// What the log's lines carry, none of which may reach a release.
const LINE_AUTHOR: &str = "Ada Inside <ada@inside.example>";
const LINE_WHY: &str = "private line message";

const CONFIG: &str = r#"stem = "Example"
author = "Pat Example // Example Works <pat@example.com>"
allow = ["src/", "README.md", "LICENSE"]

[[personal]]
text = "Zebulon"

[[personal]]
text = "HOST-9"
word = true

[[personal]]
text = "@corp.example"
except = ["pub@corp.example"]
"#;

const README: &str = "# Example\nINTERNAL\nprivate notes\nEND\npublic text\n";
const BLOB: &[u8] = &[0, 1, 2, 255, b'\n', b'I', b'N', b'T', b'E', b'R', b'N', b'A', b'L', b'\n'];

struct Env {
    server: TestServer,
    _dir: tempfile::TempDir,
    git_dir: PathBuf,
    remote: PathBuf,
}

impl Env {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let git_dir = bare(&dir.path().join("release.git"));
        let remote = bare(&dir.path().join("github.git"));
        Self { server: TestServer::start(), _dir: dir, git_dir, remote }
    }

    fn client(&self) -> Client {
        Client::new(&self.server.addr)
    }

    /// Paths under the prefix unless they start with `/`: (path, bytes, executable).
    fn land(&self, files: &[(&str, &[u8], bool)]) -> i64 {
        let c = self.client();
        let files = files
            .iter()
            .map(|(path, bytes, exec)| {
                let full = match path.strip_prefix('/') {
                    Some(outside) => outside.to_string(),
                    None => format!("{PREFIX}{path}"),
                };
                FileChange::put(full, c.put_file(bytes).unwrap(), *exec)
            })
            .collect();
        let req = LandRequest { built_on: c.latest().unwrap(), author: LINE_AUTHOR.into(), why: LINE_WHY.into(), files, request_id: None, require_latest: false };
        c.land(&req).unwrap().unwrap().number
    }

    /// The config, and a file of each kind the allow-list keeps or drops.
    fn base(&self) -> i64 {
        self.land(&[
            ("public-mirror.toml", CONFIG.as_bytes(), false),
            ("src/lib.rs", b"pub fn f() {}\n", false),
            ("src/run.sh", b"#!/bin/sh\n", true),
            ("src/logo.bin", BLOB, false),
            ("README.md", README.as_bytes(), false),
            ("PROGRESS.md", b"private log\n", false),
            ("notes/src/x.rs", b"private\n", false),
            ("/Dev/Tools/Other/README.md", b"another folder\n", false),
        ])
    }

    fn target(&self) -> Target {
        Target { git_dir: self.git_dir.clone(), remote: self.remote.to_str().unwrap().into(), branch: "main".into() }
    }

    fn request(&self, version: &str) -> Request {
        Request { prefix: PREFIX.into(), at: None, version: Some(version.into()), target: Some(self.target()) }
    }

    fn check(&self) -> Check {
        release::check(&self.request("0.0.1"), &self.client()).unwrap()
    }

    fn release(&self, version: &str, approve: bool) -> anyhow::Result<Released> {
        release::release(&self.request(version), approve, &self.client())
    }

    fn refused(&self, version: &str) -> Vec<Problem> {
        let error = self.release(version, true).unwrap_err();
        let shown = format!("{error:#}");
        match error.downcast::<Refused>() {
            Ok(refused) => {
                assert_eq!(self.tip(), None, "a refusal pushes nothing");
                refused.0
            }
            Err(other) => panic!("expected a refusal, got {other:#} ({shown})"),
        }
    }

    fn tip(&self) -> Option<String> {
        let out = Command::new("git").arg("--git-dir").arg(&self.remote).args(["rev-parse", "--verify", "--quiet", "refs/heads/main"]).output().unwrap();
        out.status.success().then(|| String::from_utf8(out.stdout).unwrap().trim().to_string())
    }

    /// Path to (bytes, executable).
    fn files(&self, commit: &str) -> BTreeMap<String, (Vec<u8>, bool)> {
        let listing = git_raw(&self.remote, &["ls-tree", "-r", "-z", "--full-tree", commit]);
        let mut files = BTreeMap::new();
        for entry in listing.split(|b| *b == 0).filter(|e| !e.is_empty()) {
            let entry = String::from_utf8(entry.to_vec()).unwrap();
            let (head, path) = entry.split_once('\t').unwrap();
            let fields: Vec<&str> = head.split(' ').collect();
            files.insert(path.to_string(), (git_raw(&self.remote, &["cat-file", "blob", fields[2]]), fields[0] == "100755"));
        }
        files
    }

    fn object(&self, commit: &str) -> String {
        String::from_utf8(git_raw(&self.remote, &["cat-file", "commit", commit])).unwrap()
    }

    fn seconds(&self, number: i64) -> i64 {
        self.client().line(number).unwrap().unwrap().landed_at_ms / 1000
    }
}

fn places(problems: &[Problem]) -> Vec<(String, usize)> {
    problems.iter().map(|p| (p.path.clone().unwrap_or_default(), p.line)).collect()
}

fn expected(pairs: &[(&str, &[u8], bool)]) -> BTreeMap<String, (Vec<u8>, bool)> {
    pairs.iter().map(|(p, b, e)| (p.to_string(), (b.to_vec(), *e))).collect()
}

// ---- a clean release ----

#[test]
fn a_release_is_one_commit_of_the_allowed_stripped_files_by_the_configured_author() {
    let env = Env::new();
    let line = env.base();
    let released = env.release("0.0.1", true).unwrap();
    assert_eq!(env.tip().as_ref(), Some(&released.commit));
    assert_eq!(released.title, "Example v0.0.1");
    assert_eq!(
        env.files(&released.commit),
        expected(&[
            ("README.md", b"# Example\npublic text\n", false),
            ("src/lib.rs", b"pub fn f() {}\n", false),
            ("src/logo.bin", BLOB, false),
            ("src/run.sh", b"#!/bin/sh\n", true),
        ]),
        "only allow-listed files, INTERNAL blocks gone, binaries untouched, the config never"
    );
    let tree = git(&env.remote, &["rev-parse", &format!("{}^{{tree}}", released.commit)]);
    let s = env.seconds(line);
    assert_eq!(env.object(&released.commit), format!("tree {tree}\nauthor {AUTHOR} {s} +0000\ncommitter {AUTHOR} {s} +0000\n\nExample v0.0.1\n"));

    let next = env.land(&[("src/lib.rs", b"pub fn g() {}\n", false)]);
    let second = env.release("0.0.2", false).unwrap();
    let object = env.object(&second.commit);
    assert!(object.contains(&format!("\nparent {}\n", released.commit)), "{object}");
    assert!(object.ends_with(&format!("{} +0000\n\nExample v0.0.2\n", env.seconds(next))), "{object}");
    assert!(!object.contains(LINE_WHY) && !object.contains("inside.example") && !object.contains(&format!(" {next}\n")));
    assert_eq!(env.files(&second.commit)["src/lib.rs"].0, b"pub fn g() {}\n");
    git(&env.remote, &["fsck", "--strict", "--no-progress"]);
}

#[test]
fn a_first_push_waits_for_the_owner_and_the_approved_rerun_pushes_the_same_commit() {
    let env = Env::new();
    env.base();
    let stop = match env.release("0.0.1", false).unwrap_err().downcast::<Stop>() {
        Ok(stop) => stop,
        Err(other) => panic!("expected a stop, got {other:#}"),
    };
    assert!(stop.reason.contains("--approve-first-push"), "{}", stop.reason);
    assert_eq!(env.tip(), None);
    assert_eq!(git(&env.git_dir, &["rev-parse", BUILT]), stop.commit, "built and kept locally");
    let released = env.release("0.0.1", true).unwrap();
    assert_eq!(released.commit, stop.commit);
    assert_eq!(env.tip(), Some(stop.commit));
}

#[test]
fn a_version_already_on_the_branch_or_not_a_version_is_refused() {
    let env = Env::new();
    env.base();
    let first = env.release("0.0.1", true).unwrap();
    env.land(&[("src/lib.rs", b"pub fn g() {}\n", false)]);
    let error = env.release("0.0.1", true).unwrap_err();
    let refused = error.downcast::<Refused>().unwrap();
    assert_eq!(refused.0.len(), 1);
    assert!(refused.0[0].what.contains("Example v0.0.1 is already released on main"), "{}", refused.0[0]);
    let bad = env.release("v1", true).unwrap_err().downcast::<Refused>().unwrap();
    assert!(bad.0[0].what.contains("is not a version"), "{}", bad.0[0]);
    assert_eq!(env.tip(), Some(first.commit));
}

// ---- each check refuses ----

#[test]
fn an_unclosed_internal_or_a_stray_end_stops_it_at_its_file_and_line() {
    let env = Env::new();
    env.base();
    env.land(&[("README.md", b"a\nINTERNAL\nb\n", false), ("src/lib.rs", b"x\n  END\n", false)]);
    let problems = env.refused("0.0.1");
    assert_eq!(places(&problems), vec![("README.md".into(), 2), ("src/lib.rs".into(), 2)]);
    assert!(problems[0].what.contains("INTERNAL with no END") && problems[1].what.contains("END with no INTERNAL"), "{problems:?}");
}

#[test]
fn each_credential_format_is_refused_without_printing_it() {
    let samples = [
        ("GitHub token", format!("{}{}", "gh", "p_") + &"a1B2".repeat(9)),
        ("GitHub token", format!("{}{}", "github", "_pat_") + &"a1_B".repeat(6)),
        ("AWS access key id", format!("{}{}", "AK", "IA") + &"Q7".repeat(8)),
        ("Anthropic key", format!("{}{}", "sk-", "ant-") + &"a1b2".repeat(6)),
        ("OpenAI-style key", format!("{}{}", "sk-", "proj") + &"a1B2".repeat(6)),
        ("Slack token", format!("{}{}", "xo", "xb-") + "1234567890-abc"),
        ("Google API key", format!("{}{}", "AI", "za") + &"x".repeat(33) + "_1"),
        ("private key block", format!("{}{}", "-----BEGIN", " OPENSSH PRIVATE KEY-----")),
    ];
    for (kind, secret) in samples {
        let env = Env::new();
        env.base();
        let text = format!("one\ntwo\nkey = \"{secret}\"\n");
        let mut blob = BLOB.to_vec();
        blob.extend_from_slice(secret.as_bytes());
        env.land(&[("src/keys.txt", text.as_bytes(), false), ("src/keys.bin", &blob, false)]);
        let problems = env.refused("0.0.1");
        assert_eq!(places(&problems), vec![("src/keys.bin".into(), 3), ("src/keys.txt".into(), 3)], "{kind}");
        assert!(problems.iter().all(|p| p.what.starts_with(kind)), "{kind}: {problems:?}");
        let shown = Refused(problems).to_string();
        let tail = &secret[secret.len() - 12..];
        assert!(!shown.contains(tail), "{kind}: the report shows the secret: {shown}");
    }
}

#[test]
fn a_secret_in_an_internal_block_or_a_dropped_file_does_not_refuse() {
    let env = Env::new();
    env.base();
    let secret = format!("{}{}", "gh", "p_") + &"a1B2".repeat(9);
    let hidden = format!("a\nINTERNAL\n{secret}\nEND\n");
    env.land(&[("README.md", hidden.as_bytes(), false), ("PROGRESS.md", secret.as_bytes(), false)]);
    assert_eq!(env.check().problems, vec![]);
}

#[test]
fn each_personal_rule_refuses_where_it_matches() {
    let env = Env::new();
    env.base();
    let text = "by zebulon\nhost-90 and xhost-9 are fine\non (host-9)\npub@corp.example is public.\nme@corp.example\nxpub@corp.example\n";
    env.land(&[("src/people.md", text.as_bytes(), false)]);
    let problems = env.refused("0.0.1");
    assert_eq!(places(&problems), vec![("src/people.md".into(), 1), ("src/people.md".into(), 3), ("src/people.md".into(), 5), ("src/people.md".into(), 6)]);
    assert!(problems[0].what.contains("\"Zebulon\""), "{}", problems[0]);
    assert!(problems[1].what.contains("\"HOST-9\" (whole word)"), "{}", problems[1]);
    assert!(problems[2].what.contains("\"@corp.example\""), "{}", problems[2]);
}

#[test]
fn a_folder_without_the_config_releases_nothing() {
    let env = Env::new();
    env.land(&[("src/lib.rs", b"pub fn f() {}\n", false)]);
    let error = env.release("0.0.1", true).unwrap_err();
    assert!(format!("{error:#}").contains("public-mirror.toml does not exist"), "{error:#}");
    assert_eq!(env.tip(), None);
}

// ---- the binary ----

fn run(env: &Env, args: &[&str]) -> std::process::Output {
    Command::new(BIN).args(args).args(["--server", &env.server.addr, "--prefix", PREFIX]).output().unwrap()
}

fn with_target<'a>(env: &'a Env, args: &[&'a str]) -> Vec<String> {
    let mut all: Vec<String> = args.iter().map(|a| a.to_string()).collect();
    all.extend(["--git-dir".into(), env.git_dir.to_str().unwrap().into(), "--remote".into(), env.remote.to_str().unwrap().into()]);
    all
}

#[test]
fn check_lists_exactly_what_would_go_out_and_pushes_nothing() {
    let env = Env::new();
    env.base();
    let args = with_target(&env, &["check", "--version", "0.0.1"]);
    let out = run(&env, &args.iter().map(String::as_str).collect::<Vec<_>>());
    let said = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(0), "{said}{}", String::from_utf8_lossy(&out.stderr));
    let listed: Vec<&str> = said.lines().filter_map(|l| l.strip_prefix("  ")).collect();
    assert_eq!(listed, vec!["README.md", "src/lib.rs", "src/logo.bin", "src/run.sh (executable)"]);
    assert!(said.contains(&format!("author: {AUTHOR}")) && said.contains("title: Example v0.0.1") && said.contains("does not exist yet"), "{said}");
    assert_eq!(env.tip(), None);

    env.land(&[("src/people.md", b"zebulon\n", false)]);
    let out = run(&env, &["check"]);
    let said = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(1), "{said}");
    assert!(said.contains("src/people.md:1: personal detail"), "{said}");
}

#[test]
fn release_exits_2_until_the_first_push_is_approved() {
    let env = Env::new();
    env.base();
    let args = with_target(&env, &["release", "--version", "0.0.1"]);
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let out = run(&env, &args);
    assert_eq!(out.status.code(), Some(2), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(env.tip(), None);
    let out = run(&env, &[args.as_slice(), &["--approve-first-push"]].concat());
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let tip = env.tip().unwrap();
    assert!(String::from_utf8_lossy(&out.stdout).contains(&tip));
}

