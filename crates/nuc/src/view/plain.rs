//! A test double for the platform backend: an ordinary folder where every projected file is
//! written out in full. It exercises the view logic where ProjFS is missing; the CLI never
//! selects it, because a full copy per view is exactly what views exist to avoid.
//!
//! It models the ProjFS behaviour the view logic depends on: a change is reported once, as a
//! notification would be; nothing is reported inside a folder the user made; the files of a
//! deleted folder read as virtual under the folder's tombstone; a path can be held open so an
//! update fails; a rename can leave a placeholder carrying another file's identity; a save can
//! land between the view's check of a file and its change to it; a read-only bit makes a
//! placeholder dirty.

use super::backend::{Allow, Backend, DiskState, OnDiskEntry, Outcome, Projection, Provider, Touch};
use super::index::{fold, is_marker, FileInfo, MARKER_DIR};
use anyhow::{bail, Context, Result};
use nucleus_server::ntfs::lowercase_fold;
use nucleus_server::store::sha256_hex;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, UNIX_EPOCH};

const STATE_FILE: &str = "plain.json";
const EVENTS_FILE: &str = "plain-events.jsonl";
/// In a plain view's marker folder: reading any path's state fails.
pub const FAIL_STATE: &str = "plain-fail-state";
/// Written to the marker folder by `stop`.
pub const STOPPED: &str = "plain-stopped";

/// What a test does to a plain view that a real file system would report on its own.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Event {
    /// A rename landed on `path` and its placeholder kept the source's identity.
    MovedOnto(String),
    /// `from` was renamed to `to`, as a ProjFS rename notification reports it.
    Renamed(String, String),
    /// `path` is held open, so updating or deleting it fails.
    Lock(String),
    Unlock(String),
    /// A writer saves `path` (path, contents) just before the view's next change to it, after
    /// the view has checked what it holds.
    EditBeforeChange(String, String),
}

/// Records `event` for the plain view at `root`; it takes effect at the view's next command.
pub fn event(root: &Path, event: &Event) -> Result<()> {
    use std::io::Write;
    if let Event::MovedOnto(path) = event {
        if !root.join(path).is_file() {
            bail!("{path} is not a file");
        }
    }
    let mut file = std::fs::OpenOptions::new().create(true).append(true).open(root.join(MARKER_DIR).join(EVENTS_FILE))?;
    writeln!(file, "{}", serde_json::to_string(event)?)?;
    Ok(())
}

pub struct Plain;

impl Backend for Plain {
    fn check(&self) -> Result<()> {
        Ok(())
    }

    fn prepare(&self, _root: &Path, _instance: [u8; 16]) -> Result<()> {
        Ok(())
    }

    fn start(&self, root: &Path, _instance: [u8; 16], provider: Arc<dyn Provider>) -> Result<Box<dyn Projection>> {
        let state_path = root.join(MARKER_DIR).join(STATE_FILE);
        let state = match std::fs::read(&state_path) {
            Ok(bytes) => serde_json::from_slice::<State>(&bytes)?.rekeyed(),
            Err(_) => State::default(),
        };
        let running = PlainRunning {
            root: root.to_path_buf(),
            provider,
            state: Mutex::new(state),
            seen: Mutex::new(BTreeMap::new()),
            state_path,
        };
        running.materialize()?;
        *running.seen.lock().unwrap() = running.disk()?;
        Ok(Box::new(running))
    }
}

/// The stand-in for placeholder metadata, keyed by folded path.
#[derive(Serialize, Deserialize)]
struct State {
    /// Files the provider wrote: (spelling, sha256 it carries).
    files: BTreeMap<String, (String, String)>,
    /// Folders the provider made; any other folder is the user's.
    dirs: BTreeSet<String>,
    locked: BTreeSet<String>,
    #[serde(default)]
    edits: BTreeMap<String, (String, String)>,
    /// Absent from a file written before the NTFS fold, whose keys are lowercase.
    #[serde(default)]
    ntfs_keys: bool,
}

impl Default for State {
    fn default() -> Self {
        Self { files: BTreeMap::new(), dirs: BTreeSet::new(), locked: BTreeSet::new(), edits: BTreeMap::new(), ntfs_keys: true }
    }
}

