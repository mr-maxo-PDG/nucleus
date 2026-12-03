mod common;

use common::{bare, git, git_raw, TestServer};
use nucleus_mirror::{Hook, Mirror, Options, Report, Step, Stop};
use nucleus_server::client::Client;
use nucleus_server::store::{FileChange, LandRequest};
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::rc::Rc;
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_nucleus-mirror");
const PREFIX: &str = "Dev/Tools/Example/";

/// A mirror's own repository and the bare repository standing in for GitHub.
struct Pair {
    git_dir: PathBuf,
    remote: PathBuf,
}

impl Pair {
    fn options(&self) -> Options {
        Options { git_dir: self.git_dir.clone(), remote: self.remote.to_str().unwrap().into(), branch: "main".into(), prefix: PREFIX.into() }
    }

    fn tip(&self) -> Option<String> {
        let out = Command::new("git").arg("--git-dir").arg(&self.remote).args(["rev-parse", "--verify", "--quiet", "refs/heads/main"]).output().unwrap();
        out.status.success().then(|| String::from_utf8(out.stdout).unwrap().trim().to_string())
    }

    /// The branch's commits, newest first.
    fn chain(&self) -> Vec<String> {
        git(&self.remote, &["rev-list", "refs/heads/main"]).lines().map(str::to_string).collect()
    }

    /// Path to (contents, executable).
    fn files(&self, commit: &str) -> BTreeMap<String, (String, bool)> {
        let listing = git_raw(&self.remote, &["ls-tree", "-r", "-z", "--full-tree", commit]);
        let mut files = BTreeMap::new();
        for entry in listing.split(|b| *b == 0).filter(|e| !e.is_empty()) {
            let entry = String::from_utf8(entry.to_vec()).unwrap();
            let (head, path) = entry.split_once('\t').unwrap();
            let fields: Vec<&str> = head.split(' ').collect();
            let bytes = git(&self.remote, &["cat-file", "blob", fields[2]]);
            files.insert(path.to_string(), (bytes, fields[0] == "100755"));
        }
        files
    }

    /// The commit object's text, exactly.
    fn object(&self, commit: &str) -> String {
        String::from_utf8(git_raw(&self.remote, &["cat-file", "commit", commit])).unwrap()
    }

    /// Someone else's commit on the remote's `parent`, made the branch's tip.
    fn stray(&self, parent: &str) -> String {
        let tree = git(&self.remote, &["rev-parse", &format!("{parent}^{{tree}}")]);
        let commit = git(&self.remote, &["commit-tree", &tree, "-p", parent, "-m", "stray"]);
        self.set(&commit);
        commit
    }

    fn set(&self, commit: &str) {
        git(&self.remote, &["update-ref", "refs/heads/main", commit]);
    }
}

struct Env {
    server: TestServer,
    dir: tempfile::TempDir,
    pair: Pair,
}

impl Env {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let pair = Self::make_pair(dir.path(), "a");
        Self { server: TestServer::start(), dir, pair }
    }

    fn make_pair(dir: &Path, name: &str) -> Pair {
        Pair { git_dir: bare(&dir.join(format!("mirror-{name}.git"))), remote: bare(&dir.join(format!("github-{name}.git"))) }
    }

    fn another_pair(&self, name: &str) -> Pair {
        Self::make_pair(self.dir.path(), name)
    }

    fn client(&self) -> Client {
        Client::new(&self.server.addr)
    }

    fn mirror(&self) -> Mirror {
        Mirror::open(&self.pair.options(), self.client()).unwrap()
    }

    fn once(&self) -> Report {
        self.mirror().once().unwrap()
    }

    fn stop(&self) -> Stop {
        stop_of(self.mirror().once().unwrap_err())
    }

    /// A line landed on Nucleus: (path, contents or None to remove, executable).
    fn land(&self, author: &str, why: &str, files: &[(&str, Option<&str>, bool)]) -> i64 {
        let c = self.client();
        let files = files
            .iter()
            .map(|(path, text, exec)| match text {
                Some(text) => FileChange::put(*path, c.put_file(text.as_bytes()).unwrap(), *exec),
                None => FileChange::remove(*path),
            })
            .collect();
        let req = LandRequest { built_on: c.latest().unwrap(), author: author.into(), why: why.into(), files, request_id: None, require_latest: false };
        c.land(&req).unwrap().unwrap().number
    }

    fn seconds(&self, number: i64) -> i64 {
        self.client().line(number).unwrap().unwrap().landed_at_ms / 1000
    }
}

