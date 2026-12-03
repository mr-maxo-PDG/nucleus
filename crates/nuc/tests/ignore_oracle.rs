//! The ignore matcher against `git check-ignore`, which is the definition it follows.

use nuc::view::ignore::Ignore;
use std::collections::{BTreeSet, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// The local git checkout these oracles read, named by NUC_ORACLE_REPO.
fn oracle_repo() -> PathBuf {
    PathBuf::from(std::env::var("NUC_ORACLE_REPO").expect("set NUC_ORACLE_REPO to a local git checkout"))
}

fn git(dir: &Path, args: &[&str]) -> Vec<u8> {
    let out = Command::new("git").args(args).current_dir(dir).output().unwrap();
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    out.stdout
}

fn nul_list(bytes: &[u8]) -> Vec<String> {
    bytes.split(|&b| b == 0).filter(|p| !p.is_empty()).map(|p| String::from_utf8(p.to_vec()).unwrap()).collect()
}

/// What git ignores among `queries` in `repo`, with no `.git/info/exclude` patterns and no
/// `core.excludesFile`.
fn git_ignored(repo: &Path, queries: &[String]) -> HashSet<String> {
    let mut child = Command::new("git")
        .args(["-c", "core.ignorecase=true", "-c", "core.excludesFile=", "check-ignore", "--no-index", "--stdin", "-z"])
        .current_dir(repo)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let input: Vec<u8> = queries.iter().flat_map(|q| q.bytes().chain([0])).collect();
    let feeder = std::thread::spawn(move || stdin.write_all(&input).unwrap());
    let out = child.wait_with_output().unwrap();
    feeder.join().unwrap();
    // 1 means nothing was ignored.
    assert!(matches!(out.status.code(), Some(0 | 1)), "check-ignore: {}", String::from_utf8_lossy(&out.stderr));
    nul_list(&out.stdout).into_iter().collect()
}

/// Every query git and the matcher disagree on, and how many git ignored.
fn compare(repo: &Path, queries: &BTreeSet<String>) -> (Vec<String>, usize) {
    let queries: Vec<String> = queries.iter().cloned().collect();
    let by_git = git_ignored(repo, &queries);
    let mut load = |p: &str| Ok::<_, std::convert::Infallible>(std::fs::read(repo.join(p)).ok());
    let mut ignore = Ignore::new();
    let mut wrong = Vec::new();
    for q in &queries {
        // Git asks the disk (lstat) whether a path is a folder.
        let ours = ignore.is_ignored(q, repo.join(q).is_dir(), &mut load).unwrap();
        if ours != by_git.contains(q) {
            wrong.push(format!("{q:?}: git {} nuc {ours}", by_git.contains(q)));
        }
    }
    (wrong, by_git.len())
}

fn scratch_repo(files: &[(String, Vec<u8>)]) -> tempfile::TempDir {
    let repo = tempfile::tempdir().unwrap();
    git(repo.path(), &["init", "-q", "."]);
    for (path, bytes) in files {
        let at = repo.path().join(path);
        std::fs::create_dir_all(at.parent().unwrap()).unwrap();
        std::fs::write(at, bytes).unwrap();
    }
    repo
}

/// Each path as given, all lower case and all upper case, plus each folder above it, made
/// on disk. Not queried as `dir/`: check-ignore matches that text with its slash, so an
/// empty pattern (a CRLF blank line) matches it, which no git walk ever asks.
fn with_variants(repo: &Path, paths: impl IntoIterator<Item = String>) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for p in paths {
        if let Some((dir, _)) = p.rsplit_once('/') {
            std::fs::create_dir_all(repo.join(dir)).unwrap();
        }
        for v in [p.clone(), p.to_ascii_lowercase(), p.to_ascii_uppercase()] {
            for (slash, _) in v.match_indices('/') {
                out.insert(v[..slash].to_string());
            }
            out.insert(v);
        }
    }
    out
}

