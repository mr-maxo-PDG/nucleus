//! Views: a folder whose files arrive from the cache when read, at a base number.
//! Changes are found by hashing only the paths the backend saw touched.

pub mod backend;
pub mod db;
pub mod eol;
pub mod ignore;
pub mod index;
pub mod plain;
#[cfg(windows)]
pub mod projfs;

use crate::cache::Cache;
use crate::failpoint;
use anyhow::{anyhow, bail, Context, Result};
use backend::{Allow, Backend, DiskState, Outcome, Projection, Provider, Touch};
use db::{now_ms, BehindRow, Db, PathTable, ViewRow};
use index::{fold, is_marker, FileInfo, Index, MARKER_DIR};
use nucleus_server::client::Client;
use nucleus_server::ntfs::lowercase_fold;
use nucleus_server::store::{sha256_hex, FileChange, LandRequest, Landed, Refusal};
use nucleus_server::union::{merged_executable, union_merge, GitAttributes};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock, RwLockReadGuard};

pub const MARKER_FILE: &str = "view";
/// In the marker folder: where a backend writes a file before moving it into place.
pub const TMP_DIR: &str = "tmp";
/// In the marker folder: where a backend moves a file while it puts a new one in its place.
pub const STASH_DIR: &str = "stash";
pub const WINDOWS_ONLY: &str = "views are Windows-only for now";

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ChangeKind {
    Added,
    Modified,
    Removed,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Change {
    pub path: String,
    pub change: ChangeKind,
    /// `None` for a removal.
    pub sha256: Option<String>,
    pub executable: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Status {
    pub id: String,
    pub root: PathBuf,
    pub base: i64,
    pub changes: Vec<Change>,
    /// Paths a sync could not update, so the disk still holds an older version.
    pub behind: Vec<String>,
    /// Paths changed here and upstream, until `nuc resolve` takes what is on disk for each.
    /// Submit refuses while any is left.
    pub conflicts: Vec<String>,
    /// Paths a sync could not fetch, so nothing is on disk for them yet.
    #[serde(default)]
    pub missing: Vec<String>,
    /// Paths status could not check; they stay touched and are checked again.
    #[serde(default)]
    pub failed: Vec<Failed>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Failed {
    pub path: String,
    pub error: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct SyncReport {
    pub from: i64,
    pub to: i64,
    pub updated: Vec<String>,
    pub removed: Vec<String>,
    /// Changed here and upstream: the local version was kept.
    pub conflicts: Vec<String>,
    /// Changed here and upstream and marked `merge=union`: the view holds git's union merge of
    /// both, a local change against the new base.
    #[serde(default)]
    pub union_merged: Vec<String>,
    /// Could not be updated; they stay behind and are retried.
    pub failed: Vec<Failed>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct DiscardReport {
    pub base: i64,
    /// Added here: deleted.
    pub removed: Vec<String>,
    /// Put back to the base's version.
    pub restored: Vec<String>,
    /// Could not be undone; status still reports each.
    pub failed: Vec<Failed>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "result", rename_all = "snake_case")]
pub enum SubmitAnswer {
    Landed { landed: Landed, sync: SyncReport },
    Refused { refusal: Refusal },
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ViewInfo {
    pub id: String,
    pub root: PathBuf,
    pub server: String,
    pub base: i64,
    pub running: bool,
    pub error: Option<String>,
    /// The hydration log's in-memory state while the view runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hydration: Option<crate::hydration::Live>,
}

struct TouchedPath {
    path: String,
    dir: bool,
    moved: bool,
    /// The path a rename or hardlink brought it from.
    from: Option<String>,
    generation: u64,
}

#[derive(Default)]
struct Touched {
    by_fold: HashMap<String, TouchedPath>,
    next: u64,
}

pub struct View {
    pub id: String,
    pub root: PathBuf,
    pub server: String,
    client: Client,
    cache: Arc<Cache>,
    db: Arc<Db>,
    index: RwLock<Arc<Index>>,
    arrivals: Mutex<Vec<(i64, i64)>>,
    touched: Mutex<Touched>,
    behind: Mutex<HashMap<String, BehindRow>>,
    /// Folded path to spelling, mirroring the db tables of the same names; `placed` also
    /// holds whether the platform has confirmed writing it.
    placed: Mutex<HashMap<String, (String, bool)>>,
    hidden: Mutex<HashMap<String, String>>,
    conflicts: Mutex<BTreeMap<String, String>>,
    /// Touched paths the db failed to record; the next command writes them or fails.
    unsaved: Mutex<HashSet<String>>,
    /// Placed paths whose confirmation the db failed to record, by folded path; the next
    /// command records them or fails.
    unconfirmed: Mutex<HashMap<String, String>>,
    /// Placed paths in folders start could not list (folded path to path and confirmed): whether
    /// each was deleted while stopped is not known yet.
    unverified: Mutex<HashMap<String, (String, bool)>>,
    projection: Mutex<Option<Arc<dyn Projection>>>,
    /// The base a sync was moving from when the daemon stopped, if it stopped midway.
    moving_from: Mutex<Option<i64>>,
    /// Touched `.gitignore` and `.gitattributes` paths whose folder was walked for what they
    /// change, by folded path, with the generation of the touch.
    rules_walked: Mutex<HashMap<String, u64>>,
    /// Serialises status, submit, sync and stop on this view.
    op: Mutex<()>,
}

struct Local {
    change: Change,
    bytes: Option<Vec<u8>>,
}

struct Scan {
    /// By `change_key`.
    changes: BTreeMap<String, Local>,
    /// Touched entries under which nothing differs from the base, with their generation.
    clean: Vec<(String, u64)>,
    /// Paths that could not be checked. Their touched entries stay.
    failed: Vec<Failed>,
    /// Base files holding what git stores for the base, but not as a new view would hold them.
    /// No change, so status shows none; they stay touched, and discard puts each back.
    drifted: Vec<String>,
}

/// What `classify` finds at one path.
#[derive(Default)]
struct Found {
    changes: Vec<Local>,
    drifted: bool,
}

/// A change's key in a scan: its folded path, but for an added path the base holds under
/// another spelling or as the file a link replaced, which sits beside that path's removal.
fn change_key(index: &Index, change: &Change) -> String {
    let key = fold(&change.path);
    if change.change == ChangeKind::Added && index.file(&change.path).is_some() {
        return format!("{key}\0");
    }
    key
}

/// A discard's progress: the report, and which folded paths it put back or could not.
struct Undo {
    report: DiscardReport,
    done: HashSet<String>,
    failed: HashSet<String>,
}

impl Undo {
    fn fail(&mut self, path: &str, error: impl std::fmt::Display) {
        if self.failed.insert(fold(path)) {
            self.report.failed.push(failed(path, error));
        }
    }

    /// A path can be in both lists: a link or a case rename removed, then the base's file restored.
    fn undone(&mut self, path: &str, removed: bool) {
        let key = fold(path);
        self.done.insert(key.clone());
        let list = if removed { &mut self.report.removed } else { &mut self.report.restored };
        if !list.iter().any(|p| fold(p) == key) {
            list.push(path.to_string());
        }
    }
}

struct Snapshot {
    key: String,
    path: String,
    dir: bool,
    moved: bool,
    from: Option<String>,
    generation: u64,
}

impl Provider for View {
    fn index(&self) -> Arc<Index> {
        self.read_index().clone()
    }

    fn read_index(&self) -> RwLockReadGuard<'_, Arc<Index>> {
        self.index.read().unwrap_or_else(|e| e.into_inner())
    }

    fn content(&self, sha: &str) -> Result<Vec<u8>> {
        self.cache.read(sha, &self.client)
    }

    fn touched(&self, touch: Touch) {
        let path = touch.path.replace('\\', "/").trim_matches('/').to_string();
        if path.is_empty() || is_marker(&path) {
            return;
        }
        let key = fold(&path);
        failpoint::reached("reach-touch", &path);
        let raw_from = touch.from.map(|f| f.replace('\\', "/").trim_matches('/').to_string()).filter(|f| !is_marker(f));
        let in_base = raw_from.as_ref().is_some_and(|f| Provider::index(self).file(f).is_some());
        // The db is written under the lock, so an untouch cannot delete the row of a newer touch.
        let mut touched = lock(&self.touched);
        // A rename of a file renamed here before came from where that one came from. One with no
        // past (an editor's temporary file saved over this path) leaves this path's own.
        let from = raw_from.clone().and_then(|f| match touched.by_fold.get(&fold(&f)).and_then(|t| t.from.clone()) {
            Some(from) => Some(from),
            None => in_base.then_some(f),
        });
        // A renamed folder takes along what was recorded for the files in it, and the old paths
        // keep none of it.
        let carried: Vec<(String, String, String)> = match (&raw_from, touch.dir) {
            (Some(old), true) => {
                let prefix = format!("{}/", fold(old));
                let depth = old.split('/').count();
                touched
                    .by_fold
                    .iter()
                    .filter(|(k, t)| k.starts_with(&prefix) && t.from.is_some())
                    .map(|(_, t)| {
                        let rest: Vec<&str> = t.path.split('/').skip(depth).collect();
                        (format!("{path}/{}", rest.join("/")), t.from.clone().unwrap_or_default(), t.path.clone())
                    })
                    .collect()
            }
            _ => Vec::new(),
        };
        touched.next += 1;
        let generation = touched.next;
        let mut fresh = !touched.by_fold.contains_key(&key);
        let t = touched.by_fold.entry(key.clone()).or_insert_with(|| TouchedPath {
            path: path.clone(),
            dir: false,
            moved: false,
            from: None,
            generation,
        });
        t.generation = generation;
        // Deleted or renamed away, the file it came from no longer describes what is here.
        let forgets = touch.gone && t.from.is_some();
        fresh |= (touch.dir && !t.dir) || (touch.moved && !t.moved) || (from.is_some() && from != t.from) || forgets;
        t.dir |= touch.dir;
        t.moved |= touch.moved;
        if from.is_some() {
            t.from = from;
        } else if forgets {
            t.from = None;
        }
        if fresh {
            let (dir, moved, from) = (t.dir, t.moved, t.from.clone());
            let saved = failpoint::fail_once("fail-touch-db", &path)
                .and_then(|_| self.db.touch(&self.id, &path, dir, moved, from.as_deref()));
            if let Err(e) = saved {
                eprintln!("view {}: could not record {path}: {e:#}", self.id);
                lock(&self.unsaved).insert(key);
            }
        }
        drop(touched);
        for (path, from, old) in carried {
            self.touched(Touch { path, dir: false, moved: true, from: Some(from), gone: false });
            self.touched(Touch { path: old, dir: false, moved: false, from: None, gone: true });
        }
    }

    fn placing(&self, path: &str) -> Result<()> {
        let key = fold(path);
        if lock(&self.placed).contains_key(&key) {
            return Ok(());
        }
        self.db.set_placed(&self.id, path, false)?;
        lock(&self.placed).insert(key, (path.to_string(), false));
        Ok(())
    }

    fn placed(&self, path: &str) {
        let key = fold(path);
        if lock(&self.placed).get(&key).is_some_and(|(_, confirmed)| *confirmed) {
            return;
        }
        match failpoint::fail_once("fail-confirm-placing", path).and_then(|_| self.db.set_placed(&self.id, path, true)) {
            Ok(()) => {
                lock(&self.placed).insert(key, (path.to_string(), true));
            }
            Err(e) => {
                eprintln!("view {}: could not confirm placing {path}: {e:#}", self.id);
                lock(&self.unconfirmed).insert(key, path.to_string());
            }
        }
    }

    fn unplacing(&self, path: &str) -> Vec<String> {
        let gone: Vec<String> = take_under(&self.placed, path).into_iter().map(|(p, _)| p).collect();
        if let Err(e) = self.db.remove_paths(PathTable::Placed, &self.id, &gone) {
            eprintln!("view {}: could not forget placing {path}: {e:#}", self.id);
        }
        gone
    }

    fn changing(&self, path: &str, expect: Option<&str>, new: Option<&str>) -> Result<()> {
        self.db.set_pending(&self.id, path, expect, new)
    }

    fn stashing(&self, path: &str, stash: &str) -> Result<()> {
        self.db.set_pending_stash(&self.id, path, stash)
    }

    fn owns_tombstone(&self, path: &str) -> Result<()> {
        self.db.set_pending_own_tombstone(&self.id, path)
    }

    fn changed(&self, path: &str) {
        if let Err(e) = self.db.remove_paths(PathTable::Pending, &self.id, &[path.to_string()]) {
            eprintln!("view {}: could not clear the pending change of {path}: {e:#}", self.id);
        }
    }

    fn hidden(&self, path: &str) -> bool {
        let hidden = lock(&self.hidden);
        !hidden.is_empty() && std::iter::once(path).chain(ancestors(path)).any(|p| hidden.contains_key(&fold(p)))
    }

    fn found_deleted(&self, index: &Index, path: &str) -> Result<bool> {
        // Recorded before it stops being unverified, so a racing caller that misses it here finds
        // a deletion already hidden rather than placing it.
        let Some((path, confirmed)) = lock(&self.unverified).get(&fold(path)).cloned() else { return Ok(Provider::hidden(self, path)) };
        let hidden = self.deleted_while_stopped(index, &path, confirmed)?;
        failpoint::hold_once("hold-once-while-recording-deleted", &path);
        lock(&self.unverified).remove(&fold(&path));
        Ok(hidden)
    }
}

/// Git's ignore verdicts against one base, from the `.gitignore` files as the view holds them
/// now. Made afresh by each command, so an edit to one counts at the next.
struct Ignored<'a> {
    view: &'a View,
    projection: &'a dyn Projection,
    base: &'a Index,
    rules: ignore::Ignore,
}

impl<'a> Ignored<'a> {
    fn new(view: &'a View, projection: &'a dyn Projection, base: &'a Index) -> Self {
        Self { view, projection, base, rules: ignore::Ignore::new() }
    }

    /// Never true of what the base tracks: git ignores only untracked paths.
    fn check(&mut self, path: &str, is_dir: bool) -> Result<bool> {
        let tracked = if is_dir { self.base.is_dir(path) } else { self.base.file(path).is_some() };
        if tracked {
            return Ok(false);
        }
        let (view, projection, base) = (self.view, self.projection, self.base);
        self.rules.is_ignored(path, is_dir, &mut |file| view.gitignore(projection, base, file))
    }

    /// Ignored whether a file or a folder, so nothing on disk need be asked.
    fn in_excluded_dir(&mut self, path: &str) -> Result<bool> {
        if self.base.lookup(path).is_some() {
            return Ok(false);
        }
        let (view, projection, base) = (self.view, self.projection, self.base);
        self.rules.in_excluded_dir(path, &mut |file| view.gitignore(projection, base, file))
    }
}

/// What `git add` would store for a file, by the `.gitattributes` as the view holds them, against
/// one base. Made afresh by each command, so an edit to one counts at the next.
struct Normalizer<'a> {
    view: &'a View,
    projection: &'a dyn Projection,
    base: &'a Index,
    attributes: GitAttributes,
}

struct OnDisk {
    raw: String,
    /// Of the bytes git would store.
    git: String,
}

/// What a union merge of a path changed on both sides merges, by sha256.
struct Sides<'a> {
    /// The version both changed; `None`: added on both.
    base: Option<&'a str>,
    /// The local file as git would store it.
    ours: &'a str,
    theirs: &'a FileInfo,
    /// The merged file's bit, `None` where git stops.
    executable: Option<bool>,
}

impl<'a> Normalizer<'a> {
    fn new(view: &'a View, projection: &'a dyn Projection, base: &'a Index) -> Self {
        Self { view, projection, base, attributes: GitAttributes::ignoring_case() }
    }

    fn to_git(&mut self, path: &str, bytes: Vec<u8>) -> Result<Vec<u8>> {
        let (view, projection, base) = (self.view, self.projection, self.base);
        let values = self.attributes.values(path, &mut |file| view.attributes_file(projection, base, file))?;
        eol::to_git(eol::checkin(&values), bytes, || base.file(path).map(|(_, f)| view.content(&f.sha256)).transpose())
    }

    /// `None` if nothing is on disk at `path`.
    fn disk(&mut self, path: &str) -> Result<Option<OnDisk>> {
        match self.projection.state(path)? {
            DiskState::Virtual | DiskState::Tombstone => Ok(None),
            DiskState::Clean | DiskState::Changed => match std::fs::read(self.view.root.join(path)) {
                Ok(bytes) => {
                    let (raw, len) = (sha256_hex(&bytes), bytes.len());
                    let stored = self.to_git(path, bytes)?;
                    let git = if stored.len() == len { raw.clone() } else { sha256_hex(&stored) };
                    Ok(Some(OnDisk { raw, git }))
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
                Err(e) => Err(e.into()),
            },
        }
    }
}

fn is_gitignore(path: &str) -> bool {
    path.rsplit('/').next().is_some_and(|name| name.eq_ignore_ascii_case(".gitignore"))
}

fn is_rule_file(path: &str) -> bool {
    is_gitignore(path) || path.rsplit('/').next().is_some_and(|name| name.eq_ignore_ascii_case(".gitattributes"))
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// `path`'s folders, nearest first.
fn ancestors(path: &str) -> impl Iterator<Item = &str> {
    path.rmatch_indices('/').map(move |(i, _)| &path[..i])
}

/// Removes `path` and everything under it from a folded-key map; returns their values.
fn take_under<V>(map: &Mutex<HashMap<String, V>>, path: &str) -> Vec<V> {
    let key = fold(path);
    let prefix = format!("{key}/");
    let mut map = lock(map);
    let keys: Vec<String> = map.keys().filter(|k| **k == key || k.starts_with(&prefix)).cloned().collect();
    keys.iter().filter_map(|k| map.remove(k)).collect()
}

fn removal(path: &str) -> Local {
    Local { change: Change { path: path.to_string(), change: ChangeKind::Removed, sha256: None, executable: false }, bytes: None }
}

fn touch(path: &str) -> Touch {
    Touch { path: path.to_string(), dir: false, moved: false, from: None, gone: false }
}

/// A junction or symlink: nuc never looks or acts through one.
fn is_link(full: &Path) -> bool {
    std::fs::symlink_metadata(full).is_ok_and(|m| m.file_type().is_symlink())
}

/// Removes the link at `full`, never what it points at.
fn remove_link(full: &Path) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::FileTypeExt;
        if std::fs::symlink_metadata(full)?.file_type().is_symlink_dir() {
            return std::fs::remove_dir(full);
        }
    }
    std::fs::remove_file(full)
}

/// `path` under `root` as the disk spells it; `None` if any part is not on disk or lies past a link.
#[cfg(windows)]
fn on_disk_spelling(root: &Path, path: &str) -> Result<Option<String>> {
    let names: Vec<&str> = path.split('/').collect();
    let (mut at, mut spelled) = (root.to_path_buf(), Vec::new());
    for (i, name) in names.iter().enumerate() {
        at.push(name);
        match projfs::spelled(&at)? {
            Some((name, folder)) if folder || i + 1 == names.len() => spelled.push(name),
            _ => return Ok(None),
        }
    }
    Ok(Some(spelled.join("/")))
}

#[cfg(not(windows))]
fn on_disk_spelling(root: &Path, path: &str) -> Result<Option<String>> {
    Ok(std::fs::symlink_metadata(root.join(path)).is_ok().then(|| path.to_string()))
}

/// Attributes a user can give a file or folder and neither a placeholder nor a file nuc writes
/// has: read-only, hidden, system, temporary, sparse, compressed, offline, not indexed,
/// encrypted, integrity, no scrub.
const OWN_ATTRIBUTES: u32 = 0x1 | 0x2 | 0x4 | 0x100 | 0x200 | 0x800 | 0x1000 | 0x2000 | 0x4000 | 0x8000 | 0x20000;
/// Those of them a new file or folder takes from the folder it is made in.
const INHERITED_ATTRIBUTES: u32 = 0x800 | 0x2000 | 0x4000 | 0x8000 | 0x20000;

/// What a file or folder holds besides its bytes.
struct Extras {
    attributes: u32,
    mtime_ms: i64,
    links: u32,
    /// Data streams: one for a file unless something added a named one, none for a folder.
    streams: usize,
}

/// Read through one handle opened for attributes only and never through a link, so no
/// placeholder is hydrated. A placeholder's listing shows the sparse bit; this does not.
#[cfg(windows)]
fn extras(full: &Path) -> Result<Extras> {
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        FileStreamInfo, GetFileInformationByHandle, GetFileInformationByHandleEx, BY_HANDLE_FILE_INFORMATION,
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES, FILE_STREAM_INFO,
    };
    let what = || format!("reading the metadata of {}", full.display());
    let file = std::fs::OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .share_mode(7)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(full)
        .with_context(what)?;
    let handle = file.as_raw_handle();
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    if unsafe { GetFileInformationByHandle(handle, &mut info) } == 0 {
        return Err(std::io::Error::last_os_error()).with_context(what);
    }
    let mut buf = vec![0u64; 128];
    let streams = loop {
        let bytes = (buf.len() * 8) as u32;
        if unsafe { GetFileInformationByHandleEx(handle, FileStreamInfo, buf.as_mut_ptr() as *mut std::ffi::c_void, bytes) } != 0 {
            let (mut count, mut at) = (1, 0usize);
            loop {
                let entry = unsafe { &*((buf.as_ptr() as *const u8).add(at) as *const FILE_STREAM_INFO) };
                if entry.NextEntryOffset == 0 {
                    break;
                }
                (count, at) = (count + 1, at + entry.NextEntryOffset as usize);
            }
            break count;
        }
        let e = std::io::Error::last_os_error();
        match e.raw_os_error() {
            // ERROR_HANDLE_EOF: no stream at all, as for a folder.
            Some(38) => break 0,
            // ERROR_MORE_DATA, ERROR_INSUFFICIENT_BUFFER
            Some(234 | 122) if buf.len() < 1 << 17 => buf.resize(buf.len() * 8, 0),
            _ => return Err(e).with_context(what),
        }
    };
    let ticks = (u64::from(info.ftLastWriteTime.dwHighDateTime) << 32) | u64::from(info.ftLastWriteTime.dwLowDateTime);
    let mtime_ms = (ticks / 10_000) as i64 - 11_644_473_600_000;
    Ok(Extras { attributes: info.dwFileAttributes, mtime_ms, links: info.nNumberOfLinks, streams })
}