fn stop_of(error: anyhow::Error) -> Stop {
    match error.downcast::<Stop>() {
        Ok(stop) => stop,
        Err(other) => panic!("expected a stop, got {other:#}"),
    }
}

fn file(text: &str, exec: bool) -> (String, bool) {
    (text.to_string(), exec)
}

/// Lines 1-3: one under the prefix between two outside it.
fn three_lines(env: &Env) {
    env.land("Ada <ada@example.com>", "outside", &[("other/x.txt", Some("x\n"), false)]);
    env.land("Ada <ada@example.com>", "inside", &[("Dev/Tools/Example/README.md", Some("hello\n"), false)]);
    env.land("Ada <ada@example.com>", "outside again", &[("other/x.txt", Some("x2\n"), false)]);
}

// ---- exporting ----

#[test]
fn only_lines_under_the_prefix_export_in_order_with_the_prefix_stripped() {
    let env = Env::new();
    env.land("Ada <ada@example.com>", "outside", &[("other/x.txt", Some("x\n"), false)]);
    env.land(
        "Ada Lovelace <ada@example.com>",
        "first\n\nwith a body",
        &[("Dev/Tools/Example/README.md", Some("hello\n"), false), ("Dev/Tools/Example/tools/run.sh", Some("#!/bin/sh\n"), true), ("other/y.txt", Some("y\n"), false)],
    );
    env.land("Ada <ada@example.com>", "a sibling that shares the prefix's letters", &[("Dev/Tools/ExampleNot/z.txt", Some("z\n"), false)]);
    env.land(
        "Bob <bob@example.com>",
        "second",
        &[("Dev/Tools/Example/tools/run.sh", None, false), ("Dev/Tools/Example/README.md", Some("hello again\n"), false), ("Dev/Tools/Example/src/lib.rs", Some("fn f() {}\n"), false)],
    );
    env.land("Bob <bob@example.com>", "the same contents again", &[("Dev/Tools/Example/README.md", Some("hello again\n"), false), ("other/x.txt", Some("x3\n"), false)]);
    env.land("Bob <bob@example.com>", "executable", &[("Dev/Tools/Example/src/lib.rs", Some("fn f() {}\n"), true)]);

    let report = env.once();
    let lines: Vec<i64> = report.exported.iter().map(|(n, _)| *n).collect();
    assert_eq!(lines, vec![2, 4, 6]);
    let commits: Vec<String> = report.exported.iter().map(|(_, c)| c.clone()).collect();
    let (c2, c4, c6) = (&commits[0], &commits[1], &commits[2]);
    assert_eq!(report.pushed.as_ref(), Some(c6));
    assert_eq!(env.pair.chain(), vec![c6.clone(), c4.clone(), c2.clone()]);
    assert_eq!(git(&env.pair.remote, &["rev-list", "--parents", "-n", "1", c2]), *c2, "the first commit has no parent");

    let files = |pairs: &[(&str, (String, bool))]| pairs.iter().map(|(p, f)| (p.to_string(), f.clone())).collect::<BTreeMap<_, _>>();
    assert_eq!(env.pair.files(c2), files(&[("README.md", file("hello", false)), ("tools/run.sh", file("#!/bin/sh", true))]));
    assert_eq!(env.pair.files(c4), files(&[("README.md", file("hello again", false)), ("src/lib.rs", file("fn f() {}", false))]), "tools/ is gone");
    assert_eq!(env.pair.files(c6), files(&[("README.md", file("hello again", false)), ("src/lib.rs", file("fn f() {}", true))]));

    let s2 = env.seconds(2);
    let tree = git(&env.pair.remote, &["rev-parse", &format!("{c2}^{{tree}}")]);
    assert_eq!(
        env.pair.object(c2),
        format!("tree {tree}\nauthor Ada Lovelace <ada@example.com> {s2} +0000\ncommitter Ada Lovelace <ada@example.com> {s2} +0000\n\nfirst\n\nwith a body")
    );
    let s4 = env.seconds(4);
    assert!(env.pair.object(c4).contains(&format!("\nauthor Bob <bob@example.com> {s4} +0000\ncommitter Bob <bob@example.com> {s4} +0000\n\nsecond")));
    git(&env.pair.remote, &["fsck", "--strict", "--no-progress"]);
}

