//! Copies one folder of the Nucleus log out to a git branch, one way (owner ruling 2026-11-14):
//! Nucleus is the only writer and the branch is its backup. Each line that changes the tree
//! under the prefix becomes one commit holding exactly that tree, the prefix stripped, made
//! from the log alone, so the same log always gives the same commits. The branch only moves
//! forward, from the commit this mirror last pushed; anything else on it stops the mirror for a
//! person, and nothing on the remote is ever overwritten or deleted.

use anyhow::{anyhow, bail, ensure, Context, Result};
use nucleus_server::client::Client;
use nucleus_server::replay::Git;
use nucleus_server::store::{ident, Line};
use rusqlite::Connection;
use serde::Serialize;
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{BufWriter, Read, Write};
use std::path::PathBuf;
use std::process::Stdio;

pub mod release;

/// Keeps the newest built commit, pushed or not, from being collected.
pub const HEAD: &str = "refs/nucleus-mirror/head";

const PAGE: i64 = 200;

const SCHEMA: &str = "
-- One row. covered: the newest line looked at. exported: the line whose tree under the prefix
-- head holds, 0 for none. head and pushed are commits, '' for none.
CREATE TABLE IF NOT EXISTS mirrored(
  id INTEGER PRIMARY KEY CHECK(id = 1),
  covered INTEGER NOT NULL,
  exported INTEGER NOT NULL,
  head TEXT NOT NULL,
  pushed TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS settings(
  key TEXT PRIMARY KEY,
  value TEXT NOT NULL
);
INSERT OR IGNORE INTO mirrored(id, covered, exported, head, pushed) VALUES (1, 0, 0, '', '');
";

/// The mirror will not push `commit` without a person.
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

/// The points between which a mirror can be killed; a hook sees each one as it passes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Step {
    Built { line: i64, commit: String },
    Recorded { line: i64, commit: String },
    Pushing { commit: String },
    Pushed { commit: String },
}