#[test]
fn the_matcher_agrees_with_git_on_crafted_rules() {
    let files = [
        (
            ".gitignore",
            "\u{feff}*.log\r\n!keep.log\n# c\n\\#hash\n\\!bang\ntwo  \nbuild/\n!build/keep.txt\nout/*\n!out/keep.txt\nobj/\n\
             /top.txt\ndoc/frotz\n**/logs\nabc/**\na/**/b\n*.p?b\n[Cc]rash[ ]?x*/\n/**/~$*\n[Ll]ibrary/\n\u{c9}.txt\n[L]x\n\
             \\Ay\n[A-C]q\n[[:upper:]]u\n.claude/harness/*\n!.claude/harness/rules.json\nkept\\ \nlast",
        ),
        ("sub/.gitignore", "!*.log\n/x\nd/y\n*.md\n"),
        ("build/.gitignore", "!*\n"),
    ];
    let files: Vec<(String, Vec<u8>)> = files.iter().map(|(p, t)| (p.to_string(), t.as_bytes().to_vec())).collect();
    let paths = [
        "a.log", "keep.log", "# c", "#hash", "!bang", "two", "build/keep.txt", "build/a", "out/keep.txt", "out/x",
        "obj", "obj/x", "a/b/obj/x", "top.txt", "a/top.txt", "doc/frotz", "a/doc/frotz", "x/y/logs", "logs/z", "abc/q/r",
        "a/b", "a/x/y/b", "q.pdb", "Crash yxz/f", "crashx/f", "d/~$tmp", "Library/x", "\u{c9}.txt", "\u{e9}.txt", "lx",
        "Ay", "bq", "Bq", "uu", "Uu", ".claude/harness/state.json", ".claude/harness/rules.json", "last", "sub/a.log",
        "sub/x", "sub/z/x", "sub/d/y", "d/y", "sub/b.md", "sub/deep/a.log", "kept ", "kept",
    ];
    let repo = scratch_repo(&files);
    let queries = with_variants(repo.path(), paths.iter().map(|p| p.to_string()));
    let (wrong, ignored) = compare(repo.path(), &queries);
    assert!(wrong.is_empty(), "{} of {} disagree:\n{}", wrong.len(), queries.len(), wrong.join("\n"));
    assert!(ignored > queries.len() / 4, "git ignored only {ignored} of {}", queries.len());
}

/// Each in its own repo: an excluded folder from one would hide the next one's paths.
#[test]
fn the_matcher_agrees_with_git_on_a_double_star_after_a_literal_head() {
    let cases: [(&str, &str, &[&str]); 4] = [
        (".gitignore", "b**//\n", &["b/x", "bx/y", "c/b/x"]),
        (".gitignore", "/A**/[[:lower:]]\n", &["ab/cd/e", "aX", "a1", "c/ab"]),
        (".gitignore", "x**/y\n", &["xa/b/y", "x/y", "xy", "c/xa/y"]),
        ("ab/a/.gitignore", "\u{c9}**/* \n", &["ab/a/\u{c9}x", "ab/a/\u{e9}x", "ab/a/\u{c9}"]),
    ];
    for (file, rules, paths) in cases {
        let repo = scratch_repo(&[(file.to_string(), rules.as_bytes().to_vec())]);
        let queries = with_variants(repo.path(), paths.iter().map(|p| p.to_string()));
        let (wrong, ignored) = compare(repo.path(), &queries);
        assert!(wrong.is_empty(), "{rules:?}: {} of {} disagree:\n{}", wrong.len(), queries.len(), wrong.join("\n"));
        assert!(ignored > 0, "{rules:?}: git ignored none of {}", queries.len());
    }
}

struct Rng(u64);

impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % n as u64) as usize
    }
}