#[test]
fn a_rerun_exports_nothing_and_a_fresh_export_makes_the_same_commits() {
    let env = Env::new();
    three_lines(&env);
    let first = env.once();
    assert_eq!(first.exported.len(), 1);
    assert_eq!(env.once(), Report::default());
    assert_eq!(env.pair.tip(), first.pushed);

    env.land("Bob <bob@example.com>", "more", &[("Dev/Tools/Example/b.txt", Some("b\n"), false)]);
    env.land("Bob <bob@example.com>", "outside", &[("other/x.txt", Some("x3\n"), false)]);
    let second = env.once();
    assert_eq!(second.exported.iter().map(|(n, _)| *n).collect::<Vec<_>>(), vec![4]);
    assert_eq!(env.once(), Report::default());

    let fresh = env.another_pair("b");
    let report = Mirror::open(&fresh.options(), env.client()).unwrap().once().unwrap();
    assert_eq!(report.exported, [first.exported, second.exported].concat());
    assert_eq!(fresh.chain(), env.pair.chain(), "byte-identical commits from the same log");
}

#[test]
fn a_line_whose_author_has_no_email_exports_with_an_empty_one() {
    let env = Env::new();
    env.land("agent-7", "no email", &[("Dev/Tools/Example/a.txt", Some("a\n"), false)]);
    let report = env.once();
    let commit = &report.exported[0].1;
    let s = env.seconds(1);
    assert!(env.pair.object(commit).contains(&format!("\nauthor agent-7 <> {s} +0000\ncommitter agent-7 <> {s} +0000\n\nno email")), "{}", env.pair.object(commit));
    git(&env.pair.remote, &["fsck", "--strict", "--no-progress"]);
}

// ---- a stray write to the branch ----

#[test]
fn a_commit_someone_pushed_on_top_stops_it_and_stays() {
    let env = Env::new();
    three_lines(&env);
    let ours = env.once().pushed.unwrap();
    let stray = env.pair.stray(&ours);
    env.land("Bob <bob@example.com>", "more", &[("Dev/Tools/Example/b.txt", Some("b\n"), false)]);
    let stop = env.stop();
    assert!(stop.reason.contains(&format!("the remote's main is at {stray}, but this mirror last pushed {ours}: someone else wrote to it")), "{}", stop.reason);
    assert_eq!(env.pair.tip(), Some(stray.clone()), "the remote is untouched");
    assert_eq!(env.stop().reason, stop.reason, "it stays stopped");
    assert_eq!(env.pair.tip(), Some(stray));
}

