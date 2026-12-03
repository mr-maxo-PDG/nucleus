//! The repo's pre-submit hook, `.nuc-hooks/pre-submit` in the view, run as git runs pre-commit:
//! from the view's root, its output on stderr, and a nonzero exit stops the submit.

use crate::view::{Change, Status};
use anyhow::{anyhow, bail, Context, Result};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

pub const PRE_SUBMIT: &str = ".nuc-hooks/pre-submit";

/// Runs the view's pre-submit hook if it has one. `Some(changes)` means a hook passed on exactly
/// these changes, and the submit must land them or nothing; `None` means the view has no hook.
pub fn pre_submit(status: &Status) -> Result<Option<Vec<Change>>> {
    let hook = status.root.join(PRE_SUBMIT);
    if !hook.is_file() {
        return Ok(None);
    }
    // Submit refuses these itself; the expected set still stops a later edit landing ungraded.
    if status.changes.is_empty() || !status.conflicts.is_empty() || !status.failed.is_empty() {
        return Ok(Some(status.changes.clone()));
    }
    let mut cmd = command(&hook)?;
    let code = cmd
        .current_dir(&status.root)
        .stdin(Stdio::null())
        .stdout(std::io::stderr())
        .status()
        .with_context(|| format!("could not run {}; nothing landed", hook.display()))?;
    if !code.success() {
        let code = code.code().map_or("no exit code".to_string(), |c| format!("exit {c}"));
        bail!("{PRE_SUBMIT} refused the submit ({code}); nothing landed");
    }
    Ok(Some(status.changes.clone()))
}

#[cfg(windows)]
fn command(hook: &Path) -> Result<Command> {
    let mut cmd = Command::new(windows_sh()?);
    cmd.arg(hook);
    Ok(cmd)
}

#[cfg(not(windows))]
fn command(hook: &Path) -> Result<Command> {
    Ok(Command::new(hook))
}

/// `sh` on PATH, else Git for Windows' own beside a `git.exe` on PATH, as git runs hooks.
#[cfg(windows)]
fn windows_sh() -> Result<PathBuf> {
    let dirs: Vec<PathBuf> = std::env::var_os("PATH").map(|p| std::env::split_paths(&p).collect()).unwrap_or_default();
    if let Some(sh) = dirs.iter().map(|d| d.join("sh.exe")).find(|p| p.is_file()) {
        return Ok(sh);
    }
    for dir in dirs.iter().filter(|d| d.join("git.exe").is_file()) {
        if let Some(top) = dir.parent() {
            for sh in [top.join("bin").join("sh.exe"), top.join("usr").join("bin").join("sh.exe")] {
                if sh.is_file() {
                    return Ok(sh);
                }
            }
        }
    }
    Err(anyhow!("no sh.exe on PATH or beside git.exe, so {PRE_SUBMIT} cannot run; nothing landed"))
}
