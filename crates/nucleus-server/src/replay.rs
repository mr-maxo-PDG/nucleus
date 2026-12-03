//! Replays a real git history through a real server, next to git, and measures how often
//! same-file send-backs would have happened. Reads git only; never writes to it.

use crate::client::Client;
use crate::proof::Server;
use crate::store::{sha256_hex, FileChange, LandRequest, Refusal, Store, TreeEntry, VerifyReport};
use crate::union::GitAttributes;
use anyhow::{anyhow, bail, ensure, Context, Result};
use serde::Serialize;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::time::Instant;

pub const GITLINK: &str = "160000";
pub const SYMLINK: &str = "120000";
pub const EXECUTABLE: &str = "100755";
pub const ABSENT: &str = "000000";
const LFS_POINTER_PREFIX: &[u8] = b"version https://git-lfs.github.com/spec/v1";
const LISTED_PATHS_CAP: usize = 200;
const LISTED_MISMATCHES_CAP: usize = 2000;
const TOP_FILES: usize = 30;
pub const PLANTED_PATH: &str = "nucleus-replay-planted.txt";

// ---- reading git ----

pub struct Git {
    dir: PathBuf,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RawChange {
    pub old_mode: String,
    pub new_mode: String,
    pub old_sha: String,
    pub new_sha: String,
    pub path: Vec<u8>,
}

#[derive(Clone, Debug)]
pub struct TreeItem {
    pub mode: String,
    pub sha: String,
    pub path: Vec<u8>,
}

#[derive(Clone, Debug)]
pub struct CommitInfo {
    pub parents: Vec<String>,
    pub author: String,
    pub message: String,
}

impl Git {
    pub fn new(dir: &Path) -> Self {
        Self { dir: dir.to_path_buf() }
    }

    pub fn command(&self) -> Command {
        let mut command = Command::new("git");
        // `git init` on a case-insensitive disk sets ignorecase, and fast-import then writes a
        // case-only rename as an edit of the old name.
        command.arg("--git-dir").arg(&self.dir).args(["-c", "core.ignorecase=false"]);
        command
    }

    pub fn output(&self, args: &[&str]) -> Result<Vec<u8>> {
        let out = self.command().args(args).output().with_context(|| format!("git {args:?}"))?;
        ensure!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
        Ok(out.stdout)
    }

    pub fn lines(&self, args: &[&str]) -> Result<Vec<String>> {
        let out = String::from_utf8(self.output(args)?)?;
        Ok(out.lines().map(str::to_string).collect())
    }

    /// Resolved once: the mirror keeps fetching while a run reads it.
    pub fn pin(&self, rev: &str) -> Result<String> {
        let spec = format!("{rev}^{{commit}}");
        let lines = self.lines(&["rev-parse", "--verify", &spec])?;
        lines.into_iter().next().ok_or_else(|| anyhow!("{rev} resolved to nothing"))
    }

    pub fn diff(&self, from: Option<&str>, to: &str) -> Result<Vec<RawChange>> {
        let out = match from {
            Some(from) => self.output(&["diff-tree", "-r", "-z", "--no-renames", from, to])?,
            None => self.output(&["diff-tree", "-r", "-z", "--no-renames", "--root", "--no-commit-id", to])?,
        };
        let mut tokens = out.split(|b| *b == 0).filter(|t| !t.is_empty());
        let mut changes = Vec::new();
        while let Some(header) = tokens.next() {
            let path = tokens.next().ok_or_else(|| anyhow!("raw diff ends after a header"))?;
            changes.push(parse_raw(header, path)?);
        }
        Ok(changes)
    }

    pub fn tree(&self, commit: &str) -> Result<Vec<TreeItem>> {
        let out = self.output(&["ls-tree", "-r", "-z", "--full-tree", commit])?;
        let mut items = Vec::new();
        for entry in out.split(|b| *b == 0).filter(|t| !t.is_empty()) {
            let tab = entry.iter().position(|b| *b == b'\t').ok_or_else(|| anyhow!("no tab in ls-tree"))?;
            let head = std::str::from_utf8(&entry[..tab])?;
            let fields: Vec<&str> = head.split(' ').collect();
            let [mode, _kind, sha] = fields[..] else { bail!("ls-tree said {head:?}") };
            items.push(TreeItem { mode: mode.into(), sha: sha.into(), path: entry[tab + 1..].to_vec() });
        }
        Ok(items)
    }

