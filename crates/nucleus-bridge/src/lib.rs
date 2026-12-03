//! Copies a git branch into the Nucleus log, one way (owner ruling 2026-11-06). Each commit on
//! the branch's first-parent chain that descends from the last one imported lands as one line
//! whose tree is exactly the commit's. The change is worked out from the log's own tree, never
//! from git's parent, so a line that once went wrong is set right by the next one; a commit whose
//! tree the log already holds lands nothing. Anything the bridge cannot account for stops it for
//! a person: another writer, rewritten history, a log whose newest line is not the one it left.
//! With a prefix, git's tree is the log's folder of that name and nothing outside it is touched.

use anyhow::{anyhow, bail, ensure, Context, Result};
use nucleus_server::client::Client;
use nucleus_server::replay::{CatFile, CommitInfo, Git, EXECUTABLE, GITLINK, SYMLINK};
use nucleus_server::store::{sha256_hex, FileChange, LandRequest, Line, Refusal};
use rusqlite::{Connection, OptionalExtension};
use serde::Serialize;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::File;
use std::path::PathBuf;

/// A line landed from git has this plus the commit as its `request_id`, so resending a landing
/// a kill cut short gets the first one back instead of landing it twice.
pub const IMPORT_PREFIX: &str = "nucleus-bridge:";

const FETCHED: &str = "refs/nucleus-bridge/fetched";

const SCHEMA: &str = "
-- One row: the newest commit on the branch accounted for, and the line that holds its tree.
CREATE TABLE IF NOT EXISTS imported(
  id INTEGER PRIMARY KEY CHECK(id = 1),
  git_commit TEXT NOT NULL,
  number INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS settings(
  key TEXT PRIMARY KEY,
  value TEXT NOT NULL
);
";

/// The two-way bridge kept every import in `imports`; its newest is where this one carries on.
const MIGRATE: &str = "INSERT INTO imported(id, git_commit, number)
  SELECT 1, git_commit, number FROM imports ORDER BY number DESC LIMIT 1";

/// The bridge will not go past `commit` without a person.
#[derive(Debug)]
pub struct Stop {
    pub commit: String,
    pub reason: String,
}

impl std::fmt::Display for Stop {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.commit.is_empty() {
            return write!(f, "stopped: {}", self.reason);
        }
        write!(f, "stopped at {}: {}", self.commit, self.reason)
    }
}

impl std::error::Error for Stop {}

fn stop(commit: &str, reason: impl Into<String>) -> anyhow::Error {
    Stop { commit: commit.into(), reason: reason.into() }.into()
}

/// The points between which a bridge can be killed; a hook sees each one as it passes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Step {
    Fetched,
    Landing { commit: String },
    Landed { commit: String, number: i64 },
    Recorded { commit: String, number: i64 },
}

pub type Hook = Box<dyn FnMut(&Step) -> Result<()>>;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Report {
    /// (commit, line) for each commit landed.
    pub imported: Vec<(String, i64)>,
    /// (commit, line) for each commit that landed nothing and stands for that line.
    pub aliased: Vec<(String, i64)>,
}

pub struct Options {
    pub git_dir: PathBuf,
    /// A remote configured in `git_dir`, or a URL or path.
    pub remote: String,
    pub branch: String,
    /// Defaults to `nucleus-bridge.sqlite3` inside `git_dir`.
    pub state: Option<PathBuf>,
    /// The log folder git's tree lands in, such as `Dev/Tools/Example/`; None for the whole log.
    pub prefix: Option<String>,
    /// Seed an empty log from the branch's first commit, so every first-parent commit lands.
    pub history: bool,
}

pub struct Bridge {
    git: Git,
    remote: String,
    branch: String,
    /// "" or ends in '/'.
    prefix: String,
    history: bool,
    client: Client,
    db: Connection,
    hook: Option<Hook>,
    _lock: File,
}