#[cfg(not(windows))]
fn extras(full: &Path) -> Result<Extras> {
    let meta = std::fs::symlink_metadata(full)?;
    let mtime_ms = meta.modified()?.duration_since(std::time::UNIX_EPOCH).map_or(-1, |d| d.as_millis() as i64);
    #[cfg(unix)]
    let links = std::os::unix::fs::MetadataExt::nlink(&meta) as u32;
    #[cfg(not(unix))]
    let links = 1;
    let attributes = if meta.permissions().readonly() { 0x1 } else { 0 };
    Ok(Extras { attributes, mtime_ms, links, streams: usize::from(!meta.is_dir()) })
}

/// Whether what is at `full`, holding the base's bytes, has what neither a placeholder nor what
/// nuc writes has: an attribute of `OWN_ATTRIBUTES` the view's root does not pass down
/// (`inherited`), a named stream, and for the base's `file` another mtime or a second link.
fn has_own_metadata(full: &Path, file: Option<&FileInfo>, inherited: u32) -> Result<bool> {
    let found = extras(full)?;
    if found.attributes & OWN_ATTRIBUTES & !inherited != 0 {
        return Ok(true);
    }
    Ok(match file {
        Some(file) => found.mtime_ms != file.time_ms.max(0) || found.links > 1 || found.streams > 1,
        None => found.streams > 0,
    })
}

/// Clears the attributes of `OWN_ATTRIBUTES` that SetFileAttributesW can clear but those the
/// root passes down (`inherited`), and removes every named stream, keeping the folder at `full`
/// where it is. The caller checks what is left.
#[cfg(windows)]
fn clear_own_metadata(full: &Path, inherited: u32) -> Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        DeleteFileW, FileStreamInfo, GetFileInformationByHandleEx, SetFileAttributesW, FILE_FLAG_BACKUP_SEMANTICS,
        FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES, FILE_STREAM_INFO,
    };
    let wide = |p: &std::ffi::OsStr| p.encode_wide().chain(std::iter::once(0)).collect::<Vec<u16>>();
    let found = extras(full)?;
    // FILE_ATTRIBUTE_ARCHIVE, or NORMAL when nothing is left.
    let kept = found.attributes & (0x20 | (inherited & 0x2000));
    if unsafe { SetFileAttributesW(wide(full.as_os_str()).as_ptr(), if kept == 0 { 0x80 } else { kept }) } == 0 {
        return Err(std::io::Error::last_os_error()).with_context(|| format!("clearing the attributes of {}", full.display()));
    }
    if found.streams == 0 {
        return Ok(());
    }
    let file = std::fs::OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .share_mode(7)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(full)
        .with_context(|| format!("opening {}", full.display()))?;
    let mut buf = vec![0u64; 1 << 13];
    let listed = unsafe {
        GetFileInformationByHandleEx(file.as_raw_handle(), FileStreamInfo, buf.as_mut_ptr() as *mut std::ffi::c_void, (buf.len() * 8) as u32)
    };
    if listed == 0 {
        return Err(std::io::Error::last_os_error()).with_context(|| format!("listing the streams of {}", full.display()));
    }
    drop(file);
    let mut at = 0usize;
    loop {
        let entry = unsafe { &*((buf.as_ptr() as *const u8).add(at) as *const FILE_STREAM_INFO) };
        let name = unsafe { std::slice::from_raw_parts(entry.StreamName.as_ptr(), entry.StreamNameLength as usize / 2) };
        let mut path = full.as_os_str().to_os_string();
        path.push(String::from_utf16_lossy(name));
        if unsafe { DeleteFileW(wide(&path).as_ptr()) } == 0 {
            return Err(std::io::Error::last_os_error()).with_context(|| format!("removing a stream of {}", full.display()));
        }
        if entry.NextEntryOffset == 0 {
            return Ok(());
        }
        at += entry.NextEntryOffset as usize;
    }
}

#[cfg(not(windows))]
fn clear_own_metadata(full: &Path, _inherited: u32) -> Result<()> {
    let mut permissions = std::fs::symlink_metadata(full)?.permissions();
    #[allow(clippy::permissions_set_readonly_false)]
    permissions.set_readonly(false);
    Ok(std::fs::set_permissions(full, permissions)?)
}

/// Renames `from` to `to`, failing with AlreadyExists rather than replacing anything there.
pub(crate) fn move_new(from: &Path, to: &Path) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Storage::FileSystem::MoveFileExW;
        let wide = |p: &Path| p.as_os_str().encode_wide().chain(std::iter::once(0)).collect::<Vec<u16>>();
        if unsafe { MoveFileExW(wide(from).as_ptr(), wide(to).as_ptr(), 0) } == 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    }
    #[cfg(not(windows))]
    {
        std::fs::hard_link(from, to)?;
        std::fs::remove_file(from)
    }
}

/// A listing failed because a file has taken the folder's place.
fn not_a_folder(e: &std::io::Error) -> bool {
    e.kind() == std::io::ErrorKind::NotADirectory || e.raw_os_error() == Some(267)
}

fn failed(path: &str, e: impl std::fmt::Display) -> Failed {
    Failed { path: path.to_string(), error: format!("{e:#}") }
}