    /// Each non-merge commit's touched paths, each with whether the commit removes it,
    /// from one `diff-tree --stdin` stream.
    fn touched(&self, commits: &[String]) -> Result<HashMap<String, Vec<(Vec<u8>, bool)>>> {
        let mut child = self
            .command()
            .args(["diff-tree", "--stdin", "-r", "-z", "--no-renames", "--root"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        let mut stdin = child.stdin.take().ok_or_else(|| anyhow!("no stdin"))?;
        let stdout = child.stdout.take().ok_or_else(|| anyhow!("no stdout"))?;
        let input = commits.join("\n") + "\n";
        // A separate writer: git blocks on a full stdout pipe while this side would block on stdin.
        let writer = std::thread::spawn(move || stdin.write_all(input.as_bytes()));

        let mut touched: HashMap<String, Vec<(Vec<u8>, bool)>> = HashMap::new();
        let mut reader = BufReader::new(stdout);
        let mut current: Option<String> = None;
        let mut token = Vec::new();
        loop {
            token.clear();
            if reader.read_until(0, &mut token)? == 0 {
                break;
            }
            if token.last() == Some(&0) {
                token.pop();
            }
            if token.is_empty() {
                continue;
            }
            if token[0] == b':' {
                let mut path = Vec::new();
                reader.read_until(0, &mut path)?;
                ensure!(path.pop() == Some(0), "raw diff ends after a header");
                let removes = parse_raw(&token, &path)?.new_mode == ABSENT;
                let commit = current.as_ref().ok_or_else(|| anyhow!("a diff before any commit id"))?;
                touched.entry(commit.clone()).or_default().push((path, removes));
            } else {
                current = Some(String::from_utf8(token.clone())?);
            }
        }
        writer.join().map_err(|_| anyhow!("writer panicked"))??;
        ensure!(child.wait()?.success(), "git diff-tree --stdin failed");
        Ok(touched)
    }

    fn sizes(&self, shas: &[String]) -> Result<u64> {
        let mut child = self
            .command()
            .args(["cat-file", "--batch-check"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        let mut stdin = child.stdin.take().ok_or_else(|| anyhow!("no stdin"))?;
        let stdout = child.stdout.take().ok_or_else(|| anyhow!("no stdout"))?;
        let input = shas.join("\n") + "\n";
        let writer = std::thread::spawn(move || stdin.write_all(input.as_bytes()));
        let mut total = 0u64;
        for line in BufReader::new(stdout).lines() {
            let line = line?;
            let fields: Vec<&str> = line.split(' ').collect();
            let [_, _, size] = fields[..] else { bail!("cat-file said {line:?}") };
            total += size.parse::<u64>()?;
        }
        writer.join().map_err(|_| anyhow!("writer panicked"))??;
        ensure!(child.wait()?.success(), "git cat-file --batch-check failed");
        Ok(total)
    }
}

fn parse_raw(header: &[u8], path: &[u8]) -> Result<RawChange> {
    let head = std::str::from_utf8(header)?;
    let fields: Vec<&str> = head.trim_start_matches(':').split(' ').collect();
    let [old_mode, new_mode, old_sha, new_sha, _status] = fields[..] else {
        bail!("raw diff said {head:?}")
    };
    Ok(RawChange {
        old_mode: old_mode.into(),
        new_mode: new_mode.into(),
        old_sha: old_sha.into(),
        new_sha: new_sha.into(),
        path: path.to_vec(),
    })
}

pub struct CatFile {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: BufReader<ChildStdout>,
}

impl CatFile {
    pub fn open(git: &Git) -> Result<Self> {
        let mut child = git
            .command()
            .args(["cat-file", "--batch"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        let stdin = child.stdin.take();
        let stdout = BufReader::new(child.stdout.take().ok_or_else(|| anyhow!("no stdout"))?);
        Ok(Self { child, stdin, stdout })
    }

    pub fn read(&mut self, id: &str) -> Result<Vec<u8>> {
        let stdin = self.stdin.as_mut().ok_or_else(|| anyhow!("no stdin"))?;
        writeln!(stdin, "{id}")?;
        stdin.flush()?;
        let mut header = String::new();
        self.stdout.read_line(&mut header)?;
        let fields: Vec<&str> = header.trim_end().split(' ').collect();
        let [_, _, size] = fields[..] else { bail!("cat-file said {header:?} for {id}") };
        let mut bytes = vec![0u8; size.parse::<usize>()? + 1];
        self.stdout.read_exact(&mut bytes)?;
        bytes.pop();
        Ok(bytes)
    }

    pub fn commit(&mut self, id: &str) -> Result<CommitInfo> {
        parse_commit(&self.read(id)?)
    }
}

impl Drop for CatFile {
    fn drop(&mut self) {
        drop(self.stdin.take());
        let _ = self.child.wait();
    }
}

fn parse_commit(bytes: &[u8]) -> Result<CommitInfo> {
    let text = String::from_utf8_lossy(bytes);
    let (head, message) = text.split_once("\n\n").unwrap_or((&text, ""));
    let mut parents = Vec::new();
    let mut author = String::new();
    for line in head.lines() {
        if let Some(parent) = line.strip_prefix("parent ") {
            parents.push(parent.to_string());
        } else if let Some(rest) = line.strip_prefix("author ") {
            // The last two fields are the timestamp and its zone.
            let fields: Vec<&str> = rest.rsplitn(3, ' ').collect();
            author = fields.last().copied().unwrap_or(rest).to_string();
        }
    }
    Ok(CommitInfo { parents, author, message: message.to_string() })
}

// ---- phase 1: exact replay ----

pub struct ExactOptions {
    pub server: PathBuf,
    pub data: PathBuf,
    pub checkpoint_every: usize,
    pub sample: usize,
    pub seed: u64,
    pub limit: Option<usize>,
    pub max_bytes: u64,
    /// After this 1-based commit, land one extra line git does not have.
    pub plant_at: Option<usize>,
    /// Before the read-back, damage one sampled file on the server's disk.
    pub plant_corrupt: bool,
}

#[derive(Debug, Default, Serialize)]
pub struct Unrepresentable {
    pub treatment: BTreeMap<&'static str, &'static str>,
    pub symlink_changes: usize,
    pub symlink_paths_at_tip: Vec<String>,
    pub gitlink_changes: usize,
    pub gitlink_paths_at_tip: Vec<String>,
    pub executable_changes: usize,
    pub executable_paths_at_tip: Vec<String>,
    /// Lines whose only effect in git was a mode change; the server records the same bytes with the new bit.
    pub mode_only_changes: usize,
    pub non_utf8_paths: Vec<String>,
    pub lfs_pointers_at_tip: usize,
}

#[derive(Debug, Serialize)]
pub struct RefusalRecord {
    pub index: usize,
    pub commit: String,
    pub kind: String,
    pub paths: Vec<String>,
    pub paths_in_change: usize,
    pub detail: serde_json::Value,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Mismatch {
    pub path: String,
    pub kind: &'static str,
    pub git_sha256: Option<String>,
    pub server_sha256: Option<String>,
    pub git_executable: Option<bool>,
    pub server_executable: Option<bool>,
}

#[derive(Debug, Serialize)]
pub struct MismatchRecord {
    pub when: &'static str,
    pub index: usize,
    pub commit: String,
    pub number: i64,
    #[serde(flatten)]
    pub mismatch: Mismatch,
}

#[derive(Debug, Serialize)]
pub struct Checkpoint {
    pub index: usize,
    pub commit: String,
    pub number: i64,
    pub files: usize,
    pub mismatches: usize,
}

#[derive(Debug, Default, Serialize)]
pub struct ReadBack {
    pub seed: u64,
    pub files: usize,
    pub bytes: u64,
    pub mismatches: Vec<String>,
}

#[derive(Debug, Default, Serialize)]
pub struct LargestFile {
    pub path: String,
    pub bytes: u64,
    pub commit: String,
}

#[derive(Debug, Default, Serialize)]
pub struct DiskUse {
    pub apparent_bytes: u64,
    pub allocated_bytes: u64,
}

#[derive(Debug, Default, Serialize)]
pub struct DiskReport {
    pub server_total: DiskUse,
    pub server_files: DiskUse,
    pub git_pack_files_bytes: u64,
    /// `rev-list --objects --disk-usage`: only what the pinned commit reaches, all parents.
    pub git_reachable_bytes: u64,
    /// The same with `--first-parent`, the like-for-like figure for what was replayed.
    pub git_first_parent_bytes: u64,
}

#[derive(Debug, Default, Serialize)]
pub struct ExactReport {
    pub commits_planned: usize,
    pub commits_landed: usize,
    pub lines_on_log: i64,
    pub planned_blob_bytes: u64,
    pub blobs_uploaded: usize,
    pub bytes_uploaded: u64,
    pub file_changes_sent: usize,
    pub refusals_by_kind: BTreeMap<String, usize>,
    pub refusals: Vec<RefusalRecord>,
    pub checkpoints: Vec<Checkpoint>,
    pub historical_checkpoints_rechecked: usize,
    pub mismatches_total: usize,
    pub mismatches: Vec<MismatchRecord>,
    pub tip: Option<String>,
    pub tip_files_compared: usize,
    pub tip_bytes_rehashed: u64,
    pub read_back: ReadBack,
    pub unrepresentable: Unrepresentable,
    pub land_p50_ms: f64,
    pub land_p99_ms: f64,
    pub land_max_ms: f64,
    pub land_total_ms: f64,
    pub upload_total_ms: f64,
    pub compare_total_ms: f64,
    pub total_ms: f64,
    pub largest_file_landed: LargestFile,
    pub largest_file_at_tip: LargestFile,
    pub largest_landing_files: usize,
    pub disk: DiskReport,
    pub verify: Option<VerifyReport>,
    pub planted: Vec<String>,
    pub aborted: Option<String>,
}

#[derive(Clone)]
struct Hashed {
    sha256: String,
    size: u64,
}

fn lossy(path: &[u8]) -> String {
    String::from_utf8_lossy(path).into_owned()
}

fn is_blob_mode(mode: &str) -> bool {
    mode != GITLINK && mode != ABSENT
}

/// What one git diff entry means to a server that only stores bytes per path.
/// `Some(Some(sha1))` writes that blob, `Some(None)` removes the path, `None` sends nothing.
pub fn server_effect(change: &RawChange) -> Option<Option<&str>> {
    if is_blob_mode(&change.new_mode) {
        Some(Some(&change.new_sha))
    } else if is_blob_mode(&change.old_mode) {
        Some(None)
    } else {
        None
    }
}

/// Path to (sha256 of the contents, git mode 100755).
pub type GitFiles = BTreeMap<String, (String, bool)>;

pub fn compare_trees(git: &GitFiles, server: &[TreeEntry]) -> Vec<Mismatch> {
    let on_server: BTreeMap<&str, &TreeEntry> = server.iter().map(|e| (e.path.as_str(), e)).collect();
    let mut found = Vec::new();
    for (path, (sha, exec)) in git {
        let mismatch = |kind, theirs: Option<&TreeEntry>| Mismatch {
            path: path.clone(),
            kind,
            git_sha256: Some(sha.clone()),
            server_sha256: theirs.map(|t| t.sha256.clone()),
            git_executable: Some(*exec),
            server_executable: theirs.map(|t| t.executable),
        };
        match on_server.get(path.as_str()) {
            None => found.push(mismatch("missing_on_server", None)),
            Some(theirs) if theirs.sha256 != *sha => found.push(mismatch("hash_differs", Some(theirs))),
            Some(theirs) if theirs.executable != *exec => found.push(mismatch("mode_differs", Some(theirs))),
            Some(_) => {}
        }
    }
    for entry in server {
        if !git.contains_key(&entry.path) {
            found.push(Mismatch {
                path: entry.path.clone(),
                kind: "extra_on_server",
                git_sha256: None,
                server_sha256: Some(entry.sha256.clone()),
                git_executable: None,
                server_executable: Some(entry.executable),
            });
        }
    }
    found
}

struct Tree {
    files: GitFiles,
    sha1_by_path: BTreeMap<String, String>,
    bytes: u64,
    largest: (u64, String),
}

// Gitlinks have no blob in this repository, so they are absent from both sides.
fn git_tree(git: &Git, commit: &str, memo: &mut HashMap<String, Hashed>, cat: &mut CatFile) -> Result<Tree> {
    let mut tree = Tree {
        files: BTreeMap::new(),
        sha1_by_path: BTreeMap::new(),
        bytes: 0,
        largest: (0, String::new()),
    };
    for item in git.tree(commit)? {
        if item.mode == GITLINK {
            continue;
        }
        let hashed = match memo.get(&item.sha) {
            Some(known) => known.clone(),
            None => {
                let bytes = cat.read(&item.sha)?;
                let hashed = Hashed { sha256: sha256_hex(&bytes), size: bytes.len() as u64 };
                memo.insert(item.sha.clone(), hashed.clone());
                hashed
            }
        };
        let path = lossy(&item.path);
        tree.bytes += hashed.size;
        if hashed.size >= tree.largest.0 {
            tree.largest = (hashed.size, path.clone());
        }
        tree.sha1_by_path.insert(path.clone(), item.sha);
        tree.files.insert(path, (hashed.sha256, item.mode == EXECUTABLE));
    }
    Ok(tree)
}

struct Planned {
    sha: String,
    info: CommitInfo,
    changes: Vec<RawChange>,
}

fn refusal_record(index: usize, commit: &str, files: &[FileChange], refusal: &Refusal) -> Result<RefusalRecord> {
    let detail = serde_json::to_value(refusal)?;
    let kind = detail["error"].as_str().unwrap_or("unknown").to_string();
    let named: Vec<String> = match refusal {
        Refusal::Moved { moved, .. } => moved.iter().map(|m| m.path.clone()).collect(),
        Refusal::PathClash { clashes, .. } => {
            clashes.iter().flat_map(|c| [c.path.clone(), c.with.clone()]).collect()
        }
        _ => files.iter().take(LISTED_PATHS_CAP).map(|f| f.path.clone()).collect(),
    };
    Ok(RefusalRecord { index, commit: commit.into(), kind, paths: named, paths_in_change: files.len(), detail })
}

fn percentile_ms(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    sorted[((sorted.len() - 1) as f64 * p).round() as usize]
}

fn ms(since: Instant) -> f64 {
    since.elapsed().as_secs_f64() * 1000.0
}

// A small seeded generator, so a sample can be reproduced from the seed in the results.
struct XorShift(u64);
impl XorShift {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
}

fn sample_paths(tree: &Tree, n: usize, seed: u64) -> Vec<String> {
    let mut paths: Vec<String> = tree.files.keys().cloned().collect();
    let mut rng = XorShift(seed | 1);
    let take = n.min(paths.len());
    for i in 0..take {
        let j = i + (rng.next() % (paths.len() - i) as u64) as usize;
        paths.swap(i, j);
    }
    paths.truncate(take);
    if !tree.largest.1.is_empty() && !paths.contains(&tree.largest.1) {
        paths.push(tree.largest.1.clone());
    }
    paths
}

fn record_mismatches(report: &mut ExactReport, when: &'static str, index: usize, commit: &str, number: i64, found: Vec<Mismatch>) {
    report.mismatches_total += found.len();
    for mismatch in found {
        if report.mismatches.len() < LISTED_MISMATCHES_CAP {
            report.mismatches.push(MismatchRecord { when, index, commit: commit.into(), number, mismatch });
        }
    }
}

fn disk_use(dir: &Path) -> Result<DiskUse> {
    let mut total = DiskUse::default();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            let meta = entry.metadata()?;
            if meta.is_dir() {
                stack.push(entry.path());
            } else {
                total.apparent_bytes += meta.len();
                #[cfg(unix)]
                {
                    use std::os::unix::fs::MetadataExt;
                    total.allocated_bytes += meta.blocks() * 512;
                }
                #[cfg(not(unix))]
                {
                    total.allocated_bytes += meta.len();
                }
            }
        }
    }
    Ok(total)
}

fn git_disk_usage(git: &Git, args: &[&str]) -> Result<u64> {
    let lines = git.lines(args)?;
    let first = lines.first().ok_or_else(|| anyhow!("no output from git {args:?}"))?;
    Ok(first.trim().parse()?)
}

fn pack_bytes(git: &Git) -> Result<u64> {
    let mut total = 0;
    for entry in fs::read_dir(git.dir.join("objects").join("pack"))? {
        let entry = entry?;
        if entry.path().extension().is_some_and(|e| e == "pack") {
            total += entry.metadata()?.len();
        }
    }
    Ok(total)
}

/// `save` runs at every checkpoint, so a run that dies keeps what it measured.
pub fn exact_replay(git: &Git, tip: &str, options: &ExactOptions, save: &mut dyn FnMut(&ExactReport) -> Result<()>) -> ExactReport {
    let mut report = ExactReport::default();
    if let Err(e) = run_exact(git, tip, options, &mut report, save) {
        report.aborted = Some(format!("{e:#}"));
    }
    report
}

fn run_exact(
    git: &Git,
    tip: &str,
    options: &ExactOptions,
    report: &mut ExactReport,
    save: &mut dyn FnMut(&ExactReport) -> Result<()>,
) -> Result<()> {
    let started = Instant::now();
    report.unrepresentable.treatment = BTreeMap::from([
        ("symlink", "stored as a regular file holding the link target; a checkout gets text, not a link"),
        ("submodule", "not stored and left out of the comparison on both sides; a blob replaced by one is removed"),
        ("executable", "stored as a flag per path and compared at every check"),
        ("non_utf8_path", "cannot travel in JSON, so not sent; it then shows as missing_on_server"),
    ]);

    let mut cat = CatFile::open(git)?;
    let mut order = git.lines(&["rev-list", "--first-parent", "--reverse", tip])?;
    if let Some(limit) = options.limit {
        order.truncate(limit);
    }
    ensure!(!order.is_empty(), "{tip} has no commits");
    let last_commit = order[order.len() - 1].clone();
    report.tip = Some(last_commit.clone());
    report.commits_planned = order.len();

    let mut planned = Vec::with_capacity(order.len());
    let mut unique_blobs = HashSet::new();
    for sha in order {
        let info = cat.commit(&sha)?;
        let changes = git.diff(info.parents.first().map(String::as_str), &sha)?;
        for change in &changes {
            if let Some(Some(blob)) = server_effect(change) {
                unique_blobs.insert(blob.to_string());
            }
        }
        planned.push(Planned { sha, info, changes });
    }
    let unique: Vec<String> = unique_blobs.into_iter().collect();
    report.planned_blob_bytes = git.sizes(&unique)?;
    ensure!(
        report.planned_blob_bytes <= options.max_bytes,
        "stopped before landing: the replay needs {} bytes of file contents, over the limit of {}",
        report.planned_blob_bytes,
        options.max_bytes
    );

    fs::create_dir_all(&options.data)?;
    let mut server = Server::start(&options.server, &options.data)?;
    let client = Client::new(&server.addr);

    let mut memo: HashMap<String, Hashed> = HashMap::new();
    let mut uploaded: HashSet<String> = HashSet::new();
    let mut latest = 0i64;
    let mut land_times = Vec::with_capacity(planned.len());
    let (mut upload_ms, mut compare_ms) = (0.0, 0.0);
    let mut checkpoints_made: Vec<(usize, String, i64)> = Vec::new();
    let every = options.checkpoint_every.max(1);
    let total = planned.len();

    for (zero, commit) in planned.iter().enumerate() {
        let index = zero + 1;
        let mut files = Vec::with_capacity(commit.changes.len());
        for change in &commit.changes {
            count_unrepresentable(change, &mut report.unrepresentable);
            let Some(effect) = server_effect(change) else { continue };
            let Ok(path) = std::str::from_utf8(&change.path) else {
                report.unrepresentable.non_utf8_paths.push(lossy(&change.path));
                continue;
            };
            let sha256 = match effect {
                None => None,
                Some(blob) => {
                    let began = Instant::now();
                    let hashed = if uploaded.contains(blob) {
                        memo[blob].clone()
                    } else {
                        let bytes = cat.read(blob)?;
                        let sha256 = client.put_file(&bytes).with_context(|| format!("uploading {path} at {}", commit.sha))?;
                        let hashed = Hashed { sha256, size: bytes.len() as u64 };
                        memo.insert(blob.to_string(), hashed.clone());
                        uploaded.insert(blob.to_string());
                        report.blobs_uploaded += 1;
                        report.bytes_uploaded += hashed.size;
                        ensure!(report.bytes_uploaded <= options.max_bytes, "stopped: uploads passed the limit of {}", options.max_bytes);
                        hashed
                    };
                    upload_ms += ms(began);
                    if hashed.size >= report.largest_file_landed.bytes {
                        report.largest_file_landed =
                            LargestFile { path: path.into(), bytes: hashed.size, commit: commit.sha.clone() };
                    }
                    Some(hashed.sha256)
                }
            };
            let executable = sha256.is_some() && change.new_mode == EXECUTABLE;
            files.push(FileChange { path: path.into(), sha256, executable, union_merged_from: None });
        }
        report.file_changes_sent += files.len();
        report.largest_landing_files = report.largest_landing_files.max(files.len());

        let request = LandRequest {
            built_on: latest,
            author: commit.info.author.clone(),
            why: commit.info.message.clone(),
            files: files.clone(),
            request_id: Some(commit.sha.clone()),
            require_latest: false,
        };
        let began = Instant::now();
        let answer = client.land(&request).with_context(|| format!("landing {}", commit.sha))?;
        land_times.push(ms(began));
        match answer {
            Ok(landed) => {
                latest = landed.number;
                report.commits_landed += 1;
            }
            Err(refusal) => {
                let record = refusal_record(index, &commit.sha, &files, &refusal)?;
                *report.refusals_by_kind.entry(record.kind.clone()).or_default() += 1;
                report.refusals.push(record);
            }
        }

        if options.plant_at == Some(index) {
            let entries = client.tree(latest)?.map_err(|r| anyhow!("{r:?}"))?;
            let victim = entries.first().ok_or_else(|| anyhow!("nothing to plant over"))?;
            let sha256 = client.put_file(format!("planted over {}\n", victim.path).as_bytes())?;
            // A rewrite alone can be overwritten by a later commit before the next check;
            // the added path stays wrong until the tip.
            let plant = LandRequest {
                built_on: latest,
                author: "nucleus-replay".into(),
                why: "planted mismatch".into(),
                files: vec![
                    FileChange::put(victim.path.clone(), sha256.clone(), victim.executable),
                    FileChange::put(PLANTED_PATH, sha256, false),
                ],
                request_id: None,
                require_latest: false,
            };
            latest = client.land(&plant)?.map_err(|r| anyhow!("{r:?}"))?.number;
            report.planted.push(format!("line {latest} rewrites {} and adds {PLANTED_PATH} after commit {index}", victim.path));
        }

        if index % every == 0 || index == total {
            let began = Instant::now();
            let tree = git_tree(git, &commit.sha, &mut memo, &mut cat)?;
            let on_server = client.tree(latest)?.map_err(|r| anyhow!("{r:?}"))?;
            let found = compare_trees(&tree.files, &on_server);
            report.checkpoints.push(Checkpoint {
                index,
                commit: commit.sha.clone(),
                number: latest,
                files: tree.files.len(),
                mismatches: found.len(),
            });
            record_mismatches(report, "after_landing", index, &commit.sha, latest, found);
            checkpoints_made.push((index, commit.sha.clone(), latest));
            compare_ms += ms(began);
            println!(
                "commit {index}/{total} line {latest} refusals {} mismatches {} uploaded {} bytes",
                report.refusals.len(),
                report.mismatches_total,
                report.bytes_uploaded
            );
            std::io::stdout().flush()?;
            report.land_total_ms = land_times.iter().sum();
            report.upload_total_ms = upload_ms;
            report.compare_total_ms = compare_ms;
            report.total_ms = ms(started);
            save(report)?;
        }
    }

    // Separate hashing with no memo, so the tip check does not trust what the landings computed.
    let mut fresh_memo = HashMap::new();
    let mut fresh_cat = CatFile::open(git)?;
    let tip_tree = git_tree(git, &last_commit, &mut fresh_memo, &mut fresh_cat)?;
    let on_server = client.tree(latest)?.map_err(|r| anyhow!("{r:?}"))?;
    let found = compare_trees(&tip_tree.files, &on_server);
    record_mismatches(report, "tip_rehashed", total, &last_commit, latest, found);
    report.tip_files_compared = tip_tree.files.len();
    report.tip_bytes_rehashed = tip_tree.bytes;
    report.largest_file_at_tip =
        LargestFile { path: tip_tree.largest.1.clone(), bytes: tip_tree.largest.0, commit: last_commit.clone() };
    record_tip_modes(git, &last_commit, &mut fresh_cat, &mut report.unrepresentable)?;

    // Each checkpoint again, now through `at`: the log must still answer for the past.
    for (index, commit, number) in &checkpoints_made {
        let tree = git_tree(git, commit, &mut memo, &mut cat)?;
        let on_server = client.tree(*number)?.map_err(|r| anyhow!("{r:?}"))?;
        let found = compare_trees(&tree.files, &on_server);
        record_mismatches(report, "historical", *index, commit, *number, found);
        report.historical_checkpoints_rechecked += 1;
    }

    let sample = sample_paths(&tip_tree, options.sample, options.seed);
    report.read_back.seed = options.seed;
    if options.plant_corrupt {
        let path = sample.first().ok_or_else(|| anyhow!("nothing sampled to corrupt"))?;
        let sha = &tip_tree.files[path].0;
        let blob = options.data.join("files").join(&sha[..2]).join(sha);
        let mut bytes = fs::read(&blob)?;
        match bytes.first_mut() {
            Some(first) => *first ^= 0xff,
            None => bytes.push(0),
        }
        fs::write(&blob, bytes)?;
        report.planted.push(format!("damaged the stored contents of {path}"));
    }
    for path in &sample {
        let expected = fresh_cat.read(&tip_tree.sha1_by_path[path])?;
        report.read_back.files += 1;
        report.read_back.bytes += expected.len() as u64;
        // Damaged contents fail to decompress, which arrives as an error rather than a refusal.
        match client.read(path, None) {
            Ok(Ok(bytes)) if bytes == expected => {}
            Ok(Ok(bytes)) => report.read_back.mismatches.push(format!(
                "{path}: {} bytes from the server, {} from git",
                bytes.len(),
                expected.len()
            )),
            Ok(Err(refusal)) => report.read_back.mismatches.push(format!("{path}: {refusal:?}")),
            Err(e) => report.read_back.mismatches.push(format!("{path}: {e:#}")),
        }
    }

    report.lines_on_log = client.latest()?;
    server.kill()?;

    report.disk = DiskReport {
        server_total: disk_use(&options.data)?,
        server_files: disk_use(&options.data.join("files"))?,
        git_pack_files_bytes: pack_bytes(git)?,
        git_reachable_bytes: git_disk_usage(git, &["rev-list", "--objects", "--disk-usage", tip])?,
        git_first_parent_bytes: git_disk_usage(git, &["rev-list", "--objects", "--first-parent", "--disk-usage", tip])?,
    };
    report.verify = Some(Store::open_existing(&options.data)?.verify(true)?);

    land_times.sort_by(f64::total_cmp);
    report.land_p50_ms = percentile_ms(&land_times, 0.50);
    report.land_p99_ms = percentile_ms(&land_times, 0.99);
    report.land_max_ms = land_times.last().copied().unwrap_or(0.0);
    report.land_total_ms = land_times.iter().sum();
    report.upload_total_ms = upload_ms;
    report.compare_total_ms = compare_ms;
    report.total_ms = ms(started);
    Ok(())
}

fn count_unrepresentable(change: &RawChange, out: &mut Unrepresentable) {
    match change.new_mode.as_str() {
        SYMLINK => out.symlink_changes += 1,
        GITLINK => out.gitlink_changes += 1,
        EXECUTABLE => out.executable_changes += 1,
        _ => {}
    }
    if change.old_mode != change.new_mode && change.old_sha == change.new_sha {
        out.mode_only_changes += 1;
    }
}

fn record_tip_modes(git: &Git, commit: &str, cat: &mut CatFile, out: &mut Unrepresentable) -> Result<()> {
    for item in git.tree(commit)? {
        let path = lossy(&item.path);
        match item.mode.as_str() {
            SYMLINK => out.symlink_paths_at_tip.push(path),
            GITLINK => out.gitlink_paths_at_tip.push(path),
            EXECUTABLE => out.executable_paths_at_tip.push(path),
            _ => {}
        }
        if item.mode != GITLINK && cat.read(&item.sha)?.starts_with(LFS_POINTER_PREFIX) {
            out.lfs_pointers_at_tip += 1;
        }
    }
    Ok(())
}

// ---- phase 2: how often would same-file send-backs have happened ----

/// One commit in a chosen order. `parents` index earlier nodes; a merge touches nothing.
#[derive(Clone, Debug, Default)]
pub struct Node {
    pub parents: Vec<usize>,
    pub files: Vec<u32>,
    /// The subset of `files` this commit removes.
    pub removes: Vec<u32>,
    /// Committer time, seconds.
    pub time: i64,
}

impl Node {
    fn is_merge(&self) -> bool {
        self.parents.len() > 1
    }
}

/// Per node, the files that would send it back under each rule.
#[derive(Debug, Default)]
pub struct Conflicts {
    /// A file touched earlier in the order by a commit that is not an ancestor.
    pub ancestry: Vec<Vec<u32>>,
    /// A file touched later in the order than the commit's first parent: what the server's
    /// `built_on` check would see, since a number means "everything up to here".
    pub built_on: Vec<Vec<u32>>,
    /// A file touched by a non-ancestor between the parent's commit time and this commit's:
    /// as if work began when the parent was made and landed when the commit was made.
    pub window: Vec<Vec<u32>>,
}

pub fn find_conflicts(nodes: &[Node], file_count: usize) -> Result<Conflicts> {
    find_conflicts_under(nodes, &vec![false; file_count])
}

/// As `find_conflicts`, but a file marked in `union` is merged instead of sent back, as the
/// server does for `merge=union` paths, unless this commit removes it or the newest earlier
/// commit to touch it removed it.
pub fn find_conflicts_under(nodes: &[Node], union: &[bool]) -> Result<Conflicts> {
    let file_count = union.len();
    let mut last_removed = vec![false; file_count];
    let words = nodes.len() / 64 + 1;
    let mut ancestors = vec![0u64; nodes.len() * words];
    let mut touchers: Vec<Vec<u32>> = vec![Vec::new(); file_count];
    let mut out = Conflicts {
        ancestry: Vec::with_capacity(nodes.len()),
        built_on: Vec::with_capacity(nodes.len()),
        window: Vec::with_capacity(nodes.len()),
    };
    for (i, node) in nodes.iter().enumerate() {
        for &parent in &node.parents {
            ensure!(parent < i, "node {i} has parent {parent} later in the order");
            let (done, rest) = ancestors.split_at_mut(i * words);
            let from = &done[parent * words..(parent + 1) * words];
            let into = &mut rest[..words];
            for (a, b) in into.iter_mut().zip(from) {
                *a |= *b;
            }
            into[parent / 64] |= 1 << (parent % 64);
        }
        let mine = &ancestors[i * words..(i + 1) * words];
        let is_ancestor = |t: usize| mine[t / 64] >> (t % 64) & 1 == 1;
        let first_parent = node.parents.first().copied();
        let began = first_parent.map_or(i64::MIN, |p| nodes[p].time);

        let (mut by_ancestry, mut by_built_on, mut by_window) = (Vec::new(), Vec::new(), Vec::new());
        if !node.is_merge() {
            for &file in &node.files {
                if union[file as usize] && !node.removes.contains(&file) && !last_removed[file as usize] {
                    continue;
                }
                let list = &touchers[file as usize];
                if list.iter().rev().any(|&t| !is_ancestor(t as usize)) {
                    by_ancestry.push(file);
                }
                let newest = list.last().map(|&t| t as usize);
                let after_parent = match (newest, first_parent) {
                    (Some(t), Some(p)) => t > p,
                    (Some(_), None) => true,
                    (None, _) => false,
                };
                if after_parent {
                    by_built_on.push(file);
                }
                let in_window = |&t: &u32| {
                    let at = nodes[t as usize].time;
                    !is_ancestor(t as usize) && at > began && at <= node.time
                };
                if list.iter().rev().any(in_window) {
                    by_window.push(file);
                }
            }
            for &file in &node.files {
                touchers[file as usize].push(i as u32);
                last_removed[file as usize] = node.removes.contains(&file);
            }
        }
        out.ancestry.push(by_ancestry);
        out.built_on.push(by_built_on);
        out.window.push(by_window);
    }
    Ok(out)
}

#[derive(Debug, Serialize)]
pub struct FileBlame {
    pub path: String,
    /// Commits this file would have sent back.
    pub send_backs: usize,
    /// Of those, commits with no other conflicting file.
    pub only_cause: usize,
    pub touches: usize,
}

#[derive(Debug, Serialize)]
pub struct RuleResult {
    pub non_merge_commits: usize,
    pub refused: usize,
    pub rate: f64,
    pub files_blamed: usize,
    pub top_files: Vec<FileBlame>,
    pub refused_excluding_top: usize,
    pub rate_excluding_top: f64,
}

#[derive(Debug, Serialize)]
pub struct OrderResult {
    pub order: &'static str,
    pub ancestry_rule: RuleResult,
    pub built_on_rule: RuleResult,
    pub time_window_rule: RuleResult,
    /// The same three with `merge=union` paths merged instead of sent back.
    pub with_union_merge: UnionRules,
}

#[derive(Debug, Serialize)]
pub struct UnionRules {
    pub ancestry_rule: RuleResult,
    pub built_on_rule: RuleResult,
    pub time_window_rule: RuleResult,
}

#[derive(Debug, Serialize, Default)]
pub struct BranchLandings {
    pub merges: usize,
    pub merges_with_unrelated_histories: usize,
    pub refused: usize,
    pub rate_of_merges: f64,
    pub top_files: Vec<(String, usize)>,
    /// Refused when `merge=union` paths are merged unless a side removed them.
    pub refused_with_union_merge: usize,
    pub rate_of_merges_with_union_merge: f64,
}

#[derive(Debug, Serialize)]
pub struct SendbackReport {
    pub method: &'static str,
    pub commits_reachable: usize,
    pub merges: usize,
    pub non_merge_commits: usize,
    pub non_merge_commits_touching_nothing: usize,
    pub distinct_paths_touched: usize,
    pub file_touches: usize,
    /// The commit whose `.gitattributes` files decide `merge=union` for the whole history.
    pub union_attributes_from: String,
    pub union_paths_touched: usize,
    pub union_paths: Vec<String>,
    pub topological: OrderResult,
    pub date_order_sensitivity: OrderResult,
    pub all_merges_as_landings: BranchLandings,
    pub first_parent_merges_as_landings: BranchLandings,
    pub total_ms: f64,
}

pub const SENDBACK_METHOD: &str = "From git alone, no server. Each non-merge commit's touched paths come from \
git diff-tree --no-renames against its only parent (a root against nothing), so a rename is a delete and an add. \
Merges touch nothing but carry ancestry. The primary figure is topological.ancestry_rule: in git rev-list --topo-order \
--reverse, a commit is refused if a path it touches was touched by any earlier commit in that order that is not an \
ancestor of it; a commit counted as refused still counts as a toucher afterwards. built_on_rule is what the server's \
check would literally see if built_on were the first parent's position in the order. time_window_rule refuses a commit \
if a non-ancestor earlier in the order touched one of its paths between the commit time of its parent and its own, as if \
work began when the parent was made and landed when the commit was made, so read it in date order; committer times are \
rewritten by a rebase and come from several machines' clocks. date_order_sensitivity repeats all three in git rev-list --date-order. The merges_as_landings \
figures treat a merge as one change built on its merge base: refused if both sides changed a path since that base. \
The with_union_merge figures and the *_with_union_merge fields repeat these with the server's union rule: a path the \
pinned commit's .gitattributes files mark merge=union does not send a commit back unless the commit removes it or the \
newest earlier commit to touch it removed it (for merges, unless either side removed it). The pinned commit's \
attributes are applied to all of history. Binary contents and executable-bit conflicts, which also stop a union merge, \
are not modelled.";

fn summarise(nodes: &[Node], conflicts: &[Vec<u32>], paths: &[Vec<u8>]) -> RuleResult {
    let non_merge = nodes.iter().filter(|n| !n.is_merge()).count();
    let mut touches = vec![0usize; paths.len()];
    for node in nodes.iter().filter(|n| !n.is_merge()) {
        for &file in &node.files {
            touches[file as usize] += 1;
        }
    }
    let mut blamed = vec![0usize; paths.len()];
    let mut only = vec![0usize; paths.len()];
    let mut refused = 0;
    for files in conflicts.iter().filter(|c| !c.is_empty()) {
        refused += 1;
        for &file in files {
            blamed[file as usize] += 1;
        }
        if let [file] = files[..] {
            only[file as usize] += 1;
        }
    }
    let mut ranked: Vec<usize> = (0..paths.len()).filter(|&f| blamed[f] > 0).collect();
    let files_blamed = ranked.len();
    ranked.sort_by(|&a, &b| blamed[b].cmp(&blamed[a]).then_with(|| paths[a].cmp(&paths[b])));
    ranked.truncate(TOP_FILES);
    let excluded: HashSet<u32> = ranked.iter().map(|&f| f as u32).collect();
    let refused_excluding_top =
        conflicts.iter().filter(|c| c.iter().any(|f| !excluded.contains(f))).count();
    let rate = |n: usize| if non_merge == 0 { 0.0 } else { n as f64 / non_merge as f64 };
    RuleResult {
        non_merge_commits: non_merge,
        refused,
        rate: rate(refused),
        files_blamed,
        top_files: ranked
            .iter()
            .map(|&f| FileBlame {
                path: lossy(&paths[f]),
                send_backs: blamed[f],
                only_cause: only[f],
                touches: touches[f],
            })
            .collect(),
        refused_excluding_top,
        rate_excluding_top: rate(refused_excluding_top),
    }
}

#[allow(clippy::too_many_arguments)]
fn order_result(
    git: &Git,
    tip: &str,
    order: &'static str,
    flag: &str,
    ids: &HashMap<Vec<u8>, u32>,
    touched: &HashMap<String, Vec<(Vec<u8>, bool)>>,
    paths: &[Vec<u8>],
    union: &[bool],
) -> Result<OrderResult> {
    let lines = git.lines(&["rev-list", flag, "--reverse", "--parents", "--timestamp", tip])?;
    let mut position = HashMap::with_capacity(lines.len());
    let mut nodes = Vec::with_capacity(lines.len());
    for (i, line) in lines.iter().enumerate() {
        let mut fields = line.split(' ');
        let time: i64 = fields.next().ok_or_else(|| anyhow!("empty rev-list line"))?.parse()?;
        let sha = fields.next().ok_or_else(|| anyhow!("no sha in {line:?}"))?;
        let parents = fields
            .map(|p| position.get(p).copied().ok_or_else(|| anyhow!("{p} comes after its child {sha}")))
            .collect::<Result<Vec<usize>>>()?;
        let (mut files, mut removes) = (Vec::new(), Vec::new());
        if parents.len() <= 1 {
            for (path, removed) in touched.get(sha).map_or(&[][..], Vec::as_slice) {
                files.push(ids[path]);
                if *removed {
                    removes.push(ids[path]);
                }
            }
        }
        position.insert(sha.to_string(), i);
        nodes.push(Node { parents, files, removes, time });
    }
    let conflicts = find_conflicts(&nodes, paths.len())?;
    let merged = find_conflicts_under(&nodes, union)?;
    Ok(OrderResult {
        order,
        ancestry_rule: summarise(&nodes, &conflicts.ancestry, paths),
        built_on_rule: summarise(&nodes, &conflicts.built_on, paths),
        time_window_rule: summarise(&nodes, &conflicts.window, paths),
        with_union_merge: UnionRules {
            ancestry_rule: summarise(&nodes, &merged.ancestry, paths),
            built_on_rule: summarise(&nodes, &merged.built_on, paths),
            time_window_rule: summarise(&nodes, &merged.window, paths),
        },
    })
}

/// `merge=union` as the `.gitattributes` files of one commit declare it.
struct UnionRule {
    attributes: GitAttributes,
    files: HashMap<String, Vec<u8>>,
    known: HashMap<Vec<u8>, bool>,
}

impl UnionRule {
    fn at(git: &Git, commit: &str) -> Result<Self> {
        let mut cat = CatFile::open(git)?;
        let mut files = HashMap::new();
        for item in git.tree(commit)? {
            let named = item.path == b".gitattributes" || item.path.ends_with(b"/.gitattributes");
            if named && item.mode != GITLINK {
                files.insert(lossy(&item.path), cat.read(&item.sha)?);
            }
        }
        Ok(Self { attributes: GitAttributes::new(), files, known: HashMap::new() })
    }

    fn is_union(&mut self, path: &[u8]) -> bool {
        if let Some(&known) = self.known.get(path) {
            return known;
        }
        let files = &self.files;
        let answer = match std::str::from_utf8(path) {
            Ok(path) => {
                let mut load = |f: &str| -> Result<Option<Vec<u8>>, std::convert::Infallible> { Ok(files.get(f).cloned()) };
                match self.attributes.merge_is_union(path, &mut load) {
                    Ok(answer) => answer,
                    Err(never) => match never {},
                }
            }
            Err(_) => false,
        };
        self.known.insert(path.to_vec(), answer);
        answer
    }
}

fn merges_as_landings(git: &Git, merges: &[String], rule: &mut UnionRule) -> Result<BranchLandings> {
    let mut cat = CatFile::open(git)?;
    let mut out = BranchLandings::default();
    let mut blame: BTreeMap<String, usize> = BTreeMap::new();
    for sha in merges {
        let info = cat.commit(sha)?;
        out.merges += 1;
        let mut overlap = HashSet::new();
        let mut not_mergeable = false;
        let mine = &info.parents[0];
        for theirs in &info.parents[1..] {
            let base = git.command().args(["merge-base", mine, theirs]).output()?;
            let base = String::from_utf8(base.stdout)?;
            let Some(base) = base.lines().next().filter(|b| !b.is_empty()) else {
                out.merges_with_unrelated_histories += 1;
                continue;
            };
            let side: HashMap<Vec<u8>, bool> = git
                .diff(Some(base), mine)?
                .into_iter()
                .map(|c| (c.path, c.new_mode == ABSENT))
                .collect();
            for change in git.diff(Some(base), theirs)? {
                if let Some(&mine_removes) = side.get(&change.path) {
                    let removed = mine_removes || change.new_mode == ABSENT;
                    if removed || !rule.is_union(&change.path) {
                        not_mergeable = true;
                    }
                    overlap.insert(lossy(&change.path));
                }
            }
        }
        if !overlap.is_empty() {
            out.refused += 1;
        }
        if not_mergeable {
            out.refused_with_union_merge += 1;
        }
        for path in overlap {
            *blame.entry(path).or_default() += 1;
        }
    }
    let rate = |n: usize| if out.merges == 0 { 0.0 } else { n as f64 / out.merges as f64 };
    out.rate_of_merges = rate(out.refused);
    out.rate_of_merges_with_union_merge = rate(out.refused_with_union_merge);
    let mut ranked: Vec<(String, usize)> = blame.into_iter().collect();
    ranked.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    ranked.truncate(TOP_FILES);
    out.top_files = ranked;
    Ok(out)
}

pub fn sendbacks(git: &Git, tip: &str) -> Result<SendbackReport> {
    let started = Instant::now();
    let all = git.lines(&["rev-list", "--topo-order", tip])?;
    let non_merge = git.lines(&["rev-list", "--no-merges", tip])?;
    let touched = git.touched(&non_merge)?;

    let mut ids: HashMap<Vec<u8>, u32> = HashMap::new();
    let mut paths: Vec<Vec<u8>> = Vec::new();
    let mut file_touches = 0;
    for list in touched.values() {
        for (path, _) in list {
            file_touches += 1;
            if !ids.contains_key(path) {
                ids.insert(path.clone(), paths.len() as u32);
                paths.push(path.clone());
            }
        }
    }

    let mut rule = UnionRule::at(git, tip)?;
    let union: Vec<bool> = paths.iter().map(|p| rule.is_union(p)).collect();
    let mut union_paths: Vec<String> =
        paths.iter().zip(&union).filter(|(_, u)| **u).map(|(p, _)| lossy(p)).collect();
    union_paths.sort();
    let union_paths_touched = union_paths.len();
    union_paths.truncate(LISTED_PATHS_CAP);

    Ok(SendbackReport {
        method: SENDBACK_METHOD,
        commits_reachable: all.len(),
        merges: all.len() - non_merge.len(),
        non_merge_commits: non_merge.len(),
        non_merge_commits_touching_nothing: non_merge.len() - touched.len(),
        distinct_paths_touched: paths.len(),
        file_touches,
        union_attributes_from: tip.to_string(),
        union_paths_touched,
        union_paths,
        topological: order_result(git, tip, "topological", "--topo-order", &ids, &touched, &paths, &union)?,
        date_order_sensitivity: order_result(git, tip, "date", "--date-order", &ids, &touched, &paths, &union)?,
        all_merges_as_landings: merges_as_landings(git, &git.lines(&["rev-list", "--merges", tip])?, &mut rule)?,
        first_parent_merges_as_landings: merges_as_landings(
            git,
            &git.lines(&["rev-list", "--first-parent", "--merges", tip])?,
            &mut rule,
        )?,
        total_ms: ms(started),
    })
}

// ---- results ----

#[derive(Debug, Default, Serialize)]
pub struct Results {
    pub built_from: &'static str,
    pub git_dir: String,
    pub git_ref: String,
    pub pinned: String,
    pub sendbacks: Option<SendbackReport>,
    pub sendbacks_error: Option<String>,
    pub exact: Option<ExactReport>,
}

/// Replaces the file whole, so a reader or a dropped run never sees half of it.
pub fn write_json<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    let tmp = path.with_extension("json.tmp");
    fs::write(&tmp, serde_json::to_vec_pretty(value)?)?;
    fs::rename(&tmp, path)?;
    Ok(())
}