impl State {
    /// A lowercase key of `dirs` or `locked` keeps no spelling, so it takes the NTFS fold of every
    /// spelling in `files` or `edits` that lowercases to it, a sibling's if only that is stored, or
    /// else its own lowercase refolded. Both guesses fail where lowercasing merged two NTFS names.
    fn rekeyed(self) -> Self {
        let files: BTreeMap<_, _> = self.files.into_values().map(|(path, sha)| (fold(&path), (path, sha))).collect();
        let edits: BTreeMap<_, _> =
            self.edits.into_values().map(|(path, contents)| (fold(&path), (path, contents))).collect();
        if self.ntfs_keys {
            return Self { files, dirs: self.dirs, locked: self.locked, edits, ntfs_keys: true };
        }
        let mut spelled: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for path in files.values().chain(edits.values()).map(|(path, _)| path.as_str()) {
            for name in ancestors(path).chain([path]) {
                spelled.entry(lowercase_fold(name)).or_default().insert(fold(name));
            }
        }
        let respell = |keys: BTreeSet<String>| -> BTreeSet<String> {
            keys.into_iter().flat_map(|k| spelled.get(&k).cloned().unwrap_or_else(|| BTreeSet::from([fold(&k)]))).collect()
        };
        Self { dirs: respell(self.dirs), locked: respell(self.locked), files, edits, ntfs_keys: true }
    }
}

#[derive(Clone, PartialEq, Eq)]
enum Seen {
    Dir,
    /// Its sha256 and read-only bit.
    File(String, bool),
    /// A junction or symlink, never looked through.
    Link,
}

struct PlainRunning {
    root: PathBuf,
    provider: Arc<dyn Provider>,
    state: Mutex<State>,
    /// The disk as last reported, by spelling: changes since are the next notifications.
    seen: Mutex<BTreeMap<String, Seen>>,
    state_path: PathBuf,
}

fn ancestors(path: &str) -> impl Iterator<Item = &str> {
    path.match_indices('/').map(move |(i, _)| &path[..i])
}

fn is_link(full: &Path) -> bool {
    std::fs::symlink_metadata(full).is_ok_and(|m| m.file_type().is_symlink())
}

fn read_only(full: &Path) -> bool {
    std::fs::symlink_metadata(full).is_ok_and(|m| m.permissions().readonly())
}

/// Removes the name `full`, read-only or not, leaving the file as it is under any other
/// hardlink to it: writing over it would change that one too.
#[cfg(windows)]
fn unlink(full: &Path) -> std::io::Result<()> {
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        FileDispositionInfoEx, SetFileInformationByHandle, DELETE, FILE_DISPOSITION_FLAG_DELETE,
        FILE_DISPOSITION_FLAG_IGNORE_READONLY_ATTRIBUTE, FILE_DISPOSITION_FLAG_POSIX_SEMANTICS, FILE_DISPOSITION_INFO_EX,
        FILE_FLAG_OPEN_REPARSE_POINT,
    };
    let file = std::fs::OpenOptions::new().access_mode(DELETE).share_mode(7).custom_flags(FILE_FLAG_OPEN_REPARSE_POINT).open(full)?;
    let flags = FILE_DISPOSITION_FLAG_DELETE | FILE_DISPOSITION_FLAG_POSIX_SEMANTICS | FILE_DISPOSITION_FLAG_IGNORE_READONLY_ATTRIBUTE;
    let info = FILE_DISPOSITION_INFO_EX { Flags: flags };
    let size = std::mem::size_of::<FILE_DISPOSITION_INFO_EX>() as u32;
    let info = &info as *const FILE_DISPOSITION_INFO_EX as *const std::ffi::c_void;
    if unsafe { SetFileInformationByHandle(file.as_raw_handle(), FileDispositionInfoEx, info, size) } == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(not(windows))]
fn unlink(full: &Path) -> std::io::Result<()> {
    std::fs::remove_file(full)
}

/// Puts `bytes` at `full` as a new file, never through whatever file was there.
fn replace(full: &Path, bytes: &[u8]) -> std::io::Result<()> {
    match unlink(full) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    std::fs::write(full, bytes)
}

impl PlainRunning {
    fn save(&self, state: &State) -> Result<()> {
        std::fs::create_dir_all(self.state_path.parent().unwrap())?;
        std::fs::write(&self.state_path, serde_json::to_vec(state)?)?;
        Ok(())
    }