impl Bridge {
    pub fn open(options: &Options, client: Client) -> Result<Self> {
        let git = Git::new(&options.git_dir);
        let bare = git.lines(&["rev-parse", "--is-bare-repository"])?;
        ensure!(bare.first().map(String::as_str) == Some("true"), "{} is not a bare repository", options.git_dir.display());
        let state = options.state.clone().unwrap_or_else(|| options.git_dir.join("nucleus-bridge.sqlite3"));
        // The OS drops this if the bridge is killed.
        let lock = File::create(state.with_extension("lock"))?;
        if lock.try_lock().is_err() {
            bail!("another bridge is using {}", state.display());
        }
        let db = Connection::open(&state).with_context(|| format!("opening {}", state.display()))?;
        db.pragma_update(None, "journal_mode", "WAL")?;
        db.pragma_update(None, "synchronous", "FULL")?;
        db.execute_batch(SCHEMA)?;
        let unmigrated: bool = db.query_row(
            "SELECT NOT EXISTS(SELECT 1 FROM imported) AND EXISTS(SELECT 1 FROM sqlite_master WHERE name='imports')",
            [],
            |r| r.get(0),
        )?;
        if unmigrated {
            db.execute(MIGRATE, [])?;
        }
        let prefix = match options.prefix.as_deref().map(|p| p.trim_matches('/')) {
            None | Some("") => String::new(),
            Some(p) => format!("{p}/"),
        };
        // A state built from one branch or folder read against another would import that
        // history as if it were new.
        for (key, value) in [("branch", &options.branch), ("prefix", &prefix)] {
            db.execute("INSERT OR IGNORE INTO settings(key, value) VALUES (?1, ?2)", [key, value.as_str()])?;
            let kept: String = db.query_row("SELECT value FROM settings WHERE key=?1", [key], |r| r.get(0))?;
            match key {
                "branch" => ensure!(&kept == value, "{} follows {kept}, not {value}", state.display()),
                _ => ensure!(&kept == value, "{} follows prefix {kept:?}, not {value:?}", state.display()),
            }
        }
        Ok(Self {
            git,
            remote: options.remote.clone(),
            branch: options.branch.clone(),
            prefix,
            history: options.history,
            client,
            db,
            hook: None,
            _lock: lock,
        })
    }

    pub fn with_hook(mut self, hook: Hook) -> Self {
        self.hook = Some(hook);
        self
    }

    /// The newest commit accounted for and the line that holds its tree; None before the seed.
    pub fn imported(&self) -> Result<Option<(String, i64)>> {
        Ok(self.db.query_row("SELECT git_commit, number FROM imported", [], |r| Ok((r.get(0)?, r.get(1)?))).optional()?)
    }

    /// Fetch, then land each new commit on the branch's first-parent chain, oldest first.
    /// "New" is descended from the last import: after a pull merge whose second parent is that
    /// import, the first parent's own chain was never the branch's tip after it and lands nothing.
    /// Descent is read on the whole graph: `--first-parent --ancestry-path` together lose a tip
    /// that descends only through a second parent's second parent.
    pub fn once(&mut self) -> Result<Report> {
        let fetch = format!("+refs/heads/{}:{FETCHED}", self.branch);
        self.git.output(&["fetch", "--quiet", "--no-tags", "--no-write-fetch-head", &self.remote, &fetch])?;
        self.step(Step::Fetched)?;
        let tip = self.resolve(FETCHED)?;
        let mut cat = CatFile::open(&self.git)?;
        // Blob ids to sha256 for this pass, so a run of commits reads each unchanged file once.
        let mut hashes = HashMap::new();
        let mut report = Report::default();
        let (at, mut number) = match self.imported()? {
            Some(imported) => imported,
            None => self.seed(&tip, &mut hashes, &mut cat, &mut report)?,
        };
        if !self.is_ancestor(&at, &tip)? {
            return Err(stop(&at, format!("it is no longer an ancestor of {}'s tip {tip}: the branch's history was rewritten", self.branch)));
        }
        let range = format!("{at}..{tip}");
        let descendants: HashSet<String> = self.git.lines(&["rev-list", "--ancestry-path", &range])?.into_iter().collect();
        let mut arrivals = self.git.lines(&["rev-list", "--first-parent", "--reverse", &range])?;
        arrivals.retain(|c| descendants.contains(c));
        if arrivals.is_empty() && at != tip {
            return Err(stop(&at, format!("no commit on {}'s first-parent chain up to {tip} descends from it, so nothing would land", self.branch)));
        }
        self.check_log(&at, number, arrivals.first().map(String::as_str))?;
        for commit in &arrivals {
            let info = cat.commit(commit)?;
            let files = self.changes(number, commit, &mut hashes, &mut cat)?;
            if files.is_empty() {
                self.record(commit, number)?;
                report.aliased.push((commit.clone(), number));
                self.step(Step::Recorded { commit: commit.clone(), number })?;
                continue;
            }
            number = self.land(commit, number, &info, files)?;
            report.imported.push((commit.clone(), number));
        }
        Ok(report)
    }