impl View {
    pub fn load(row: &ViewRow, cache: Arc<Cache>, db: Arc<Db>) -> Result<Arc<Self>> {
        let client = Client::new(&row.server);
        let tree = match cache.tree(row.base, &client)? {
            Ok(tree) => tree,
            Err(refusal) => bail!("tree {} for view {}: {}", row.base, row.id, crate::api::describe(&refusal)),
        };
        let mut touched = Touched::default();
        for (path, dir, moved, from) in db.touched(&row.id)? {
            touched.next += 1;
            let generation = touched.next;
            touched.by_fold.insert(fold(&path), TouchedPath { path, dir, moved, from, generation });
        }
        let behind = db.behind(&row.id)?.into_iter().map(|b| (fold(&b.path), b)).collect();
        let arrivals = db.arrivals(&row.id)?;
        let by_fold = |paths: Vec<String>| paths.into_iter().map(|p| (fold(&p), p)).collect::<HashMap<_, _>>();
        let placed = db.placed(&row.id)?.into_iter().map(|(p, confirmed)| (fold(&p), (p, confirmed))).collect();
        let hidden = by_fold(db.paths(PathTable::Hidden, &row.id)?);
        let conflicts = db.paths(PathTable::Conflicts, &row.id)?.into_iter().map(|p| (fold(&p), p)).collect();
        Ok(Arc::new(Self {
            id: row.id.clone(),
            root: row.root.clone(),
            server: row.server.clone(),
            client,
            cache,
            index: RwLock::new(Arc::new(Index::build(row.base, &tree, &arrivals))),
            arrivals: Mutex::new(arrivals),
            db,
            touched: Mutex::new(touched),
            behind: Mutex::new(behind),
            placed: Mutex::new(placed),
            hidden: Mutex::new(hidden),
            conflicts: Mutex::new(conflicts),
            unsaved: Mutex::new(HashSet::new()),
            unconfirmed: Mutex::new(HashMap::new()),
            unverified: Mutex::new(HashMap::new()),
            projection: Mutex::new(None),
            moving_from: Mutex::new(row.moving_from),
            rules_walked: Mutex::new(HashMap::new()),
            op: Mutex::new(()),
        }))
    }

    pub fn instance(&self) -> Result<[u8; 16]> {
        instance_of(&self.id)
    }

    pub fn base(&self) -> i64 {
        Provider::index(self).number
    }

    pub fn running(&self) -> bool {
        self.projection.lock().unwrap_or_else(|e| e.into_inner()).is_some()
    }

    fn projection(&self) -> Result<Arc<dyn Projection>> {
        self.projection
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .ok_or_else(|| anyhow!("view {} is not running", self.id))
    }

    /// Starts projecting, then finds edits made while nothing was watching before any
    /// command can read the touched set.
    pub fn start(self: &Arc<Self>, backend: &dyn Backend) -> Result<()> {
        let _op = self.op.lock().unwrap_or_else(|e| e.into_inner());
        clean_tmp(&self.root, &self.id);
        self.find_deleted_while_stopped()?;
        let provider: Arc<dyn Provider> = self.clone();
        let projection: Arc<dyn Projection> = Arc::from(backend.start(&self.root, self.instance()?, provider)?);
        *self.projection.lock().unwrap_or_else(|e| e.into_inner()) = Some(projection.clone());
        let ready = self
            .finish_pending(projection.as_ref())
            .and_then(|_| self.reconcile(projection.as_ref()))
            .and_then(|_| self.resume_move(projection.as_ref()));
        if ready.is_err() {
            // Not one bad path: those are reported per path. The projection holds this view as its
            // provider: only stopping it breaks the cycle.
            if let Some(projection) = self.projection.lock().unwrap_or_else(|e| e.into_inner()).take() {
                projection.stop();
            }
        }
        ready
    }

    /// Before projecting starts, a listing shows only what is on disk. A path placed there and
    /// now missing left no tombstone, so projecting would bring it back unless it is recorded.
    fn find_deleted_while_stopped(&self) -> Result<()> {
        let index = Provider::index(self);
        let mut placed: Vec<(String, bool)> = lock(&self.placed).values().cloned().collect();
        placed.sort_by_key(|(p, _)| p.matches('/').count());
        let mut listings: HashMap<String, std::result::Result<Option<HashSet<String>>, std::io::ErrorKind>> = HashMap::new();
        let linked = |dir: &str| std::iter::once(dir).chain(ancestors(dir)).any(|d| !d.is_empty() && is_link(&self.root.join(d)));
        for (path, confirmed) in placed {
            if index.lookup(&path).is_none() || Provider::hidden(self, &path) {
                continue;
            }
            let (parent, name) = path.rsplit_once('/').unwrap_or(("", &path));
            // `None` past a link: what it lists is outside the view, and the link itself is found
            // once the view runs.
            let listed = listings.entry(fold(parent)).or_insert_with(|| match (!linked(parent)).then(|| std::fs::read_dir(self.root.join(parent))) {
                None => Ok(None),
                Some(Ok(entries)) => Ok(Some(entries.filter_map(|e| e.ok()).map(|e| fold(&e.file_name().to_string_lossy())).collect())),
                Some(Err(e)) => {
                    if e.kind() != std::io::ErrorKind::NotFound {
                        eprintln!("view {}: listing {parent}: {e}; checked again by each command", self.id);
                    }
                    Err(e.kind())
                }
            });
            match listed {
                Ok(Some(names)) if !names.contains(&fold(name)) => {
                    self.deleted_while_stopped(&index, &path, confirmed)?;
                }
                Ok(_) => {}
                // Deleted itself, so its own entry above decided.
                Err(std::io::ErrorKind::NotFound) => {}
                Err(_) => {
                    lock(&self.unverified).insert(fold(&path), (path.clone(), confirmed));
                }
            }
        }
        Ok(())
    }

    /// `path`, placed before, is missing from disk. Confirmed, it was deleted while nothing
    /// watched, and is hidden; returns whether it is.
    fn deleted_while_stopped(&self, index: &Index, path: &str, confirmed: bool) -> Result<bool> {
        if !confirmed {
            // A kill before the write and a deletion while stopped leave the same nothing, so the
            // base is served again and the conflict asks the user. Conflict first: a kill between
            // the two must not leave the base served with nothing asked.
            self.add_conflict(path)?;
            failpoint::exit("exit-before-forgetting-placement", path);
            Provider::unplacing(self, path);
            return Ok(false);
        }
        self.db.add_path(PathTable::Hidden, &self.id, path)?;
        lock(&self.hidden).insert(fold(path), path.to_string());
        self.touched(Touch { path: path.to_string(), dir: index.is_dir(path), moved: false, from: None, gone: true });
        Provider::unplacing(self, path);
        Ok(true)
    }

    /// The check start could not make, for each unverified path that can be looked at now.
    /// Running, ProjFS projects a placed path deleted while stopped as if never placed.
    fn check_unverified(&self, projection: &dyn Projection) -> Result<()> {
        let paths: Vec<String> = lock(&self.unverified).values().map(|(p, _)| p.clone()).collect();
        if paths.is_empty() {
            return Ok(());
        }
        let index = Provider::index(self);
        for path in paths {
            if index.lookup(&path).is_some() && !Provider::hidden(self, &path) {
                match failpoint::fail_while("fail-check-unverified", &path).and_then(|_| projection.state(&path)) {
                    Ok(DiskState::Virtual) => {
                        Provider::found_deleted(self, &index, &path)?;
                    }
                    Ok(_) => {}
                    Err(e) => {
                        eprintln!("view {}: checking {path}: {e:#}", self.id);
                        continue;
                    }
                }
            }
            lock(&self.unverified).remove(&fold(&path));
        }
        Ok(())
    }

    /// Nothing of the user's can be at `path`: it was never placed, nor touched, nor anything
    /// above it (a folder made, deleted or unreadable here is touched), so the provider serves
    /// whatever the base holds there.
    fn never_used(&self, projection: &dyn Projection, path: &str) -> bool {
        if !projection.serves_unplaced() || lock(&self.placed).contains_key(&fold(path)) {
            return false;
        }
        let touched = lock(&self.touched);
        !std::iter::once(path).chain(ancestors(path)).any(|p| touched.by_fold.contains_key(&fold(p)))
    }

    fn resume_move(&self, projection: &dyn Projection) -> Result<()> {
        let interrupted = *self.moving_from.lock().unwrap_or_else(|e| e.into_inner());
        let Some(from) = interrupted else { return Ok(()) };
        let arrivals = self.arrivals.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let old = match self.cache.tree(from, &self.client)? {
            Ok(tree) => Index::build(from, &tree, &arrivals),
            Err(refusal) => bail!("resuming the sync from {from}: {}", crate::api::describe(&refusal)),
        };
        let new = Provider::index(self);
        let scan = self.scan(&old, projection, false)?;
        self.forget_hidden_outside(&new)?;
        let mut report = self.apply_move(projection, &old, &new, &scan, &HashMap::new())?;
        report.failed.extend(scan.failed);
        self.db.finish_move(&self.id)?;
        self.moving_from.lock().unwrap_or_else(|e| e.into_inner()).take();
        if !report.conflicts.is_empty() || !report.failed.is_empty() {
            eprintln!("view {}: resumed sync {from} -> {}: {report:?}", self.id, new.number);
        }
        Ok(())
    }

    pub fn stop(&self) {
        let _op = self.op.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(projection) = self.projection.lock().unwrap_or_else(|e| e.into_inner()).take() {
            projection.stop();
        }
    }

    /// Finds edits made while nothing watched. A path that cannot be checked is touched, so
    /// status checks it again and reports it; only the root failing stops the view.
    fn reconcile(&self, projection: &dyn Projection) -> Result<()> {
        let index = Provider::index(self);
        let mut broken = Vec::new();
        self.find_deleted(&index, projection, "", &mut broken)?;
        let (mut found, mut folders) = (Vec::new(), Vec::new());
        let mut ignored = Ignored::new(self, projection, &index);
        self.walk_disk(projection, &mut ignored, "", Some(&mut folders), &mut found, &mut broken)?;
        for (path, state) in found {
            if state == DiskState::Changed {
                self.touched(touch(&path));
            }
        }
        // An empty folder made meanwhile holds no file to find it by.
        for dir in folders.into_iter().filter(|d| !index.is_dir(d)) {
            self.touched(Touch { dir: true, ..touch(&dir) });
        }
        for f in broken {
            eprintln!("view {}: checking {}: {}", self.id, f.path, f.error);
            self.touched(Touch { path: f.path, dir: true, moved: false, from: None, gone: false });
        }
        Ok(())
    }

    /// Marks base entries missing from the listing of `dir`: deleted while nothing watched. A
    /// listing costs one enumeration, where asking per path would make a placeholder of each.
    fn find_deleted(&self, index: &Index, projection: &dyn Projection, dir: &str, broken: &mut Vec<Failed>) -> Result<()> {
        let Some(children) = index.children(dir) else { return Ok(()) };
        // What a link lists is outside the view; the walk that follows finds the link itself.
        if !dir.is_empty() && is_link(&self.root.join(dir)) {
            return Ok(());
        }
        let listed: HashSet<String> = match std::fs::read_dir(self.root.join(dir)) {
            Ok(entries) => entries.filter_map(|e| e.ok()).map(|e| fold(&e.file_name().to_string_lossy())).collect(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) if dir.is_empty() => return Err(e).context("listing the view"),
            Err(e) => {
                broken.push(failed(dir, e));
                return Ok(());
            }
        };
        for child in children {
            let is_dir = child.file.is_none();
            if !listed.contains(&fold(&child.name)) {
                self.touched(Touch { path: child.path.clone(), dir: is_dir, moved: false, from: None, gone: true });
            } else if is_dir {
                // A folder only the provider has holds nothing anyone could have deleted.
                match projection.state(&child.path) {
                    Ok(DiskState::Virtual) => {}
                    Ok(_) => self.find_deleted(index, projection, &child.path, broken)?,
                    Err(e) => broken.push(failed(&child.path, e)),
                }
            }
        }
        Ok(())
    }