/// A push of the next commit would fast-forward here, so only the check catches it.
#[test]
fn a_branch_moved_back_to_an_older_commit_stops_it() {
    let env = Env::new();
    three_lines(&env);
    let older = env.once().pushed.unwrap();
    env.land("Bob <bob@example.com>", "more", &[("Dev/Tools/Example/b.txt", Some("b\n"), false)]);
    let newer = env.once().pushed.unwrap();
    env.pair.set(&older);
    env.land("Bob <bob@example.com>", "more again", &[("Dev/Tools/Example/c.txt", Some("c\n"), false)]);
    let stop = env.stop();
    assert!(stop.reason.contains(&format!("is at {older}, but this mirror last pushed {newer}")), "{}", stop.reason);
    assert_eq!(env.pair.tip(), Some(older));
}

#[test]
fn a_deleted_branch_stops_it() {
    let env = Env::new();
    three_lines(&env);
    let ours = env.once().pushed.unwrap();
    git(&env.pair.remote, &["update-ref", "-d", "refs/heads/main"]);
    env.land("Bob <bob@example.com>", "more", &[("Dev/Tools/Example/b.txt", Some("b\n"), false)]);
    let stop = env.stop();
    assert!(stop.reason.contains(&format!("is at nothing (no branch), but this mirror last pushed {ours}")), "{}", stop.reason);
    assert_eq!(env.pair.tip(), None);
}

#[test]
fn a_branch_that_exists_before_the_first_push_stops_it() {
    let env = Env::new();
    let theirs = git(&env.pair.remote, &["commit-tree", "4b825dc642cb6eb9a060e54bf8d69288fbee4904", "-m", "someone's"]);
    env.pair.set(&theirs);
    three_lines(&env);
    let stop = env.stop();
    assert!(stop.reason.contains(&format!("is at {theirs}, but this mirror last pushed nothing (no branch)")), "{}", stop.reason);
    assert_eq!(env.pair.tip(), Some(theirs));
}

#[test]
fn a_push_the_remote_refuses_stops_it() {
    let env = Env::new();
    three_lines(&env);
    let ours = env.once().pushed.unwrap();
    env.land("Bob <bob@example.com>", "more", &[("Dev/Tools/Example/b.txt", Some("b\n"), false)]);
    let pair = Pair { git_dir: env.pair.git_dir.clone(), remote: env.pair.remote.clone() };
    let raced = Rc::new(RefCell::new(None));
    let seen = raced.clone();
    let hook: Hook = Box::new(move |step: &Step| {
        if matches!(step, Step::Pushing { .. }) {
            *seen.borrow_mut() = Some(pair.stray(&ours));
        }
        Ok(())
    });
    let stop = stop_of(env.mirror().with_hook(hook).once().unwrap_err());
    assert!(stop.reason.contains("the remote refused the push to main") && stop.reason.contains("[rejected]"), "{}", stop.reason);
    assert_eq!(env.pair.tip(), raced.borrow().clone());
}

// ---- a kill anywhere ----

/// What the remote holds after the story: each commit's message and files, oldest first.
type Outcome = Vec<(String, BTreeMap<String, (String, bool)>)>;