    /// An empty log takes the tip's tree as line 1, or with history the first-parent chain's
    /// first commit's; a seed a kill cut short is read back from it.
    fn seed(&mut self, tip: &str, hashes: &mut HashMap<String, String>, cat: &mut CatFile, report: &mut Report) -> Result<(String, i64)> {
        match self.client.latest()? {
            0 => {
                let first = match self.history {
                    true => self.git.lines(&["rev-list", "--first-parent", "--max-parents=0", tip])?.pop().ok_or_else(|| anyhow!("{tip} has no first commit"))?,
                    false => tip.to_string(),
                };
                let info = cat.commit(&first)?;
                let files = self.changes(0, &first, hashes, cat)?;
                let number = self.land(&first, 0, &info, files)?;
                report.imported.push((first.clone(), number));
                Ok((first, number))
            }
            1 => match imported_from(&self.line(1)?) {
                Some(seed) => {
                    let seed = seed.to_string();
                    self.record(&seed, 1)?;
                    Ok((seed, 1))
                }
                None => Err(stop(tip, "line 1 of the log is not a bridge seed; the bridge only seeds an empty log")),
            },
            latest => Err(stop(tip, format!("the log has {latest} lines and this state has imported none; the bridge only seeds an empty log"))),
        }
    }

    /// The log must end at the line this state last landed, or one past it, landed from `next`
    /// by a pass a kill cut short. Who landed the last line is not checked: the next line is
    /// exact whatever the log holds, and the check left a force-push with no recovery.
    fn check_log(&self, at: &str, number: i64, next: Option<&str>) -> Result<()> {
        let latest = self.client.latest()?;
        if latest == number + 1 && next.is_some() && imported_from(&self.line(latest)?) == next {
            return Ok(());
        }
        if latest != number {
            return Err(stop(
                at,
                format!("the log's newest line is {latest}, but the bridge last landed line {number}: someone else wrote to the log, or it was restored"),
            ));
        }
        Ok(())
    }