    /// Files under `dir` that exist on disk, with their state, never descending into folders only
    /// the provider has. Ignored files and folders the base lacks are left out, the folders
    /// unwalked; with `folders`, the folders walked are listed there. Only the root failing to list
    /// is an error; the rest goes to `broken`.
    fn walk_disk(
        &self,
        projection: &dyn Projection,
        ignored: &mut Ignored,
        dir: &str,
        mut folders: Option<&mut Vec<String>>,
        out: &mut Vec<(String, DiskState)>,
        broken: &mut Vec<Failed>,
    ) -> Result<()> {
        let full = self.root.join(dir);
        if !dir.is_empty() && is_link(&full) {
            return Ok(());
        }
        let entries = match std::fs::read_dir(&full) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound || not_a_folder(&e) => return Ok(()),
            Err(e) if dir.is_empty() => return Err(e).context("listing the view"),
            Err(e) => {
                broken.push(failed(dir, e));
                return Ok(());
            }
        };
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(e) => {
                    broken.push(failed(dir, e));
                    continue;
                }
            };
            let Some(name) = entry.file_name().to_str().map(str::to_string) else { continue };
            let rel = if dir.is_empty() { name } else { format!("{dir}/{name}") };
            if is_marker(&rel) {
                continue;
            }
            let state = match projection.state(&rel) {
                Ok(DiskState::Virtual) => continue,
                Ok(state) => state,
                Err(e) => {
                    broken.push(failed(&rel, e));
                    continue;
                }
            };
            let is_dir = match entry.file_type() {
                Ok(kind) => kind.is_dir(),
                Err(e) => {
                    broken.push(failed(&rel, e));
                    continue;
                }
            };
            match ignored.check(&rel, is_dir) {
                Ok(true) => {}
                Ok(false) if is_dir => {
                    if let Some(folders) = folders.as_deref_mut() {
                        folders.push(rel.clone());
                    }
                    self.walk_disk(projection, ignored, &rel, folders.as_deref_mut(), out, broken)?
                }
                Ok(false) => out.push((rel, state)),
                Err(e) => broken.push(failed(&rel, e)),
            }
        }
        Ok(())
    }

    /// Whether the folder holds anything on disk: files or folders the provider did not put
    /// there. Anything it cannot tell counts as something.
    fn holds_anything(&self, projection: &dyn Projection, dir: &str) -> bool {
        let entries = match std::fs::read_dir(self.root.join(dir)) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return false,
            Err(_) => return true,
        };
        entries.into_iter().any(|entry| match entry {
            Ok(entry) => {
                let name = entry.file_name().to_string_lossy().into_owned();
                !matches!(projection.state(&format!("{dir}/{name}")), Ok(DiskState::Virtual))
            }
            Err(_) => true,
        })
    }

    /// A `.gitignore` as the view holds it. What still holds the provider's bytes is read from the
    /// cache: opening a virtual path places it, and reading a placeholder hydrates it.
    fn gitignore(&self, projection: &dyn Projection, base: &Index, path: &str) -> Result<Option<Vec<u8>>> {
        let state = projection.state(path)?;
        let clean = (state == DiskState::Clean && !lock(&self.behind).contains_key(&fold(path)))
            .then(|| base.file(path).map(|(_, file)| file.sha256.clone()))
            .flatten();
        if let Some(sha) = clean {
            return Ok(Some(self.cache.read(&sha, &self.client)?));
        }
        match state {
            DiskState::Tombstone => Ok(None),
            DiskState::Virtual => {
                let index = Provider::index(self);
                let Some((path, file)) = index.file(path) else { return Ok(None) };
                if Provider::hidden(self, path) || self.under_tombstone(projection, path)? {
                    return Ok(None);
                }
                Ok(Some(self.cache.read(&file.sha256, &self.client)?))
            }
            DiskState::Clean | DiskState::Changed => {
                let full = self.root.join(path);
                match std::fs::read(&full) {
                    Ok(bytes) => Ok(Some(bytes)),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound || full.is_dir() => Ok(None),
                    Err(e) => Err(e).with_context(|| format!("reading {}", full.display())),
                }
            }
        }
    }

    /// A `.gitattributes` as `git add -A` reads it: the view's own, read from `base` where that
    /// holds the same bytes. A deleted one says nothing: `add -A` drops it from the index first
    /// unless a path sorting before `.gitattributes` is added before it (git caches the rules).
    fn attributes_file(&self, projection: &dyn Projection, base: &Index, path: &str) -> Result<Option<Vec<u8>>> {
        let from_base = || base.file(path).map(|(_, file)| self.content(&file.sha256)).transpose();
        match projection.state(path)? {
            DiskState::Tombstone => Ok(None),
            DiskState::Virtual if Provider::hidden(self, path) || self.under_tombstone(projection, path)? => Ok(None),
            DiskState::Virtual => from_base(),
            DiskState::Clean if !lock(&self.behind).contains_key(&fold(path)) => from_base(),
            DiskState::Clean | DiskState::Changed => {
                let full = self.root.join(path);
                match std::fs::read(&full) {
                    Ok(bytes) => Ok(Some(bytes)),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound || full.is_dir() => Ok(None),
                    Err(e) => Err(e).with_context(|| format!("reading {}", full.display())),
                }
            }
        }
    }

    /// A deleted or renamed folder leaves a tombstone; the files under it are then simply not
    /// on disk, so they read as virtual although they are gone.
    fn under_tombstone(&self, projection: &dyn Projection, path: &str) -> Result<bool> {
        Ok(self.tombstone_above(projection, path)?.is_some())
    }

    /// The deleted folder whose tombstone hides `path`, if one does.
    fn tombstone_above<'p>(&self, projection: &dyn Projection, path: &'p str) -> Result<Option<&'p str>> {
        let mut at = path;
        while let Some((parent, _)) = at.rsplit_once('/') {
            match projection.state(parent)? {
                DiskState::Tombstone => return Ok(Some(parent)),
                DiskState::Virtual => at = parent,
                DiskState::Clean | DiskState::Changed => return Ok(None),
            }
        }
        Ok(None)
    }

    fn snapshot(&self) -> Vec<Snapshot> {
        let touched = self.touched.lock().unwrap_or_else(|e| e.into_inner());
        touched
            .by_fold
            .iter()
            .map(|(k, t)| Snapshot {
                key: k.clone(),
                path: t.path.clone(),
                dir: t.dir,
                moved: t.moved,
                from: t.from.clone(),
                generation: t.generation,
            })
            .collect()
    }

    /// Forgets a touched path unless it was touched again after `generation` was read.
    fn untouch(&self, key: &str, generation: Option<u64>) {
        // Held throughout, so a touch arriving meanwhile waits and then writes its own row.
        let mut touched = lock(&self.touched);
        let Some(t) = touched.by_fold.get(key) else { return };
        if generation.is_some_and(|g| g != t.generation) {
            return;
        }
        let path = t.path.clone();
        failpoint::hold("hold-untouch", &path);
        if let Err(e) = self.db.untouch(&self.id, &path) {
            eprintln!("view {}: could not forget {path}: {e:#}", self.id);
            return;
        }
        touched.by_fold.remove(key);
    }

    /// Whether `path`, or a folder above it, is placed where start could not look yet.
    fn unverified_at(&self, path: &str) -> bool {
        let unverified = lock(&self.unverified);
        std::iter::once(path).chain(ancestors(path)).any(|p| unverified.contains_key(&fold(p)))
    }

    fn pull_touches(&self, projection: &dyn Projection) -> Result<()> {
        for t in projection.pending_touches()? {
            self.touched(t);
        }
        Ok(())
    }

    /// The disk still holds `old`'s version of `path`, or an edit made to it.
    fn mark_behind(&self, old: &Index, path: &str) {
        let left = old.files().get(path);
        let from = lock(&self.touched).by_fold.get(&fold(path)).and_then(|t| t.from.clone());
        let source = from.map(|f| {
            let bit = old.file(&f).map(|(_, f)| f.executable);
            (f, bit)
        });
        let row = BehindRow {
            path: path.to_string(),
            stale: left.map(|f| f.sha256.clone()),
            executable: left.map(|f| f.executable),
            source,
        };
        self.behind.lock().unwrap_or_else(|e| e.into_inner()).entry(fold(path)).or_insert_with(|| row.clone());
        if let Err(e) = self.db.set_behind(&self.id, &row) {
            eprintln!("view {}: could not record {path} as behind: {e:#}", self.id);
        }
    }

    fn clear_behind(&self, key: &str) {
        let removed = self.behind.lock().unwrap_or_else(|e| e.into_inner()).remove(key);
        if let Some(b) = removed {
            if let Err(e) = self.db.clear_behind(&self.id, &b.path) {
                eprintln!("view {}: could not clear {}: {e:#}", self.id, b.path);
            }
        }
    }

    /// A union merge writes only the base's bit, so a rename's source stops supplying the
    /// path's. One a rename since brought (no longer `source`) stays.
    fn forget_source(&self, key: &str, source: Option<&str>) {
        let mut touched = lock(&self.touched);
        let Some(t) = touched.by_fold.get_mut(key).filter(|t| source.is_some() && t.from.as_deref() == source) else { return };
        t.from = None;
        let (path, dir, moved) = (t.path.clone(), t.dir, t.moved);
        if let Err(e) = self.db.touch(&self.id, &path, dir, moved, None) {
            eprintln!("view {}: could not record {path}: {e:#}", self.id);
            lock(&self.unsaved).insert(key.to_string());
        }
    }

    /// Tries again to bring paths a sync left behind up to the base; returns those still behind.
    fn retry_behind(&self, index: &Index, projection: &dyn Projection) -> Result<Vec<String>> {
        let entries: Vec<(String, BehindRow)> =
            self.behind.lock().unwrap_or_else(|e| e.into_inner()).iter().map(|(k, b)| (k.clone(), b.clone())).collect();
        let mut still = Vec::new();
        let mut normal = Normalizer::new(self, projection, index);
        let mut attributes = GitAttributes::new();
        for (key, BehindRow { path, stale, executable: left, source: left_source }) in entries {
            // Read as virtual, a deletion made while stopped, of it or a folder above, would look served.
            if self.unverified_at(&path) {
                still.push(path);
                continue;
            }
            let wanted = index.file(&path).map(|(_, f)| f.clone());
            // Never placed, and not under a deleted folder: the provider already serves the base's
            // version (a sync that could not look at it marked it behind all the same).
            let served = match projection.state(&path) {
                Ok(DiskState::Virtual) => self.under_tombstone(projection, &path).map(|t| !t),
                Ok(_) => Ok(false),
                Err(e) => Err(e),
            };
            if matches!(served, Ok(true)) {
                self.clear_behind(&key);
                continue;
            }
            // Whatever keeps the update out (another process holding it) can keep a read out too.
            let Ok(on_disk) = normal.disk(&path) else {
                still.push(path);
                continue;
            };
            // Raw too: the bytes a sync left are the old base's, which git's rules can rewrite.
            let holds = |sha: Option<&str>| match &on_disk {
                Some(d) => sha.is_some_and(|s| d.raw == s || d.git == s),
                None => sha.is_none(),
            };
            if holds(wanted.as_ref().map(|f| f.sha256.as_str())) {
                self.clear_behind(&key);
                continue;
            }
            if !holds(stale.as_deref()) {
                // Edited while behind: the edit was made to the older version, so it is merged
                // with the base's as a sync merges it.
                let from = lock(&self.touched).by_fold.get(&key).and_then(|t| t.from.clone());
                let merged = match (&on_disk, &wanted) {
                    (Some(d), Some(theirs)) => {
                        // A rename made after the sync left it takes its source's bit from this base.
                        let source = from.as_ref().and_then(|f| match &left_source {
                            Some((s, bit)) if fold(s) == fold(f) => *bit,
                            _ => index.file(f).map(|(_, f)| f.executable),
                        });
                        // A row from before the bits were kept has none: without a rename, theirs stands.
                        let ours = source.unwrap_or(left.unwrap_or(stale.is_some() && theirs.executable));
                        let executable = merged_executable(left, ours, theirs.executable);
                        let sides = Sides { base: stale.as_deref(), ours: &d.git, theirs, executable };
                        self.union_merge(projection, index, &path, &path, sides, &mut attributes, &mut normal)
                            .unwrap_or_else(|e| {
                                eprintln!("view {}: union merging {path}: {e:#}", self.id);
                                false
                            })
                    }
                    _ => false,
                };
                if merged {
                    self.clear_behind(&key);
                    self.forget_source(&key, from.as_deref());
                    self.touched(touch(&path));
                    continue;
                }
                // Else a conflict, recorded first so a kill cannot leave it a plain change.
                self.add_conflict(&path)?;
                self.clear_behind(&key);
                self.touched(touch(&path));
                continue;
            }
            if wanted.is_some() {
                self.unhide(&path, false)?;
            }
            match projection.replace_if(&path, on_disk.as_ref().map(|d| d.raw.as_str()), wanted.as_ref()) {
                Ok(Outcome::Done) => self.clear_behind(&key),
                // What is there now keeps the base's version out (a file in its folder's place).
                Ok(Outcome::Refused) => {
                    self.add_conflict(&path)?;
                    self.clear_behind(&key);
                    self.touched(touch(&path));
                }
                Err(_) => still.push(path),
            }
        }
        still.sort();
        Ok(still)
    }

    /// For daemon.log: what a submit that found nothing had to go on. With no change and no
    /// failure, each touched entry was found clean or is a folder the user made.
    fn log_nothing_to_submit(&self, projection: &dyn Projection, scan: &Scan) {
        let clean: HashSet<&str> = scan.clean.iter().map(|(k, _)| k.as_str()).collect();
        let snapshot = self.snapshot();
        eprintln!("{} view {}: nothing to submit; {} touched", now_ms(), self.id, snapshot.len());
        for t in snapshot {
            let found = if clean.contains(t.key.as_str()) {
                "clean"
            } else if scan.drifted.iter().any(|p| fold(p) == t.key) {
                "the base's bytes, not as placed"
            } else {
                "a folder the user made"
            };
            let disk = projection.state(&t.path).map_or_else(|e| format!("{e:#}"), |s| format!("{s:?}"));
            eprintln!("  touched {} (dir {}, moved {}, from {:?}, generation {}): {found}; on disk {disk}", t.path, t.dir, t.moved, t.from, t.generation);
        }
    }

    fn scan(&self, index: &Index, projection: &dyn Projection, keep_bytes: bool) -> Result<Scan> {
        self.pull_touches(projection)?;
        let mut changes = BTreeMap::new();
        let mut drifted = BTreeMap::new();
        let mut clean = Vec::new();
        let mut failed_paths = Vec::new();
        let mut ignored = Ignored::new(self, projection, index);
        let mut normal = Normalizer::new(self, projection, index);
        failed_paths.extend(self.touch_what_rules_reveal(projection, &mut ignored)?);
        let snapshot = self.snapshot();
        let sources: HashMap<String, String> =
            snapshot.iter().filter_map(|t| t.from.clone().map(|from| (t.key.clone(), from))).collect();
        for t in snapshot {
            // ProjFS reports each file a build writes into an ignored folder, so asking the disk
            // about each would cost seconds per ten thousand.
            match ignored.in_excluded_dir(&t.path) {
                Ok(true) => {
                    clean.push((t.key, t.generation));
                    continue;
                }
                Ok(false) => {}
                Err(e) => {
                    failed_paths.push(failed(&t.path, e));
                    continue;
                }
            }
            let mut candidates = vec![t.path.clone()];
            let mut broken = Vec::new();
            let on_disk_dir = projection.is_dir(&t.path);
            if t.dir || on_disk_dir || index.is_dir(&t.path) {
                candidates.extend(index.files_under(&t.path).into_iter().map(str::to_string));
                match if on_disk_dir { ignored.check(&t.path, true) } else { Ok(false) } {
                    Ok(true) => {}
                    Ok(false) => {
                        let mut on_disk = Vec::new();
                        self.walk_disk(projection, &mut ignored, &t.path, None, &mut on_disk, &mut broken)?;
                        candidates.extend(on_disk.into_iter().map(|(path, _)| path));
                    }
                    Err(e) => broken.push(failed(&t.path, e)),
                }
            }
            let mut any = false;
            for candidate in candidates {
                let ckey = fold(&candidate);
                if changes.contains_key(&ckey) || drifted.contains_key(&ckey) {
                    any = true;
                    continue;
                }
                let from = sources.get(&ckey).cloned();
                let classified = failpoint::fail_once("fail-classify", &candidate).and_then(|_| {
                    self.classify(index, projection, &mut ignored, &mut normal, &candidate, t.moved, from.as_deref(), keep_bytes)
                });
                match classified {
                    Ok(found) => {
                        if found.drifted {
                            drifted.insert(ckey, index.file(&candidate).map_or(candidate.clone(), |(p, _)| p.to_string()));
                            any = true;
                        }
                        for local in found.changes {
                            changes.insert(change_key(index, &local.change), local);
                            any = true;
                        }
                    }
                    Err(e) => broken.push(failed(&candidate, e)),
                }
            }
            // A folder the user made gets no notifications for what is later put in it.
            let user_folder = on_disk_dir && matches!(projection.state(&t.path), Ok(DiskState::Changed));
            if !broken.is_empty() {
                failed_paths.append(&mut broken);
            } else if !any && !user_folder {
                clean.push((t.key, t.generation));
            }
        }
        Ok(Scan { changes, clean, failed: failed_paths, drifted: drifted.into_values().collect() })
    }

    /// What a `.gitignore` edit un-ignores was dismissed when its touch came, or never touched
    /// (the start-up walk skips it), and a file a `.gitattributes` edit makes a change was dropped
    /// as clean, so the folder of each touched one is walked once per touch.
    fn touch_what_rules_reveal(&self, projection: &dyn Projection, ignored: &mut Ignored) -> Result<Vec<Failed>> {
        let mut broken = Vec::new();
        for t in self.snapshot() {
            if !is_rule_file(&t.path) || lock(&self.rules_walked).get(&t.key) == Some(&t.generation) {
                continue;
            }
            let before = broken.len();
            let dir = t.path.rsplit_once('/').map_or("", |(dir, _)| dir);
            let mut found = Vec::new();
            match ignored.in_excluded_dir(&t.path) {
                Ok(true) => {}
                // A folder only the provider has holds nothing made here.
                Ok(false) if !dir.is_empty() && matches!(projection.state(dir), Ok(DiskState::Virtual)) => {}
                Ok(false) => self.walk_disk(projection, ignored, dir, None, &mut found, &mut broken)?,
                Err(e) => broken.push(failed(&t.path, e)),
            }
            for (path, state) in found {
                if state == DiskState::Changed {
                    self.touched(touch(&path));
                }
            }
            if broken.len() == before {
                lock(&self.rules_walked).insert(t.key, t.generation);
            }
        }
        Ok(broken)
    }

    /// `from`: where a rename or hardlink brought the file from; its bits come with it.
    #[allow(clippy::too_many_arguments)]
    fn classify(
        &self,
        index: &Index,
        projection: &dyn Projection,
        ignored: &mut Ignored,
        normal: &mut Normalizer,
        path: &str,
        moved: bool,
        from: Option<&str>,
        keep_bytes: bool,
    ) -> Result<Found> {
        if is_marker(path) {
            return Ok(Found::default());
        }
        let base = index.file(path).map(|(p, f)| (p.to_string(), f.clone()));
        let state = projection.state(path)?;
        if let (Some((at, _)), DiskState::Clean | DiskState::Changed) = (&base, state) {
            if let Some(spelled) = on_disk_spelling(&self.root, path)?.filter(|s| s != at) {
                // As a case-sensitive checkout sees it: the base's file is gone and another added.
                // NTFS renamed that same file, so it keeps the base's bits.
                let from = from.or(Some(at.as_str()));
                let mut found = self.classify_at(index, projection, ignored, normal, &spelled, None, state, moved, from, keep_bytes)?;
                found.changes.insert(0, removal(at));
                return Ok(found);
            }
        }
        self.classify_at(index, projection, ignored, normal, path, base, state, moved, from, keep_bytes)
    }

    /// `classify` once `base`, the base's file at `path` taken as that path, and `state` are known.
    #[allow(clippy::too_many_arguments)]
    fn classify_at(
        &self,
        index: &Index,
        projection: &dyn Projection,
        ignored: &mut Ignored,
        normal: &mut Normalizer,
        path: &str,
        base: Option<(String, FileInfo)>,
        state: DiskState,
        moved: bool,
        from: Option<&str>,
        keep_bytes: bool,
    ) -> Result<Found> {
        let changes = |locals: Vec<Local>| Ok(Found { changes: locals, drifted: false });
        let removed = |base: Option<(String, FileInfo)>| base.map(|(path, _)| removal(&path)).into_iter().collect::<Vec<_>>();
        let behind_stale =
            self.behind.lock().unwrap_or_else(|e| e.into_inner()).get(&fold(path)).map(|b| b.stale.clone());
        // A sync could not fetch it: never here, so not removed either.
        let missing = matches!(behind_stale, Some(None));
        match state {
            // Hidden is a deletion even where nothing above it is a tombstone: a folder served
            // again after a kill while placing it can hold a file deleted while stopped.
            DiskState::Virtual if base.is_some() && !missing && (Provider::hidden(self, path) || self.under_tombstone(projection, path)?) => {
                changes(removed(base))
            }
            DiskState::Virtual => changes(vec![]),
            DiskState::Tombstone if missing => changes(vec![]),
            DiskState::Tombstone => changes(removed(base)),
            DiskState::Clean if base.is_some() && !moved && behind_stale.is_none() => changes(vec![]),
            DiskState::Clean | DiskState::Changed => {
                // Something is there again, so a deletion made while the daemon was down is over.
                self.unhide(path, true)?;
                let full = self.root.join(path);
                let kind = std::fs::symlink_metadata(&full).map(|m| m.file_type());
                let link = kind.as_ref().is_ok_and(|k| k.is_symlink());
                // Whatever stands where the base has a file, a folder or a link, is not that file. A
                // link is also an added path, so submit refuses it as it refuses any other.
                if link || kind.as_ref().is_ok_and(|k| k.is_dir()) {
                    let mut found = removed(base.clone());
                    // Its bytes are not nuc's to read, so it carries no sha256.
                    if link && (base.is_some() || !ignored.check(path, false)?) {
                        found.push(Local {
                            change: Change { path: path.to_string(), change: ChangeKind::Added, sha256: None, executable: false },
                            bytes: None,
                        });
                    }
                    return changes(found);
                }
                if base.is_none() && ignored.check(path, false)? {
                    return changes(vec![]);
                }
                let bytes = match std::fs::read(&full) {
                    Ok(bytes) => bytes,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => return changes(removed(base)),
                    Err(e) => return Err(e).with_context(|| format!("reading {}", full.display())),
                };
                let raw = sha256_hex(&bytes);
                let len = bytes.len();
                let bytes = normal.to_git(path, bytes)?;
                let sha = if bytes.len() == len { raw.clone() } else { sha256_hex(&bytes) };
                if behind_stale.as_ref().is_some_and(|stale| stale.as_deref().is_some_and(|s| s == raw || s == sha)) {
                    // Still the older version a sync could not replace: reported as behind, not as a change.
                    return changes(vec![]);
                }
                let bytes = keep_bytes.then_some(bytes);
                let source = from.and_then(|f| index.file(f)).map(|(_, f)| f.executable);
                match base {
                    None => changes(vec![Local {
                        change: Change {
                            path: path.to_string(),
                            change: ChangeKind::Added,
                            sha256: Some(sha),
                            executable: source.unwrap_or(false),
                        },
                        bytes,
                    }]),
                    Some((path, file)) if file.sha256 != sha || source.is_some_and(|x| x != file.executable) => changes(vec![Local {
                        change: Change {
                            path,
                            change: ChangeKind::Modified,
                            sha256: Some(sha),
                            executable: source.unwrap_or(file.executable),
                        },
                        bytes,
                    }]),
                    Some((_, file)) => {
                        let drifted = state == DiskState::Changed
                            && (raw != file.sha256 || projection.dirty(path)? || has_own_metadata(&full, Some(&file), self.inherited())?);
                        Ok(Found { changes: Vec::new(), drifted })
                    }
                }
            }
        }
    }

    pub fn status(&self) -> Result<Status> {
        let _op = self.op.lock().unwrap_or_else(|e| e.into_inner());
        let projection = self.projection()?;
        let mut stuck = self.prepare(projection.as_ref())?;
        let index = Provider::index(self);
        self.pull_touches(projection.as_ref())?;
        let still = self.retry_behind(&index, projection.as_ref())?;
        let (missing, mut behind): (Vec<String>, Vec<String>) = {
            let records = lock(&self.behind);
            still.into_iter().partition(|p| records.get(&fold(p)).is_some_and(|b| b.stale.is_none()))
        };
        behind.append(&mut stuck);
        behind.sort();
        behind.dedup();
        let scan = self.scan(&index, projection.as_ref(), false)?;
        for (key, generation) in &scan.clean {
            self.untouch(key, Some(*generation));
        }
        failpoint::hold("hold-status", &self.id);
        let mut changes: Vec<Change> = scan.changes.into_values().map(|l| l.change).collect();
        // Stable, so a removal still comes before the addition that respells it.
        changes.sort_by_cached_key(|c| lowercase_fold(&c.path));
        Ok(Status {
            id: self.id.clone(),
            root: self.root.clone(),
            base: index.number,
            changes,
            behind,
            conflicts: self.conflict_list(),
            missing,
            failed: scan.failed,
        })
    }

    /// The unsubmitted changes, for `unview` to refuse on.
    pub fn changes(&self) -> Result<Vec<Change>> {
        Ok(self.status()?.changes)
    }

    pub fn submit(&self, why: &str, author: &str, expect: Option<&[Change]>) -> Result<SubmitAnswer> {
        let _op = self.op.lock().unwrap_or_else(|e| e.into_inner());
        let projection = self.projection()?;
        let stuck = self.prepare(projection.as_ref())?;
        let index = Provider::index(self);
        self.pull_touches(projection.as_ref())?;
        self.retry_behind(&index, projection.as_ref())?;
        let scan = self.scan(&index, projection.as_ref(), true)?;
        if let Some(f) = scan.failed.first() {
            bail!("could not check {}: {}; run nuc status", f.path, f.error);
        }
        if let Some(expect) = expect {
            let key = |c: &Change| serde_json::to_string(c).unwrap_or_default();
            let graded: HashMap<String, &str> = expect.iter().map(|c| (key(c), c.path.as_str())).collect();
            let now: HashMap<String, &str> = scan.changes.values().map(|l| (key(&l.change), l.change.path.as_str())).collect();
            let moved = now.iter().find(|(k, _)| !graded.contains_key(*k)).or_else(|| graded.iter().find(|(k, _)| !now.contains_key(*k)));
            if let Some((_, path)) = moved {
                bail!("{path} changed after the pre-submit hook graded the view; nothing landed; submit again");
            }
        }
        let conflicts = self.conflict_list();
        if !conflicts.is_empty() {
            bail!("in conflict: {}; once each holds what should land, run nuc resolve <path>", conflicts.join(", "));
        }
        if scan.changes.is_empty() {
            self.log_nothing_to_submit(projection.as_ref(), &scan);
            bail!("nothing to submit: no changes against {}", index.number);
        }
        if let Some(path) = stuck.iter().find(|p| scan.changes.contains_key(&fold(p))) {
            bail!("the view could not finish an earlier change to {path}; run nuc status");
        }
        {
            // Sending an older version the view never replaced would undo a landing.
            let behind = self.behind.lock().unwrap_or_else(|e| e.into_inner());
            for (key, local) in &scan.changes {
                if let Some(b) = behind.get(key) {
                    if b.stale == local.change.sha256 {
                        bail!("{} still holds a version from before {}; close it and run nuc sync", local.change.path, index.number);
                    }
                }
            }
        }
        let mut files = Vec::new();
        // By the path as sent: a case rename sends two paths with one folded key.
        let mut sent = HashMap::new();
        for local in scan.changes.values() {
            let change = &local.change;
            match (&local.bytes, &change.sha256) {
                (Some(bytes), Some(sha)) => {
                    let stored = self.client.put_file(bytes).with_context(|| format!("uploading {}", change.path))?;
                    if &stored != sha {
                        bail!("{} uploaded as {stored}, expected {sha}", change.path);
                    }
                    files.push(FileChange::put(change.path.clone(), sha.clone(), change.executable));
                }
                (None, None) if change.change != ChangeKind::Removed => bail!("{} is a link, which nuc does not submit", change.path),
                _ => files.push(FileChange::remove(change.path.clone())),
            }
            sent.insert(change.path.clone(), change.sha256.clone());
        }
        let request = LandRequest {
            built_on: index.number,
            author: author.to_string(),
            why: why.to_string(),
            files,
            request_id: Some(crate::config::random_hex(16)?),
            require_latest: false,
        };
        match self.client.land(&request)? {
            Err(refusal) => Ok(SubmitAnswer::Refused { refusal }),
            Ok(landed) => {
                let mut sync = self.move_to(projection.as_ref(), landed.number, &sent)?;
                sync.conflicts = self.conflict_list();
                Ok(SubmitAnswer::Landed { landed, sync })
            }
        }
    }

    pub fn sync(&self, to: Option<i64>) -> Result<SyncReport> {
        let _op = self.op.lock().unwrap_or_else(|e| e.into_inner());
        let projection = self.projection()?;
        let target = match to {
            Some(to) => to,
            None => self.client.latest()?,
        };
        let stuck = self.prepare(projection.as_ref())?;
        self.pull_touches(projection.as_ref())?;
        self.retry_behind(&Provider::index(self), projection.as_ref())?;
        let mut report = self.move_to(projection.as_ref(), target, &HashMap::new())?;
        report.conflicts = self.conflict_list();
        report.failed.extend(stuck.into_iter().map(|path| Failed { path, error: "an earlier change is unfinished".into() }));
        Ok(report)
    }

    /// Puts every path status would report back to the base, which stays where it is. A path
    /// that cannot be put back (held open, say) is reported and left as it is.
    pub fn discard(&self) -> Result<DiscardReport> {
        let _op = self.op.lock().unwrap_or_else(|e| e.into_inner());
        let projection = self.projection()?;
        let projection = projection.as_ref();
        let stuck = self.prepare(projection)?;
        let index = Provider::index(self);
        self.pull_touches(projection)?;
        // Not retry_behind first: it merges an edit made to a behind file, a change this drops.
        let scan = self.scan(&index, projection, false)?;
        let generations: HashMap<String, u64> = self.snapshot().into_iter().map(|t| (t.key, t.generation)).collect();
        let forget = |path: &str| {
            let key = fold(path);
            if let Some(generation) = generations.get(&key) {
                self.untouch(&key, Some(*generation));
            }
        };
        let mut undo = Undo { report: DiscardReport { base: index.number, ..Default::default() }, done: HashSet::new(), failed: HashSet::new() };
        for path in &stuck {
            undo.fail(path, "an earlier change is unfinished");
        }
        for f in &scan.failed {
            undo.fail(&f.path, &f.error);
        }
        let (unseen, unseen_folders) = self.drifted_unseen(&index, projection, &scan, &mut undo);
        let of = |kind: ChangeKind| scan.changes.values().map(|l| &l.change).filter(move |c| c.change == kind);
        let changed_meanwhile = "changed while discarding";

        let mut folders = BTreeSet::new();
        // A link goes itself, unread; what it points at is outside the view. One standing where
        // the base has a file is also that file removed, put back below.
        for c in of(ChangeKind::Added) {
            let link_at = |p: &str| is_link(&self.root.join(p));
            if !link_at(&c.path) || ancestors(&c.path).any(link_at) || self.blocked(&mut undo, &c.path) {
                continue;
            }
            match remove_link(&self.root.join(&c.path)) {
                Ok(()) => {
                    undo.undone(&c.path, true);
                    forget(&c.path);
                    folders.extend(ancestors(&c.path).map(str::to_string));
                }
                Err(e) => undo.fail(&c.path, e),
            }
        }

        let mut added: Vec<&Change> = of(ChangeKind::Added).collect();
        added.sort_by_key(|c| std::cmp::Reverse(c.path.matches('/').count()));
        for c in added {
            if undo.done.contains(&fold(&c.path)) || self.blocked(&mut undo, &c.path) {
                continue;
            }
            match self.disk_sha(projection, &c.path).and_then(|raw| projection.replace_if(&c.path, raw.as_deref(), None)) {
                Ok(Outcome::Done) => {
                    undo.undone(&c.path, true);
                    forget(&c.path);
                    folders.extend(ancestors(&c.path).map(str::to_string));
                }
                Ok(Outcome::Refused) => undo.fail(&c.path, changed_meanwhile),
                Err(e) => undo.fail(&c.path, e),
            }
        }

        let stuck_folders = self.remove_user_folders(projection, &index, folders, &undo.failed);
        for f in stuck_folders {
            undo.fail(&f.path, &f.error);
        }

        // A drifted file is replaced like an edit: by the base's, as a new view would hold it.
        for path in of(ChangeKind::Modified).map(|c| &c.path).chain(&scan.drifted).chain(&unseen) {
            let Some((_, file)) = index.file(path) else { continue };
            if self.blocked(&mut undo, path) {
                continue;
            }
            // A placeholder holds the provider's bytes: put back unread, so it is not hydrated.
            let reset = projection.reset(path).and_then(|outcome| match outcome {
                Outcome::Done => Ok(Outcome::Done),
                Outcome::Refused => self.disk_sha(projection, path).and_then(|raw| projection.replace_if(path, raw.as_deref(), Some(file))),
            });
            match reset {
                Ok(Outcome::Done) => {
                    undo.undone(path, false);
                    forget(path);
                    self.clear_behind(&fold(path));
                }
                Ok(Outcome::Refused) => undo.fail(path, changed_meanwhile),
                Err(e) => undo.fail(path, e),
            }
        }

        let rows: Vec<(String, String)> = lock(&self.behind).iter().map(|(k, b)| (k.clone(), b.path.clone())).collect();
        for (key, path) in rows {
            if undo.done.contains(&key) || undo.failed.contains(&key) || self.blocked(&mut undo, &path) {
                continue;
            }
            match self.restore_behind(projection, &index, &path) {
                Ok(Some(Outcome::Done)) => {
                    self.clear_behind(&key);
                    undo.undone(&path, false);
                }
                Ok(Some(Outcome::Refused)) => undo.fail(&path, changed_meanwhile),
                Ok(None) => {}
                Err(e) => undo.fail(&path, e),
            }
        }

        // Deleted folders whose tombstone this cleared, or why it could not.
        let mut cleared = HashMap::new();
        for c in of(ChangeKind::Removed) {
            let Some((_, file)) = index.file(&c.path) else { continue };
            if self.blocked(&mut undo, &c.path) {
                continue;
            }
            match self.restore_removed(projection, &c.path, file, &mut cleared) {
                Ok(Some(Outcome::Done)) => {
                    undo.undone(&c.path, false);
                    forget(&c.path);
                }
                Ok(Some(Outcome::Refused)) => undo.fail(&c.path, changed_meanwhile),
                Ok(None) => {}
                Err(e) => undo.fail(&c.path, e),
            }
        }
        for (dir, outcome) in cleared {
            match outcome {
                Ok(()) => forget(&dir),
                Err(e) => undo.fail(&dir, e),
            }
        }
        for (dir, own) in unseen_folders {
            if !self.blocked(&mut undo, &dir) {
                self.reset_folder(projection, &dir, own, &mut undo);
            }
        }

        let behind: HashSet<String> = lock(&self.behind).keys().cloned().collect();
        let failed_at = |p: &str| std::iter::once(p).chain(ancestors(p)).any(|a| undo.failed.contains(&fold(a)));
        let as_base = |p: &str| {
            let key = fold(p);
            undo.done.contains(&key) || (!scan.changes.contains_key(&key) && !behind.contains(&key) && !failed_at(p) && !self.unverified_at(p))
        };
        let ended: Vec<String> = self.conflict_list().into_iter().filter(|p| as_base(p)).collect();
        for path in &ended {
            self.db.remove_paths(PathTable::Conflicts, &self.id, std::slice::from_ref(path))?;
            lock(&self.conflicts).remove(&fold(path));
        }
        projection.base_changed()?;
        let report = &mut undo.report;
        report.removed.sort();
        report.restored.sort();
        report.failed.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(undo.report)
    }

    /// Base files and folders, unreported, that differ from a new view's only in attributes,
    /// streams, mtime or links; each folder with whether it has such metadata or is only a dirty
    /// placeholder. A folder it could not look in fails, so nothing under it is taken for clean.
    fn drifted_unseen(&self, index: &Index, projection: &dyn Projection, scan: &Scan, undo: &mut Undo) -> (Vec<String>, Vec<(String, bool)>) {
        let changes = scan.changes.values().map(|l| fold(&l.change.path));
        let seen: HashSet<String> = changes.chain(scan.drifted.iter().map(|p| fold(p))).chain(lock(&self.behind).keys().cloned()).collect();
        let (entries, unlisted) = projection.on_disk_entries(&|dir| index.is_dir(dir));
        for (path, error) in unlisted {
            undo.fail(&path, error);
        }
        let inherited = self.inherited();
        let (mut files, mut folders) = (Vec::new(), Vec::new());
        for found in entries.iter().filter(|found| !seen.contains(&fold(&found.path))) {
            let full = self.root.join(&found.path);
            if found.dir {
                let own = has_own_metadata(&full, None, inherited).unwrap_or(true);
                if index.is_dir(&found.path) && (own || found.dirty) {
                    folders.push((found.path.clone(), own));
                }
            } else if let Some((path, file)) = index.file(&found.path) {
                if found.dirty || has_own_metadata(&full, Some(file), inherited).unwrap_or(true) {
                    files.push(path.to_string());
                }
            }
        }
        (files, folders)
    }

    /// The attributes the view's root passes down to what is made in it.
    fn inherited(&self) -> u32 {
        extras(&self.root).map_or(0, |e| e.attributes & INHERITED_ATTRIBUTES)
    }

    /// For discard: a base folder back as a new view holds it, remade by the provider or else
    /// stripped of attributes and streams in place. Reported only when `own` (it had metadata of
    /// its own): a dirty placeholder and nothing else is no change anyone can see.
    fn reset_folder(&self, projection: &dyn Projection, dir: &str, own: bool, undo: &mut Undo) {
        let full = self.root.join(dir);
        if !projection.is_dir(dir) || is_link(&full) {
            return;
        }
        let inherited = self.inherited();
        let reset = projection.reset(dir).and_then(|outcome| match outcome {
            Outcome::Done => Ok(()),
            Outcome::Refused if own => clear_own_metadata(&full, inherited),
            Outcome::Refused => Ok(()),
        });
        let left = reset.and_then(|()| has_own_metadata(&full, None, inherited));
        match left {
            Ok(false) if own => undo.undone(dir, false),
            Ok(false) => {}
            Ok(true) => undo.fail(dir, "its attributes could not be reset"),
            Err(e) => undo.fail(dir, e),
        }
    }

    fn blocked(&self, undo: &mut Undo, path: &str) -> bool {
        if std::iter::once(path).chain(ancestors(path)).any(|p| undo.failed.contains(&fold(p))) {
            return true;
        }
        if self.unverified_at(path) {
            undo.fail(path, "cannot be checked yet");
            return true;
        }
        false
    }

    /// Removes, deepest first, the folders the user made that hold nothing now: each in
    /// `folders`, each touched one, and those under them, but none at or under a path in
    /// `failed_at` (folded). `remove_dir` is the real guard: it fails on a folder that is not
    /// empty. Returns those it could not remove.
    fn remove_user_folders(
        &self,
        projection: &dyn Projection,
        index: &Index,
        mut folders: BTreeSet<String>,
        failed_at: &HashSet<String>,
    ) -> Vec<Failed> {
        let mut generations = HashMap::new();
        for t in self.snapshot() {
            generations.insert(t.key, t.generation);
            folders.insert(t.path);
        }
        let left_alone = |d: &str| std::iter::once(d).chain(ancestors(d)).any(|a| failed_at.contains(&fold(a)));
        // A base folder on disk under another spelling is the user's: the base's goes back in its place.
        let respelled = |d: &str| {
            let base = index.lookup(d).map(|n| n.path.as_str());
            matches!(on_disk_spelling(&self.root, d), Ok(Some(s)) if Some(s.as_str()) != base)
        };
        // The provider's folder, dirty or not, is the base's; one the user made in its place is not.
        let user_made = |d: &str| {
            !left_alone(d) && projection.is_dir(d) && (!index.is_dir(d) || projection.made_here(d) || respelled(d))
        };
        let mut ignored = Ignored::new(self, projection, index);
        let mut found = BTreeSet::new();
        for dir in folders.iter().filter(|d| user_made(d)) {
            found.insert(dir.clone());
            self.folders_under(&mut ignored, dir, &mut found);
        }
        let mut found: Vec<String> = found.into_iter().filter(|d| user_made(d)).collect();
        found.sort_by_key(|d| std::cmp::Reverse(d.matches('/').count()));
        let mut failed_dirs = Vec::new();
        for dir in found {
            if self.holds_anything(projection, &dir) {
                continue;
            }
            match std::fs::remove_dir(self.root.join(&dir)) {
                // Where the base has a file, the touch stays until that file is back.
                Ok(()) if index.file(&dir).is_none() => {
                    if let Some(generation) = generations.get(&fold(&dir)) {
                        self.untouch(&fold(&dir), Some(*generation));
                    }
                }
                Ok(()) => {}
                // Gone already under another spelling.
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                // Status cannot see a folder, so this report is all that says it is still there.
                Err(e) => failed_dirs.push(failed(&dir, e)),
            }
        }
        failed_dirs
    }

    /// Folders on disk under `dir`, at any depth, but for ignored ones and what is in them.
    fn folders_under(&self, ignored: &mut Ignored, dir: &str, out: &mut BTreeSet<String>) {
        let Ok(entries) = std::fs::read_dir(self.root.join(dir)) else { return };
        for entry in entries.flatten() {
            let Some(name) = entry.file_name().to_str().map(str::to_string) else { continue };
            let rel = format!("{dir}/{name}");
            if !entry.file_type().is_ok_and(|t| t.is_dir()) || !matches!(ignored.check(&rel, true), Ok(false)) {
                continue;
            }
            self.folders_under(ignored, &rel, out);
            out.insert(rel);
        }
    }

    /// For discard: a path a sync left behind, put at the base's version unless that version is
    /// already served. `None`: nothing on disk to replace.
    fn restore_behind(&self, projection: &dyn Projection, index: &Index, path: &str) -> Result<Option<Outcome>> {
        if projection.state(path)? == DiskState::Virtual {
            return Ok((!self.under_tombstone(projection, path)?).then_some(Outcome::Done));
        }
        let Some(raw) = self.disk_sha(projection, path)? else { return Ok(None) };
        let wanted = index.file(path).map(|(_, f)| f);
        Ok(Some(projection.replace_if(path, Some(&raw), wanted)?))
    }

    /// For discard: brings back the base's `file` at `path`, removed here. The state is read
    /// now, not taken from the scan: removing a user's file or folder can since have uncovered it.
    fn restore_removed(
        &self,
        projection: &dyn Projection,
        path: &str,
        file: &FileInfo,
        cleared: &mut HashMap<String, std::result::Result<(), String>>,
    ) -> Result<Option<Outcome>> {
        let mut state = projection.state(path)?;
        // Deleted while the daemon was down. The provider refuses a hidden file, so ProjFS reads it
        // as a tombstone; unhidden with its folders, it is projected again.
        if matches!(state, DiskState::Virtual | DiskState::Tombstone) && Provider::hidden(self, path) {
            self.unhide(path, true)?;
            state = projection.state(path)?;
        }
        Ok(Some(match state {
            DiskState::Virtual => match self.tombstone_above(projection, path)? {
                None => Outcome::Done,
                Some(dir) => {
                    let outcome = cleared.entry(dir.to_string()).or_insert_with(|| match self.clear_folder_tombstone(projection, dir) {
                        Ok(Outcome::Done) => Ok(()),
                        Ok(Outcome::Refused) => Err("its tombstone was not cleared".into()),
                        Err(e) => Err(format!("{e:#}")),
                    });
                    match outcome {
                        Ok(()) => Outcome::Done,
                        Err(_) => return Ok(None),
                    }
                }
            },
            DiskState::Clean => Outcome::Done,
            DiskState::Tombstone | DiskState::Changed => projection.update(path, file, Allow::Tombstone)?,
        }))
    }

    /// Clears the tombstone a deleted folder left, so the provider serves the folder again. One
    /// this fails to clear stays pending, retried by every command.
    fn clear_folder_tombstone(&self, projection: &dyn Projection, dir: &str) -> Result<Outcome> {
        Provider::changing(self, dir, None, None)?;
        Provider::owns_tombstone(self, dir)?;
        let cleared = failpoint::fail_once("fail-folder-tombstone", dir).and_then(|_| projection.delete(dir, Allow::Tombstone));
        if matches!(cleared, Ok(Outcome::Done)) {
            Provider::changed(self, dir);
        }
        cleared
    }

    /// Ends the conflict on each of `paths`: what is there in the view now, a file or nothing, is
    /// the change the next submit lands. All are checked before any is ended; each ends alone.
    pub fn resolve(&self, paths: &[String]) -> Result<Vec<String>> {
        let _op = self.op.lock().unwrap_or_else(|e| e.into_inner());
        let projection = self.projection()?;
        self.prepare(projection.as_ref())?;
        let index = Provider::index(self);
        self.pull_touches(projection.as_ref())?;
        self.retry_behind(&index, projection.as_ref())?;
        let scan = self.scan(&index, projection.as_ref(), false)?;
        let mut resolved = Vec::new();
        for path in paths {
            let Some(path) = lock(&self.conflicts).get(&fold(path)).cloned() else { bail!("{path} is not in conflict") };
            if self.unverified_at(&path) {
                bail!("{path} cannot be checked yet: its folder could not be listed; run nuc status");
            }
            let at = |f: &&Failed| std::iter::once(path.as_str()).chain(ancestors(&path)).any(|p| fold(p) == fold(&f.path));
            if let Some(f) = scan.failed.iter().find(at) {
                bail!("{path} cannot be checked: {}: {}; run nuc status", f.path, f.error);
            }
            resolved.push(path);
        }
        for path in &resolved {
            self.db.remove_paths(PathTable::Conflicts, &self.id, std::slice::from_ref(path))?;
            lock(&self.conflicts).remove(&fold(path));
            failpoint::exit("exit-after-resolve", path);
        }
        Ok(resolved)
    }

    fn conflict_list(&self) -> Vec<String> {
        let mut list: Vec<String> = lock(&self.conflicts).values().cloned().collect();
        list.sort_by_cached_key(|p| lowercase_fold(p));
        list
    }

    fn add_conflict(&self, path: &str) -> Result<()> {
        self.db.add_path(PathTable::Conflicts, &self.id, path)?;
        lock(&self.conflicts).insert(fold(path), path.to_string());
        Ok(())
    }

    /// Ends hiding `path`: something is there again, or the view writes it. Its folders only
    /// when `path` is on disk, so they are too; unhidden otherwise, they would be projected again
    /// with every file deleted from them.
    fn unhide(&self, path: &str, on_disk: bool) -> Result<()> {
        let folders = ancestors(path).filter(|_| on_disk);
        let keys: Vec<String> = std::iter::once(path).chain(folders).map(fold).collect();
        let found: Vec<String> = {
            let hidden = lock(&self.hidden);
            keys.iter().filter_map(|k| hidden.get(k).cloned()).collect()
        };
        if found.is_empty() {
            return Ok(());
        }
        self.db.remove_paths(PathTable::Hidden, &self.id, &found)?;
        let mut hidden = lock(&self.hidden);
        for k in &keys {
            hidden.remove(k);
        }
        Ok(())
    }

    /// What every command does first: records touches the db missed, finishes changes a kill
    /// or a failure interrupted, and resumes an interrupted sync. Returns paths still unfinished.
    fn prepare(&self, projection: &dyn Projection) -> Result<Vec<String>> {
        let unsaved: Vec<String> = lock(&self.unsaved).iter().cloned().collect();
        for key in unsaved {
            let row = lock(&self.touched).by_fold.get(&key).map(|t| (t.path.clone(), t.dir, t.moved, t.from.clone()));
            if let Some((path, dir, moved, from)) = row {
                self.db.touch(&self.id, &path, dir, moved, from.as_deref())?;
            }
            lock(&self.unsaved).remove(&key);
        }
        let unconfirmed: Vec<(String, String)> = lock(&self.unconfirmed).iter().map(|(k, p)| (k.clone(), p.clone())).collect();
        for (key, path) in unconfirmed {
            if lock(&self.placed).get(&key).is_some_and(|(_, confirmed)| !confirmed) {
                self.db.set_placed(&self.id, &path, true)?;
                lock(&self.placed).insert(key.clone(), (path, true));
            }
            lock(&self.unconfirmed).remove(&key);
        }
        clean_tmp(&self.root, &self.id);
        self.check_unverified(projection)?;
        let stuck = self.finish_pending(projection)?;
        self.resume_move(projection)?;
        Ok(stuck)
    }

    /// Finishes or checks each change the view began and may not have completed. Anything but
    /// the old or new bytes, or a tombstone the change did not make, is reported as a conflict.
    fn finish_pending(&self, projection: &dyn Projection) -> Result<Vec<String>> {
        let mut stuck = Vec::new();
        for row in self.db.pending(&self.id)? {
            // Unreadable (held open, say): checked again by the next command.
            let done = match self.finish_one(projection, &row) {
                Ok(done) => done,
                Err(e) => {
                    eprintln!("view {}: finishing the change to {}: {e:#}", self.id, row.path);
                    false
                }
            };
            if done {
                Provider::changed(self, &row.path);
            } else {
                stuck.push(row.path);
            }
        }
        Ok(stuck)
    }

    fn finish_one(&self, projection: &dyn Projection, row: &db::PendingRow) -> Result<bool> {
        let path = row.path.as_str();
        if let Some(stash) = &row.stash {
            return self.finish_swap(projection, row, Path::new(stash));
        }
        Ok(match projection.state(path)? {
            DiskState::Virtual => true,
            DiskState::Tombstone if row.own_tombstone => matches!(projection.delete(path, Allow::Tombstone), Ok(Outcome::Done)),
            DiskState::Tombstone => {
                self.doubt(path)?;
                true
            }
            DiskState::Clean | DiskState::Changed if self.root.join(path).is_dir() => true,
            DiskState::Clean | DiskState::Changed => {
                let Ok(on_disk) = self.disk_sha(projection, path) else { return Ok(false) };
                if on_disk != row.expect && on_disk != row.new {
                    self.doubt(path)?;
                }
                true
            }
        })
    }

    /// A change that moved the old file to `stash` to put the new one in its place.
    fn finish_swap(&self, projection: &dyn Projection, row: &db::PendingRow, stash: &Path) -> Result<bool> {
        let path = row.path.as_str();
        let Ok(on_disk) = self.disk_sha(projection, path) else { return Ok(false) };
        if on_disk.is_some() && (on_disk == row.expect || on_disk == row.new) {
            let _ = std::fs::remove_file(stash);
            return Ok(true);
        }
        // Moved out and not yet in: putting the new one in finishes it.
        let file = Provider::index(self).file(path).map(|(_, f)| f.clone()).filter(|f| Some(&f.sha256) == row.new.as_ref());
        match (on_disk, stash.exists(), file) {
            (None, true, Some(file)) => {
                if projection.update(path, &file, Allow::Tombstone)? == Outcome::Refused {
                    self.doubt(path)?;
                }
            }
            // Moved out and the new bytes not to be had (a merge): the old file goes back, unchanged,
            // unless a file was made there meanwhile: both stay, the path a conflict, the change
            // unfinished. A start drops the unfinished list, so the conflict is the lasting report.
            (None, true, None) => {
                failpoint::hold("hold-unstash", path);
                match move_new(stash, &self.root.join(path)) {
                    Ok(()) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                        self.doubt(path)?;
                        return Ok(false);
                    }
                    Err(_) => self.doubt(path)?,
                }
            }
            _ => self.doubt(path)?,
        }
        let _ = std::fs::remove_file(stash);
        Ok(true)
    }

    /// Reports `path` as a conflict, so nothing is taken for the user's without them seeing it.
    fn doubt(&self, path: &str) -> Result<()> {
        self.add_conflict(path)?;
        self.touched(touch(path));
        Ok(())
    }

    /// Moves the base to `target`. `sent` maps the paths this view just landed, as sent, to the
    /// contents it sent (`None` for a removal); those become clean if the disk still holds them.
    fn move_to(&self, projection: &dyn Projection, target: i64, sent: &HashMap<String, Option<String>>) -> Result<SyncReport> {
        let old = Provider::index(self);
        if target < old.number {
            bail!("{target} is behind the view's base {}; sync only moves forward", old.number);
        }
        if target == old.number {
            return Ok(SyncReport { from: target, to: target, ..Default::default() });
        }
        let tree = match self.cache.tree(target, &self.client)? {
            Ok(tree) => tree,
            Err(refusal) => bail!("{}", crate::api::describe(&refusal)),
        };
        let scan = self.scan(&old, projection, false)?;
        let now = now_ms();
        let arrivals = {
            let mut arrivals = self.arrivals.lock().unwrap_or_else(|e| e.into_inner());
            arrivals.push((target, now));
            arrivals.clone()
        };
        let new = Arc::new(Index::build(target, &tree, &arrivals));
        // Recorded before anything moves: a failure here leaves the base where it was, and once
        // it is recorded, a kill or a failure below is resumed by the next command or start.
        failpoint::fail_once("fail-begin-move", "")?;
        self.db.begin_move(&self.id, old.number, target, now)?;
        *lock(&self.moving_from) = Some(old.number);
        // Taking the write lock waits for any placeholder being written from the old base.
        *self.index.write().unwrap_or_else(|e| e.into_inner()) = new.clone();
        failpoint::exit("exit-before-forget-hidden", "");
        self.forget_hidden_outside(&new)?;
        let mut report = self.apply_move(projection, &old, &new, &scan, sent)?;
        report.failed.extend(scan.failed);
        self.db.finish_move(&self.id)?;
        lock(&self.moving_from).take();
        Ok(report)
    }

    /// A hidden path the base no longer has needs no hiding.
    fn forget_hidden_outside(&self, index: &Index) -> Result<()> {
        let gone: Vec<String> = {
            let mut hidden = lock(&self.hidden);
            let keys: Vec<String> =
                hidden.iter().filter(|(_, p)| index.lookup(p).is_none()).map(|(k, _)| k.clone()).collect();
            keys.iter().filter_map(|k| hidden.remove(k)).collect()
        };
        if !gone.is_empty() {
            self.db.remove_paths(PathTable::Hidden, &self.id, &gone)?;
        }
        Ok(())
    }

    /// Brings the disk from `old` to `new` given the local changes `scan` found against `old`.
    fn apply_move(
        &self,
        projection: &dyn Projection,
        old: &Index,
        new: &Index,
        scan: &Scan,
        sent: &HashMap<String, Option<String>>,
    ) -> Result<SyncReport> {
        let mut report = SyncReport { from: old.number, to: new.number, ..Default::default() };
        let generations: HashMap<String, u64> = self.snapshot().into_iter().map(|t| (t.key, t.generation)).collect();

        // Paths the scan could not check, and folders whose contents it could not.
        let unchecked: HashSet<String> = scan.failed.iter().map(|f| fold(&f.path)).collect();
        let mut upstream: Vec<(String, Option<FileInfo>)> = Vec::new();
        for path in old.files().keys() {
            if !new.files().contains_key(path) {
                upstream.push((path.clone(), None));
            }
        }
        for (path, file) in new.files() {
            if old.files().get(path).is_none_or(|o| o.sha256 != file.sha256) {
                upstream.push((path.clone(), Some(file.clone())));
            }
        }
        let rule_files: Vec<String> = upstream.iter().map(|(p, _)| p.clone()).filter(|p| is_rule_file(p)).collect();
        let mut attributes = GitAttributes::new();
        let mut normal = Normalizer::new(self, projection, old);

        for (path, file) in upstream {
            let key = fold(&path);
            let generation = generations.get(&key).copied();
            let wanted = file.as_ref().map(|f| f.sha256.clone());
            if std::iter::once(path.as_str()).chain(ancestors(&path)).any(|p| unchecked.contains(&fold(p))) {
                // Whatever is there may be an edit: left as the old version, for status to compare
                // once it can. The scan's failure is already in the report.
                if !self.never_used(projection, &path) {
                    self.mark_behind(old, &path);
                }
                continue;
            }
            let result = if let Some(sent_sha) = sent.get(&path) {
                self.settle(projection, &mut normal, &path, file.as_ref(), sent_sha.as_deref(), &key, generation, &mut report)
            } else if let Some(local) = scan.changes.get(&key) {
                if local.change.sha256 == wanted {
                    let sha = local.change.sha256.clone();
                    self.settle(projection, &mut normal, &path, file.as_ref(), sha.as_deref(), &key, generation, &mut report)
                } else {
                    // A failure (the file held open, say) takes the failure path below, so the next
                    // retry_behind merges it if it can write by then. A refused write stays a conflict.
                    let from = lock(&self.touched).by_fold.get(&key).and_then(|t| t.from.clone());
                    let merged = match (file.as_ref(), local.change.sha256.as_deref()) {
                        (Some(theirs), Some(ours)) => {
                            let base = old.files().get(&path);
                            let executable = merged_executable(base.map(|b| b.executable), local.change.executable, theirs.executable);
                            let base = base.map(|b| b.sha256.as_str());
                            let sides = Sides { base, ours, theirs, executable };
                            self.union_merge(projection, new, &path, &local.change.path, sides, &mut attributes, &mut normal)
                        }
                        _ => Ok(false),
                    };
                    match merged {
                        Ok(true) => {
                            self.forget_source(&key, from.as_deref());
                            report.union_merged.push(path.clone());
                            Ok(())
                        }
                        Ok(false) => {
                            self.add_conflict(&path)?;
                            report.conflicts.push(path.clone());
                            Ok(())
                        }
                        Err(e) => Err(e),
                    }
                }
            } else {
                self.apply_upstream(projection, old, &mut normal, &path, file.as_ref(), &mut report)
            };
            if let Err(e) = result {
                // The disk still holds the old version; status must not take it for the base's. A
                // path nobody used is served from the new base, so an edit after is to that one.
                if !self.never_used(projection, &path) {
                    self.mark_behind(old, &path);
                }
                report.failed.push(Failed { path, error: format!("{e:#}") });
            }
        }
        // A changed `.gitignore` can un-ignore files here, and a changed `.gitattributes` make a
        // change of a file dropped as clean. Touched after settling, which would forget them, so
        // the next scan walks their folders.
        for path in rule_files {
            self.touched(touch(&path));
        }

        let mut gone: Vec<&str> = old.dirs().into_iter().filter(|d| !new.is_dir(d)).collect();
        gone.sort_by_key(|d| std::cmp::Reverse(d.matches('/').count()));
        for dir in gone {
            match projection.state(dir).ok() {
                // A dirty placeholder or a folder the user made too: a new view has no folder here.
                Some(DiskState::Clean | DiskState::Changed) if !self.holds_anything(projection, dir) => {
                    let _ = projection.delete(dir, Allow::Anything);
                }
                // A tombstone left here hides whatever the base later puts under it. One this fails
                // to clear stays pending, retried by every command, and is reported.
                Some(DiskState::Tombstone) => {
                    Provider::changing(self, dir, None, None)?;
                    Provider::owns_tombstone(self, dir)?;
                    let cleared = failpoint::fail_once("fail-folder-tombstone", dir).and_then(|_| projection.delete(dir, Allow::Tombstone));
                    match cleared {
                        Ok(Outcome::Done) => Provider::changed(self, dir),
                        Ok(Outcome::Refused) => report.failed.push(Failed { path: dir.to_string(), error: "its tombstone was not cleared".into() }),
                        Err(e) => report.failed.push(Failed { path: dir.to_string(), error: format!("{e:#}") }),
                    }
                }
                _ => {}
            }
        }
        projection.base_changed()?;
        Ok(report)
    }

    /// The disk should hold `expect` (`None`: nothing), as git would store it, and the new base
    /// holds `file`: if the disk still matches, make the path clean again and forget it was touched.
    #[allow(clippy::too_many_arguments)]
    fn settle(
        &self,
        projection: &dyn Projection,
        normal: &mut Normalizer,
        path: &str,
        file: Option<&FileInfo>,
        expect: Option<&str>,
        key: &str,
        generation: Option<u64>,
        report: &mut SyncReport,
    ) -> Result<()> {
        if file.is_some() {
            self.unhide(path, false)?;
        }
        let expect = match (expect, normal.disk(path)?) {
            (Some(sha), Some(d)) if d.git == sha => Some(d.raw),
            (expect, _) => expect.map(str::to_string),
        };
        if projection.replace_if(path, expect.as_deref(), file)? == Outcome::Done {
            if file.is_some() {
                report.updated.push(path.to_string());
            }
            self.untouch(key, generation);
        }
        Ok(())
    }

    /// For a path changed here (the file at `local_path`) and upstream (in `new`): if `new`'s
    /// `.gitattributes` mark it `merge=union`, writes git's union merge of `sides` over the local
    /// file. False where git would stop with a conflict, or the disk changed since.
    #[allow(clippy::too_many_arguments)]
    fn union_merge(
        &self,
        projection: &dyn Projection,
        new: &Index,
        path: &str,
        local_path: &str,
        sides: Sides,
        attributes: &mut GitAttributes,
        normal: &mut Normalizer,
    ) -> Result<bool> {
        let mut load = |file: &str| new.files().get(file).map(|f| self.content(&f.sha256)).transpose();
        if !attributes.merge_is_union(path, &mut load)? {
            return Ok(false);
        }
        // A view carries an executable bit other than its base's only through a rename's source.
        if sides.executable != Some(sides.theirs.executable) {
            return Ok(false);
        }
        let ours = std::fs::read(self.root.join(local_path)).with_context(|| format!("reading {local_path}"))?;
        let on_disk = sha256_hex(&ours);
        // Merged as git would merge it, committed: CRLF lines would never match theirs.
        let ours = normal.to_git(local_path, ours)?;
        if sha256_hex(&ours) != sides.ours {
            return Ok(false);
        }
        let base = sides.base.map(|sha| self.content(sha)).transpose()?.unwrap_or_default();
        let Some(merged) = union_merge(&base, &ours, &self.content(&sides.theirs.sha256)?) else { return Ok(false) };
        Ok(projection.write_if(local_path, &on_disk, &merged)? == Outcome::Done)
    }

    /// A path changed upstream and not here.
    fn apply_upstream(
        &self,
        projection: &dyn Projection,
        old: &Index,
        normal: &mut Normalizer,
        path: &str,
        file: Option<&FileInfo>,
        report: &mut SyncReport,
    ) -> Result<()> {
        let state = projection.state(path)?;
        let writes = match state {
            DiskState::Virtual => file.is_some() && old.files().get(path).is_none() && self.under_tombstone(projection, path)?,
            DiskState::Tombstone => file.is_some() && old.files().get(path).is_none(),
            DiskState::Clean | DiskState::Changed => true,
        };
        if !writes {
            return Ok(());
        }
        self.unhide(path, false)?;
        let outcome = match state {
            DiskState::Virtual => match file {
                // A file new upstream under a folder deleted here: the folder's tombstone hides it,
                // and status would report it removed.
                Some(file) => projection.update(path, file, Allow::Tombstone)?,
                None => return Ok(()),
            },
            DiskState::Clean => match file {
                Some(file) => projection.update(path, file, Allow::CleanOnly)?,
                None => projection.delete(path, Allow::CleanOnly)?,
            },
            DiskState::Changed => {
                // Not in the touched set, so check rather than trust that it is unchanged.
                // A rewrite git would store as the old version (CRLF only) is unchanged too.
                let before = old.files().get(path).map(|f| f.sha256.clone());
                let expect = match normal.disk(path)? {
                    Some(d) if Some(&d.git) == before.as_ref() => Some(d.raw),
                    _ => before,
                };
                projection.replace_if(path, expect.as_deref(), file)?
            }
            DiskState::Tombstone => match file {
                Some(file) => projection.update(path, file, Allow::Tombstone)?,
                None => return Ok(()),
            },
        };
        match (outcome, file) {
            (Outcome::Refused, _) => {
                self.add_conflict(path)?;
                self.touched(touch(path));
                report.conflicts.push(path.to_string());
            }
            (Outcome::Done, Some(_)) => report.updated.push(path.to_string()),
            (Outcome::Done, None) => report.removed.push(path.to_string()),
        }
        Ok(())
    }

    /// The sha256 of what is on disk at `path`, `None` if nothing is.
    fn disk_sha(&self, projection: &dyn Projection, path: &str) -> Result<Option<String>> {
        match projection.state(path)? {
            DiskState::Virtual | DiskState::Tombstone => Ok(None),
            DiskState::Clean | DiskState::Changed => match std::fs::read(self.root.join(path)) {
                Ok(bytes) => Ok(Some(sha256_hex(&bytes))),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
                Err(e) => Err(e.into()),
            },
        }
    }

    pub fn info(&self, error: Option<String>) -> ViewInfo {
        let projection = self.projection.lock().unwrap_or_else(|e| e.into_inner()).clone();
        ViewInfo {
            id: self.id.clone(),
            root: self.root.clone(),
            server: self.server.clone(),
            base: self.base(),
            running: projection.is_some(),
            error,
            hydration: projection.and_then(|p| p.hydration()),
        }
    }
}

