use nucleus_bridge::{Bridge, Hook, Options, Report, Step, Stop, IMPORT_PREFIX};
use nucleus_server::client::Client;
use nucleus_server::store::{sha256_hex, FileChange, LandRequest, Store};
use std::cell::Cell;
use std::collections::{BTreeMap, HashMap};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

const BIN: &str = env!("CARGO_BIN_EXE_nucleus-bridge");

// ---- the server, in this process ----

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
        let app = nucleus_server::http::router(store);
        let (addr_tx, addr_rx) = std::sync::mpsc::channel();
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let thread = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
            runtime.block_on(async move {
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                addr_tx.send(listener.local_addr().unwrap().to_string()).unwrap();
                axum::serve(listener, app)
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

// ---- a bare repository standing in for GitHub ----

static CLOCK: AtomicU64 = AtomicU64::new(1_700_000_000);

enum Entry<'a> {
    Put(&'a str, &'a str),
    Exec(&'a str, &'a str),
    Link(&'a str, &'a str),
    /// A submodule link at the path to the given commit id.
    Sub(&'a str, &'a str),
    Remove(&'a str),
}
use Entry::{Exec, Link, Put, Remove, Sub};

struct Repo {
    path: PathBuf,
}

impl Repo {
    fn raw(&self, args: &[&str], input: Option<&[u8]>, index: Option<&Path>) -> Vec<u8> {
        let when = format!("{} +0000", CLOCK.fetch_add(1, Ordering::Relaxed));
        let mut command = Command::new("git");
        command
            .arg("--git-dir")
            .arg(&self.path)
            .args(args)
            .env("GIT_AUTHOR_NAME", "Dev")
            .env("GIT_AUTHOR_EMAIL", "dev@example.com")
            .env("GIT_AUTHOR_DATE", &when)
            .env("GIT_COMMITTER_NAME", "Dev")
            .env("GIT_COMMITTER_EMAIL", "dev@example.com")
            .env("GIT_COMMITTER_DATE", &when)
            .stdin(if input.is_some() { Stdio::piped() } else { Stdio::null() })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(index) = index {
            command.env("GIT_INDEX_FILE", index);
        }
        let mut child = command.spawn().unwrap();
        if let Some(input) = input {
            child.stdin.take().unwrap().write_all(input).unwrap();
        }
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        out.stdout
    }

    fn git(&self, args: &[&str]) -> String {
        String::from_utf8(self.raw(args, None, None)).unwrap().trim().to_string()
    }

    /// A commit holding its first parent's tree with `entries` applied.
    fn commit(&self, parents: &[&str], message: &str, entries: &[Entry]) -> String {
        let index = self.path.join(format!("test-index-{}", CLOCK.fetch_add(1, Ordering::Relaxed)));
        let run = |args: &[&str], input: Option<&[u8]>| String::from_utf8(self.raw(args, input, Some(&index))).unwrap().trim().to_string();
        match parents.first() {
            Some(first) => run(&["read-tree", first], None),
            None => run(&["read-tree", "--empty"], None),
        };
        for entry in entries {
            match entry {
                Put(path, content) | Exec(path, content) | Link(path, content) => {
                    let mode = match entry {
                        Exec(..) => "100755",
                        Link(..) => "120000",
                        _ => "100644",
                    };
                    let blob = run(&["hash-object", "-w", "--stdin"], Some(content.as_bytes()));
                    run(&["update-index", "--add", "--cacheinfo", &format!("{mode},{blob},{path}")], None);
                }
                Sub(path, target) => {
                    run(&["update-index", "--add", "--cacheinfo", &format!("160000,{target},{path}")], None);
                }
                Remove(path) => {
                    let line = format!("0 {}\t{path}\n", "0".repeat(40));
                    run(&["update-index", "--index-info"], Some(line.as_bytes()));
                }
            }
        }
        let tree = run(&["write-tree"], None);
        let _ = std::fs::remove_file(&index);
        let mut args = vec!["commit-tree".to_string(), tree];
        for parent in parents {
            args.push("-p".into());
            args.push(parent.to_string());
        }
        args.push("-m".into());
        args.push(message.into());
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        self.git(&args)
    }

    /// A commit that becomes main's tip.
    fn push(&self, parents: &[&str], message: &str, entries: &[Entry]) -> String {
        let commit = self.commit(parents, message, entries);
        self.set_main(&commit);
        commit
    }

    fn set_main(&self, commit: &str) {
        self.git(&["update-ref", "refs/heads/main", commit]);
    }

    /// Path to (sha256 of the contents, executable).
    fn files(&self, commit: &str) -> BTreeMap<String, (String, bool)> {
        let listing = self.raw(&["ls-tree", "-r", "-z", "--full-tree", commit], None, None);
        let mut files = BTreeMap::new();
        for entry in listing.split(|b| *b == 0).filter(|e| !e.is_empty()) {
            let entry = String::from_utf8(entry.to_vec()).unwrap();
            let (head, path) = entry.split_once('\t').unwrap();
            let fields: Vec<&str> = head.split(' ').collect();
            let bytes = self.raw(&["cat-file", "blob", fields[2]], None, None);
            files.insert(path.to_string(), (sha256_hex(&bytes), fields[0] == "100755"));
        }
        files
    }
}

// ---- the whole setup ----

struct Env {
    server: TestServer,
    github: Repo,
    _github_dir: tempfile::TempDir,
    local: tempfile::TempDir,
}

impl Env {
    fn new() -> Self {
        let github_dir = tempfile::tempdir().unwrap();
        let github = Repo { path: github_dir.path().join("github.git") };
        let local = tempfile::tempdir().unwrap();
        for dir in [&github.path, &local.path().join("bridge.git")] {
            let out = Command::new("git").args(["init", "--quiet", "--bare"]).arg(dir).output().unwrap();
            assert!(out.status.success());
        }
        Self { server: TestServer::start(), github, _github_dir: github_dir, local }
    }

    fn git_dir(&self) -> PathBuf {
        self.local.path().join("bridge.git")
    }

    fn options(&self) -> Options {
        Options { git_dir: self.git_dir(), remote: self.github.path.to_str().unwrap().to_string(), branch: "main".into(), state: None, prefix: None, history: false }
    }

    fn client(&self) -> Client {
        Client::new(&self.server.addr)
    }

    fn bridge(&self) -> Bridge {
        Bridge::open(&self.options(), self.client()).unwrap()
    }

    fn once(&self) -> Report {
        self.bridge().once().unwrap()
    }

    fn stop(&self) -> Stop {
        stop_of(self.bridge().once().unwrap_err())
    }

    fn latest(&self) -> i64 {
        self.client().latest().unwrap()
    }

    /// A landing made on Nucleus directly: (path, contents or None to remove, executable).
    fn land(&self, files: &[(&str, Option<&[u8]>, bool)], request_id: Option<String>) -> i64 {
        let c = self.client();
        let files = files
            .iter()
            .map(|(path, bytes, exec)| match bytes {
                Some(bytes) => FileChange::put(*path, c.put_file(bytes).unwrap(), *exec),
                None => FileChange::remove(*path),
            })
            .collect();
        let req = LandRequest { built_on: self.latest(), author: "agent-7".into(), why: "native".into(), files, request_id, require_latest: false };
        c.land(&req).unwrap().unwrap().number
    }

    fn tree(&self, at: i64) -> BTreeMap<String, (String, bool)> {
        self.client().tree(at).unwrap().unwrap().into_iter().map(|e| (e.path, (e.sha256, e.executable))).collect()
    }

    fn request_id(&self, number: i64) -> Option<String> {
        self.client().line(number).unwrap().unwrap().request_id
    }

    /// The one state edit each stop's recovery makes.
    fn set_state(&self, commit: &str, number: i64) {
        let db = rusqlite::Connection::open(self.git_dir().join("nucleus-bridge.sqlite3")).unwrap();
        db.execute("INSERT OR REPLACE INTO imported(id, git_commit, number) VALUES (1, ?1, ?2)", rusqlite::params![commit, number]).unwrap();
    }

    /// Each landed line's commit, oldest first, from line `from` on, each checked exact.
    fn lines_from(&self, from: i64) -> Vec<String> {
        (from..=self.latest())
            .map(|n| {
                let commit = self.request_id(n).unwrap().strip_prefix(IMPORT_PREFIX).unwrap().to_string();
                assert_eq!(self.tree(n), self.github.files(&commit), "line {n}");
                commit
            })
            .collect()
    }
}

fn stop_of(error: anyhow::Error) -> Stop {
    match error.downcast::<Stop>() {
        Ok(stop) => stop,
        Err(other) => panic!("expected a stop, got {other:#}"),
    }
}

fn id(commit: &str) -> Option<String> {
    Some(format!("{IMPORT_PREFIX}{commit}"))
}

const SEED: &[Entry] = &[
    Put("README.md", "hello\n"),
    Exec("tools/run.sh", "#!/bin/sh\necho run\n"),
    Put("loop.ledger.md", "- seeded\n"),
];

fn seeded() -> (Env, String) {
    let env = Env::new();
    let seed = env.github.push(&[], "seed", SEED);
    assert_eq!(env.once().imported, vec![(seed.clone(), 1)]);
    (env, seed)
}

// ---- landing ----

#[test]
fn an_empty_log_takes_the_tips_tree_as_line_1() {
    let (env, seed) = seeded();
    assert_eq!(env.tree(1), env.github.files(&seed));
    assert_eq!(env.request_id(1), id(&seed));
    assert_eq!(env.bridge().imported().unwrap(), Some((seed.clone(), 1)));
    assert_eq!(env.once(), Report::default(), "nothing new, nothing landed");
}

#[test]
fn each_commit_on_the_first_parent_chain_lands_as_one_line_with_exactly_its_tree() {
    let (env, seed) = seeded();
    let a = env.github.push(&[&seed], "edit", &[Put("README.md", "hello again\n")]);
    let b = env.github.push(&[&a], "move things", &[Remove("loop.ledger.md"), Put("tools/run.sh", "plain now\n"), Put("docs/new.md", "new\n")]);
    let side = env.github.commit(&[&a], "on a branch", &[Put("side.txt", "side\n")]);
    let merge = env.github.push(&[&b, &side], "Merge branch", &[Put("side.txt", "side\n")]);
    let report = env.once();
    assert_eq!(report.imported, vec![(a.clone(), 2), (b.clone(), 3), (merge.clone(), 4)]);
    for (number, commit) in [(2, &a), (3, &b), (4, &merge)] {
        assert_eq!(env.tree(number), env.github.files(commit), "line {number}");
        assert_eq!(env.request_id(number), id(commit));
    }
    assert_eq!(env.latest(), 4, "the branch's own commit lands once, through the merge, not on its own");
}

#[test]
fn a_merge_whose_first_parent_is_the_last_import_lands_as_one_line() {
    let (env, seed) = seeded();
    let a = env.github.push(&[&seed], "edit", &[Put("README.md", "two\n")]);
    env.once();
    let side = env.github.commit(&[&seed], "on a branch", &[Put("side.txt", "side\n")]);
    let merge = env.github.push(&[&a, &side], "Merge branch", &[Put("side.txt", "side\n")]);
    assert_eq!(env.once().imported, vec![(merge.clone(), 3)]);
    assert_eq!(env.tree(3), env.github.files(&merge));
}

/// `git pull --no-rebase` over a pushed A: M = (B, A). B was never the branch's tip after A.
#[test]
fn a_pull_merge_with_the_last_import_as_its_second_parent_lands_only_the_merge() {
    let (env, seed) = seeded();
    let a = env.github.push(&[&seed], "pushed", &[Put("README.md", "two\n")]);
    env.once();
    let b = env.github.commit(&[&seed], "local", &[Put("local.txt", "l\n")]);
    let merge = env.github.push(&[&b, &a], "Merge branch 'main' of github", &[Put("README.md", "two\n")]);
    assert_eq!(env.once().imported, vec![(merge.clone(), 3)]);
    assert_eq!(env.tree(3), env.github.files(&merge));
    assert_eq!(env.bridge().imported().unwrap(), Some((merge, 3)));
}

#[test]
fn a_pull_merge_with_several_commits_on_its_first_parent_side_lands_only_what_follows_the_import() {
    let (env, seed) = seeded();
    let a = env.github.push(&[&seed], "pushed", &[Put("README.md", "two\n")]);
    env.once();
    let b1 = env.github.commit(&[&seed], "local 1", &[Put("local.txt", "1\n")]);
    let b2 = env.github.commit(&[&b1], "local 2", &[Put("local.txt", "2\n")]);
    let b3 = env.github.commit(&[&b2], "local 3", &[Remove("loop.ledger.md")]);
    let merge = env.github.push(&[&b3, &a], "Merge branch 'main' of github", &[Put("README.md", "two\n")]);
    let after = env.github.push(&[&merge], "after", &[Put("local.txt", "3\n")]);
    assert_eq!(env.once().imported, vec![(merge.clone(), 3), (after.clone(), 4)]);
    assert_eq!(env.tree(3), env.github.files(&merge));
    assert_eq!(env.tree(4), env.github.files(&after));
}

/// A last import A, then commits pushed together, one pass: which land, as which lines.
fn one_pass(shape: impl FnOnce(&Repo, &str, &str) -> Vec<String>) -> (Vec<String>, Vec<String>) {
    let (env, seed) = seeded();
    let a = env.github.push(&[&seed], "pushed", &[Put("README.md", "two\n")]);
    env.once();
    let expected = shape(&env.github, &seed, &a);
    env.once();
    (env.lines_from(3), expected)
}

#[test]
fn stacked_pull_merges_land_the_first_parent_commits_that_descend_from_the_import() {
    let (landed, expected) = one_pass(|g, seed, a| {
        let b = g.commit(&[seed], "B", &[Put("b.txt", "b\n")]);
        let m = g.commit(&[&b, a], "M = (B, A)", &[Put("README.md", "two\n")]);
        let c = g.commit(&[seed], "C", &[Put("c.txt", "c\n")]);
        let n = g.commit(&[&c, &m], "N = (C, M)", &[Put("README.md", "two\n"), Put("b.txt", "b\n")]);
        let d = g.push(&[&n], "D", &[Put("d.txt", "d\n")]);
        vec![n, d]
    });
    assert_eq!(landed, expected, "M is N's second parent, so it is not on the chain");
}

#[test]
fn a_tip_descending_through_a_nested_second_parent_lands() {
    let (landed, expected) = one_pass(|g, seed, a| {
        let h = g.commit(&[seed], "H", &[Put("h.txt", "h\n")]);
        let hm = g.commit(&[&h, a], "HM = (H, A)", &[Put("README.md", "two\n")]);
        let j = g.commit(&[seed], "J", &[Put("j.txt", "j\n")]);
        vec![g.push(&[&j, &hm], "T = (J, HM)", &[Put("README.md", "two\n"), Put("h.txt", "h\n")])]
    });
    assert_eq!(landed, expected);
}

#[test]
fn an_octopus_merge_with_the_import_among_its_parents_lands() {
    let (landed, expected) = one_pass(|g, seed, a| {
        let e = g.commit(&[seed], "E", &[Put("e.txt", "e\n")]);
        let f = g.commit(&[seed], "F", &[Put("f.txt", "f\n")]);
        vec![g.push(&[&e, &f, a], "O = (E, F, A)", &[Put("README.md", "two\n"), Put("f.txt", "f\n")])]
    });
    assert_eq!(landed, expected);
}

#[test]
fn a_criss_cross_lands_its_first_parent_chain() {
    let (landed, expected) = one_pass(|g, seed, a| {
        let gg = g.commit(&[seed], "G", &[Put("g.txt", "g\n")]);
        let p = g.commit(&[&gg, a], "P = (G, A)", &[Put("README.md", "two\n")]);
        // Its own file, or Q's tree is P's and it would alias even if walked.
        let q = g.commit(&[a, &gg], "Q = (A, G)", &[Put("g.txt", "g\n"), Put("q.txt", "from Q\n")]);
        let r = g.push(&[&p, &q], "R = (P, Q)", &[Put("q.txt", "q\n")]);
        vec![p, r]
    });
    assert_eq!(landed, expected);
}

#[test]
fn an_empty_commit_lands_nothing_and_stands_for_the_line_below() {
    let (env, seed) = seeded();
    let empty = env.github.push(&[&seed], "empty", &[]);
    let report = env.once();
    assert_eq!((report.imported, report.aliased), (vec![], vec![(empty.clone(), 1)]));
    assert_eq!(env.latest(), 1);
    let next = env.github.push(&[&empty], "after it", &[Put("README.md", "next\n")]);
    assert_eq!(env.once().imported, vec![(next.clone(), 2)]);
    assert_eq!(env.tree(2), env.github.files(&next));
}

/// Nucleus line 10 on the host: imported by the two-way bridge, with two ledger rows doubled.
/// Carried on from that bridge's own state, the next commit's line is exactly git's tree, even
/// when that commit is empty in git, so no corrective line is needed first.
#[test]
fn a_line_that_differs_from_its_commit_is_set_right_by_the_next_from_the_two_way_state() {
    let env = Env::new();
    let seed = env.github.push(&[], "seed", SEED);
    let raced = env.github.push(&[&seed], "ledger row", &[Put("loop.ledger.md", "- seeded\n- row\n")]);
    let whole: Vec<(String, Vec<u8>, bool)> = vec![
        ("README.md".into(), b"hello\n".to_vec(), false),
        ("tools/run.sh".into(), b"#!/bin/sh\necho run\n".to_vec(), true),
        ("loop.ledger.md".into(), b"- seeded\n".to_vec(), false),
    ];
    let files: Vec<(&str, Option<&[u8]>, bool)> = whole.iter().map(|(p, b, e)| (p.as_str(), Some(b.as_slice()), *e)).collect();
    env.land(&files, id(&seed));
    env.land(&[("loop.ledger.md", Some(b"- seeded\n- row\n- row\n"), false)], id(&raced));
    let db = rusqlite::Connection::open(env.git_dir().join("nucleus-bridge.sqlite3")).unwrap();
    db.execute_batch(&format!(
        "CREATE TABLE lines(number INTEGER PRIMARY KEY, git_commit TEXT NOT NULL UNIQUE);
         CREATE TABLE imports(git_commit TEXT PRIMARY KEY, number INTEGER NOT NULL UNIQUE, exact INTEGER NOT NULL);
         CREATE TABLE aliases(git_commit TEXT PRIMARY KEY, number INTEGER NOT NULL, exact INTEGER NOT NULL);
         CREATE TABLE settings(key TEXT PRIMARY KEY, value TEXT NOT NULL);
         INSERT INTO lines VALUES (1, '{seed}'), (2, '{}');
         INSERT INTO imports VALUES ('{seed}', 1, 1), ('{raced}', 2, 0);
         INSERT INTO settings VALUES ('branch', 'main');",
        "7".repeat(40)
    ))
    .unwrap();
    drop(db);
    assert_ne!(env.tree(2), env.github.files(&raced), "line 2 holds the doubled row");

    let empty = env.github.push(&[&raced], "empty", &[]);
    let next = env.github.push(&[&empty], "edit", &[Put("README.md", "hello again\n")]);
    let report = env.once();
    assert_eq!(report.aliased, vec![]);
    assert_eq!(report.imported, vec![(empty.clone(), 3), (next.clone(), 4)]);
    assert_eq!(env.tree(3), env.github.files(&empty), "line 3 is git's tree, the doubled row gone");
    assert_eq!(env.tree(4), env.github.files(&next));
    assert_eq!(env.bridge().imported().unwrap(), Some((next, 4)), "migrated once; reopening keeps the state");
}

#[test]
fn the_bridge_follows_the_branch_it_is_given_and_its_state_keeps_to_it() {
    let env = Env::new();
    let on_main = env.github.push(&[], "main's seed", &[Put("README.md", "main\n")]);
    let seed = env.github.commit(&[&on_main], "experimental's seed", &[Put("README.md", "experimental\n"), Put("exp.txt", "e\n")]);
    env.github.git(&["update-ref", "refs/heads/experimental", &seed]);
    let options = Options { branch: "experimental".into(), ..env.options() };
    let report = Bridge::open(&options, env.client()).unwrap().once().unwrap();
    assert_eq!(report.imported, vec![(seed.clone(), 1)]);
    assert_eq!(env.github.files(&seed), env.tree(1));

    env.github.push(&[&on_main], "only on main", &[Put("main-only.txt", "m\n")]);
    let next = env.github.commit(&[&seed], "on experimental", &[Put("exp.txt", "e2\n")]);
    env.github.git(&["update-ref", "refs/heads/experimental", &next]);
    let report = Bridge::open(&options, env.client()).unwrap().once().unwrap();
    assert_eq!(report.imported, vec![(next.clone(), 2)]);
    assert!(!env.tree(2).contains_key("main-only.txt"));

    let error = Bridge::open(&env.options(), env.client()).err().unwrap();
    assert!(error.to_string().contains("follows experimental, not main"), "{error:#}");
}

// ---- a kill anywhere ----

/// What the log and the state hold after the story, with each commit named by its label.
type Outcome = (Vec<(i64, String, bool)>, (String, i64));

/// Seeds, then lands an edit, an empty commit, a removal and a merge, killed at step `kill_at`
/// (counted across both passes) and restarted as systemd would restart it.
fn story(kill_at: Option<usize>) -> (Outcome, usize) {
    let env = Env::new();
    let mut labels = HashMap::new();
    let steps = Rc::new(Cell::new(0));
    let run = |env: &Env| {
        let steps = steps.clone();
        let hook: Hook = Box::new(move |step: &Step| {
            let n = steps.get();
            steps.set(n + 1);
            anyhow::ensure!(Some(n) != kill_at, "killed at {step:?}");
            Ok(())
        });
        let result = env.bridge().with_hook(hook).once();
        if let Err(killed) = result {
            assert!(killed.to_string().starts_with("killed at"), "{killed:#}");
            env.once();
        }
    };
    let seed = env.github.push(&[], "seed", SEED);
    labels.insert(seed.clone(), "seed");
    run(&env);
    let a = env.github.push(&[&seed], "edit", &[Put("README.md", "two\n")]);
    let empty = env.github.push(&[&a], "empty", &[]);
    let b = env.github.push(&[&empty], "remove", &[Remove("loop.ledger.md"), Exec("README.md", "three\n")]);
    let side = env.github.commit(&[&a], "side", &[Put("side.txt", "s\n")]);
    let merge = env.github.push(&[&b, &side], "merge", &[Put("side.txt", "s\n")]);
    for (commit, label) in [(a, "a"), (empty, "empty"), (b, "b"), (side, "side"), (merge, "merge")] {
        labels.insert(commit, label);
    }
    run(&env);
    assert_eq!(env.once(), Report::default(), "a finished story lands nothing more");
    let label = |commit: &str| labels.get(commit).map_or_else(|| format!("unknown {commit}"), |l| l.to_string());
    let lines = (1..=env.latest())
        .map(|n| {
            let from = env.request_id(n).unwrap().strip_prefix(IMPORT_PREFIX).unwrap().to_string();
            (n, label(&from), env.tree(n) == env.github.files(&from))
        })
        .collect();
    let (commit, number) = env.bridge().imported().unwrap().unwrap();
    ((lines, (label(&commit), number)), steps.get())
}

#[test]
fn a_kill_at_every_step_then_a_restart_lands_what_an_uninterrupted_run_lands() {
    let (whole, steps) = story(None);
    let expected = vec![(1, "seed".into(), true), (2, "a".into(), true), (3, "b".into(), true), (4, "merge".into(), true)];
    assert_eq!(whole, (expected, ("merge".into(), 4)));
    assert_eq!(steps, 15, "fetch, land, landed, recorded for the seed; then fetch and 3 lands and an empty commit");
    for kill_at in 0..steps {
        assert_eq!(story(Some(kill_at)).0, whole, "killed at step {kill_at}");
    }
}

// ---- stops ----

#[test]
fn a_second_writer_landing_while_the_bridge_lands_stops_it() {
    let (env, seed) = seeded();
    let a = env.github.push(&[&seed], "edit", &[Put("README.md", "two\n")]);
    let client = env.client();
    let hook: Hook = Box::new(move |step: &Step| {
        if matches!(step, Step::Landing { .. }) {
            let sha = client.put_file(b"native\n").unwrap();
            let req = LandRequest { built_on: 1, author: "agent-7".into(), why: "native".into(), files: vec![FileChange::put("n.txt", sha, false)], request_id: None, require_latest: false };
            client.land(&req).unwrap().unwrap();
        }
        Ok(())
    });
    let stop = stop_of(env.bridge().with_hook(hook).once().unwrap_err());
    assert_eq!(stop.commit, a);
    assert!(stop.reason.contains("line 2 landed after line 1, which this was built on: another writer"), "{}", stop.reason);
    assert_eq!(env.latest(), 2, "nothing of the bridge's landed");
    assert_eq!(env.bridge().imported().unwrap(), Some((seed, 1)));
}

#[test]
fn a_line_someone_else_landed_since_the_last_pass_stops_it() {
    let (env, seed) = seeded();
    env.land(&[("n.txt", Some(b"native\n"), false)], None);
    env.github.push(&[&seed], "edit", &[Put("README.md", "two\n")]);
    let stop = env.stop();
    assert_eq!(stop.commit, seed);
    assert!(stop.reason.contains("the log's newest line is 2, but the bridge last landed line 1: someone else wrote"), "{}", stop.reason);
    assert_eq!(env.latest(), 2);
    assert_eq!(env.stop().reason, stop.reason, "it stays stopped");
}

/// Not a stop (lead 2026-11-06): the next line is exact whatever the log held.
#[test]
fn a_log_replaced_with_as_many_lines_is_carried_on_exactly() {
    let (env, seed) = seeded();
    let other = Env::new();
    other.land(&[("n.txt", Some(b"native\n"), false)], None);
    let a = env.github.push(&[&seed], "edit", &[Put("README.md", "two\n")]);
    let report = Bridge::open(&env.options(), other.client()).unwrap().once().unwrap();
    assert_eq!(report.imported, vec![(a.clone(), 2)]);
    assert_eq!(other.tree(2), env.github.files(&a));
}

// ---- each stop recovers with one state edit ----

#[test]
fn history_rewritten_recovers_by_setting_the_state_on_the_new_history() {
    let (env, seed) = seeded();
    env.github.push(&[&seed], "leaks a file", &[Put("leaked.txt", "secret\n")]);
    env.once();
    let fixed = env.github.push(&[&seed], "force-pushed without it", &[Put("README.md", "two\n")]);
    env.stop();
    env.set_state(&seed, env.latest());
    assert_eq!(env.once().imported, vec![(fixed.clone(), 3)]);
    assert_eq!(env.tree(3), env.github.files(&fixed), "the leaked file is gone from the newest line");
}

#[test]
fn a_line_someone_else_landed_recovers_by_setting_the_state_to_the_latest_line() {
    let (env, seed) = seeded();
    env.land(&[("n.txt", Some(b"native\n"), false)], None);
    let a = env.github.push(&[&seed], "edit", &[Put("README.md", "two\n")]);
    let stop = env.stop();
    env.set_state(&stop.commit, env.latest());
    assert_eq!(env.once().imported, vec![(a.clone(), 3)]);
    assert_eq!(env.tree(3), env.github.files(&a), "the other writer's file is gone");
}

#[test]
fn history_rewritten_under_the_last_import_stops_it() {
    let (env, seed) = seeded();
    let a = env.github.push(&[&seed], "edit", &[Put("README.md", "two\n")]);
    env.once();
    env.github.push(&[&seed], "rewritten", &[Put("README.md", "other\n")]);
    let stop = env.stop();
    assert_eq!(stop.commit, a);
    assert!(stop.reason.contains("is no longer an ancestor of main's tip"), "{}", stop.reason);
    assert_eq!(env.latest(), 2);
}

#[test]
fn a_landing_nucleus_refuses_stops_it() {
    let (env, seed) = seeded();
    let clash = env.github.push(&[&seed], "case clash", &[Put("readme.md", "lower\n")]);
    let stop = env.stop();
    assert_eq!(stop.commit, clash);
    assert!(stop.reason.starts_with("Nucleus refused it:") && stop.reason.contains("path_clash"), "{}", stop.reason);
    assert_eq!(env.latest(), 1);
}

#[test]
fn a_symlink_stops_it() {
    let (env, seed) = seeded();
    let link = env.github.push(&[&seed], "link", &[Link("latest", "README.md")]);
    let stop = env.stop();
    assert_eq!(stop.commit, link);
    assert!(stop.reason.contains("latest is a symlink"), "{}", stop.reason);
}

#[test]
fn a_submodule_link_is_skipped_and_the_rest_of_its_commit_lands() {
    let (env, seed) = seeded();
    let with = env.github.push(&[&seed], "farm", &[Sub("scratch/farm", &seed), Put("README.md", "two\n")]);
    let without = env.github.commit(&[&seed], "same", &[Put("README.md", "two\n")]);
    assert_eq!(env.once().imported, vec![(with.clone(), 2)]);
    assert_eq!(env.tree(2), env.github.files(&without));
    let gone = env.github.push(&[&with], "unfarm", &[Remove("scratch/farm")]);
    let report = env.once();
    assert_eq!((report.imported, report.aliased), (vec![], vec![(gone, 2)]));
    assert_eq!(env.latest(), 2);
}

#[test]
fn a_log_with_lines_the_bridge_did_not_seed_stops_it() {
    let env = Env::new();
    env.github.push(&[], "seed", SEED);
    env.land(&[("n.txt", Some(b"native\n"), false)], None);
    assert!(env.stop().reason.contains("line 1 of the log is not a bridge seed"));
    env.land(&[("m.txt", Some(b"native\n"), false)], None);
    assert!(env.stop().reason.contains("the log has 2 lines and this state has imported none"));
}

// ---- a folder of the log, and history ----

fn under(prefix: &str, files: BTreeMap<String, (String, bool)>) -> BTreeMap<String, (String, bool)> {
    files.into_iter().map(|(p, v)| (format!("{prefix}{p}"), v)).collect()
}

#[test]
fn with_history_an_empty_log_takes_every_first_parent_commit_as_its_own_line() {
    let env = Env::new();
    let a = env.github.push(&[], "first", SEED);
    let side = env.github.commit(&[&a], "side", &[Put("side.txt", "s\n")]);
    let b = env.github.push(&[&a, &side], "merge", &[Put("side.txt", "s\n")]);
    let c = env.github.push(&[&b], "third", &[Remove("loop.ledger.md")]);
    let options = Options { history: true, ..env.options() };
    let report = Bridge::open(&options, env.client()).unwrap().once().unwrap();
    assert_eq!(report.imported, vec![(a.clone(), 1), (b.clone(), 2), (c.clone(), 3)]);
    assert_eq!(env.lines_from(1), vec![a, b, c.clone()]);
    let d = env.github.push(&[&c], "fourth", &[Put("README.md", "later\n")]);
    assert_eq!(Bridge::open(&options, env.client()).unwrap().once().unwrap().imported, vec![(d, 4)], "a later pass lands only what is new");
}

#[test]
fn under_a_prefix_each_line_holds_the_commits_tree_in_that_folder() {
    let env = Env::new();
    let a = env.github.push(&[], "first", SEED);
    let b = env.github.push(&[&a], "second", &[Remove("README.md"), Exec("tools/new.sh", "#!/bin/sh\n")]);
    let options = Options { prefix: Some("/Dev/Tools/Example".into()), history: true, ..env.options() };
    let report = Bridge::open(&options, env.client()).unwrap().once().unwrap();
    assert_eq!(report.imported, vec![(a.clone(), 1), (b.clone(), 2)]);
    assert_eq!(env.tree(1), under("Dev/Tools/Example/", env.github.files(&a)));
    assert_eq!(env.tree(2), under("Dev/Tools/Example/", env.github.files(&b)));
    let c = env.github.push(&[&b], "third", &[Put("README.md", "back\n")]);
    Bridge::open(&options, env.client()).unwrap().once().unwrap();
    assert_eq!(env.tree(3), under("Dev/Tools/Example/", env.github.files(&c)));
}

#[test]
fn a_state_keeps_to_the_folder_it_was_made_for() {
    let env = Env::new();
    env.github.push(&[], "first", SEED);
    let options = Options { prefix: Some("Dev/Tools/Example/".into()), ..env.options() };
    Bridge::open(&options, env.client()).unwrap().once().unwrap();
    let other = Options { prefix: Some("Dev/Games/Other/".into()), ..env.options() };
    let refused = Bridge::open(&other, env.client()).err().expect("a state made for one folder refuses another");
    assert!(refused.to_string().contains("follows prefix"), "{refused:#}");
    assert!(Bridge::open(&env.options(), env.client()).is_err(), "nor the whole log");
}

// ---- the binary ----

#[test]
fn the_binary_names_the_commit_it_was_built_from() {
    let out = Command::new(BIN).arg("--version").output().unwrap();
    assert!(out.status.success());
    let rev = option_env!("NUCLEUS_REV").unwrap_or("unknown");
    assert_eq!(String::from_utf8(out.stdout).unwrap().trim_end(), format!("nucleus-bridge {rev}"));
}

#[test]
fn the_binary_runs_a_pass_and_exits_2_on_a_stop() {
    let env = Env::new();
    let seed = env.github.push(&[], "seed", SEED);
    let run = || {
        Command::new(BIN)
            .arg("once")
            .arg("--git-dir")
            .arg(env.git_dir())
            .args(["--remote", env.github.path.to_str().unwrap(), "--server", &env.server.addr])
            .output()
            .unwrap()
    };
    let out = run();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(String::from_utf8_lossy(&out.stdout).contains(&seed));
    let empty = env.github.push(&[&seed], "empty", &[]);
    let out = run();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let said = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(said.lines().any(|l| l.starts_with(&empty) && l.ends_with("line 1")), "{said}");
    env.land(&[("n.txt", Some(b"native\n"), false)], None);
    let out = run();
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains(&format!("stopped at {empty}")));
}
