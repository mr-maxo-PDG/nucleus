//! The log: numbered lines in SQLite, file contents in a folder named by fingerprint.
//! Contents are stored zstd-compressed under the sha256 of the uncompressed bytes.

use crate::ntfs::{fold, lowercase_fold};
use crate::union::{merged_executable, union_merge, GitAttributes};
use anyhow::{anyhow, Context, Result};
use rusqlite::{params, Connection, OpenFlags, OptionalExtension, Transaction, TransactionBehavior};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS changes(
  number INTEGER PRIMARY KEY,
  built_on INTEGER NOT NULL,
  author TEXT NOT NULL,
  why TEXT NOT NULL,
  landed_at_ms INTEGER NOT NULL,
  reverts INTEGER REFERENCES changes(number),
  request_id TEXT UNIQUE
);
CREATE TABLE IF NOT EXISTS change_files(
  path TEXT NOT NULL,
  number INTEGER NOT NULL REFERENCES changes(number),
  sha256 TEXT,
  executable INTEGER NOT NULL CHECK(executable IN (0, 1)),
  union_merged_from TEXT,
  PRIMARY KEY(path, number)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS change_files_number ON change_files(number, path);
CREATE TABLE IF NOT EXISTS tree(
  path TEXT PRIMARY KEY,
  ntfs_folded TEXT NOT NULL,
  sha256 TEXT NOT NULL,
  executable INTEGER NOT NULL CHECK(executable IN (0, 1)),
  number INTEGER NOT NULL
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS tree_ntfs_folded ON tree(ntfs_folded);
CREATE TABLE IF NOT EXISTS releases(
  name TEXT PRIMARY KEY,
  number INTEGER NOT NULL REFERENCES changes(number),
  author TEXT NOT NULL,
  marked_at_ms INTEGER NOT NULL
);
CREATE TRIGGER IF NOT EXISTS changes_no_update BEFORE UPDATE ON changes
  BEGIN SELECT RAISE(ABORT, 'the log is append-only'); END;
CREATE TRIGGER IF NOT EXISTS changes_no_delete BEFORE DELETE ON changes
  BEGIN SELECT RAISE(ABORT, 'the log is append-only'); END;
CREATE TRIGGER IF NOT EXISTS change_files_no_update BEFORE UPDATE ON change_files
  BEGIN SELECT RAISE(ABORT, 'the log is append-only'); END;
CREATE TRIGGER IF NOT EXISTS change_files_no_delete BEFORE DELETE ON change_files
  BEGIN SELECT RAISE(ABORT, 'the log is append-only'); END;
CREATE TRIGGER IF NOT EXISTS releases_no_update BEFORE UPDATE ON releases
  BEGIN SELECT RAISE(ABORT, 'a release mark is permanent'); END;
-- A blob's uncompressed size, so a tree can be listed without reading contents. Rows are
-- written at upload; blobs from before this table get theirs the first time a tree needs them.
CREATE TABLE IF NOT EXISTS blob_sizes(
  sha256 TEXT PRIMARY KEY,
  size INTEGER NOT NULL CHECK(size >= 0)
) WITHOUT ROWID;
CREATE TRIGGER IF NOT EXISTS releases_no_delete BEFORE DELETE ON releases
  BEGIN SELECT RAISE(ABORT, 'a release mark is permanent'); END;
";

/// `PRAGMA user_version` of the schema above. 1 keyed `tree` by `folded`, a lowercase fold, and
/// is migrated on open; no other older log will open.
const SCHEMA_VERSION: i64 = 2;

/// `tree`'s key column in schema 1. A schema 1 build stamps user_version 1 over any log it opens
/// in a race with the migration, so the migration renames this column: that build's opening
/// `CREATE INDEX` and every landing's clash query then fail with "no such column: folded".
const SCHEMA_1_COLUMN: &str = "folded";
const FOLD_COLUMN: &str = "ntfs_folded";
const BOTH_COLUMNS: &str = "both";

const BUSY_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct FileChange {
    pub path: String,
    /// `null` removes the file. The key is required, so a mistyped key cannot read as a removal.
    #[serde(deserialize_with = "Option::deserialize")]
    pub sha256: Option<String>,
    /// Git's mode 100755. A removal cannot set it.
    #[serde(default)]
    pub executable: bool,
    /// Set when the sender union-merged the file itself: the contents before that merge.
    /// The log keeps it as the line's `union_merged_from`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub union_merged_from: Option<String>,
}

impl FileChange {
    pub fn put(path: impl Into<String>, sha256: impl Into<String>, executable: bool) -> Self {
        Self { path: path.into(), sha256: Some(sha256.into()), executable, union_merged_from: None }
    }

    pub fn remove(path: impl Into<String>) -> Self {
        Self { path: path.into(), sha256: None, executable: false, union_merged_from: None }
    }
}

/// One file of a landed line, as the log holds it.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct LandedFile {
    pub path: String,
    pub sha256: Option<String>,
    pub executable: bool,
    /// Set when the file was union-merged, by the server because the path had moved since
    /// `built_on`, or by the sender: the contents the change brought before any merge.
    /// `sha256` is then the merge.
    pub union_merged_from: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LandRequest {
    pub built_on: i64,
    pub author: String,
    pub why: String,
    pub files: Vec<FileChange>,
    /// Makes a retry safe: if the first attempt landed but its answer was lost,
    /// resending returns the original number instead of a refusal.
    #[serde(default)]
    pub request_id: Option<String>,
    /// Refused unless `built_on` is the latest line, so the line holds the sender's own merge
    /// onto it rather than the server's merge of lines it never read. Omitted when false: a
    /// server older than this field refuses it as an unknown field.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub require_latest: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RevertRequest {
    pub number: i64,
    pub author: String,
    pub why: String,
    #[serde(default)]
    pub request_id: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Landed {
    pub number: i64,
    pub already_landed: bool,
    /// Paths whose contents are a union merge, by the server or by the sender.
    #[serde(default)]
    pub union_merged: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Line {
    pub number: i64,
    pub built_on: i64,
    pub author: String,
    pub why: String,
    pub landed_at_ms: i64,
    pub reverts: Option<i64>,
    pub request_id: Option<String>,
    pub files: Vec<LandedFile>,
}

impl Line {
    fn landed(&self, already_landed: bool) -> Landed {
        let union_merged =
            self.files.iter().filter(|f| f.union_merged_from.is_some()).map(|f| f.path.clone()).collect();
        Landed { number: self.number, already_landed, union_merged }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct MovedFile {
    pub path: String,
    pub number: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PathClash {
    pub path: String,
    pub with: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "error", rename_all = "snake_case")]
pub enum Refusal {
    Moved { moved: Vec<MovedFile>, latest: i64 },
    PathClash { clashes: Vec<PathClash> },
    MissingFiles { missing: Vec<String> },
    RequestIdReused { request_id: String, number: i64 },
    NotLatest { latest: i64 },
    ReleaseExists { name: String, number: i64 },
    NotFound { detail: String },
    Invalid { detail: String },
}

#[derive(Debug)]
pub enum Failure {
    Refused(Refusal),
    Internal(anyhow::Error),
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Failure::Refused(r) => write!(f, "refused: {r:?}"),
            Failure::Internal(e) => write!(f, "internal: {e:#}"),
        }
    }
}

impl From<rusqlite::Error> for Failure {
    fn from(e: rusqlite::Error) -> Self {
        Failure::Internal(e.into())
    }
}
impl From<anyhow::Error> for Failure {
    fn from(e: anyhow::Error) -> Self {
        Failure::Internal(e)
    }
}
impl From<std::io::Error> for Failure {
    fn from(e: std::io::Error) -> Self {
        Failure::Internal(e.into())
    }
}

fn invalid<T>(detail: impl Into<String>) -> Result<T, Failure> {
    Err(Failure::Refused(Refusal::Invalid { detail: detail.into() }))
}
fn not_found<T>(detail: impl Into<String>) -> Result<T, Failure> {
    Err(Failure::Refused(Refusal::NotFound { detail: detail.into() }))
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Release {
    pub name: String,
    pub number: i64,
    pub author: String,
    pub marked_at_ms: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Changelog {
    pub release: Release,
    pub since_release: Option<String>,
    pub lines: Vec<Line>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct TreeEntry {
    pub path: String,
    pub sha256: String,
    pub executable: bool,
    pub number: i64,
    /// Uncompressed bytes.
    pub size: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct FileAt {
    pub sha256: String,
    pub executable: bool,
    pub number: i64,
}

/// Stored contents, decompressed as they are read.
pub type BlobReader = zstd::stream::read::Decoder<'static, std::io::BufReader<File>>;

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
pub struct VerifyReport {
    pub latest: i64,
    pub lines: i64,
    pub file_changes: i64,
    pub blobs_rehashed: i64,
    pub problems: Vec<String>,
}

pub struct Store {
    root: PathBuf,
    writer: Mutex<Connection>,
    /// Opened by `open_existing`: the connection is SQLite read-only and nothing may land.
    read_only: bool,
}

/// `serve.lock`, held by the one process serving a folder. The OS drops it when that process
/// dies, so a crash never leaves it stuck.
pub struct ServeLock(#[allow(dead_code)] File);

impl ServeLock {
    pub fn take(root: &Path) -> Result<Self> {
        fs::create_dir_all(root)?;
        let file = File::create(root.join("serve.lock"))?;
        if file.try_lock().is_err() {
            anyhow::bail!("another server is already using {}", root.display());
        }
        Ok(Self(file))
    }
}

enum Migrate {
    /// The caller holds the serve lock.
    Held,
    /// Take the serve lock for the migration, or refuse.
    Take,
}

/// What a log's own shape says about it, read in one statement and so from one snapshot.
struct Layout {
    version: i64,
    has_log: bool,
    /// `tree`'s key column, by which the schema is decided: user_version alone can be stale.
    column: Option<String>,
}

impl Layout {
    fn read(conn: &Connection) -> Result<Self> {
        Ok(conn.query_row(
            "SELECT (SELECT user_version FROM pragma_user_version),
                    EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='changes'),
                    (SELECT CASE COUNT(*) WHEN 0 THEN NULL WHEN 1 THEN MAX(name) ELSE ?3 END
                     FROM pragma_table_info('tree') WHERE name IN (?1, ?2))",
            params![SCHEMA_1_COLUMN, FOLD_COLUMN, BOTH_COLUMNS],
            |r| Ok(Self { version: r.get(0)?, has_log: r.get(1)?, column: r.get(2)? }),
        )?)
    }

    /// `None` for a folder with no log yet. Schema 2's shape under user_version 1 is a migrated
    /// log a schema 1 build opened, and is read as 2.
    fn schema(&self, root: &Path) -> Result<Option<i64>> {
        if !self.has_log {
            return Ok(None);
        }
        match (self.column.as_deref(), self.version) {
            (Some(FOLD_COLUMN), 1 | SCHEMA_VERSION) => Ok(Some(SCHEMA_VERSION)),
            (Some(SCHEMA_1_COLUMN), 1) => Ok(Some(1)),
            (Some(SCHEMA_1_COLUMN), SCHEMA_VERSION) => anyhow::bail!(
                "the log at {} keys tree by {SCHEMA_1_COLUMN} under schema {SCHEMA_VERSION}, as only an unmerged \
                 pre-release build wrote it; this server cannot open it",
                root.display()
            ),
            (Some(BOTH_COLUMNS), _) => anyhow::bail!(
                "the log at {} has both {SCHEMA_1_COLUMN} and {FOLD_COLUMN} in tree, which no build writes; \
                 this server cannot open it",
                root.display()
            ),
            (_, version @ (1 | SCHEMA_VERSION)) => anyhow::bail!(
                "the log at {} has schema {version} but tree has neither {SCHEMA_1_COLUMN} nor {FOLD_COLUMN}; \
                 this server cannot open it",
                root.display()
            ),
            (_, version) => anyhow::bail!(
                "the log at {} has schema {version}; this server reads {SCHEMA_VERSION} and has no migration from it",
                root.display()
            ),
        }
    }
}

impl Store {
    /// A schema 1 log is migrated only under the serve lock: a server of an older build still
    /// serving it would go on landing schema 1 keys into the migrated log.
    pub fn open(root: &Path) -> Result<Self> {
        Self::open_with(root, Migrate::Take)
    }

    /// Takes the lock before the log is touched, so a log another server is serving is never
    /// migrated under it.
    pub fn open_serving(root: &Path) -> Result<(Self, ServeLock)> {
        let lock = ServeLock::take(root)?;
        let store = Self::open_with(root, Migrate::Held)?;
        Ok((store, lock))
    }

    /// For commands that read an existing log: a mistyped folder must not create an empty one.
    /// SQLite read-only, so a schema 1 log is read as it is and nothing is written beside any server.
    pub fn open_existing(root: &Path) -> Result<Self> {
        let path = root.join("log.sqlite3");
        if !fs::metadata(&path).is_ok_and(|m| m.is_file() && m.len() > 0) {
            anyhow::bail!("no log at {}", root.display());
        }
        let conn = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)
            .context("opening the log")?;
        conn.busy_timeout(BUSY_TIMEOUT)?;
        if Layout::read(&conn)?.schema(root)?.is_none() {
            anyhow::bail!("no log at {}", root.display());
        }
        Ok(Self { root: root.to_path_buf(), writer: Mutex::new(conn), read_only: true })
    }

    fn open_with(root: &Path, migrate: Migrate) -> Result<Self> {
        fs::create_dir_all(root.join("files"))?;
        fs::create_dir_all(root.join("tmp"))?;
        let conn = Connection::open(root.join("log.sqlite3")).context("opening the log")?;
        conn.busy_timeout(BUSY_TIMEOUT)?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        // FULL fsyncs the write-ahead log on every commit: an acknowledged landing
        // survives power loss, not only a process crash.
        conn.pragma_update(None, "synchronous", "FULL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        let schema = Layout::read(&conn)?.schema(root)?;
        let _lock = match migrate {
            Migrate::Take if schema == Some(1) => Some(
                ServeLock::take(root).with_context(|| format!("migrating {} from schema 1", root.display()))?,
            ),
            _ => None,
        };
        if schema == Some(1) {
            migrate_from_1(&conn, root).with_context(|| format!("migrating {} from schema 1", root.display()))?;
        }
        conn.execute_batch(SCHEMA)?;
        conn.pragma_update(None, "user_version", SCHEMA_VERSION)?;
        Ok(Self { root: root.to_path_buf(), writer: Mutex::new(conn), read_only: false })
    }

    /// The writer's (journal_mode, synchronous). Landings rely on these being ("wal", 2).
    pub fn durability(&self) -> Result<(String, i64)> {
        let conn = self.lock();
        let mode = conn.query_row("PRAGMA journal_mode", [], |r| r.get(0))?;
        let sync = conn.query_row("PRAGMA synchronous", [], |r| r.get(0))?;
        Ok((mode, sync))
    }

    /// Only the process holding the serve lock may call this: it deletes uploads in progress.
    pub fn clear_tmp(&self) -> Result<()> {
        for entry in fs::read_dir(self.root.join("tmp"))? {
            fs::remove_file(entry?.path())?;
        }
        Ok(())
    }

    fn lock(&self) -> MutexGuard<'_, Connection> {
        self.writer.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn write<T>(&self, f: impl FnOnce(&Transaction) -> Result<T, Failure>) -> Result<T, Failure> {
        let mut conn = self.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let out = f(&tx)?;
        tx.commit()?;
        Ok(out)
    }

    fn reader(&self) -> Result<Connection, Failure> {
        let conn = Connection::open_with_flags(
            self.root.join("log.sqlite3"),
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        conn.busy_timeout(BUSY_TIMEOUT)?;
        Ok(conn)
    }

    pub fn land(&self, req: LandRequest) -> Result<Landed, Failure> {
        check_text("author", &req.author)?;
        check_text("why", &req.why)?;
        check_request_id(req.request_id.as_deref())?;
        if req.built_on < 0 {
            return invalid("built_on cannot be negative");
        }
        let files = normalise(req.files)?;
        self.write(|tx| {
            if let Some(id) = req.request_id.as_deref() {
                if let Some(line) = line_by_request(tx, id)? {
                    let same = self.same_files(tx, &line, &files)?
                        && line.reverts.is_none()
                        && line.built_on == req.built_on
                        && line.author == req.author
                        && line.why == req.why;
                    if same {
                        return Ok(line.landed(true));
                    }
                    return Err(Failure::Refused(Refusal::RequestIdReused {
                        request_id: id.into(),
                        number: line.number,
                    }));
                }
            }
            // After the request_id check: a resend whose first answer was lost is built on a line
            // that is no longer the latest, and gets its line back.
            if req.require_latest {
                let latest = latest_in(tx)?;
                if req.built_on < latest {
                    return Err(Failure::Refused(Refusal::NotLatest { latest }));
                }
            }
            self.append(tx, req.built_on, &req.author, &req.why, &files, None, req.request_id.as_deref(), true)
        })
    }

    /// Adds a new line that puts every file of `number` back as it was before it.
    /// Refused if any of those files has changed since, like any other landing.
    pub fn revert(&self, req: RevertRequest) -> Result<Landed, Failure> {
        check_text("author", &req.author)?;
        check_text("why", &req.why)?;
        check_request_id(req.request_id.as_deref())?;
        self.write(|tx| {
            if let Some(id) = req.request_id.as_deref() {
                if let Some(line) = line_by_request(tx, id)? {
                    if line.reverts == Some(req.number) && line.author == req.author && line.why == req.why {
                        return Ok(line.landed(true));
                    }
                    return Err(Failure::Refused(Refusal::RequestIdReused {
                        request_id: id.into(),
                        number: line.number,
                    }));
                }
            }
            let Some(target) = line_at(tx, req.number)? else {
                return not_found(format!("no line {}", req.number));
            };
            let mut undo = Vec::with_capacity(target.files.len());
            for f in &target.files {
                let before = version_at(tx, &f.path, req.number - 1)?;
                undo.push(match before {
                    Some((sha256, executable)) => FileChange { path: f.path.clone(), sha256, executable, union_merged_from: None },
                    None => FileChange::remove(f.path.clone()),
                });
            }
            // Union merging is specified for landings only; a revert still refuses on any moved path.
            self.append(tx, req.number, &req.author, &req.why, &undo, Some(req.number), req.request_id.as_deref(), false)
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn append(
        &self,
        tx: &Transaction,
        built_on: i64,
        author: &str,
        why: &str,
        files: &[FileChange],
        reverts: Option<i64>,
        request_id: Option<&str>,
        union_allowed: bool,
    ) -> Result<Landed, Failure> {
        if self.read_only {
            return Err(anyhow!("the log was opened only to read").into());
        }
        let latest = latest_in(tx)?;
        if built_on > latest {
            return invalid(format!("built_on {built_on} is past the latest line {latest}"));
        }

        let mut moved = Vec::new();
        for f in files {
            let last: Option<i64> = tx.query_row(
                "SELECT MAX(number) FROM change_files WHERE path=?1 AND number>?2",
                params![f.path, built_on],
                |r| r.get(0),
            )?;
            if let Some(number) = last {
                moved.push(MovedFile { path: f.path.clone(), number });
            }
        }
        let union_paths = if union_allowed && !moved.is_empty() {
            self.union_paths(tx, moved.iter().map(|m| m.path.as_str()))?
        } else {
            HashSet::new()
        };
        let blocking: Vec<MovedFile> = moved.iter().filter(|m| !union_paths.contains(&m.path)).cloned().collect();
        if !blocking.is_empty() {
            return Err(Failure::Refused(Refusal::Moved { moved: blocking, latest }));
        }

        let mut missing = Vec::new();
        for f in files {
            if let Some(sha) = &f.sha256 {
                for sha in std::iter::once(sha).chain(&f.union_merged_from) {
                    if !self.blob_path(sha).is_file() {
                        missing.push(sha.clone());
                    }
                }
            } else if !is_live(tx, &f.path)? {
                return invalid(format!("cannot remove {}: it does not exist", f.path));
            }
        }
        if !missing.is_empty() {
            return Err(Failure::Refused(Refusal::MissingFiles { missing }));
        }

        let mut merged: HashMap<&str, Merged> = HashMap::new();
        let mut unmergeable = Vec::new();
        for m in &moved {
            let Some(f) = files.iter().find(|f| f.path == m.path) else { continue };
            let current = tx
                .query_row("SELECT sha256, executable FROM tree WHERE path=?1", params![f.path], |r| {
                    Ok((r.get(0)?, r.get(1)?))
                })
                .optional()?;
            match self.union_one(tx, built_on, current, f)? {
                Some(result) => {
                    merged.insert(f.path.as_str(), result);
                }
                None => unmergeable.push(m.clone()),
            }
        }
        if !unmergeable.is_empty() {
            return Err(Failure::Refused(Refusal::Moved { moved: unmergeable, latest }));
        }

        let clashes = find_clashes(tx, files)?;
        if !clashes.is_empty() {
            return Err(Failure::Refused(Refusal::PathClash { clashes }));
        }

        for result in merged.values() {
            self.put_blob(&result.bytes)?;
            tx.execute(
                "INSERT OR IGNORE INTO blob_sizes(sha256, size) VALUES (?1, ?2)",
                params![result.sha256, result.bytes.len() as i64],
            )?;
        }
        let number = latest + 1;
        tx.execute(
            "INSERT INTO changes(number, built_on, author, why, landed_at_ms, reverts, request_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![number, built_on, author, why, now_ms(), reverts, request_id],
        )?;
        let mut union_merged = Vec::new();
        for f in files {
            let (sha256, executable, union_merged_from) = match merged.get(f.path.as_str()) {
                Some(m) => (Some(m.sha256.clone()), m.executable, f.union_merged_from.clone().or(f.sha256.clone())),
                None => (f.sha256.clone(), f.executable, f.union_merged_from.clone()),
            };
            if union_merged_from.is_some() {
                union_merged.push(f.path.clone());
            }
            tx.execute(
                "INSERT INTO change_files(path, number, sha256, executable, union_merged_from)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![f.path, number, sha256, executable, union_merged_from],
            )?;
            match &sha256 {
                Some(sha) => tx.execute(
                    "INSERT INTO tree(path, ntfs_folded, sha256, executable, number) VALUES (?1, ?2, ?3, ?4, ?5)
                     ON CONFLICT(path) DO UPDATE SET sha256=excluded.sha256,
                       executable=excluded.executable, number=excluded.number",
                    params![f.path, fold(&f.path), sha, executable, number],
                )?,
                None => tx.execute("DELETE FROM tree WHERE path=?1", params![f.path])?,
            };
        }
        Ok(Landed { number, already_landed: false, union_merged })
    }

    /// Whether `line` holds what landing `sent` on its `built_on` stored. A path that had
    /// moved since was union merged then, so the merge is redone against the same versions.
    fn same_files(&self, tx: &Transaction, line: &Line, sent: &[FileChange]) -> Result<bool, Failure> {
        if line.files.len() != sent.len() {
            return Ok(false);
        }
        for (l, s) in line.files.iter().zip(sent) {
            if l.path != s.path {
                return Ok(false);
            }
            let moved: Option<i64> = tx.query_row(
                "SELECT MAX(number) FROM change_files WHERE path=?1 AND number>?2 AND number<?3",
                params![s.path, line.built_on, line.number],
                |r| r.get(0),
            )?;
            let stored = if moved.is_none() {
                (s.sha256.clone(), s.executable, s.union_merged_from.clone())
            } else {
                if s.sha256.as_ref().is_some_and(|sha| !self.blob_path(sha).is_file()) {
                    return Ok(false);
                }
                let ours = match version_at(tx, &s.path, line.number - 1)? {
                    Some((Some(sha), executable)) => Some((sha, executable)),
                    _ => None,
                };
                match self.union_one(tx, line.built_on, ours, s)? {
                    Some(m) => (Some(m.sha256), m.executable, s.union_merged_from.clone().or(s.sha256.clone())),
                    None => return Ok(false),
                }
            };
            if (l.sha256.clone(), l.executable, l.union_merged_from.clone()) != stored {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Which of `paths` the spine's current `.gitattributes` files mark `merge=union`.
    fn union_paths<'a>(&self, tx: &Transaction, paths: impl Iterator<Item = &'a str>) -> Result<HashSet<String>, Failure> {
        let mut attributes = GitAttributes::new();
        let mut load = |file: &str| -> Result<Option<Vec<u8>>, Failure> {
            let sha: Option<String> = tx
                .query_row("SELECT sha256 FROM tree WHERE path=?1", params![file], |r| r.get(0))
                .optional()?;
            sha.map(|sha| self.read_blob(&sha)).transpose()
        };
        let mut out = HashSet::new();
        for path in paths {
            if attributes.merge_is_union(path, &mut load)? {
                out.insert(path.to_string());
            }
        }
        Ok(out)
    }

    /// Git's union merge of `f` into `ours`, the spine's version, against its version at `built_on`.
    /// `None` where git would stop with a conflict: either side removed the file, a side
    /// is binary, or both sides set the executable bit differently.
    fn union_one(&self, tx: &Transaction, built_on: i64, ours: Option<(String, bool)>, f: &FileChange) -> Result<Option<Merged>, Failure> {
        let Some(theirs_sha) = &f.sha256 else { return Ok(None) };
        let Some((ours_sha, ours_exec)) = ours else { return Ok(None) };
        let base = match version_at(tx, &f.path, built_on)? {
            Some((Some(sha), exec)) => Some((self.read_blob(&sha)?, exec)),
            _ => None,
        };
        let base_exec = base.as_ref().map(|(_, exec)| *exec);
        let Some(executable) = merged_executable(base_exec, ours_exec, f.executable) else { return Ok(None) };
        let base_bytes = base.map(|(bytes, _)| bytes).unwrap_or_default();
        let ours = self.read_blob(&ours_sha)?;
        let theirs = self.read_blob(theirs_sha)?;
        Ok(union_merge(&base_bytes, &ours, &theirs).map(|bytes| Merged {
            sha256: sha256_hex(&bytes),
            executable,
            bytes,
        }))
    }

    pub fn latest(&self) -> Result<i64, Failure> {
        latest_in(&self.reader()?)
    }

    pub fn line(&self, number: i64) -> Result<Line, Failure> {
        match line_at(&self.reader()?, number)? {
            Some(line) => Ok(line),
            None => not_found(format!("no line {number}")),
        }
    }

    /// Lines with `after < number <= upto`, oldest first.
    pub fn log(&self, after: i64, upto: Option<i64>, limit: i64) -> Result<Vec<Line>, Failure> {
        lines_between(&self.reader()?, after, upto.unwrap_or(i64::MAX), limit)
    }

    /// Every file that exists at `at`, or at the latest line if `at` is omitted.
    pub fn tree(&self, at: Option<i64>) -> Result<Vec<TreeEntry>, Failure> {
        let conn = self.reader()?;
        let at = resolve_at(&conn, at)?;
        let mut stmt = conn.prepare(
            "SELECT c.path, c.sha256, c.executable, c.number, s.size FROM change_files AS c
             LEFT JOIN blob_sizes AS s ON s.sha256 = c.sha256
             WHERE c.number = (SELECT MAX(number) FROM change_files
                               WHERE path = c.path AND number <= ?1)
               AND c.sha256 IS NOT NULL
             ORDER BY c.path",
        )?;
        let rows = stmt.query_map(params![at], |r| {
            let entry = TreeEntry { path: r.get(0)?, sha256: r.get(1)?, executable: r.get(2)?, number: r.get(3)?, size: 0 };
            Ok((entry, r.get::<_, Option<i64>>(4)?))
        })?;
        let mut tree = Vec::new();
        let mut computed: HashMap<String, u64> = HashMap::new();
        for row in rows {
            let (mut entry, size) = row?;
            entry.size = match size {
                Some(size) => size as u64,
                None => match computed.get(&entry.sha256) {
                    Some(size) => *size,
                    None => {
                        let size = self.blob_size(&entry.sha256)?;
                        computed.insert(entry.sha256.clone(), size);
                        size
                    }
                },
            };
            tree.push(entry);
        }
        if !computed.is_empty() && !self.read_only {
            self.write(|tx| {
                let mut insert = tx.prepare_cached("INSERT OR IGNORE INTO blob_sizes(sha256, size) VALUES (?1, ?2)")?;
                for (sha, size) in &computed {
                    insert.execute(params![sha, *size as i64])?;
                }
                Ok(())
            })?;
        }
        Ok(tree)
    }

    /// Records the uncompressed size of an uploaded blob.
    pub fn record_size(&self, sha: &str, size: u64) -> Result<(), Failure> {
        check_sha(sha)?;
        self.lock().execute("INSERT OR IGNORE INTO blob_sizes(sha256, size) VALUES (?1, ?2)", params![sha, size as i64])?;
        Ok(())
    }

    /// Counts a blob's bytes by decompressing it, for blobs stored before sizes were kept.
    fn blob_size(&self, sha: &str) -> Result<u64, Failure> {
        let Some(mut reader) = self.open_blob(sha)? else {
            return Err(Failure::Internal(anyhow!("the contents of {sha} are missing")));
        };
        Ok(std::io::copy(&mut reader, &mut std::io::sink())?)
    }

    /// The version of `path` as of line `at`, or `None` if it does not exist there.
    pub fn file_at(&self, path: &str, at: Option<i64>) -> Result<Option<FileAt>, Failure> {
        check_path(path)?;
        let conn = self.reader()?;
        let at = resolve_at(&conn, at)?;
        let row: Option<(Option<String>, bool, i64)> = conn
            .query_row(
                "SELECT sha256, executable, number FROM change_files WHERE path=?1 AND number<=?2
                 ORDER BY number DESC LIMIT 1",
                params![path, at],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        Ok(row.and_then(|(sha, executable, number)| sha.map(|sha256| FileAt { sha256, executable, number })))
    }

    /// Every path some line in `(after, upto]` touched, with its contents as of `after`.
    pub fn changed_between(&self, after: i64, upto: i64) -> Result<Vec<(String, Option<String>)>, Failure> {
        let conn = self.reader()?;
        let mut stmt = conn.prepare(
            "SELECT p.path, (SELECT c.sha256 FROM change_files AS c WHERE c.path = p.path AND c.number <= ?1
                             ORDER BY c.number DESC LIMIT 1)
             FROM (SELECT DISTINCT path FROM change_files WHERE number > ?1 AND number <= ?2) AS p",
        )?;
        let rows = stmt.query_map(params![after, upto], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Where the compressed contents live; for tests and repair, not for reading.
    pub fn blob_file(&self, sha: &str) -> Result<PathBuf, Failure> {
        check_sha(sha)?;
        Ok(self.blob_path(sha))
    }

    fn blob_path(&self, sha: &str) -> PathBuf {
        self.root.join("files").join(&sha[..2]).join(sha)
    }

    /// The original bytes of `sha`, or `None` if they were never uploaded.
    pub fn open_blob(&self, sha: &str) -> Result<Option<BlobReader>, Failure> {
        check_sha(sha)?;
        match File::open(self.blob_path(sha)) {
            Ok(file) => Ok(Some(zstd::stream::read::Decoder::new(file)?)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    pub fn read_blob(&self, sha: &str) -> Result<Vec<u8>, Failure> {
        let Some(mut reader) = self.open_blob(sha)? else {
            return Err(Failure::Internal(anyhow!("the contents of {sha} are missing")));
        };
        let mut bytes = Vec::new();
        reader.read_to_end(&mut bytes)?;
        Ok(bytes)
    }

    pub fn blob_writer(&self, expected_sha: &str) -> Result<BlobWriter, Failure> {
        check_sha(expected_sha)?;
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let tmp = self.root.join("tmp").join(format!(
            "{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let mut encoder = zstd::stream::write::Encoder::new(File::create(&tmp)?, zstd::DEFAULT_COMPRESSION_LEVEL)?;
        // The frame's own checksum makes damage inside the compressed bytes fail the read.
        encoder.include_checksum(true)?;
        Ok(BlobWriter {
            encoder: Some(encoder),
            hasher: Sha256::new(),
            tmp,
            dest: self.blob_path(expected_sha),
            expected: expected_sha.to_string(),
        })
    }

    pub fn put_blob(&self, bytes: &[u8]) -> Result<String, Failure> {
        let sha = sha256_hex(bytes);
        let mut w = self.blob_writer(&sha)?;
        w.write(bytes)?;
        w.finish()?;
        Ok(sha)
    }

    /// `number` may equal the highest mark but not go below it, because a mark in
    /// the past would rewrite the changelog of a release already reviewed.
    pub fn mark_release(&self, name: &str, number: i64, author: &str) -> Result<Release, Failure> {
        check_text("author", author)?;
        if name.is_empty() || name.chars().any(|c| c == '/' || c.is_whitespace() || c.is_control()) {
            return invalid("a release name cannot be empty or contain slashes or whitespace");
        }
        self.write(|tx| {
            if let Some(existing) = release_named(tx, name)? {
                if existing.number == number {
                    return Ok(existing);
                }
                return Err(Failure::Refused(Refusal::ReleaseExists {
                    name: name.into(),
                    number: existing.number,
                }));
            }
            let latest = latest_in(tx)?;
            if number < 1 || number > latest {
                return invalid(format!("no line {number}; latest is {latest}"));
            }
            let highest: Option<i64> =
                tx.query_row("SELECT MAX(number) FROM releases", [], |r| r.get(0))?;
            if let Some(highest) = highest.filter(|h| number < *h) {
                return invalid(format!("line {number} is before the last release at {highest}"));
            }
            let release = Release {
                name: name.into(),
                number,
                author: author.into(),
                marked_at_ms: now_ms(),
            };
            tx.execute(
                "INSERT INTO releases(name, number, author, marked_at_ms) VALUES (?1, ?2, ?3, ?4)",
                params![release.name, release.number, release.author, release.marked_at_ms],
            )?;
            Ok(release)
        })
    }

    pub fn releases(&self) -> Result<Vec<Release>, Failure> {
        let conn = self.reader()?;
        let mut stmt = conn.prepare(
            "SELECT name, number, author, marked_at_ms FROM releases ORDER BY number, marked_at_ms, name",
        )?;
        let rows = stmt.query_map([], release_row)?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Every line since the last release at a lower number, up to and including this one.
    pub fn changelog(&self, name: &str) -> Result<Changelog, Failure> {
        let conn = self.reader()?;
        let Some(release) = release_named(&conn, name)? else {
            return not_found(format!("no release {name}"));
        };
        let previous: Option<(String, i64)> = conn
            .query_row(
                "SELECT name, number FROM releases WHERE number<?1
                 ORDER BY number DESC, marked_at_ms DESC LIMIT 1",
                params![release.number],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let after = previous.as_ref().map_or(0, |p| p.1);
        let lines = lines_between(&conn, after, release.number, i64::MAX)?;
        Ok(Changelog { release, since_release: previous.map(|p| p.0), lines })
    }

    /// Checks everything the log promises. `rehash` also rereads every referenced file.
    pub fn verify(&self, rehash: bool) -> Result<VerifyReport> {
        let mut conn = self.lock();
        // One snapshot: a migration committing between two queries would be checked half
        // under each schema.
        let conn = conn.transaction()?;
        let Some(schema) = Layout::read(&conn)?.schema(&self.root)? else {
            anyhow::bail!("no log at {}", self.root.display());
        };
        let (column, fold_of): (&str, fn(&str) -> String) =
            if schema == 1 { (SCHEMA_1_COLUMN, lowercase_fold) } else { (FOLD_COLUMN, fold) };
        let mut report = VerifyReport::default();

        let integrity: String = conn.query_row("PRAGMA integrity_check", [], |r| r.get(0))?;
        if integrity != "ok" {
            report.problems.push(format!("sqlite integrity_check: {integrity}"));
        }
        let (lines, low, high): (i64, Option<i64>, Option<i64>) = conn.query_row(
            "SELECT COUNT(*), MIN(number), MAX(number) FROM changes",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        report.lines = lines;
        report.latest = high.unwrap_or(0);
        if lines > 0 && (low != Some(1) || high != Some(lines)) {
            report.problems.push(format!("numbers have gaps: {lines} lines, {low:?}..{high:?}"));
        }
        let case_twins = format!("SELECT COUNT(*) FROM (SELECT {column} FROM tree GROUP BY {column} HAVING COUNT(*)>1)");
        for (label, sql) in [
            ("lines with no files", "SELECT COUNT(*) FROM changes c WHERE NOT EXISTS (SELECT 1 FROM change_files f WHERE f.number=c.number)"),
            ("files with no line", "SELECT COUNT(*) FROM change_files f WHERE NOT EXISTS (SELECT 1 FROM changes c WHERE c.number=f.number)"),
            ("lines built on the future", "SELECT COUNT(*) FROM changes WHERE built_on>=number OR built_on<0"),
            ("releases past the log", "SELECT COUNT(*) FROM releases WHERE number NOT IN (SELECT number FROM changes)"),
            ("live files the log disagrees with", "SELECT COUNT(*) FROM tree t WHERE NOT EXISTS (SELECT 1 FROM change_files f WHERE f.path=t.path AND f.number=t.number AND f.sha256=t.sha256 AND f.executable=t.executable AND f.number=(SELECT MAX(number) FROM change_files WHERE path=t.path))"),
            ("live paths differing only by case", case_twins.as_str()),
            ("files the log has live but the tree lacks", "SELECT COUNT(*) FROM change_files f WHERE f.sha256 IS NOT NULL AND f.number=(SELECT MAX(number) FROM change_files WHERE path=f.path) AND NOT EXISTS (SELECT 1 FROM tree t WHERE t.path=f.path)"),
            ("removals marked executable or merged", "SELECT COUNT(*) FROM change_files WHERE sha256 IS NULL AND (executable=1 OR union_merged_from IS NOT NULL)"),
        ] {
            let n: i64 = conn.query_row(sql, [], |r| r.get(0))?;
            if n != 0 {
                report.problems.push(format!("{label}: {n}"));
            }
        }
        report.file_changes = conn.query_row("SELECT COUNT(*) FROM change_files", [], |r| r.get(0))?;
        let mut stmt = conn.prepare(&format!("SELECT path, {column} FROM tree"))?;
        let rows: Vec<(String, String)> = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<Result<_, _>>()?;
        let misfolded = rows.iter().filter(|(path, folded)| fold_of(path) != *folded).count();
        if misfolded != 0 {
            report.problems.push(format!("live paths keyed by another fold: {misfolded}"));
        }
        drop(stmt);

        let mut stmt = conn.prepare(
            "SELECT sha256 FROM change_files WHERE sha256 IS NOT NULL
             UNION SELECT union_merged_from FROM change_files WHERE union_merged_from IS NOT NULL",
        )?;
        let shas: Vec<String> = stmt.query_map([], |r| r.get(0))?.collect::<Result<_, _>>()?;
        drop(stmt);
        drop(conn);
        for sha in shas {
            let path = self.blob_path(&sha);
            if !path.is_file() {
                report.problems.push(format!("missing file contents {sha}"));
            } else if rehash {
                report.blobs_rehashed += 1;
                match hash_blob(&path) {
                    Ok(actual) if actual == sha => {}
                    Ok(actual) => report.problems.push(format!("{sha} hashes to {actual}")),
                    Err(e) => report.problems.push(format!("{sha} cannot be read: {e:#}")),
                }
            }
        }
        Ok(report)
    }
}

/// A union merge's result, written only once the whole landing is known to succeed.
struct Merged {
    sha256: String,
    executable: bool,
    bytes: Vec<u8>,
}

/// The latest (contents, executable) of `path` at or before `at`; contents `None` if removed.
fn version_at(conn: &Connection, path: &str, at: i64) -> Result<Option<(Option<String>, bool)>, Failure> {
    Ok(conn
        .query_row(
            "SELECT sha256, executable FROM change_files WHERE path=?1 AND number<=?2
             ORDER BY number DESC LIMIT 1",
            params![path, at],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?)
}

/// Writes one upload, compressed, to a temporary file; nothing is visible until `finish`.
pub struct BlobWriter {
    encoder: Option<zstd::stream::write::Encoder<'static, File>>,
    hasher: Sha256,
    tmp: PathBuf,
    dest: PathBuf,
    expected: String,
}

impl BlobWriter {
    pub fn write(&mut self, bytes: &[u8]) -> Result<(), Failure> {
        self.hasher.update(bytes);
        self.encoder.as_mut().ok_or_else(|| anyhow!("write after finish"))?.write_all(bytes)?;
        Ok(())
    }

    pub fn finish(mut self) -> Result<String, Failure> {
        let actual = hex(&std::mem::take(&mut self.hasher).finalize());
        if actual != self.expected {
            return invalid(format!("contents hash to {actual}, not {}", self.expected));
        }
        let encoder = self.encoder.take().ok_or_else(|| anyhow!("finish twice"))?;
        let file = encoder.finish()?;
        file.sync_all()?;
        drop(file);
        let dir = self.dest.parent().ok_or_else(|| anyhow!("no parent"))?.to_path_buf();
        fs::create_dir_all(&dir)?;
        // Always replace and always sync, even if the name exists: this repairs a damaged
        // copy, and an earlier upload may have died between its rename and its sync.
        if let Err(e) = fs::rename(&self.tmp, &self.dest) {
            // Windows refuses while a reader has the file open, which is fine if it is intact.
            if hash_blob(&self.dest).ok().as_deref() != Some(actual.as_str()) {
                return Err(e.into());
            }
        }
        sync_dir(&dir)?;
        if let Some(files) = dir.parent() {
            sync_dir(files)?;
        }
        Ok(actual)
    }
}

impl Drop for BlobWriter {
    fn drop(&mut self) {
        drop(self.encoder.take());
        let _ = fs::remove_file(&self.tmp);
    }
}

#[cfg(unix)]
fn sync_dir(dir: &Path) -> std::io::Result<()> {
    File::open(dir)?.sync_all()
}
#[cfg(not(unix))]
fn sync_dir(_dir: &Path) -> std::io::Result<()> {
    Ok(())
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    hex(&Sha256::digest(bytes))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// The sha256 of a stored file's original bytes.
fn hash_blob(path: &Path) -> Result<String> {
    let mut file = zstd::stream::read::Decoder::new(File::open(path)?)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 1 << 16];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            return Ok(hex(&hasher.finalize()));
        }
        hasher.update(&buf[..n]);
    }
}

fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64)
}

/// A git commit carries these: git refuses one holding a NUL, or an author `ident` cannot
/// write. Any other control character is valid git.
fn check_text(field: &str, value: &str) -> Result<(), Failure> {
    if value.trim().is_empty() {
        return invalid(format!("{field} cannot be empty"));
    }
    if value.contains('\0') {
        return invalid(format!("{field} cannot hold a NUL"));
    }
    if field == "author" && ident(value).is_none() {
        return invalid(format!("author {value:?} has no name git can write"));
    }
    Ok(())
}

/// `name <email>` from an author's parts, without control characters; any other author
/// becomes a name with an empty email. None when no name is left, which git refuses.
pub fn ident(author: &str) -> Option<String> {
    let clean: String = author.chars().filter(|c| !c.is_control()).collect();
    let parts = clean.strip_suffix('>').and_then(|s| s.split_once('<')).filter(|(name, email)| {
        !name.trim().is_empty() && !name.contains(['<', '>']) && !email.contains(['<', '>'])
    });
    let (name, email) = match parts {
        Some((name, email)) => (name.trim().to_string(), email.trim().to_string()),
        None => (clean.replace(['<', '>'], "").trim().to_string(), String::new()),
    };
    (!name.is_empty()).then(|| format!("{name} <{email}>"))
}

fn check_request_id(id: Option<&str>) -> Result<(), Failure> {
    if id.is_some_and(|i| i.trim().is_empty()) {
        return invalid("request_id cannot be empty");
    }
    Ok(())
}

// The lowercase-hex rule is also what stops a fingerprint escaping the files folder.
fn check_sha(sha: &str) -> Result<(), Failure> {
    if sha.len() != 64 || !sha.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) {
        return invalid(format!("not a lowercase sha256: {sha}"));
    }
    Ok(())
}

fn check_path(path: &str) -> Result<(), Failure> {
    if path.is_empty() || path.split('/').any(bad_segment) {
        return invalid(format!("not a path every checkout can hold: {path:?}"));
    }
    Ok(())
}

// Checkouts include Windows, so its naming rules apply on every platform.
fn bad_segment(segment: &str) -> bool {
    const RESERVED: [&str; 22] = [
        "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
        "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
    ];
    let stem = segment.split('.').next().unwrap_or(segment).trim_end_matches(' ');
    segment.is_empty()
        || segment.encode_utf16().count() > 255
        || segment.ends_with('.')
        || segment.ends_with(' ')
        || segment.eq_ignore_ascii_case(".git")
        // The short name of .git on Windows volumes that keep 8.3 names; git refuses it too.
        || segment.eq_ignore_ascii_case("git~1")
        || segment.chars().any(|c| c.is_control() || "<>:\"|?*\\".contains(c))
        || RESERVED.iter().any(|r| stem.eq_ignore_ascii_case(r))
}

fn normalise(files: Vec<FileChange>) -> Result<Vec<FileChange>, Failure> {
    if files.is_empty() {
        return invalid("a change must touch at least one file");
    }
    let mut by_path = BTreeMap::new();
    for f in files {
        check_path(&f.path)?;
        match &f.sha256 {
            Some(sha) => check_sha(sha)?,
            None if f.executable => return invalid(format!("removing {} cannot set executable", f.path)),
            None => {}
        }
        match &f.union_merged_from {
            Some(_) if f.sha256.is_none() => return invalid(format!("removing {} cannot be union-merged", f.path)),
            Some(sha) => check_sha(sha)?,
            None => {}
        }
        if by_path.contains_key(&f.path) {
            return invalid(format!("{} appears twice in one change", f.path));
        }
        by_path.insert(f.path.clone(), f);
    }
    Ok(by_path.into_values().collect())
}

fn latest_in(conn: &Connection) -> Result<i64, Failure> {
    Ok(conn.query_row("SELECT COALESCE(MAX(number), 0) FROM changes", [], |r| r.get(0))?)
}

// A future number would read as "latest" today and silently mean something else later.
fn resolve_at(conn: &Connection, at: Option<i64>) -> Result<i64, Failure> {
    let latest = latest_in(conn)?;
    match at {
        None => Ok(latest),
        Some(n) if (0..=latest).contains(&n) => Ok(n),
        Some(n) => not_found(format!("no line {n}; latest is {latest}")),
    }
}

fn is_live(conn: &Connection, path: &str) -> Result<bool, Failure> {
    let row: Option<i64> =
        conn.query_row("SELECT 1 FROM tree WHERE path=?1", params![path], |r| r.get(0)).optional()?;
    Ok(row.is_some())
}

/// Schema 1 folded with `char::to_lowercase`, which merges names NTFS keeps apart (KELVIN SIGN
/// and k). The shape is re-read under the write lock: another opener may have migrated it.
fn migrate_from_1(conn: &Connection, root: &Path) -> Result<()> {
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    if Layout::read(&tx)?.schema(root)? == Some(1) {
        tx.execute_batch(&format!(
            "DROP INDEX IF EXISTS tree_folded; ALTER TABLE tree RENAME COLUMN {SCHEMA_1_COLUMN} TO {FOLD_COLUMN};"
        ))?;
        let paths: Vec<String> =
            tx.prepare("SELECT path FROM tree")?.query_map([], |r| r.get(0))?.collect::<Result<_, _>>()?;
        let mut update = tx.prepare("UPDATE tree SET ntfs_folded=?2 WHERE path=?1")?;
        for path in &paths {
            update.execute(params![path, fold(path)])?;
        }
        drop(update);
        tx.execute_batch("CREATE INDEX tree_ntfs_folded ON tree(ntfs_folded);")?;
    }
    tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
    tx.commit()?;
    Ok(())
}

/// A path cannot be both a file and a folder, and two files cannot differ only by case,
/// or the tree could not be checked out on every machine.
fn find_clashes(conn: &Connection, files: &[FileChange]) -> Result<Vec<PathClash>, Failure> {
    let removed: HashSet<&str> =
        files.iter().filter(|f| f.sha256.is_none()).map(|f| f.path.as_str()).collect();
    let mut added: HashMap<String, Vec<&str>> = HashMap::new();
    for f in files.iter().filter(|f| f.sha256.is_some()) {
        added.entry(fold(&f.path)).or_default().push(&f.path);
    }
    let mut same_fold = conn.prepare_cached("SELECT path FROM tree WHERE ntfs_folded=?1")?;
    let mut below = conn.prepare_cached("SELECT path FROM tree WHERE ntfs_folded>=?1 AND ntfs_folded<?2")?;
    let mut clashes = Vec::new();
    for (fold, paths) in &added {
        for path in paths {
            let mut clash = |with: &str| {
                clashes.push(PathClash { path: (*path).into(), with: with.into() });
            };
            for other in paths.iter().filter(|o| *o != path) {
                clash(other);
            }
            let live = same_fold.query_map(params![fold], |r| r.get::<_, String>(0))?;
            for other in live {
                let other = other?;
                if other != **path && !removed.contains(other.as_str()) {
                    clash(&other);
                }
            }
            for (slash, _) in fold.match_indices('/') {
                let parent = &fold[..slash];
                if let Some(in_change) = added.get(parent) {
                    clash(in_change[0]);
                }
                let live = same_fold.query_map(params![parent], |r| r.get::<_, String>(0))?;
                for other in live {
                    let other = other?;
                    if !removed.contains(other.as_str()) {
                        clash(&other);
                    }
                }
            }
            // '0' is the byte after '/', so this range is exactly "<path>/...".
            let rows = below.query_map(params![format!("{fold}/"), format!("{fold}0")], |r| {
                r.get::<_, String>(0)
            })?;
            for child in rows {
                let child = child?;
                if !removed.contains(child.as_str()) {
                    clash(&child);
                }
            }
        }
    }
    clashes.sort_by(|a, b| (&a.path, &a.with).cmp(&(&b.path, &b.with)));
    Ok(clashes)
}

const LINE_COLUMNS: &str = "number, built_on, author, why, landed_at_ms, reverts, request_id";

fn line_row(r: &rusqlite::Row) -> rusqlite::Result<Line> {
    Ok(Line {
        number: r.get(0)?,
        built_on: r.get(1)?,
        author: r.get(2)?,
        why: r.get(3)?,
        landed_at_ms: r.get(4)?,
        reverts: r.get(5)?,
        request_id: r.get(6)?,
        files: Vec::new(),
    })
}

fn fill_files(conn: &Connection, line: &mut Line) -> Result<(), Failure> {
    let mut stmt = conn.prepare_cached(
        "SELECT path, sha256, executable, union_merged_from FROM change_files WHERE number=?1 ORDER BY path",
    )?;
    let rows = stmt.query_map(params![line.number], |r| {
        Ok(LandedFile { path: r.get(0)?, sha256: r.get(1)?, executable: r.get(2)?, union_merged_from: r.get(3)? })
    })?;
    line.files = rows.collect::<Result<_, _>>()?;
    Ok(())
}

fn line_at(conn: &Connection, number: i64) -> Result<Option<Line>, Failure> {
    let sql = format!("SELECT {LINE_COLUMNS} FROM changes WHERE number=?1");
    let line = conn.query_row(&sql, params![number], line_row).optional()?;
    line.map(|mut l| fill_files(conn, &mut l).map(|()| l)).transpose()
}

fn line_by_request(conn: &Connection, id: &str) -> Result<Option<Line>, Failure> {
    let sql = format!("SELECT {LINE_COLUMNS} FROM changes WHERE request_id=?1");
    let line = conn.query_row(&sql, params![id], line_row).optional()?;
    line.map(|mut l| fill_files(conn, &mut l).map(|()| l)).transpose()
}

fn lines_between(conn: &Connection, after: i64, upto: i64, limit: i64) -> Result<Vec<Line>, Failure> {
    let sql = format!(
        "SELECT {LINE_COLUMNS} FROM changes WHERE number>?1 AND number<=?2 ORDER BY number LIMIT ?3"
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(params![after, upto, limit], line_row)?;
    let mut lines: Vec<Line> = rows.collect::<Result<_, _>>()?;
    for line in &mut lines {
        fill_files(conn, line)?;
    }
    Ok(lines)
}

fn release_row(r: &rusqlite::Row) -> rusqlite::Result<Release> {
    Ok(Release { name: r.get(0)?, number: r.get(1)?, author: r.get(2)?, marked_at_ms: r.get(3)? })
}

fn release_named(conn: &Connection, name: &str) -> Result<Option<Release>, Failure> {
    Ok(conn
        .query_row(
            "SELECT name, number, author, marked_at_ms FROM releases WHERE name=?1",
            params![name],
            release_row,
        )
        .optional()?)
}