    /// The landing that takes line `number`'s tree to exactly `commit`'s.
    fn changes(&self, number: i64, commit: &str, hashes: &mut HashMap<String, String>, cat: &mut CatFile) -> Result<Vec<FileChange>> {
        let mut log: BTreeMap<String, (String, bool)> = BTreeMap::new();
        if number > 0 {
            let tree = self.client.tree(number)?.map_err(|r| anyhow!("reading the tree at {number}: {r:?}"))?;
            log.extend(tree.into_iter().filter(|e| e.path.starts_with(&self.prefix)).map(|e| (e.path, (e.sha256, e.executable))));
        }
        let mut files = Vec::new();
        for item in self.git.tree(commit)? {
            let path = format!("{}{}", self.prefix, utf8(commit, &item.path)?);
            // A submodule link holds no files, only a commit id in another repository.
            if item.mode == GITLINK {
                continue;
            }
            if item.mode == SYMLINK {
                return Err(stop(commit, format!("{path} is a symlink, which Nucleus cannot hold")));
            }
            let executable = item.mode == EXECUTABLE;
            let sha = match hashes.get(&item.sha) {
                Some(sha) => sha.clone(),
                None => {
                    let sha = sha256_hex(&cat.read(&item.sha)?);
                    hashes.insert(item.sha.clone(), sha.clone());
                    sha
                }
            };
            if log.remove(&path) != Some((sha, executable)) {
                let stored = self.client.put_file(&cat.read(&item.sha)?)?;
                files.push(FileChange::put(path, stored, executable));
            }
        }
        files.extend(log.into_keys().map(FileChange::remove));
        files.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(files)
    }

    /// Lands `commit` on line `built_on`, which must still be the newest, so it lands as line
    /// `built_on + 1` with nothing union-merged; a resend gets that first landing back.
    fn land(&mut self, commit: &str, built_on: i64, info: &CommitInfo, files: Vec<FileChange>) -> Result<i64> {
        let request = LandRequest {
            built_on,
            author: info.author.clone(),
            why: info.message.clone(),
            files,
            request_id: Some(format!("{IMPORT_PREFIX}{commit}")),
            require_latest: true,
        };
        self.step(Step::Landing { commit: commit.into() })?;
        let landed = match self.client.land(&request)? {
            Ok(landed) => landed,
            Err(Refusal::NotLatest { latest }) => {
                return Err(stop(commit, format!("line {latest} landed after line {built_on}, which this was built on: another writer is landing on the log")))
            }
            Err(refusal) => {
                let detail = serde_json::to_string(&refusal).unwrap_or_else(|_| format!("{refusal:?}"));
                return Err(stop(commit, format!("Nucleus refused it: {detail}")));
            }
        };
        self.step(Step::Landed { commit: commit.into(), number: landed.number })?;
        self.record(commit, landed.number)?;
        self.step(Step::Recorded { commit: commit.into(), number: landed.number })?;
        Ok(landed.number)
    }

    fn record(&self, commit: &str, number: i64) -> Result<()> {
        self.db.execute("INSERT OR REPLACE INTO imported(id, git_commit, number) VALUES (1, ?1, ?2)", rusqlite::params![commit, number])?;
        Ok(())
    }

    fn step(&mut self, step: Step) -> Result<()> {
        match &mut self.hook {
            Some(hook) => hook(&step),
            None => Ok(()),
        }
    }

    fn resolve(&self, name: &str) -> Result<String> {
        let lines = self.git.lines(&["rev-parse", "--verify", &format!("{name}^{{commit}}")])?;
        lines.into_iter().next().ok_or_else(|| anyhow!("{name} resolved to nothing"))
    }

    fn line(&self, number: i64) -> Result<Line> {
        self.client.line(number)?.map_err(|r| anyhow!("reading line {number}: {r:?}"))
    }

    fn is_ancestor(&self, ancestor: &str, of: &str) -> Result<bool> {
        let out = self.git.command().args(["merge-base", "--is-ancestor", ancestor, of]).output()?;
        match out.status.code() {
            Some(0) => Ok(true),
            Some(1) => Ok(false),
            _ => bail!("git merge-base --is-ancestor {ancestor} {of}: {}", String::from_utf8_lossy(&out.stderr).trim()),
        }
    }
}

fn imported_from(line: &Line) -> Option<&str> {
    line.request_id.as_deref()?.strip_prefix(IMPORT_PREFIX)
}

fn utf8(commit: &str, path: &[u8]) -> Result<String> {
    String::from_utf8(path.to_vec())
        .map_err(|_| stop(commit, format!("{} is not UTF-8, which a Nucleus path must be", String::from_utf8_lossy(path))))
}