pub type Hook = Box<dyn FnMut(&Step) -> Result<()>>;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Report {
    /// (line, commit) for each line that became a commit.
    pub exported: Vec<(i64, String)>,
    /// The commit the branch was moved to, if it moved.
    pub pushed: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct State {
    pub covered: i64,
    pub exported: i64,
    pub head: Option<String>,
    pub pushed: Option<String>,
}

pub struct Options {
    /// The mirror's own bare repository; it holds the state too, so one mirror per repository.
    pub git_dir: PathBuf,
    /// A remote configured in `git_dir`, or a URL or path.
    pub remote: String,
    pub branch: String,
    /// The folder of the log to export, such as `Dev/Tools/Example/`.
    pub prefix: String,
}

pub struct Mirror {
    git: Git,
    remote: String,
    branch: String,
    prefix: String,
    client: Client,
    db: Connection,
    hook: Option<Hook>,
    _lock: File,
}

type Tree = BTreeMap<String, (String, bool)>;

impl Mirror {
    pub fn open(options: &Options, client: Client) -> Result<Self> {
        let git = Git::new(&options.git_dir);
        let bare = git.lines(&["rev-parse", "--is-bare-repository"])?;
        ensure!(bare.first().map(String::as_str) == Some("true"), "{} is not a bare repository", options.git_dir.display());
        let trimmed = options.prefix.trim_matches('/');
        // An empty prefix would publish the whole monorepo.
        ensure!(!trimmed.is_empty(), "the prefix cannot be empty");
        let prefix = format!("{trimmed}/");
        let state = options.git_dir.join("nucleus-mirror.sqlite3");
        // The OS drops this if the mirror is killed.
        let lock = File::create(state.with_extension("lock"))?;
        if lock.try_lock().is_err() {
            bail!("another mirror is using {}", state.display());
        }
        let db = Connection::open(&state).with_context(|| format!("opening {}", state.display()))?;
        db.pragma_update(None, "journal_mode", "WAL")?;
        db.pragma_update(None, "synchronous", "FULL")?;
        db.execute_batch(SCHEMA)?;
        for (key, value) in [("branch", &options.branch), ("prefix", &prefix)] {
            db.execute("INSERT OR IGNORE INTO settings(key, value) VALUES (?1, ?2)", [key, value.as_str()])?;
            let kept: String = db.query_row("SELECT value FROM settings WHERE key=?1", [key], |r| r.get(0))?;
            ensure!(&kept == value, "{} mirrors {key} {kept}, not {value}", state.display());
        }
        Ok(Self { git, remote: options.remote.clone(), branch: options.branch.clone(), prefix, client, db, hook: None, _lock: lock })
    }

    pub fn with_hook(mut self, hook: Hook) -> Self {
        self.hook = Some(hook);
        self
    }

    pub fn state(&self) -> Result<State> {
        let some = |s: String| (!s.is_empty()).then_some(s);
        Ok(self.db.query_row("SELECT covered, exported, head, pushed FROM mirrored", [], |r| {
            Ok(State { covered: r.get(0)?, exported: r.get(1)?, head: some(r.get(2)?), pushed: some(r.get(3)?) })
        })?)
    }

    /// Push anything a kill left unpushed, export each new line that changes the prefix's tree,
    /// then push the newest commit.
    pub fn once(&mut self) -> Result<Report> {
        let mut report = Report { pushed: self.publish()?, ..Report::default() };
        let mut state = self.state()?;
        let latest = self.client.latest()?;
        if latest < state.covered {
            return Err(stop(
                state.head.as_deref().unwrap_or(""),
                format!("the log's newest line is {latest}, but this mirror has covered line {}: the log was restored or replaced", state.covered),
            ));
        }
        let mut last: Option<Tree> = None;
        while state.covered < latest {
            let lines = self.client.log(state.covered, PAGE)?;
            ensure!(!lines.is_empty(), "the log lists nothing after line {} though its newest is {latest}", state.covered);
            for line in lines {
                ensure!(line.number == state.covered + 1, "the log went from line {} to line {}", state.covered, line.number);
                state.covered = line.number;
                // A line's files are exactly what its tree changes, so one with none under the
                // prefix cannot change the export.
                if line.files.iter().any(|f| f.path.starts_with(&self.prefix)) {
                    let tree = self.subtree(line.number)?;
                    if last.is_none() {
                        last = Some(self.subtree(state.exported)?);
                    }
                    let before = last.as_ref().expect("set above");
                    if tree != *before {
                        let commit = self.build(state.head.as_deref(), before, &tree, &line)?;
                        self.step(Step::Built { line: line.number, commit: commit.clone() })?;
                        state.exported = line.number;
                        state.head = Some(commit.clone());
                        self.save(&state)?;
                        self.step(Step::Recorded { line: line.number, commit: commit.clone() })?;
                        report.exported.push((line.number, commit));
                        last = Some(tree);
                        continue;
                    }
                }
                self.save(&state)?;
            }
        }
        if let Some(pushed) = self.publish()? {
            report.pushed = Some(pushed);
        }
        if !report.exported.is_empty() {
            // Each build leaves its own pack.
            self.git.output(&["gc", "--auto", "--quiet"])?;
        }
        Ok(report)
    }

    /// The files under the prefix at line `number`, the prefix stripped.
    fn subtree(&self, number: i64) -> Result<Tree> {
        if number == 0 {
            return Ok(Tree::new());
        }
        let tree = self.client.tree(number)?.map_err(|r| anyhow!("reading the tree at {number}: {r:?}"))?;
        Ok(tree
            .into_iter()
            .filter_map(|e| e.path.strip_prefix(&self.prefix).map(|p| (p.to_string(), (e.sha256, e.executable))))
            .collect())
    }

    /// The commit on `parent` whose tree is `to`, where `parent`'s tree is `before`.
    fn build(&self, parent: Option<&str>, before: &Tree, to: &Tree, line: &Line) -> Result<String> {
        let who = ident(&line.author)
            .ok_or_else(|| stop(parent.unwrap_or(""), format!("line {}'s author {:?} has no name git can write", line.number, line.author)))?;
        let when = format!("{} +0000", line.landed_at_ms.div_euclid(1000));
        let mut child = self
            .git
            .command()
            .args(["fast-import", "--quiet", "--done", "--force"])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .context("starting git fast-import")?;
        let mut stderr = child.stderr.take().ok_or_else(|| anyhow!("no stderr"))?;
        let errors = std::thread::spawn(move || {
            let mut text = String::new();
            let _ = stderr.read_to_string(&mut text);
            text
        });
        let written = (|| -> Result<()> {
            let mut out = BufWriter::new(child.stdin.take().ok_or_else(|| anyhow!("no stdin"))?);
            // A reset first, or fast-import would take the ref left by a killed build as the
            // first commit's parent.
            write!(out, "reset {HEAD}\ncommit {HEAD}\nauthor {who} {when}\ncommitter {who} {when}\ndata {}\n", line.why.len())?;
            out.write_all(line.why.as_bytes())?;
            out.write_all(b"\n")?;
            if let Some(parent) = parent {
                writeln!(out, "from {parent}")?;
            }
            // Removals first, so a file can become a folder of the same name.
            for path in before.keys().filter(|p| !to.contains_key(*p)) {
                writeln!(out, "D {path}")?;
            }
            for (path, (sha, executable)) in to {
                if before.get(path) == Some(&(sha.clone(), *executable)) {
                    continue;
                }
                let bytes = self.client.get_file(sha)?.map_err(|r| anyhow!("reading {path} ({sha}): {r:?}"))?;
                writeln!(out, "M {} inline {path}\ndata {}", if *executable { "100755" } else { "100644" }, bytes.len())?;
                out.write_all(&bytes)?;
                out.write_all(b"\n")?;
            }
            out.write_all(b"done\n")?;
            out.flush()?;
            Ok(())
        })();
        let status = child.wait()?;
        let errors = errors.join().unwrap_or_default();
        written?;
        ensure!(status.success(), "git fast-import for line {}: {}", line.number, errors.trim());
        let lines = self.git.lines(&["rev-parse", "--verify", HEAD])?;
        lines.into_iter().next().ok_or_else(|| anyhow!("{HEAD} resolved to nothing"))
    }

    /// Pushes the newest commit if it has not gone out, only over the commit this mirror last
    /// pushed. Returns the commit the branch now holds when this moved it.
    fn publish(&mut self) -> Result<Option<String>> {
        let mut state = self.state()?;
        let Some(head) = state.head.clone() else { return Ok(None) };
        if state.pushed.as_deref() == Some(head.as_str()) {
            return Ok(None);
        }
        let remote = self.remote_tip()?;
        // Already there: a push a kill cut off before it was recorded.
        if remote.as_deref() != Some(head.as_str()) {
            if remote != state.pushed {
                let name = |c: &Option<String>| c.clone().unwrap_or_else(|| "nothing (no branch)".into());
                return Err(stop(
                    &head,
                    format!(
                        "the remote's {} is at {}, but this mirror last pushed {}: someone else wrote to it",
                        self.branch,
                        name(&remote),
                        name(&state.pushed)
                    ),
                ));
            }
            self.step(Step::Pushing { commit: head.clone() })?;
            self.push(&head)?;
            self.step(Step::Pushed { commit: head.clone() })?;
        }
        state.pushed = Some(head.clone());
        self.save(&state)?;
        Ok(Some(head))
    }

    fn remote_tip(&self) -> Result<Option<String>> {
        remote_tip(&self.git, &self.remote, &self.branch)
    }

    fn push(&self, head: &str) -> Result<()> {
        push(&self.git, &self.remote, &self.branch, head)
    }

    fn save(&self, state: &State) -> Result<()> {
        self.db.execute(
            "UPDATE mirrored SET covered=?1, exported=?2, head=?3, pushed=?4 WHERE id=1",
            rusqlite::params![state.covered, state.exported, state.head.as_deref().unwrap_or(""), state.pushed.as_deref().unwrap_or("")],
        )?;
        Ok(())
    }

    fn step(&mut self, step: Step) -> Result<()> {
        match &mut self.hook {
            Some(hook) => hook(&step),
            None => Ok(()),
        }
    }
}

fn remote_tip(git: &Git, remote: &str, branch: &str) -> Result<Option<String>> {
    let full = format!("refs/heads/{branch}");
    let lines = git.lines(&["ls-remote", remote, &full])?;
    Ok(lines.iter().find_map(|l| l.split_once('\t').filter(|(_, name)| *name == full).map(|(sha, _)| sha.to_string())))
}

/// A plain push: the remote refuses anything but a fast-forward.
fn push(git: &Git, remote: &str, branch: &str, head: &str) -> Result<()> {
    let refspec = format!("{head}:refs/heads/{branch}");
    let out = git.command().args(["push", "--porcelain", remote, &refspec]).output().context("git push")?;
    if out.status.success() {
        return Ok(());
    }
    let said = String::from_utf8_lossy(&out.stdout);
    if let Some(refused) = said.lines().find(|l| l.starts_with('!')) {
        return Err(stop(head, format!("the remote refused the push to {branch}: {}", refused.trim_start_matches('!').trim())));
    }
    bail!("git push {remote}: {}", String::from_utf8_lossy(&out.stderr).trim())
}