pub fn instance_of(id: &str) -> Result<[u8; 16]> {
    if id.len() != 32 {
        bail!("view id {id:?} is not 32 hex digits");
    }
    let mut out = [0u8; 16];
    for (i, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&id[i * 2..i * 2 + 2], 16).with_context(|| format!("view id {id:?}"))?;
    }
    Ok(out)
}

pub fn marker_path(root: &Path) -> PathBuf {
    root.join(MARKER_DIR).join(MARKER_FILE)
}

/// Removes files a kill left half-written on their way in. One that cannot be removed (held
/// open, say) is left for the next command; new ones never reuse a name. Found by listing:
/// with no provider running, ProjFS fails any lookup of a missing name in the root with 369.
pub fn clean_tmp(root: &Path, id: &str) {
    let holds = |dir: &Path, name: &str| match std::fs::read_dir(dir) {
        Ok(listed) => listed.filter_map(|e| e.ok()).any(|e| e.file_name().eq_ignore_ascii_case(name)),
        Err(_) => false,
    };
    let marker = root.join(MARKER_DIR);
    if !holds(root, MARKER_DIR) || !holds(&marker, TMP_DIR) {
        return;
    }
    let Ok(entries) = std::fs::read_dir(marker.join(TMP_DIR)) else { return };
    for entry in entries.filter_map(|e| e.ok()) {
        if let Err(e) = std::fs::remove_file(entry.path()) {
            eprintln!("view {id}: could not remove {}: {e}", entry.path().display());
        }
    }
}