/// Rules stitched from pieces that each change how a line reads, in nested files.
#[test]
fn the_matcher_agrees_with_git_on_generated_rules() {
    let tokens = ["a", "b", "A", "ab", "*", "**", "?", "/", "[ab]", "[!a]", "[A-b]", "\\*", ".log", " ", "\u{e9}", "[[:upper:]]", "\\"];
    let names = ["a", "b", "A", "ab", "Ab", "x.log", "X.LOG", "c d", "\u{e9}", "\u{c9}"];
    let dirs = ["a", "b", "ab", "sub"];
    let mut rng = Rng(0x853c_49e6_748f_ea9b);
    let mut total = 0;
    let mut ignored = 0;
    for round in 0..12 {
        let rules = |rng: &mut Rng| -> Vec<u8> {
            let mut text = String::new();
            for _ in 0..1 + rng.below(5) {
                let mut line: String = (0..1 + rng.below(4)).map(|_| tokens[rng.below(tokens.len())]).collect();
                match rng.below(8) {
                    0 => line.insert(0, '!'),
                    1 => line.insert(0, '/'),
                    2 => line.push('/'),
                    3 => line.push_str(["  ", "\\ ", "\r"][rng.below(3)]),
                    _ => {}
                }
                text.push_str(&line);
                text.push('\n');
            }
            text.into_bytes()
        };
        let mut files = vec![(".gitignore".to_string(), rules(&mut rng))];
        files.push((format!("{}/.gitignore", dirs[rng.below(dirs.len())]), rules(&mut rng)));
        let paths: Vec<String> = (0..20)
            .map(|_| {
                let mut p: Vec<&str> = (0..rng.below(3)).map(|_| dirs[rng.below(dirs.len())]).collect();
                p.push(names[rng.below(names.len())]);
                p.join("/")
            })
            .collect();
        let repo = scratch_repo(&files);
        // A name both a folder and a file cannot be on disk: folders win.
        let folders: BTreeSet<String> = paths.iter().filter_map(|p| p.rsplit_once('/')).map(|(d, _)| d.to_ascii_lowercase()).collect();
        let paths: Vec<String> = paths.into_iter().filter(|p| !folders.iter().any(|f| f.starts_with(&p.to_ascii_lowercase()))).collect();
        let queries = with_variants(repo.path(), paths);
        let (wrong, by_git) = compare(repo.path(), &queries);
        assert!(wrong.is_empty(), "round {round} {files:?}: {} of {} disagree:\n{}", wrong.len(), queries.len(), wrong.join("\n"));
        total += queries.len();
        ignored += by_git;
    }
    assert!(ignored > total / 10 && ignored < total * 9 / 10, "git ignored {ignored} of {total}");
}

/// Reads the checkout without changing it: its `.gitignore` files and path lists.
#[test]
#[ignore = "reads the checkout named by NUC_ORACLE_REPO"]
fn the_matcher_agrees_with_git_on_every_path_of_a_checkout() {
    let repo = oracle_repo();
    let se = repo.as_path();
    let tracked = nul_list(&git(se, &["--no-optional-locks", "ls-files", "-z"]));
    let untracked = nul_list(&git(se, &["--no-optional-locks", "ls-files", "-z", "-o"]));
    let files: Vec<(String, Vec<u8>)> = tracked
        .iter()
        .filter(|p| p.rsplit('/').next() == Some(".gitignore"))
        .map(|p| (p.clone(), std::fs::read(se.join(p)).unwrap()))
        .collect();
    assert_eq!(files.len(), 5, "S:E's .gitignore files changed: {:?}", files.iter().map(|f| &f.0).collect::<Vec<_>>());
    // The verdicts the design read from git in the checkout itself.
    let edge = [
        ("Assets/Foo/obj/x.cs", false),
        ("Assets/Screenshots/a.png", true),
        ("Tools/atom_oracle/AtomOracle.csproj", false),
        ("Tools/atom_oracle/obj/x", true),
        (".claude/harness/state.json", true),
        (".claude/harness/rules.json", false),
        (".coord/dispatch-1.json", true),
        (".coord/dispatch-queue.json", false),
        ("LIBRARY/x", true),
        ("OBJ/y", true),
        ("Assets/x.LOG", true),
        ("Assets/\u{c9}.log", true),
        ("Assets/\u{e9}.meta", false),
    ];
    let repo = scratch_repo(&files);
    let mut load = |p: &str| Ok::<_, std::convert::Infallible>(std::fs::read(repo.path().join(p)).ok());
    for (path, expected) in edge {
        assert_eq!(Ignore::new().is_ignored(path, false, &mut load).unwrap(), expected, "{path}");
    }
    let queries =
        with_variants(repo.path(), tracked.iter().chain(&untracked).cloned().chain(edge.iter().map(|e| e.0.to_string())));
    let (wrong, ignored) = compare(repo.path(), &queries);
    eprintln!("{} queries ({} tracked, {} untracked), git ignored {ignored}", queries.len(), tracked.len(), untracked.len());
    assert!(wrong.is_empty(), "{} of {} disagree:\n{}", wrong.len(), queries.len(), wrong.iter().take(50).cloned().collect::<Vec<_>>().join("\n"));
    assert!(ignored > 60_000, "git ignored only {ignored}: Library/ alone should be most of the untracked paths");
}
