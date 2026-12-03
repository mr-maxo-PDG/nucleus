use nucleus_server::client::Client;
use nucleus_server::proof::Server;
use nucleus_server::replay::{
    compare_trees, exact_replay, find_conflicts, find_conflicts_under, sendbacks, ExactOptions, ExactReport, Git, Node,
    PLANTED_PATH,
};
use nucleus_server::store::{FileChange, LandRequest, Refusal, TreeEntry};
use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use tempfile::TempDir;

const BIN: &str = env!("CARGO_BIN_EXE_nucleus-server");
const REPLAY_BIN: &str = env!("CARGO_BIN_EXE_nucleus-replay");
const REGULAR: &str = "100644";
const EXEC: &str = "100755";
const LINK: &str = "120000";
const SUBMODULE: &str = "160000";

/// A bare repository built with plumbing, so modes and names need no filesystem support.
struct Repo {
    _dir: TempDir,
    git_dir: PathBuf,
    index: PathBuf,
    clock: AtomicU64,
}

enum Entry<'a> {
    Put(&'a str, &'a str, &'a str),
    Remove(&'a str),
}
use Entry::{Put, Remove};

impl Repo {
    fn new() -> Self {
        let dir = TempDir::new().unwrap();
        let git_dir = dir.path().join("repo.git");
        let index = dir.path().join("index");
        let repo = Self { _dir: dir, git_dir, index, clock: AtomicU64::new(1_600_000_000) };
        let out = Command::new("git").args(["init", "--quiet", "--bare"]).arg(&repo.git_dir).output().unwrap();
        assert!(out.status.success());
        repo
    }

    fn git(&self, args: &[&str], input: Option<&[u8]>) -> String {
        let stamp = format!("{} +0000", self.clock.fetch_add(1, Ordering::SeqCst));
        let mut child = Command::new("git")
            .arg("--git-dir")
            .arg(&self.git_dir)
            // Git for Windows refuses reserved names otherwise; the point is to send one.
            .args(["-c", "core.protectNTFS=false"])
            .args(args)
            .env("GIT_INDEX_FILE", &self.index)
            .env("GIT_AUTHOR_NAME", "Ann Author")
            .env("GIT_AUTHOR_EMAIL", "ann@example.com")
            .env("GIT_COMMITTER_NAME", "Ann Author")
            .env("GIT_COMMITTER_EMAIL", "ann@example.com")
            .env("GIT_AUTHOR_DATE", &stamp)
            .env("GIT_COMMITTER_DATE", &stamp)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let stdin = child.stdin.take();
        if let (Some(mut stdin), Some(input)) = (stdin, input) {
            stdin.write_all(input).unwrap();
        }
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    }

    fn commit(&self, parents: &[&str], message: &str, entries: &[Entry]) -> String {
        match parents.first() {
            Some(first) => self.git(&["read-tree", first], None),
            None => self.git(&["read-tree", "--empty"], None),
        };
        for entry in entries {
            match entry {
                Put(mode, path, content) => {
                    let blob = if *mode == SUBMODULE {
                        content.to_string()
                    } else {
                        self.git(&["hash-object", "-w", "--stdin"], Some(content.as_bytes()))
                    };
                    self.git(&["update-index", "--add", "--cacheinfo", &format!("{mode},{blob},{path}")], None);
                }
                Remove(path) => {
                    let line = format!("0 {}	{path}
", "0".repeat(40));
                    self.git(&["update-index", "--index-info"], Some(line.as_bytes()));
                }
            }
        }
        let tree = self.git(&["write-tree"], None);
        let mut args = vec!["commit-tree".to_string(), tree];
        for parent in parents {
            args.push("-p".into());
            args.push(parent.to_string());
        }
        args.push("-m".into());
        args.push(message.into());
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        self.git(&args, None)
    }
}

struct Run {
    report: ExactReport,
    _dir: TempDir,
}

fn options(data: PathBuf) -> ExactOptions {
    ExactOptions {
        server: PathBuf::from(BIN),
        data,
        checkpoint_every: 2,
        sample: 500,
        seed: 7,
        limit: None,
        max_bytes: 1 << 30,
        plant_at: None,
        plant_corrupt: false,
    }
}

fn run(repo: &Repo, tip: &str, change: impl FnOnce(&mut ExactOptions)) -> Run {
    let dir = TempDir::new().unwrap();
    let mut opts = options(dir.path().join("server"));
    change(&mut opts);
    let report = exact_replay(&Git::new(&repo.git_dir), tip, &opts, &mut |_| Ok(()));
    Run { report, _dir: dir }
}

const SUB_SHA: &str = "1234567890123456789012345678901234567890";

/// Every kind of diff entry the replay treats differently.
fn mixed_history(repo: &Repo) -> String {
    let a = repo.commit(&[], "root", &[
        Put(REGULAR, "src/a.txt", "a1"),
        Put(REGULAR, "src/gone.txt", "gone"),
        Put(REGULAR, "src/old-name.txt", "renamed bytes"),
        Put(EXEC, "tool.sh", "#!/bin/sh\n"),
        Put(LINK, "link", "src/a.txt"),
        Put(SUBMODULE, "vendor/sub", SUB_SHA),
        Put(REGULAR, "becomes-sub", "was a file"),
        Put(REGULAR, "folder", "file that becomes a folder"),
        Put(REGULAR, "empty.txt", ""),
        Put(REGULAR, "pointer.psd", "version https://git-lfs.github.com/spec/v1
oid sha256:ab
size 2
"),
    ]);
    let b = repo.commit(&[&a], "edit, delete, rename", &[
        Put(REGULAR, "src/a.txt", "a2"),
        Remove("src/gone.txt"),
        Remove("src/old-name.txt"),
        Put(REGULAR, "src/new-name.txt", "renamed bytes"),
    ]);
    let c = repo.commit(&[&b], "mode only", &[Put(EXEC, "src/a.txt", "a2")]);
    let side = repo.commit(&[&c], "side branch", &[Put(REGULAR, "side.txt", "from the branch")]);
    let main = repo.commit(&[&c], "main moves", &[Put(REGULAR, "main.txt", "from main")]);
    let merged = repo.commit(&[&main, &side], "merge", &[Put(REGULAR, "side.txt", "from the branch")]);
    repo.commit(&[&merged], "file to folder and file to submodule", &[
        Remove("folder"),
        Put(REGULAR, "folder/inside.txt", "inside"),
        Remove("becomes-sub"),
        Put(SUBMODULE, "becomes-sub", SUB_SHA),
    ])
}

#[test]
fn a_faithful_replay_of_every_entry_kind_has_nothing_to_report() {
    let repo = Repo::new();
    let tip = mixed_history(&repo);
    let Run { report, _dir } = run(&repo, &tip, |_| {});

    assert_eq!(report.aborted, None);
    assert_eq!(report.commits_planned, 6, "first parent only, so not the side branch's own commit");
    assert_eq!(report.commits_landed, report.commits_planned);
    assert_eq!(report.lines_on_log, report.commits_landed as i64);
    assert!(report.refusals.is_empty(), "{:?}", report.refusals);
    assert_eq!(report.mismatches_total, 0, "{:?}", report.mismatches);
    assert!(report.read_back.mismatches.is_empty(), "{:?}", report.read_back.mismatches);
    assert!(report.verify.as_ref().unwrap().problems.is_empty());
    assert!(report.checkpoints.len() >= 2);
    assert_eq!(report.historical_checkpoints_rechecked, report.checkpoints.len());

    let u = &report.unrepresentable;
    assert_eq!(u.symlink_paths_at_tip, vec!["link"]);
    assert_eq!(u.gitlink_paths_at_tip, vec!["becomes-sub", "vendor/sub"]);
    assert_eq!(u.executable_paths_at_tip, vec!["src/a.txt", "tool.sh"]);
    assert_eq!(u.mode_only_changes, 1);
    assert_eq!(u.gitlink_changes, 2);
    assert_eq!(u.lfs_pointers_at_tip, 1);
    assert_eq!(report.tip_files_compared, report.read_back.files);
}

#[test]
fn a_planted_landing_is_reported_with_its_commit_and_path() {
    let repo = Repo::new();
    let tip = mixed_history(&repo);
    let Run { report, _dir } = run(&repo, &tip, |o| o.plant_at = Some(1));

    assert_eq!(report.aborted, None);
    assert_eq!(report.planted.len(), 1);
    // The first path on the server sorts first, and no later commit touches it.
    let planted = "becomes-sub";
    assert!(report.planted[0].contains(planted), "{:?}", report.planted);
    let at_first: Vec<(&str, &str)> = report
        .mismatches
        .iter()
        .filter(|m| m.when == "after_landing" && m.index == 2)
        .map(|m| (m.mismatch.path.as_str(), m.mismatch.kind))
        .collect();
    assert_eq!(at_first, vec![(planted, "hash_differs"), (PLANTED_PATH, "extra_on_server")]);
    assert_eq!(report.checkpoints[0].mismatches, 2);

    // A later commit overwrites the rewrite, so only the added path reaches the tip.
    let at_tip: Vec<(&str, &str)> = report
        .mismatches
        .iter()
        .filter(|m| m.when == "tip_rehashed")
        .map(|m| (m.mismatch.path.as_str(), m.mismatch.kind))
        .collect();
    assert_eq!(at_tip, vec![(PLANTED_PATH, "extra_on_server")]);
    assert!(report.mismatches.iter().any(|m| m.when == "historical" && m.index == 2));
}

#[test]
fn damaged_contents_on_disk_are_caught_by_the_read_back_and_the_rehash() {
    let repo = Repo::new();
    let tip = mixed_history(&repo);
    let Run { report, _dir } = run(&repo, &tip, |o| o.plant_corrupt = true);

    assert_eq!(report.aborted, None);
    assert_eq!(report.mismatches_total, 0, "the tree holds fingerprints only, so it cannot see this");
    assert_eq!(report.read_back.mismatches.len(), 1, "{:?}", report.read_back);
    assert_eq!(report.verify.as_ref().unwrap().problems.len(), 1);
}

#[test]
fn refusals_are_recorded_by_kind_with_their_paths_and_their_effect_shows() {
    let repo = Repo::new();
    let a = repo.commit(&[], "root", &[Put(REGULAR, "ok.txt", "ok")]);
    let empty = repo.commit(&[&a], "nothing changes", &[]);
    let bad = repo.commit(&[&empty], "windows name", &[Put(REGULAR, "aux.txt", "reserved")]);
    let tip = repo.commit(&[&bad], "case pair", &[Put(REGULAR, "OK.TXT", "case")]);
    let Run { report, _dir } = run(&repo, &tip, |_| {});

    assert_eq!(report.aborted, None);
    assert_eq!(report.commits_landed, 1);
    assert_eq!(report.refusals_by_kind.get("invalid"), Some(&2));
    assert_eq!(report.refusals_by_kind.get("path_clash"), Some(&1));
    let by_index = |i: usize| report.refusals.iter().find(|r| r.index == i).unwrap();
    assert_eq!(by_index(2).paths_in_change, 0);
    assert_eq!(by_index(3).paths, vec!["aux.txt"]);
    assert!(by_index(4).paths.contains(&"OK.TXT".to_string()));
    assert_eq!(by_index(4).commit, tip);

    let missing: Vec<&str> = report
        .mismatches
        .iter()
        .filter(|m| m.when == "tip_rehashed")
        .map(|m| m.mismatch.path.as_str())
        .collect();
    assert_eq!(missing, vec!["OK.TXT", "aux.txt"]);
}

#[test]
fn a_replay_that_would_pass_the_disk_limit_stops_before_landing() {
    let repo = Repo::new();
    let tip = repo.commit(&[], "root", &[Put(REGULAR, "big", "more than ten bytes")]);
    let Run { report, _dir } = run(&repo, &tip, |o| o.max_bytes = 10);
    assert!(report.aborted.unwrap().contains("stopped before landing"));
    assert_eq!(report.commits_landed, 0);
}

#[test]
fn comparing_trees_finds_all_three_kinds() {
    let sha = |c: char| c.to_string().repeat(64);
    let entry = |path: &str, c: char| TreeEntry { path: path.into(), sha256: sha(c), executable: false, number: 1, size: 1 };
    let git = BTreeMap::from([
        ("same".to_string(), (sha('a'), false)),
        ("differs".to_string(), (sha('b'), false)),
        ("missing".to_string(), (sha('c'), false)),
    ]);
    let server = vec![entry("same", 'a'), entry("differs", 'd'), entry("extra", 'e')];
    let found = compare_trees(&git, &server);
    let kinds: BTreeMap<&str, &str> = found.iter().map(|m| (m.path.as_str(), m.kind)).collect();
    assert_eq!(
        kinds,
        BTreeMap::from([("differs", "hash_differs"), ("missing", "missing_on_server"), ("extra", "extra_on_server")])
    );
    assert!(compare_trees(&git, &[entry("same", 'a'), entry("differs", 'b'), entry("missing", 'c')]).is_empty());
}

// ---- send-backs ----

fn node(parents: &[usize], files: &[u32]) -> Node {
    Node { parents: parents.to_vec(), files: files.to_vec(), removes: Vec::new(), time: 0 }
}

fn refused(list: &[Vec<u32>]) -> Vec<usize> {
    list.iter().enumerate().filter(|(_, c)| !c.is_empty()).map(|(i, _)| i).collect()
}

#[test]
fn the_time_window_only_counts_touches_after_the_parent_was_made() {
    let timed = |parents: &[usize], files: &[u32], time: i64| Node { time, ..node(parents, files) };
    let nodes = vec![
        timed(&[], &[0], 0),
        timed(&[0], &[0], 10),
        timed(&[0], &[0], 20),
        // Never saw node 1, but node 1 was already made when its parent was.
        timed(&[2], &[0], 30),
        timed(&[1], &[0], 35),
        timed(&[3], &[0], 50),
    ];
    let conflicts = find_conflicts(&nodes, 1).unwrap();
    assert_eq!(refused(&conflicts.window), vec![2, 4, 5]);
    assert_eq!(refused(&conflicts.ancestry), vec![2, 3, 4, 5]);
    assert_eq!(refused(&conflicts.built_on), vec![2, 4, 5]);

    // Earlier in a topological order but made after this commit landed: not in its window.
    let nodes = vec![timed(&[], &[0], 0), timed(&[0], &[0], 100), timed(&[0], &[0], 50)];
    let conflicts = find_conflicts(&nodes, 1).unwrap();
    assert_eq!(refused(&conflicts.window), Vec::<usize>::new());
    assert_eq!(refused(&conflicts.ancestry), vec![2]);
}

#[test]
fn hand_worked_history_gives_the_hand_worked_answer() {
    // 0 root(f)  1 a(f)  2 b(f)  3 b2(f)  4 c(g)  5 merge(1,3)  6 merge(5,4)  7 d(f)  8 late(f, on 1)
    let nodes = vec![
        node(&[], &[0]),
        node(&[0], &[0]),
        node(&[0], &[0]),
        node(&[2], &[0]),
        node(&[0], &[1]),
        node(&[1, 3], &[]),
        node(&[5, 4], &[]),
        node(&[6], &[0]),
        node(&[1], &[0]),
    ];
    let conflicts = find_conflicts(&nodes, 2).unwrap();
    // b conflicts with a; b2 never saw a; d saw everything; late saw only root and a.
    assert_eq!(refused(&conflicts.ancestry), vec![2, 3, 8]);
    // By number, b2's parent b sits after a, so the literal check lets b2 through.
    assert_eq!(refused(&conflicts.built_on), vec![2, 8]);
}

#[test]
fn a_straight_line_is_never_sent_back() {
    let nodes: Vec<Node> = (0..50)
        .map(|i| if i == 0 { node(&[], &[0]) } else { node(&[i - 1], &[0]) })
        .collect();
    let conflicts = find_conflicts(&nodes, 1).unwrap();
    assert!(conflicts.ancestry.iter().all(Vec::is_empty));
    assert!(conflicts.built_on.iter().all(Vec::is_empty));
}

#[test]
fn the_bitset_rule_agrees_with_walking_the_parents_on_random_histories() {
    let mut state = 0x9e37_79b9_7f4a_7c15u64;
    let mut next = move |n: u64| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state % n
    };
    for _ in 0..200 {
        let count = 2 + next(150) as usize;
        let mut nodes = vec![node(&[], &[next(8) as u32])];
        for i in 1..count {
            let first = next(i as u64) as usize;
            if next(5) == 0 && i > 1 {
                let second = next(i as u64) as usize;
                nodes.push(node(&[first, second], &[]));
            } else {
                let files: Vec<u32> = (0..8).filter(|_| next(4) == 0).collect();
                nodes.push(node(&[first], &files));
            }
        }
        let fast = find_conflicts(&nodes, 8).unwrap();

        let reaches = |from: usize, target: usize| {
            let mut seen = vec![false; nodes.len()];
            let mut stack = vec![from];
            while let Some(at) = stack.pop() {
                for &p in &nodes[at].parents {
                    if p == target {
                        return true;
                    }
                    if !seen[p] {
                        seen[p] = true;
                        stack.push(p);
                    }
                }
            }
            false
        };
        for (i, n) in nodes.iter().enumerate() {
            let expected: Vec<u32> = if n.parents.len() > 1 {
                Vec::new()
            } else {
                n.files
                    .iter()
                    .copied()
                    .filter(|f| {
                        (0..i).any(|t| {
                            nodes[t].parents.len() <= 1 && nodes[t].files.contains(f) && !reaches(i, t)
                        })
                    })
                    .collect()
            };
            assert_eq!(fast.ancestry[i], expected, "node {i} of {nodes:?}");
        }
    }
}

#[test]
fn the_literal_rule_refuses_what_a_real_server_refuses() {
    // A refused commit still counts as a toucher in the model but never reaches the server,
    // so nothing here touches a refused commit's files again.
    let nodes = vec![
        node(&[], &[0, 1]),
        node(&[0], &[0]),
        node(&[0], &[0]),
        node(&[0], &[1]),
        node(&[1], &[2]),
        node(&[0], &[2]),
        node(&[3], &[1]),
        node(&[1], &[1]),
    ];
    let paths = ["f", "g", "h"];
    let model = find_conflicts(&nodes, paths.len()).unwrap();
    assert_eq!(refused(&model.built_on), vec![2, 5, 7]);

    let dir = TempDir::new().unwrap();
    let server = Server::start(Path::new(BIN), &dir.path().join("data")).unwrap();
    let client = Client::new(&server.addr);
    let mut number_of: Vec<i64> = Vec::new();
    for (i, n) in nodes.iter().enumerate() {
        let built_on = n.parents.first().map_or(0, |&p| number_of[p]);
        let files = n
            .files
            .iter()
            .map(|&f| FileChange {
                path: paths[f as usize].into(),
                sha256: Some(client.put_file(format!("{i} {f}").as_bytes()).unwrap()),
                executable: false,
                union_merged_from: None,
            })
            .collect();
        let req = LandRequest { built_on, author: "a".into(), why: format!("{i}"), files, request_id: None, require_latest: false };
        let server_refused = match client.land(&req).unwrap() {
            Ok(landed) => {
                number_of.push(landed.number);
                false
            }
            Err(Refusal::Moved { .. }) => {
                number_of.push(built_on);
                true
            }
            Err(other) => panic!("unexpected refusal {other:?}"),
        };
        assert_eq!(server_refused, !model.built_on[i].is_empty(), "node {i}");
    }
}

fn result_counts(repo: &Repo, tip: &str) -> nucleus_server::replay::SendbackReport {
    sendbacks(&Git::new(&repo.git_dir), tip).unwrap()
}

#[test]
fn sendbacks_read_a_real_repository() {
    let repo = Repo::new();
    let root = repo.commit(&[], "root", &[
        Put(REGULAR, "shared.txt", "0"),
        Put(REGULAR, "old-name.txt", "bytes"),
        Put(REGULAR, "quiet.txt", "q"),
    ]);
    let a = repo.commit(&[&root], "a edits shared", &[Put(REGULAR, "shared.txt", "a")]);
    let b = repo.commit(&[&root], "b edits shared", &[Put(REGULAR, "shared.txt", "b")]);
    let c = repo.commit(&[&root], "c renames", &[
        Remove("old-name.txt"),
        Put(REGULAR, "new-name.txt", "bytes"),
    ]);
    let d = repo.commit(&[&root], "d edits the rename's source", &[Put(REGULAR, "old-name.txt", "d")]);
    let empty = repo.commit(&[&root], "e changes nothing", &[]);
    let m1 = repo.commit(&[&a, &b], "merge one", &[Put(REGULAR, "shared.txt", "ab")]);
    let m2 = repo.commit(&[&m1, &c], "merge two", &[
        Remove("old-name.txt"),
        Put(REGULAR, "new-name.txt", "bytes"),
    ]);
    let m3 = repo.commit(&[&m2, &d], "merge three", &[]);
    let m4 = repo.commit(&[&m3, &empty], "merge four", &[]);
    let tip = repo.commit(&[&m4], "after all that", &[Put(REGULAR, "shared.txt", "last")]);

    let report = result_counts(&repo, &tip);
    assert_eq!(report.commits_reachable, 11);
    assert_eq!(report.merges, 4);
    assert_eq!(report.non_merge_commits, 7);
    assert_eq!(report.non_merge_commits_touching_nothing, 1);
    assert_eq!(report.distinct_paths_touched, 4, "a rename is a delete and an add, both counted");

    // One of a/b and one of c/d, whichever comes second; the root and the last saw everything.
    let topo = &report.topological.ancestry_rule;
    assert_eq!(topo.refused, 2);
    let blamed: Vec<&str> = topo.top_files.iter().map(|f| f.path.as_str()).collect();
    assert_eq!(blamed, vec!["old-name.txt", "shared.txt"]);
    assert_eq!(topo.refused_excluding_top, 0);
    assert!((topo.rate - 2.0 / 7.0).abs() < 1e-9);
    assert_eq!(report.date_order_sensitivity.time_window_rule.refused, 2);

    let branches = &report.first_parent_merges_as_landings;
    assert_eq!(branches.merges, 4);
    assert_eq!(branches.refused, 2, "merge one on shared.txt, merge three on old-name.txt");
}

#[test]
fn merges_off_the_first_parent_line_are_counted_only_in_the_all_merges_figure() {
    let repo = Repo::new();
    let root = repo.commit(&[], "root", &[Put(REGULAR, "x", "0"), Put(REGULAR, "y", "0")]);
    let left = repo.commit(&[&root], "left", &[Put(REGULAR, "x", "left")]);
    let right = repo.commit(&[&root], "right", &[Put(REGULAR, "x", "right")]);
    let joined = repo.commit(&[&left, &right], "branch merge", &[Put(REGULAR, "x", "both")]);
    let main = repo.commit(&[&root], "main moves", &[Put(REGULAR, "y", "main")]);
    let tip = repo.commit(&[&main, &joined], "release merge", &[Put(REGULAR, "x", "both")]);

    let report = result_counts(&repo, &tip);
    assert_eq!(report.first_parent_merges_as_landings.merges, 1);
    assert_eq!(report.first_parent_merges_as_landings.refused, 0);
    assert_eq!(report.all_merges_as_landings.merges, 2);
    assert_eq!(report.all_merges_as_landings.refused, 1);
    assert_eq!(report.all_merges_as_landings.top_files, vec![("x".to_string(), 1)]);
}

#[test]
fn excluding_the_top_files_leaves_the_commits_with_other_causes() {
    let repo = Repo::new();
    let root = repo.commit(&[], "root", &[]);
    let paths: Vec<String> = (0..31).map(|i| format!("f{i:02}.txt")).collect();
    // Two branches share every file, each as its own commit, so all 31 files are blamed once.
    let (mut left, mut right) = (root.clone(), root);
    for path in &paths {
        left = repo.commit(&[&left], "left", &[Put(REGULAR, path, "left")]);
        right = repo.commit(&[&right], "right", &[Put(REGULAR, path, "right")]);
    }
    let tip = repo.commit(&[&left, &right], "merge", &[]);

    let report = result_counts(&repo, &tip);
    let topo = &report.topological.ancestry_rule;
    assert_eq!(topo.refused, 31);
    assert_eq!(topo.files_blamed, 31);
    assert_eq!(topo.top_files.len(), 30);
    assert_eq!(topo.refused_excluding_top, 1);
}

// ---- the binary ----

#[test]
fn the_binary_writes_results_and_exits_nonzero_on_a_planted_mismatch() {
    let repo = Repo::new();
    let tip = mixed_history(&repo);
    repo.git(&["update-ref", "refs/remotes/origin/main", &tip], None);

    let dir = TempDir::new().unwrap();
    let run = |out: &Path, extra: &[&str]| {
        Command::new(REPLAY_BIN)
            .arg("--git-dir")
            .arg(&repo.git_dir)
            .args(["--ref", "refs/remotes/origin/main", "--server", BIN])
            .arg("--out")
            .arg(out)
            .args(extra)
            .output()
            .unwrap()
    };

    let clean = dir.path().join("clean");
    let out = run(&clean, &[]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let results: serde_json::Value =
        serde_json::from_slice(&std::fs::read(clean.join("results.json")).unwrap()).unwrap();
    assert_eq!(results["pinned"], tip.as_str());
    assert_eq!(results["exact"]["mismatches_total"], 0);
    assert!(results["sendbacks"]["non_merge_commits"].as_u64().unwrap() > 0);

    let planted = dir.path().join("planted");
    // Every commit, because a later commit in this history overwrites the planted path.
    let out = run(&planted, &["--plant-at", "1", "--checkpoint-every", "1"]);
    assert!(!out.status.success(), "a planted mismatch must fail the run");

    let again = run(&clean, &[]);
    assert!(!again.status.success(), "an existing folder must be refused");
}

#[test]
fn comparing_trees_sees_the_executable_bit() {
    let sha = "a".repeat(64);
    let git = BTreeMap::from([("tool.sh".to_string(), (sha.clone(), true))]);
    let server = vec![TreeEntry { path: "tool.sh".into(), sha256: sha.clone(), executable: false, number: 1, size: 1 }];
    let found = compare_trees(&git, &server);
    assert_eq!(found.len(), 1);
    assert_eq!(
        (found[0].kind, found[0].git_executable, found[0].server_executable),
        ("mode_differs", Some(true), Some(false))
    );
    let server = vec![TreeEntry { executable: true, ..server[0].clone() }];
    assert!(compare_trees(&git, &server).is_empty());
}

#[test]
fn union_paths_are_not_sent_back_unless_a_side_removes_them() {
    let repo = Repo::new();
    let root = repo.commit(&[], "root", &[
        Put(REGULAR, ".gitattributes", "*.ledger.md merge=union\n"),
        Put(REGULAR, "a.ledger.md", "0\n"),
        Put(REGULAR, "gone.ledger.md", "0\n"),
        Put(REGULAR, "plain.txt", "0\n"),
    ]);
    let x = repo.commit(&[&root], "x appends", &[Put(REGULAR, "a.ledger.md", "0\nx\n")]);
    let y = repo.commit(&[&root], "y appends", &[Put(REGULAR, "a.ledger.md", "0\ny\n")]);
    let z = repo.commit(&[&root], "z edits", &[Put(REGULAR, "plain.txt", "z\n")]);
    let w = repo.commit(&[&root], "w edits", &[Put(REGULAR, "plain.txt", "w\n")]);
    let r1 = repo.commit(&[&root], "r1 appends", &[Put(REGULAR, "gone.ledger.md", "0\nr\n")]);
    let r2 = repo.commit(&[&root], "r2 removes", &[Remove("gone.ledger.md")]);
    let m1 = repo.commit(&[&x, &y], "m1", &[Put(REGULAR, "a.ledger.md", "0\nx\ny\n")]);
    let m2 = repo.commit(&[&m1, &z], "m2", &[Put(REGULAR, "plain.txt", "z\n")]);
    let m3 = repo.commit(&[&m2, &w], "m3", &[Put(REGULAR, "plain.txt", "zw\n")]);
    let m4 = repo.commit(&[&m3, &r1], "m4", &[Put(REGULAR, "gone.ledger.md", "0\nr\n")]);
    let tip = repo.commit(&[&m4, &r2], "m5", &[Remove("gone.ledger.md")]);

    let report = result_counts(&repo, &tip);
    assert_eq!(report.union_attributes_from, tip);
    assert_eq!(report.union_paths, vec!["a.ledger.md", "gone.ledger.md"]);
    assert_eq!(report.union_paths_touched, 2);

    // One of x/y, one of z/w, one of r1/r2; with union only the plain file and the removal.
    for order in [&report.topological, &report.date_order_sensitivity] {
        assert_eq!(order.ancestry_rule.refused, 3, "{}", order.order);
        assert_eq!(order.with_union_merge.ancestry_rule.refused, 2, "{}", order.order);
        let blamed: Vec<&str> =
            order.with_union_merge.ancestry_rule.top_files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(blamed, vec!["gone.ledger.md", "plain.txt"], "{}", order.order);
    }

    // m1 (both appended), m3 (plain.txt), m5 (one side removed the ledger).
    let branches = &report.first_parent_merges_as_landings;
    assert_eq!((branches.merges, branches.refused, branches.refused_with_union_merge), (5, 3, 2));
}

#[test]
fn the_union_rule_waives_a_file_only_while_nobody_removes_it() {
    let removing = |parents: &[usize], files: &[u32], removes: &[u32]| Node {
        removes: removes.to_vec(),
        ..node(parents, files)
    };
    let nodes = vec![
        node(&[], &[0, 1]),
        node(&[0], &[0]),
        node(&[0], &[0]),
        removing(&[0], &[1], &[1]),
        node(&[0], &[1]),
    ];
    let plain = find_conflicts(&nodes, 2).unwrap();
    let union = find_conflicts_under(&nodes, &[true, true]).unwrap();
    assert_eq!(refused(&plain.built_on), vec![2, 4]);
    // Node 2 merges with node 1; node 4 edits what node 3 removed, so it is still sent back.
    assert_eq!(refused(&union.built_on), vec![4]);
    assert_eq!(refused(&union.ancestry), vec![4]);
}