/// The view holding `start`: the nearest folder upward with a marker file.
pub fn find_marker(start: &Path) -> Result<(PathBuf, String)> {
    let start = std::path::absolute(start)?;
    for dir in start.ancestors() {
        let marker = marker_path(dir);
        if let Ok(text) = std::fs::read_to_string(&marker) {
            return Ok((dir.to_path_buf(), text.trim().to_string()));
        }
    }
    bail!("{} is not inside a view (no {MARKER_DIR}/{MARKER_FILE} above it)", start.display())
}

/// `arg`, given at `cwd` inside the view at `root`, as the view stores it. Lexical, as in git:
/// `..` drops the folder before it whether or not that folder is a link.
pub fn view_path(root: &Path, cwd: &Path, arg: &str) -> Result<String> {
    lexical(root, cwd, arg, false)
}

/// As `view_path`, but the view's root itself is `""`.
pub fn view_prefix(root: &Path, cwd: &Path, arg: &str) -> Result<String> {
    lexical(root, cwd, arg, true)
}

fn lexical(root: &Path, cwd: &Path, arg: &str, root_ok: bool) -> Result<String> {
    use std::path::Component;
    let outside = || anyhow!("{arg} is not a path inside the view at {}", root.display());
    let (given, root) = (std::path::absolute(cwd)?.join(arg), std::path::absolute(root)?);
    let mut parts: Vec<Component> = Vec::new();
    for part in given.components() {
        match part {
            Component::ParentDir => {
                if matches!(parts.last(), Some(Component::Normal(_))) {
                    parts.pop();
                }
            }
            part => parts.push(part),
        }
    }
    let root: Vec<Component> = root.components().collect();
    let same = |a: &Component, b: &Component| {
        let (a, b) = (a.as_os_str().to_string_lossy(), b.as_os_str().to_string_lossy());
        if cfg!(windows) { fold(&a) == fold(&b) } else { a == b }
    };
    if parts.len() < root.len() + usize::from(!root_ok) || !root.iter().zip(&parts).all(|(r, p)| same(r, p)) {
        return Err(outside());
    }
    let names: Option<Vec<&str>> = parts[root.len()..].iter().map(|p| p.as_os_str().to_str()).collect();
    Ok(names.ok_or_else(outside)?.join("/"))
}