    /// Writes every file of the current base that is neither on disk nor deleted by the user.
    fn materialize(&self) -> Result<()> {
        let index = self.provider.index();
        let mut state = self.state.lock().unwrap();
        for (path, file) in index.files() {
            if self.root.join(path).exists() || state.files.contains_key(&fold(path)) {
                continue;
            }
            if ancestors(path).any(|a| (state.dirs.contains(&fold(a)) && !self.root.join(a).exists()) || is_link(&self.root.join(a))) {
                continue;
            }
            self.write(&mut state, path, file)?;
        }
        self.save(&state)
    }

    fn write(&self, state: &mut State, path: &str, file: &FileInfo) -> Result<()> {
        let full = self.root.join(path);
        if ancestors(path).any(|a| is_link(&self.root.join(a))) {
            bail!("{path} is under a link");
        }
        // As in ProjFS, a folder made over a folder's tombstone, and anything made inside it, is the user's.
        let mut users = false;
        for dir in ancestors(path) {
            if !self.root.join(dir).exists() {
                std::fs::create_dir(self.root.join(dir))?;
                users |= state.dirs.remove(&fold(dir));
                if !users {
                    state.dirs.insert(fold(dir));
                    self.seen.lock().unwrap().insert(dir.to_string(), Seen::Dir);
                }
            }
        }
        replace(&full, &self.provider.content(&file.sha256)?).with_context(|| format!("writing {}", full.display()))?;
        let mtime = UNIX_EPOCH + Duration::from_millis(file.time_ms.max(0) as u64);
        std::fs::File::options().write(true).open(&full)?.set_modified(mtime)?;
        state.files.insert(fold(path), (path.to_string(), file.sha256.clone()));
        self.seen.lock().unwrap().insert(path.to_string(), Seen::File(file.sha256.clone(), false));
        Ok(())
    }

    fn state_of(&self, state: &State, path: &str) -> Result<DiskState> {
        let full = self.root.join(path);
        let key = fold(path);
        // A folder replaced by a file or a link: what was in it is gone.
        if ancestors(path).any(|a| self.root.join(a).is_file() || is_link(&self.root.join(a))) {
            return Ok(DiskState::Tombstone);
        }
        if is_link(&full) {
            return Ok(DiskState::Changed);
        }
        if full.is_dir() {
            return Ok(if state.dirs.contains(&key) { DiskState::Clean } else { DiskState::Changed });
        }
        match std::fs::read(&full) {
            Ok(bytes) => Ok(match state.files.get(&key) {
                Some((_, sha)) if *sha == sha256_hex(&bytes) && !read_only(&full) => DiskState::Clean,
                _ => DiskState::Changed,
            }),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let parent_gone = path.rsplit_once('/').is_some_and(|(parent, _)| !self.root.join(parent).is_dir());
                let mine = state.files.contains_key(&key) || state.dirs.contains(&key);
                Ok(if mine && !parent_gone { DiskState::Tombstone } else { DiskState::Virtual })
            }
            Err(e) => Err(e.into()),
        }
    }

    fn disk(&self) -> Result<BTreeMap<String, Seen>> {
        let mut out = BTreeMap::new();
        self.walk(&self.root, "", &mut out)?;
        Ok(out)
    }

    fn walk(&self, dir: &Path, rel: &str, out: &mut BTreeMap<String, Seen>) -> Result<()> {
        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().into_owned();
            let path = if rel.is_empty() { name } else { format!("{rel}/{name}") };
            if is_marker(&path) {
                continue;
            }
            let kind = entry.file_type()?;
            if kind.is_symlink() {
                out.insert(path, Seen::Link);
            } else if kind.is_dir() {
                out.insert(path.clone(), Seen::Dir);
                self.walk(&entry.path(), &path, out)?;
            } else {
                out.insert(path, Seen::File(sha256_hex(&std::fs::read(entry.path())?), read_only(&entry.path())));
            }
        }
        Ok(())
    }

    fn take_events(&self) -> Result<Vec<Event>> {
        let path = self.root.join(MARKER_DIR).join(EVENTS_FILE);
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(_) => return Ok(Vec::new()),
        };
        std::fs::remove_file(&path)?;
        text.lines().filter(|l| !l.is_empty()).map(|l| Ok(serde_json::from_str(l)?)).collect()
    }

    /// Plays a writer's save registered with `Event::EditBeforeChange`. `seen` is left as it
    /// was, so the save is reported like any other.
    fn race(&self, state: &mut State, path: &str) -> Result<()> {
        if let Some((spelling, contents)) = state.edits.remove(&fold(path)) {
            std::fs::write(self.root.join(spelling), contents)?;
        }
        Ok(())
    }

    fn check_unlocked(&self, state: &State, path: &str) -> Result<()> {
        if state.locked.contains(&fold(path)) {
            bail!("{path} is open in another process (sharing violation)");
        }
        Ok(())
    }
}