fn story(kill_at: Option<usize>) -> (Outcome, usize) {
    let env = Env::new();
    let steps = Rc::new(RefCell::new(0));
    let built = Rc::new(RefCell::new(Vec::new()));
    let run = |env: &Env| {
        let (steps, built) = (steps.clone(), built.clone());
        let hook: Hook = Box::new(move |step: &Step| {
            if let Step::Built { commit, .. } = step {
                built.borrow_mut().push(commit.clone());
            }
            let n = *steps.borrow();
            *steps.borrow_mut() = n + 1;
            anyhow::ensure!(Some(n) != kill_at, "killed at {step:?}");
            Ok(())
        });
        // Bound first: an if-let scrutinee's temporary mirror would hold the lock into the body.
        let result = env.mirror().with_hook(hook).once();
        if let Err(killed) = result {
            assert!(killed.to_string().starts_with("killed at"), "{killed:#}");
            env.once();
        }
    };
    three_lines(&env);
    run(&env);
    env.land("Bob <bob@example.com>", "add", &[("Dev/Tools/Example/b.txt", Some("b\n"), true)]);
    env.land("Bob <bob@example.com>", "outside", &[("other/x.txt", Some("x3\n"), false)]);
    env.land("Bob <bob@example.com>", "remove", &[("Dev/Tools/Example/README.md", None, false)]);
    run(&env);
    assert_eq!(env.once(), Report::default(), "a finished story exports nothing more");
    let chain = env.pair.chain();
    for commit in built.borrow().iter() {
        assert!(chain.contains(commit), "built {commit}, which never reached the branch: a second commit for its line");
    }
    let state = env.mirror().state().unwrap();
    assert_eq!((state.head.as_ref(), state.pushed.as_ref(), state.covered), (chain.first(), chain.first(), 6));
    let outcome = chain
        .iter()
        .rev()
        .map(|c| {
            let object = env.pair.object(c);
            (object.split_once("\n\n").unwrap().1.to_string(), env.pair.files(c))
        })
        .collect();
    let steps = *steps.borrow();
    (outcome, steps)
}

#[test]
fn a_kill_at_every_step_then_a_restart_pushes_what_an_uninterrupted_run_pushes() {
    let (whole, steps) = story(None);
    let messages: Vec<&str> = whole.iter().map(|(m, _)| m.as_str()).collect();
    assert_eq!(messages, vec!["inside", "add", "remove"]);
    assert_eq!(steps, 10, "built, recorded, pushing, pushed; then two builds and records and one push");
    for kill_at in 0..steps {
        assert_eq!(story(Some(kill_at)).0, whole, "killed at step {kill_at}");
    }
}

// ---- the binary ----

#[test]
fn the_binary_runs_a_pass_and_exits_2_on_a_stop() {
    let env = Env::new();
    three_lines(&env);
    let run = || {
        Command::new(BIN)
            .arg("once")
            .arg("--git-dir")
            .arg(&env.pair.git_dir)
            .args(["--remote", env.pair.remote.to_str().unwrap(), "--server", &env.server.addr, "--prefix", PREFIX])
            .output()
            .unwrap()
    };
    let out = run();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let ours = env.pair.tip().unwrap();
    assert!(String::from_utf8_lossy(&out.stdout).contains(&ours));
    env.pair.stray(&ours);
    env.land("Bob <bob@example.com>", "more", &[("Dev/Tools/Example/b.txt", Some("b\n"), false)]);
    let out = run();
    assert_eq!(out.status.code(), Some(2), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(String::from_utf8_lossy(&out.stderr).contains("someone else wrote to it"));
}

#[test]
fn run_records_a_stop_in_its_status_file() {
    let env = Env::new();
    three_lines(&env);
    let mut child = Command::new(BIN)
        .arg("run")
        .arg("--git-dir")
        .arg(&env.pair.git_dir)
        .args(["--remote", env.pair.remote.to_str().unwrap(), "--server", &env.server.addr, "--prefix", PREFIX, "--every", "1"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(60);
    let ours = loop {
        if let Some(tip) = env.pair.tip() {
            break tip;
        }
        assert!(Instant::now() < deadline, "never pushed");
        std::thread::sleep(Duration::from_millis(50));
    };
    let stray = env.pair.stray(&ours);
    env.land("Bob <bob@example.com>", "more", &[("Dev/Tools/Example/b.txt", Some("b\n"), false)]);
    let code = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status.code();
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            panic!("the mirror never stopped");
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    assert_eq!(code, Some(2));
    let status: serde_json::Value = serde_json::from_slice(&std::fs::read(env.pair.git_dir.join("nucleus-mirror.status.json")).unwrap()).unwrap();
    assert_eq!(status["state"], "stopped", "{status}");
    assert!(status["reason"].as_str().unwrap().contains(&stray), "{status}");
    assert_eq!(env.pair.tip(), Some(stray));
}