#[cfg(test)]
mod tests {
    use super::view_path;
    use std::path::PathBuf;

    fn root() -> PathBuf {
        PathBuf::from(if cfg!(windows) { r"C:\v\root" } else { "/v/root" })
    }

    fn at(cwd: &str, arg: &str) -> Result<String, String> {
        view_path(&root(), &root().join(cwd), arg).map_err(|e| e.to_string())
    }

    #[test]
    fn a_path_is_taken_from_the_current_folder() {
        assert_eq!(at("", "d/e/f.txt").unwrap(), "d/e/f.txt");
        assert_eq!(at("d", "e/f.txt").unwrap(), "d/e/f.txt");
        assert_eq!(at("d/e", "./f.txt").unwrap(), "d/e/f.txt");
        assert_eq!(at("d/x", "../e/f.txt").unwrap(), "d/e/f.txt");
        assert_eq!(at("d", root().join("g.txt").to_str().unwrap()).unwrap(), "g.txt");
        let above_the_top = if cfg!(windows) { r"C:\..\v\root\g.txt" } else { "/../v/root/g.txt" };
        assert_eq!(at("d", above_the_top).unwrap(), "g.txt");
    }

    #[test]
    fn a_path_outside_the_view_is_refused() {
        for (cwd, arg) in [("", "../f.txt"), ("d", "../../f.txt"), ("d", ".."), ("", "."), ("", "../rootx/f.txt")] {
            assert!(at(cwd, arg).unwrap_err().contains("not a path inside the view"), "{cwd} {arg}");
        }
        let elsewhere = if cfg!(windows) { r"D:\v\root\f.txt" } else { "/w/root/f.txt" };
        assert!(at("", elsewhere).is_err());
    }

    #[cfg(windows)]
    #[test]
    fn a_windows_path_is_stored_with_slashes_and_any_case_of_the_root() {
        assert_eq!(at("d", r"e\f.txt").unwrap(), "d/e/f.txt");
        assert_eq!(at("d", r"..\d\e\f.txt").unwrap(), "d/e/f.txt");
        assert_eq!(at("", r"c:\V\ROOT\d\f.txt").unwrap(), "d/f.txt");
    }

    #[cfg(windows)]
    #[test]
    fn a_folder_name_that_is_not_text_is_refused() {
        use std::os::windows::ffi::OsStringExt;
        let cwd = root().join(std::ffi::OsString::from_wide(&[0xD800]));
        assert!(view_path(&root(), &cwd, "f.txt").is_err());
    }
}