impl Projection for PlainRunning {
    fn state(&self, path: &str) -> Result<DiskState> {
        if self.root.join(MARKER_DIR).join(FAIL_STATE).exists() {
            bail!("reading the state of {path} failed ({FAIL_STATE})");
        }
        let state = self.state.lock().unwrap();
        self.state_of(&state, path)
    }

    fn is_dir(&self, path: &str) -> bool {
        !ancestors(path).any(|a| is_link(&self.root.join(a))) && std::fs::symlink_metadata(self.root.join(path)).is_ok_and(|m| m.is_dir())
    }

    /// Every file is written out, so all of them are on disk; none is dirty, having no placeholder.
    fn on_disk_entries(&self, into: &dyn Fn(&str) -> bool) -> (Vec<OnDiskEntry>, Vec<(String, String)>) {
        let (mut entries, mut unlisted) = (Vec::new(), Vec::new());
        let mut dirs = vec![String::new()];
        while let Some(dir) = dirs.pop() {
            let listed = match std::fs::read_dir(self.root.join(&dir)) {
                Ok(listed) => listed,
                Err(e) => {
                    unlisted.push((dir, format!("listing it: {e}")));
                    continue;
                }
            };
            for entry in listed {
                let entry = match entry {
                    Ok(entry) => entry,
                    Err(e) => {
                        unlisted.push((dir.clone(), format!("listing it: {e}")));
                        continue;
                    }
                };
                let name = entry.file_name().to_string_lossy().into_owned();
                let path = if dir.is_empty() { name } else { format!("{dir}/{name}") };
                let Ok(kind) = entry.file_type() else { continue };
                if is_marker(&path) || kind.is_symlink() || (kind.is_dir() && !into(&path)) {
                    continue;
                }
                if kind.is_dir() {
                    dirs.push(path.clone());
                }
                entries.push(OnDiskEntry { path, dir: kind.is_dir(), dirty: false });
            }
        }
        (entries, unlisted)
    }

    fn update(&self, path: &str, file: &FileInfo, allow: Allow) -> Result<Outcome> {
        let mut state = self.state.lock().unwrap();
        self.race(&mut state, path)?;
        let refused = match self.state_of(&state, path)? {
            DiskState::Changed => true,
            DiskState::Tombstone => allow != Allow::Tombstone,
            DiskState::Clean | DiskState::Virtual => false,
        };
        if refused {
            return Ok(Outcome::Refused);
        }
        self.check_unlocked(&state, path)?;
        self.write(&mut state, path, file)?;
        self.save(&state)?;
        Ok(Outcome::Done)
    }

    fn delete(&self, path: &str, allow: Allow) -> Result<Outcome> {
        let mut state = self.state.lock().unwrap();
        self.race(&mut state, path)?;
        let full = self.root.join(path);
        match self.state_of(&state, path)? {
            DiskState::Changed if allow != Allow::Anything => return Ok(Outcome::Refused),
            DiskState::Tombstone if !matches!(allow, Allow::Tombstone | Allow::Anything) => return Ok(Outcome::Refused),
            _ => {}
        }
        self.check_unlocked(&state, path)?;
        let key = fold(path);
        if full.is_dir() {
            // Deliberately the worst case: whatever the folder holds goes with it.
            std::fs::remove_dir_all(&full)?;
            state.dirs.remove(&key);
            let prefix = format!("{key}/");
            self.seen.lock().unwrap().retain(|p, _| fold(p) != key && !fold(p).starts_with(&prefix));
        } else {
            let _ = unlink(&full);
            // A folder's tombstone covers everything under it, so clearing it frees them all.
            let prefix = format!("{key}/");
            state.files.retain(|k, _| *k != key && !k.starts_with(&prefix));
            state.dirs.retain(|k| *k != key && !k.starts_with(&prefix));
            self.seen.lock().unwrap().remove(path);
        }
        self.save(&state)?;
        Ok(Outcome::Done)
    }

