//! `nuc grep`: git grep over Nucleus. The server searches the tree at a line; inside a view
//! the view's own added and modified files are searched here from the bytes on disk, and
//! nothing else in the view is read, so no file is fetched into it.

use crate::daemon::DaemonClient;
use crate::view::index::fold;
use crate::view::{find_marker, view_prefix, ChangeKind, Failed};
use anyhow::{anyhow, bail, Result};
use nucleus_server::client::Client;
use nucleus_server::search::{finish, Binary, Compiled, FileResult, Mode, Params};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::Path;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct GrepLine {
    pub line: u64,
    pub text: String,
    pub context: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct GrepFile {
    /// From the root of the tree.
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub matches: Option<Vec<GrepLine>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub count: Option<u64>,
    /// Content mode: the NUL this file's search met, which rg notes after its lines.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binary: Option<Binary>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Grep {
    /// The line searched: the view's base, `--at`, or the latest.
    pub at: i64,
    pub files: Vec<GrepFile>,
    /// Paths the view could not check, as `nuc status` lists them; their base version was searched.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub failed: Vec<Failed>,
    /// The folder the command ran in, from the root of the tree; text output is relative to it.
    #[serde(skip)]
    pub cwd: String,
}

fn ours(files: Vec<FileResult>) -> Vec<GrepFile> {
    files
        .into_iter()
        .map(|f| GrepFile {
            path: f.path,
            matches: f.matches.map(|m| m.into_iter().map(|l| GrepLine { line: l.line, text: l.text, context: l.context }).collect()),
            count: f.count,
            binary: f.binary,
        })
        .collect()
}

fn ask(client: &Client, params: &Params, at: Option<i64>) -> Result<nucleus_server::search::SearchResult> {
    client.search(params, at)?.map_err(|r| anyhow!("{}", crate::api::describe(&r)))
}

/// `params.path` is what the user gave: a tree path outside a view, a path from `cwd` inside one.
pub fn grep(home: &Path, server: impl FnOnce() -> Result<String>, cwd: &Path, mut params: Params, at: Option<i64>) -> Result<Grep> {
    let Ok((root, id)) = find_marker(cwd) else {
        let client = Client::new(&server()?);
        let found = ask(&client, &params, at)?;
        return Ok(Grep { at: found.at, files: ours(found.files), failed: Vec::new(), cwd: String::new() });
    };
    let here = view_prefix(&root, cwd, ".")?;
    let scope = view_prefix(&root, cwd, params.path.as_deref().unwrap_or("."))?;
    params.path = (!scope.is_empty()).then_some(scope);
    let daemon = DaemonClient::ensure(home)?;
    let view = daemon.list()?.into_iter().find(|v| v.id == id).ok_or_else(|| anyhow!("view {id} is not registered"))?;
    let client = Client::new(&view.server);
    if at.is_some() {
        let found = ask(&client, &params, at)?;
        return Ok(Grep { at: found.at, files: ours(found.files), failed: Vec::new(), cwd: here });
    }
    let status = daemon.status(&id)?;
    let found = ask(&client, &params, Some(status.base))?;
    // The server's answer for a path changed here is the base's, which the view no longer holds.
    let changed: HashSet<String> = status.changes.iter().map(|c| fold(&c.path)).collect();
    let mut files: Vec<FileResult> = found.files.into_iter().filter(|f| !changed.contains(&fold(&f.path))).collect();
    let compiled = Compiled::new(&params).map_err(|e| anyhow!("{e}"))?;
    let mut searcher = compiled.searcher();
    for c in status.changes.iter().filter(|c| c.change != ChangeKind::Removed && compiled.wants(&c.path)) {
        let bytes = match std::fs::read(root.join(&c.path)) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => bail!("reading {}: {e}", c.path),
        };
        files.extend(compiled.search(&mut searcher, &c.path, &bytes));
    }
    let (files, _) = finish(files, compiled.mode(), None);
    Ok(Grep { at: status.base, files: ours(files), failed: status.failed, cwd: here })
}

/// `path` as seen from the folder `from`, both from the root of the tree.
pub fn relative(from: &str, path: &str) -> String {
    let from: Vec<&str> = from.split('/').filter(|s| !s.is_empty()).collect();
    let to: Vec<&str> = path.split('/').collect();
    let common = from.iter().zip(&to).take_while(|(a, b)| a == b).count();
    let mut parts: Vec<&str> = vec![".."; from.len() - common];
    parts.extend(&to[common..]);
    parts.join("/")
}

/// git grep's and rg's text output: `path:line:text` for a match, `path-line-text` for
/// context, `--` between groups that are not adjacent. Returns whether that output counted a
/// match, which rg's exit code says.
pub fn print(out: &mut impl std::io::Write, grep: &Grep, mode: Mode, context: bool) -> std::io::Result<bool> {
    let (mut first, mut matched) = (true, false);
    for f in &grep.files {
        let path = relative(&grep.cwd, &f.path);
        match mode {
            Mode::Files => writeln!(out, "{path}")?,
            Mode::Count => writeln!(out, "{path}:{}", f.count.unwrap_or(0))?,
            Mode::Content => {
                let binary = f.binary.unwrap_or_default();
                let lines = f.matches.as_deref().unwrap_or(&[]);
                let lines = &lines[..binary.printed.unwrap_or(lines.len())];
                let mut last = None;
                for l in lines {
                    let gap = match last {
                        None => !first,
                        Some(n) => l.line > n + 1,
                    };
                    if context && gap {
                        writeln!(out, "--")?;
                    }
                    let sep = if l.context { '-' } else { ':' };
                    writeln!(out, "{path}{sep}{}{sep}{}", l.line, l.text)?;
                    last = Some(l.line);
                }
                if binary.parted {
                    writeln!(out, "--")?;
                }
                let noted = f.binary.is_some() && !binary.silent;
                if noted {
                    writeln!(out, "{path}: {}", binary.note())?;
                }
                first &= lines.is_empty() && !binary.parted && !noted;
                matched |= !binary.silent;
                continue;
            }
        }
        matched = true;
    }
    Ok(matched)
}
