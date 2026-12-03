//! Commands that work against the server alone: no daemon, nothing on disk but the cache.

use crate::cache::Cache;
use anyhow::{bail, Context, Result};
use nucleus_server::client::Client;
use nucleus_server::store::{FileChange, LandRequest, Landed, Refusal, TreeEntry};
use std::collections::HashSet;
use std::path::PathBuf;

/// `at`, or the latest number if `None`.
pub fn resolve(client: &Client, at: Option<i64>) -> Result<i64> {
    match at {
        Some(at) => Ok(at),
        None => client.latest(),
    }
}

pub fn tree(cache: &Cache, client: &Client, at: Option<i64>) -> Result<(i64, Vec<TreeEntry>)> {
    let number = resolve(client, at)?;
    match cache.tree(number, client)? {
        Ok(tree) => Ok((number, tree)),
        Err(refusal) => bail!("{}", describe(&refusal)),
    }
}

/// Entries whose path starts with `prefix`.
pub fn ls(cache: &Cache, client: &Client, at: Option<i64>, prefix: Option<&str>) -> Result<Vec<TreeEntry>> {
    let (_, tree) = tree(cache, client, at)?;
    Ok(tree.into_iter().filter(|e| prefix.is_none_or(|p| e.path.starts_with(p))).collect())
}

pub fn cat(cache: &Cache, client: &Client, path: &str, at: Option<i64>) -> Result<Vec<u8>> {
    let (number, tree) = tree(cache, client, at)?;
    let Some(entry) = tree.iter().find(|e| e.path == path) else {
        bail!("{path} does not exist at {number}");
    };
    cache.read(&entry.sha256, client)
}

pub struct Land {
    pub built_on: i64,
    pub why: String,
    pub author: String,
    pub put: Vec<(String, PathBuf)>,
    pub remove: Vec<String>,
    pub exec: Vec<String>,
}

/// Uploads every `put` file, then lands them and the removals as one change.
pub fn land(client: &Client, land: Land) -> Result<Result<Landed, Refusal>> {
    let exec: HashSet<&str> = land.exec.iter().map(String::as_str).collect();
    for path in &exec {
        if !land.put.iter().any(|(p, _)| p == path) {
            bail!("--exec {path} names no --put");
        }
    }
    let mut files = Vec::new();
    for (path, local) in &land.put {
        let bytes = std::fs::read(local).with_context(|| format!("reading {}", local.display()))?;
        let sha = client.put_file(&bytes).with_context(|| format!("uploading {path}"))?;
        files.push(FileChange::put(path.clone(), sha, exec.contains(path.as_str())));
    }
    files.extend(land.remove.iter().map(FileChange::remove));
    client.land(&LandRequest {
        built_on: land.built_on,
        author: land.author,
        why: land.why,
        files,
        request_id: None,
        require_latest: false,
    })
}

pub fn describe(refusal: &Refusal) -> String {
    match refusal {
        Refusal::Moved { moved, latest } => {
            let paths: Vec<String> = moved.iter().map(|m| format!("{} (at {})", m.path, m.number)).collect();
            format!("refused: changed since then: {}; latest is {latest}", paths.join(", "))
        }
        Refusal::PathClash { clashes } => {
            let pairs: Vec<String> = clashes.iter().map(|c| format!("{} with {}", c.path, c.with)).collect();
            format!("refused: paths clash: {}", pairs.join(", "))
        }
        Refusal::MissingFiles { missing } => format!("refused: contents never uploaded: {}", missing.join(", ")),
        Refusal::RequestIdReused { request_id, number } => {
            format!("refused: request id {request_id} already used by {number}")
        }
        Refusal::NotLatest { latest } => format!("refused: not built on the latest line {latest}"),
        Refusal::ReleaseExists { name, number } => format!("refused: release {name} exists at {number}"),
        Refusal::NotFound { detail } => format!("not found: {detail}"),
        Refusal::Invalid { detail } => format!("refused: {detail}"),
    }
}

pub fn parse_put(spec: &str) -> Result<(String, PathBuf)> {
    match spec.split_once('=') {
        Some((path, local)) if !path.is_empty() && !local.is_empty() => Ok((path.to_string(), PathBuf::from(local))),
        _ => bail!("--put takes <path>=<localfile>, not {spec:?}"),
    }
}