    fn replace_if(&self, path: &str, expect: Option<&str>, file: Option<&FileInfo>) -> Result<Outcome> {
        let mut state = self.state.lock().unwrap();
        self.race(&mut state, path)?;
        self.check_unlocked(&state, path)?;
        let full = self.root.join(path);
        let on_disk = match std::fs::read(&full) {
            Ok(bytes) => Some(sha256_hex(&bytes)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(e.into()),
        };
        if on_disk.as_deref() != expect {
            return Ok(Outcome::Refused);
        }
        match file {
            Some(file) => self.write(&mut state, path, file)?,
            None => {
                if on_disk.is_some() {
                    unlink(&full)?;
                }
                state.files.remove(&fold(path));
                self.seen.lock().unwrap().remove(path);
            }
        }
        self.save(&state)?;
        Ok(Outcome::Done)
    }

    fn write_if(&self, path: &str, expect: &str, bytes: &[u8]) -> Result<Outcome> {
        let mut state = self.state.lock().unwrap();
        self.race(&mut state, path)?;
        self.check_unlocked(&state, path)?;
        let full = self.root.join(path);
        if sha256_hex(&std::fs::read(&full)?) != expect {
            return Ok(Outcome::Refused);
        }
        replace(&full, bytes)?;
        Ok(Outcome::Done)
    }

    fn pending_touches(&self) -> Result<Vec<Touch>> {
        let mut out = Vec::new();
        {
            let mut state = self.state.lock().unwrap();
            for event in self.take_events()? {
                match event {
                    Event::MovedOnto(path) => {
                        let sha = sha256_hex(&std::fs::read(self.root.join(&path))?);
                        state.files.insert(fold(&path), (path.clone(), sha.clone()));
                        self.seen.lock().unwrap().insert(path.clone(), Seen::File(sha, read_only(&self.root.join(&path))));
                        out.push(Touch { path, dir: false, moved: true, from: None, gone: false });
                    }
                    Event::Renamed(from, to) => {
                        out.push(Touch { path: to, dir: false, moved: true, from: Some(from.clone()), gone: false });
                        out.push(Touch { path: from, dir: false, moved: false, from: None, gone: true });
                    }
                    Event::Lock(path) => {
                        state.locked.insert(fold(&path));
                    }
                    Event::Unlock(path) => {
                        state.locked.remove(&fold(&path));
                    }
                    Event::EditBeforeChange(path, contents) => {
                        state.edits.insert(fold(&path), (path, contents));
                    }
                }
            }
            self.save(&state)?;
        }
        let now = self.disk()?;
        let state = self.state.lock().unwrap();
        let mut seen = self.seen.lock().unwrap();
        let in_user_folder = |path: &str| ancestors(path).any(|a| !state.dirs.contains(&fold(a)));
        for (path, what) in &now {
            if seen.get(path) != Some(what) && !in_user_folder(path) {
                out.push(Touch { path: path.clone(), dir: *what == Seen::Dir, moved: false, from: None, gone: false });
            }
        }
        for (path, what) in seen.iter() {
            if !now.contains_key(path) && !in_user_folder(path) {
                out.push(Touch { path: path.clone(), dir: *what == Seen::Dir, moved: false, from: None, gone: true });
            }
        }
        *seen = now;
        Ok(out)
    }

    fn base_changed(&self) -> Result<()> {
        self.materialize()
    }

    fn stop(&self) {
        let _ = std::fs::write(self.root.join(MARKER_DIR).join(STOPPED), b"");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_lowercase_keyed_state_takes_its_folder_and_lock_keys_from_stored_spellings() {
        // KELVIN SIGN lowercases to k, so its schema 1 key cannot tell it from K.
        let old = r#"{"files":{"kdir/a.md":["Kdir/a.md","s"]},"dirs":["kdir","gone"],"locked":["kdir/a.md"]}"#;
        let state = serde_json::from_str::<State>(old).unwrap().rekeyed();
        assert_eq!(state.dirs, BTreeSet::from([fold("\u{212A}dir"), fold("gone")]));
        assert_eq!(state.locked, BTreeSet::from([fold("\u{212A}dir/a.md")]));
        assert_ne!(fold("\u{212A}dir"), fold("kdir"));
        let again = serde_json::from_str::<State>(&serde_json::to_string(&state).unwrap()).unwrap().rekeyed();
        assert_eq!((again.dirs, again.locked), (state.dirs, state.locked));
    }
}
