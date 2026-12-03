//! `run` leaves its health in `<git-dir>/nucleus-bridge.status.json` after every pass, for a
//! watcher that tells a person when the bridge has stopped or keeps failing the same way.

use nucleus_bridge::Stop;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum State {
    Ok,
    Failing,
    Stopped,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Status {
    pub state: State,
    /// Unix ms when this run began: a failing run lasts whatever its errors, a stop while its
    /// text stays the same.
    pub since: u64,
    pub error: Option<String>,
    /// A stop's commit and reason; empty commit when the stop names none.
    pub commit: Option<String>,
    pub reason: Option<String>,
    /// Unix ms of the pass that wrote this.
    pub updated: u64,
}

pub enum Outcome {
    Ok,
    Failed(String),
    Stopped { error: String, commit: String, reason: String },
}

impl Outcome {
    pub fn of(error: &anyhow::Error) -> Self {
        match error.downcast_ref::<Stop>() {
            Some(stop) => Outcome::Stopped { error: format!("{error:#}"), commit: stop.commit.clone(), reason: stop.reason.clone() },
            None => Outcome::Failed(format!("{error:#}")),
        }
    }
}

pub fn next(prev: Option<&Status>, outcome: &Outcome, now: u64) -> Status {
    let (state, error, commit, reason) = match outcome {
        Outcome::Ok => (State::Ok, None, None, None),
        Outcome::Failed(error) => (State::Failing, Some(error.clone()), None, None),
        Outcome::Stopped { error, commit, reason } => (State::Stopped, Some(error.clone()), Some(commit.clone()), Some(reason.clone())),
    };
    let since = match prev {
        Some(p) if p.state == state && (state != State::Stopped || p.error == error) => p.since,
        _ => now,
    };
    Status { state, since, error, commit, reason, updated: now }
}

pub fn path(git_dir: &Path) -> PathBuf {
    git_dir.join("nucleus-bridge.status.json")
}

pub fn read(file: &Path) -> Option<Status> {
    serde_json::from_slice(&std::fs::read(file).ok()?).ok()
}

/// A reader sees the old file or the new one, never half of one.
pub fn write(file: &Path, status: &Status) -> std::io::Result<()> {
    let tmp = file.with_extension("json.tmp");
    let mut out = std::fs::File::create(&tmp)?;
    std::io::Write::write_all(&mut out, &serde_json::to_vec_pretty(status)?)?;
    // Without it a power loss after the rename can leave the new name on empty contents.
    out.sync_all()?;
    drop(out);
    std::fs::rename(&tmp, file)
}

fn now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

/// Carries the last status across passes, and across restarts through the file itself.
pub struct Tracker {
    file: PathBuf,
    last: Option<Status>,
}

impl Tracker {
    pub fn new(git_dir: &Path) -> Self {
        let file = path(git_dir);
        let last = read(&file);
        Self { file, last }
    }

    pub fn record(&mut self, outcome: &Outcome) {
        let status = next(self.last.as_ref(), outcome, now_ms());
        if let Err(e) = write(&self.file, &status) {
            eprintln!("writing {}: {e}", self.file.display());
        }
        self.last = Some(status);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn failed(text: &str) -> Outcome {
        Outcome::Failed(text.into())
    }

    fn stopped(commit: &str, reason: &str) -> Outcome {
        Outcome::Stopped { error: format!("stopped at {commit}: {reason}"), commit: commit.into(), reason: reason.into() }
    }

    #[test]
    fn a_first_pass_starts_its_state_now() {
        let s = next(None, &failed("e"), 100);
        assert_eq!((s.state, s.since, s.updated, s.error.as_deref()), (State::Failing, 100, 100, Some("e")));
        assert_eq!(next(None, &Outcome::Ok, 7).since, 7);
    }

    #[test]
    fn a_failing_run_keeps_its_since_whatever_its_errors() {
        let a = next(None, &failed("e"), 100);
        let b = next(Some(&a), &failed("e"), 160);
        assert_eq!((b.since, b.updated), (100, 160));
        let c = next(Some(&b), &failed("e2"), 220);
        assert_eq!((c.since, c.updated, c.error.as_deref()), (100, 220, Some("e2")));
    }

    #[test]
    fn an_ok_pass_ends_a_failing_run() {
        let a = next(None, &failed("e"), 100);
        let ok = next(Some(&a), &Outcome::Ok, 160);
        assert_eq!((ok.state, ok.since, ok.error.as_deref()), (State::Ok, 160, None));
        let again = next(Some(&ok), &failed("e"), 220);
        assert_eq!(again.since, 220, "the same error after an ok pass is a new run");
        assert_eq!(next(Some(&ok), &Outcome::Ok, 220).since, 160);
    }

    #[test]
    fn a_stop_starts_now_and_names_its_commit_and_reason() {
        let a = next(None, &failed("stopped at c1: conflict in README.md"), 100);
        let s = next(Some(&a), &stopped("c1", "conflict in README.md"), 160);
        assert_eq!((s.state, s.since), (State::Stopped, 160), "a failing run with the same text is not the stop");
        assert_eq!((s.commit.as_deref(), s.reason.as_deref()), (Some("c1"), Some("conflict in README.md")));
        let restarted = next(Some(&s), &stopped("c1", "conflict in README.md"), 500);
        assert_eq!(restarted.since, 160, "the same stop after a restart is the same stop");
        assert_eq!(next(Some(&s), &stopped("c2", "conflict in x"), 500).since, 500);
    }

    #[test]
    fn the_file_is_replaced_whole_and_read_back() {
        let dir = tempfile::tempdir().unwrap();
        let file = path(dir.path());
        assert_eq!(read(&file), None);
        let a = next(None, &stopped("c1", "r"), 100);
        write(&file, &a).unwrap();
        write(&file, &a).unwrap();
        assert_eq!(read(&file), Some(a));
        let names: Vec<_> = std::fs::read_dir(dir.path()).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(names, vec![std::ffi::OsString::from("nucleus-bridge.status.json")]);
    }
}
