//! The view registry and each view's base and touched paths. The daemon is its only writer.

use anyhow::{Context, Result};
use rusqlite::{params, Connection, OptionalExtension};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS views(
  id TEXT PRIMARY KEY,
  root TEXT NOT NULL UNIQUE,
  server TEXT NOT NULL,
  base INTEGER NOT NULL,
  -- Set while a sync from this number to base is being applied to the disk.
  moving_from INTEGER,
  created_ms INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS touched(
  view TEXT NOT NULL REFERENCES views(id),
  path TEXT NOT NULL,
  dir INTEGER NOT NULL CHECK(dir IN (0, 1)),
  -- A rename or hardlink landed here: hash it even if it reads as a clean placeholder.
  moved INTEGER NOT NULL CHECK(moved IN (0, 1)),
  -- The path the rename or hardlink came from, when the platform says.
  moved_from TEXT,
  PRIMARY KEY(view, path)
) WITHOUT ROWID;
-- Paths a sync could not update (open elsewhere, say): the disk still holds `stale`
-- (NULL: nothing), not the base's version. Retried on every status, sync and submit.
CREATE TABLE IF NOT EXISTS behind(
  view TEXT NOT NULL REFERENCES views(id),
  path TEXT NOT NULL,
  stale TEXT,
  -- `stale`'s executable bit, and a rename's source with its bit then: a merge later is
  -- against those. NULL in rows from before they were kept.
  executable INTEGER,
  source TEXT,
  source_executable INTEGER,
  PRIMARY KEY(view, path)
) WITHOUT ROWID;
-- When this machine's view reached each base: a file's timestamp is the arrival of its version.
CREATE TABLE IF NOT EXISTS arrivals(
  view TEXT NOT NULL REFERENCES views(id),
  number INTEGER NOT NULL,
  at_ms INTEGER NOT NULL,
  PRIMARY KEY(view, number)
) WITHOUT ROWID;
-- Paths the platform holds on disk for the provider. One missing at start-up was deleted
-- while the daemon was down, which ProjFS allows without leaving a tombstone.
CREATE TABLE IF NOT EXISTS placed(
  view TEXT NOT NULL REFERENCES views(id),
  path TEXT NOT NULL,
  -- 0 from just before the platform writes it until it has: missing at start-up, such a path
  -- may never have been on disk, so it is reported, not taken for deleted.
  confirmed INTEGER NOT NULL DEFAULT 1,
  PRIMARY KEY(view, path)
) WITHOUT ROWID;
-- Base paths deleted while the daemon was down: never projected again, as under a tombstone.
CREATE TABLE IF NOT EXISTS hidden(
  view TEXT NOT NULL REFERENCES views(id),
  path TEXT NOT NULL,
  PRIMARY KEY(view, path)
) WITHOUT ROWID;
-- Paths changed here and upstream, or otherwise in doubt, that no sync report has yet shown:
-- submit refuses them.
CREATE TABLE IF NOT EXISTS conflicts(
  view TEXT NOT NULL REFERENCES views(id),
  path TEXT NOT NULL,
  PRIMARY KEY(view, path)
) WITHOUT ROWID;
-- A change the view began on disk and may not have finished: `path` was going from the
-- bytes `expect` names to those `new` names (NULL: nothing).
CREATE TABLE IF NOT EXISTS pending(
  view TEXT NOT NULL REFERENCES views(id),
  path TEXT NOT NULL,
  expect TEXT,
  new TEXT,
  -- 1 once a tombstone at `path` is the change's own to clear; before that, one is the user's.
  own_tombstone INTEGER NOT NULL DEFAULT 0,
  -- Where the change moves the old file while it puts the new one in its place.
  stash TEXT,
  PRIMARY KEY(view, path)
) WITHOUT ROWID;
";

/// Adds a column that databases made before it lack.
fn add_column(conn: &Connection, table: &str, column: &str, decl: &str) -> Result<()> {
    let has = conn.prepare(&format!("SELECT 1 FROM pragma_table_info('{table}') WHERE name=?1"))?.exists([column])?;
    if !has {
        conn.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN {column} {decl}"))?;
    }
    Ok(())
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct ViewRow {
    pub id: String,
    pub root: PathBuf,
    pub server: String,
    pub base: i64,
    pub moving_from: Option<i64>,
}

pub struct Db {
    conn: Mutex<Connection>,
    dir: PathBuf,
}

impl Db {
    pub fn open(home: &Path) -> Result<Self> {
        let dir = home.join("views");
        std::fs::create_dir_all(&dir)?;
        let path = dir.join("views.sqlite");
        let conn = Connection::open(&path).with_context(|| format!("opening {}", path.display()))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        conn.busy_timeout(std::time::Duration::from_secs(30))?;
        conn.execute_batch(SCHEMA)?;
        add_column(&conn, "touched", "moved_from", "TEXT")?;
        add_column(&conn, "placed", "confirmed", "INTEGER NOT NULL DEFAULT 1")?;
        add_column(&conn, "pending", "own_tombstone", "INTEGER NOT NULL DEFAULT 0")?;
        add_column(&conn, "pending", "stash", "TEXT")?;
        add_column(&conn, "behind", "executable", "INTEGER")?;
        add_column(&conn, "behind", "source", "TEXT")?;
        add_column(&conn, "behind", "source_executable", "INTEGER")?;
        write_roots(&dir, &conn, None)?;
        Ok(Self { conn: Mutex::new(conn), dir })
    }

    fn conn(&self) -> std::sync::MutexGuard<'_, Connection> {
        self.conn.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn views(&self) -> Result<Vec<ViewRow>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(&format!("{SELECT_VIEW} ORDER BY created_ms, id"))?;
        let rows = stmt.query_map([], view_row)?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    pub fn view(&self, id: &str) -> Result<Option<ViewRow>> {
        Ok(self
            .conn()
            .query_row(&format!("{SELECT_VIEW} WHERE id=?1"), params![id], view_row)
            .optional()?)
    }

    /// The roots file gains the root before the row exists and loses it after the row is gone, so
    /// a crash between the two leaves it listing a root no view has; `open` then rewrites it.
    pub fn add(&self, row: &ViewRow) -> Result<()> {
        let mut conn = self.conn();
        write_roots(&self.dir, &conn, Some(&row.root))?;
        crate::failpoint::exit("exit-before-view-row", &row.id);
        let added = insert_view(&mut conn, row);
        if added.is_err() {
            let _ = write_roots(&self.dir, &conn, None);
        }
        added
    }

    pub fn remove(&self, id: &str) -> Result<()> {
        let mut conn = self.conn();
        delete_view(&mut conn, id)?;
        crate::failpoint::exit("exit-after-view-row-gone", id);
        if let Err(e) = write_roots(&self.dir, &conn, None) {
            eprintln!("view {id}: unregistered, but {e:#}; rewritten when the daemon next starts");
        }
        Ok(())
    }

    /// Records the new base before the disk is changed, so a crash midway resumes the move.
    pub fn begin_move(&self, id: &str, from: i64, to: i64, at_ms: i64) -> Result<()> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        tx.execute("UPDATE views SET base=?3, moving_from=?2 WHERE id=?1", params![id, from, to])?;
        tx.execute("INSERT OR IGNORE INTO arrivals(view, number, at_ms) VALUES(?1, ?2, ?3)", params![id, to, at_ms])?;
        tx.commit()?;
        Ok(())
    }

    /// (number, at_ms), oldest first.
    pub fn arrivals(&self, id: &str) -> Result<Vec<(i64, i64)>> {
        let conn = self.conn();
        let mut stmt = conn.prepare("SELECT number, at_ms FROM arrivals WHERE view=?1 ORDER BY number")?;
        let rows = stmt.query_map(params![id], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    pub fn behind(&self, id: &str) -> Result<Vec<BehindRow>> {
        let conn = self.conn();
        let mut stmt = conn.prepare("SELECT path, stale, executable, source, source_executable FROM behind WHERE view=?1")?;
        let rows = stmt.query_map(params![id], |r| {
            let source: Option<String> = r.get(3)?;
            let source_executable: Option<bool> = r.get(4)?;
            Ok(BehindRow { path: r.get(0)?, stale: r.get(1)?, executable: r.get(2)?, source: source.map(|s| (s, source_executable)) })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    pub fn set_behind(&self, id: &str, row: &BehindRow) -> Result<()> {
        let (source, source_executable) = row.source.clone().unzip();
        self.conn().execute(
            "INSERT INTO behind(view, path, stale, executable, source, source_executable) VALUES(?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(view, path) DO NOTHING",
            params![id, row.path, row.stale, row.executable, source, source_executable.flatten()],
        )?;
        Ok(())
    }

    pub fn clear_behind(&self, id: &str, path: &str) -> Result<()> {
        self.conn().execute("DELETE FROM behind WHERE view=?1 AND path=?2", params![id, path])?;
        Ok(())
    }

    pub fn finish_move(&self, id: &str) -> Result<()> {
        self.conn().execute("UPDATE views SET moving_from=NULL WHERE id=?1", params![id])?;
        Ok(())
    }

    pub fn touched(&self, id: &str) -> Result<Vec<TouchedRow>> {
        let conn = self.conn();
        let mut stmt = conn.prepare("SELECT path, dir, moved, moved_from FROM touched WHERE view=?1")?;
        let rows = stmt.query_map(params![id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    pub fn touch(&self, id: &str, path: &str, dir: bool, moved: bool, moved_from: Option<&str>) -> Result<()> {
        self.conn().execute(
            "INSERT INTO touched(view, path, dir, moved, moved_from) VALUES(?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(view, path) DO UPDATE SET dir = MAX(dir, excluded.dir), moved = MAX(moved, excluded.moved),
               moved_from = excluded.moved_from",
            params![id, path, dir, moved, moved_from],
        )?;
        Ok(())
    }

    /// (path, confirmed).
    pub fn placed(&self, id: &str) -> Result<Vec<(String, bool)>> {
        let conn = self.conn();
        let mut stmt = conn.prepare("SELECT path, confirmed FROM placed WHERE view=?1")?;
        let rows = stmt.query_map(params![id], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    pub fn set_placed(&self, id: &str, path: &str, confirmed: bool) -> Result<()> {
        self.conn().execute(
            "INSERT INTO placed(view, path, confirmed) VALUES(?1, ?2, ?3)
             ON CONFLICT(view, path) DO UPDATE SET confirmed = excluded.confirmed",
            params![id, path, confirmed],
        )?;
        Ok(())
    }

    pub fn pending(&self, id: &str) -> Result<Vec<PendingRow>> {
        let conn = self.conn();
        let mut stmt = conn.prepare("SELECT path, expect, new, own_tombstone, stash FROM pending WHERE view=?1")?;
        let rows = stmt.query_map(params![id], |r| {
            Ok(PendingRow { path: r.get(0)?, expect: r.get(1)?, new: r.get(2)?, own_tombstone: r.get(3)?, stash: r.get(4)? })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    pub fn set_pending(&self, id: &str, path: &str, expect: Option<&str>, new: Option<&str>) -> Result<()> {
        self.conn().execute(
            "INSERT INTO pending(view, path, expect, new) VALUES(?1, ?2, ?3, ?4)
             ON CONFLICT(view, path) DO UPDATE SET expect = excluded.expect, new = excluded.new,
               own_tombstone = 0, stash = NULL",
            params![id, path, expect, new],
        )?;
        Ok(())
    }

    pub fn set_pending_stash(&self, id: &str, path: &str, stash: &str) -> Result<()> {
        self.conn().execute("UPDATE pending SET stash=?3 WHERE view=?1 AND path=?2", params![id, path, stash])?;
        Ok(())
    }

    pub fn set_pending_own_tombstone(&self, id: &str, path: &str) -> Result<()> {
        self.conn().execute("UPDATE pending SET own_tombstone=1 WHERE view=?1 AND path=?2", params![id, path])?;
        Ok(())
    }

    pub fn untouch(&self, id: &str, path: &str) -> Result<()> {
        self.conn().execute("DELETE FROM touched WHERE view=?1 AND path=?2", params![id, path])?;
        Ok(())
    }

    pub fn paths(&self, table: PathTable, id: &str) -> Result<Vec<String>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(&format!("SELECT path FROM {} WHERE view=?1", table.name()))?;
        let rows = stmt.query_map(params![id], |r| r.get(0))?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    pub fn add_path(&self, table: PathTable, id: &str, path: &str) -> Result<()> {
        let sql = format!("INSERT OR IGNORE INTO {}(view, path) VALUES(?1, ?2)", table.name());
        self.conn().execute(&sql, params![id, path])?;
        Ok(())
    }

    pub fn remove_paths(&self, table: PathTable, id: &str, paths: &[String]) -> Result<()> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        for path in paths {
            tx.execute(&format!("DELETE FROM {} WHERE view=?1 AND path=?2", table.name()), params![id, path])?;
        }
        tx.commit()?;
        Ok(())
    }
}

fn insert_view(conn: &mut Connection, row: &ViewRow) -> Result<()> {
    let now = now_ms();
    let tx = conn.transaction()?;
    tx.execute(
        "INSERT INTO views(id, root, server, base, created_ms) VALUES(?1, ?2, ?3, ?4, ?5)",
        params![row.id, root_text(&row.root), row.server, row.base, now],
    )?;
    tx.execute("INSERT INTO arrivals(view, number, at_ms) VALUES(?1, ?2, ?3)", params![row.id, row.base, now])?;
    tx.commit()?;
    Ok(())
}

fn delete_view(conn: &mut Connection, id: &str) -> Result<()> {
    let tx = conn.transaction()?;
    tx.execute("DELETE FROM touched WHERE view=?1", params![id])?;
    tx.execute("DELETE FROM behind WHERE view=?1", params![id])?;
    tx.execute("DELETE FROM arrivals WHERE view=?1", params![id])?;
    tx.execute("DELETE FROM placed WHERE view=?1", params![id])?;
    tx.execute("DELETE FROM hidden WHERE view=?1", params![id])?;
    tx.execute("DELETE FROM conflicts WHERE view=?1", params![id])?;
    tx.execute("DELETE FROM pending WHERE view=?1", params![id])?;
    tx.execute("DELETE FROM views WHERE id=?1", params![id])?;
    tx.commit()?;
    Ok(())
}

/// `<home>/views/roots.txt`: every view's root, one per line, for readers that must not load
/// SQLite (tools/nuc_view_guard.py runs on every search). Replaced whole by a rename, which on
/// Windows succeeds only while every reader holds it open sharing delete.
fn write_roots(dir: &Path, conn: &Connection, extra: Option<&Path>) -> Result<()> {
    let mut roots: Vec<String> = conn.prepare("SELECT root FROM views")?.query_map([], |r| r.get(0))?.collect::<Result<_, _>>()?;
    roots.extend(extra.map(root_text));
    roots.sort();
    roots.dedup();
    let text: String = roots.iter().map(|r| format!("{r}\n")).collect();
    let path = dir.join("roots.txt");
    let tmp = dir.join(format!("roots.txt.{}.tmp", std::process::id()));
    std::fs::write(&tmp, text).with_context(|| format!("writing {}", tmp.display()))?;
    std::fs::rename(&tmp, &path).with_context(|| format!("replacing {}", path.display())).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })
}

/// (path, dir, moved, moved_from).
pub type TouchedRow = (String, bool, bool, Option<String>);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BehindRow {
    pub path: String,
    pub stale: Option<String>,
    pub executable: Option<bool>,
    /// A `None` bit: the source was not in the base left behind.
    pub source: Option<(String, Option<bool>)>,
}
pub struct PendingRow {
    pub path: String,
    pub expect: Option<String>,
    pub new: Option<String>,
    pub own_tombstone: bool,
    pub stash: Option<String>,
}

#[derive(Clone, Copy)]
pub enum PathTable {
    Placed,
    Hidden,
    Conflicts,
    Pending,
}

impl PathTable {
    fn name(self) -> &'static str {
        match self {
            PathTable::Placed => "placed",
            PathTable::Hidden => "hidden",
            PathTable::Conflicts => "conflicts",
            PathTable::Pending => "pending",
        }
    }
}

pub fn now_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64)
}

const SELECT_VIEW: &str = "SELECT id, root, server, base, moving_from FROM views";

fn view_row(r: &rusqlite::Row) -> rusqlite::Result<ViewRow> {
    Ok(ViewRow {
        id: r.get(0)?,
        root: PathBuf::from(r.get::<_, String>(1)?),
        server: r.get(2)?,
        base: r.get(3)?,
        moving_from: r.get(4)?,
    })
}

pub fn root_text(root: &Path) -> String {
    root.to_string_lossy().into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_behind_row_from_before_the_bits_were_kept_reads_without_them() {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(home.path().join("views")).unwrap();
        let old = Connection::open(home.path().join("views/views.sqlite")).unwrap();
        old.execute_batch(
            "CREATE TABLE behind(view TEXT NOT NULL, path TEXT NOT NULL, stale TEXT, PRIMARY KEY(view, path)) WITHOUT ROWID;
             INSERT INTO behind VALUES('v', 'a.txt', 'sha');",
        )
        .unwrap();
        drop(old);
        let db = Db::open(home.path()).unwrap();
        let row = BehindRow { path: "a.txt".into(), stale: Some("sha".into()), executable: None, source: None };
        assert_eq!(db.behind("v").unwrap(), [row]);
    }

    fn row(id: &str, root: &Path) -> ViewRow {
        ViewRow { id: id.into(), root: root.into(), server: "s".into(), base: 0, moving_from: None }
    }

    fn roots_file(home: &Path) -> Vec<String> {
        std::fs::read_to_string(home.join("views/roots.txt")).unwrap().lines().map(String::from).collect()
    }

    fn db_roots(db: &Db) -> Vec<String> {
        let mut roots: Vec<String> = db.views().unwrap().iter().map(|r| root_text(&r.root)).collect();
        roots.sort();
        roots
    }

    #[test]
    fn the_roots_file_lists_the_registered_roots() {
        let home = tempfile::tempdir().unwrap();
        let db = Db::open(home.path()).unwrap();
        assert_eq!(roots_file(home.path()), Vec::<String>::new());
        let (a, b) = (home.path().join("work/b view"), home.path().join("work/a"));
        db.add(&row("v1", &a)).unwrap();
        db.add(&row("v2", &b)).unwrap();
        assert_eq!(roots_file(home.path()), db_roots(&db));
        assert_eq!(db_roots(&db).len(), 2);
        db.remove("v1").unwrap();
        assert_eq!(roots_file(home.path()), [root_text(&b)]);
        db.remove("v2").unwrap();
        assert_eq!(roots_file(home.path()), Vec::<String>::new());
    }

    #[test]
    fn a_view_that_fails_to_register_leaves_the_roots_file_as_the_db() {
        let home = tempfile::tempdir().unwrap();
        let db = Db::open(home.path()).unwrap();
        db.add(&row("v1", &home.path().join("a"))).unwrap();
        assert!(db.add(&row("v1", &home.path().join("b"))).is_err(), "a second view with the same id");
        assert_eq!(roots_file(home.path()), db_roots(&db));
    }

    #[test]
    fn opening_rewrites_a_roots_file_a_crash_left_behind() {
        let home = tempfile::tempdir().unwrap();
        let db = Db::open(home.path()).unwrap();
        db.add(&row("v1", &home.path().join("a"))).unwrap();
        drop(db);
        std::fs::write(home.path().join("views/roots.txt"), "C:\\gone\n").unwrap();
        let db = Db::open(home.path()).unwrap();
        assert_eq!(roots_file(home.path()), db_roots(&db));
    }

    #[cfg(windows)]
    #[test]
    fn the_roots_file_is_replaced_while_a_reader_holds_it_sharing_delete() {
        use std::io::Read;
        use std::os::windows::fs::OpenOptionsExt;
        let home = tempfile::tempdir().unwrap();
        let db = Db::open(home.path()).unwrap();
        // FILE_SHARE_READ | WRITE | DELETE, as the guard opens it.
        let mut reader = std::fs::OpenOptions::new().read(true).share_mode(7).open(home.path().join("views/roots.txt")).unwrap();
        db.add(&row("v1", &home.path().join("a"))).unwrap();
        assert_eq!(roots_file(home.path()), db_roots(&db));
        let mut old = String::new();
        reader.read_to_string(&mut old).unwrap();
        assert_eq!(old, "", "the reader keeps the file it opened");
    }
}
