//! The platform part of a view. ProjFS implements it on Windows; a FUSE backend can follow.

use super::index::{FileInfo, Index};
use anyhow::Result;
use std::path::Path;
use std::sync::{Arc, RwLockReadGuard};

/// What a path is on disk, as the file system filter sees it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiskState {
    /// Not on disk: the provider answers for it.
    Virtual,
    /// A placeholder whose contents are still the provider's, read or not.
    Clean,
    /// A placeholder or full file the user may have changed.
    Changed,
    /// Deleted by the user; hides the provider's entry.
    Tombstone,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Allow {
    /// Only clean placeholders and virtual paths. A changed file goes through `replace_if`.
    CleanOnly,
    /// Also replace a tombstone.
    Tombstone,
    /// Also a placeholder whose attributes, times or streams changed, never one whose bytes did.
    Metadata,
    /// Whatever is there, a folder the user made included: only for a folder that holds nothing.
    Anything,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    Done,
    /// The file changed on disk, so it was left alone.
    Refused,
}

/// A file or folder on disk, found by a listing that asks no provider.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OnDiskEntry {
    pub path: String,
    pub dir: bool,
    /// A placeholder something changed besides its bytes.
    pub dirty: bool,
}

/// A path the backend saw change.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Touch {
    /// Relative, `/`-separated.
    pub path: String,
    /// Everything under it may have changed.
    pub dir: bool,
    /// A rename or hardlink landed on it, so it may be a placeholder carrying another file's identity.
    pub moved: bool,
    /// The path it was renamed or hardlinked from, when the platform says. For a folder, each
    /// file under it came from the same place under this.
    pub from: Option<String>,
    /// It was deleted or renamed away: whatever it came from no longer describes the path.
    pub gone: bool,
}

/// What the backend asks of the view it projects.
pub trait Provider: Send + Sync {
    fn index(&self) -> Arc<Index>;
    /// Holding this keeps the base from moving until it is dropped.
    fn read_index(&self) -> RwLockReadGuard<'_, Arc<Index>>;
    /// The verified bytes `sha` names.
    fn content(&self, sha: &str) -> Result<Vec<u8>>;
    fn touched(&self, touch: Touch);
    /// Called before the platform puts `path` on disk; an error stops it from doing so.
    fn placing(&self, path: &str) -> Result<()>;
    /// Called once the platform has put `path` on disk.
    fn placed(&self, path: &str);
    /// Called before the backend changes `path` from the bytes `expect` names to those `new`
    /// names (`None`: nothing), in steps a kill can split; an error stops it.
    fn changing(&self, path: &str, expect: Option<&str>, new: Option<&str>) -> Result<()>;
    /// Called before the backend moves the file at `path` to `stash`, during that change.
    fn stashing(&self, path: &str, stash: &str) -> Result<()>;
    /// Called once the backend itself has removed `path` during that change, or when the change
    /// is to clear a tombstone already there: a tombstone found at `path` is now the change's own.
    fn owns_tombstone(&self, path: &str) -> Result<()>;
    /// Called once that change is complete.
    fn changed(&self, path: &str);
    /// Called before the platform removes `path` and everything under it from disk. Returns
    /// what it forgot, to be placed again if the removal fails.
    fn unplacing(&self, path: &str) -> Vec<String>;
    /// Deleted while the daemon was down: the backend must not project it or anything under it.
    fn hidden(&self, path: &str) -> bool;
    /// `path` is asked for, so it is not on disk. Placed before start where start could not look,
    /// it is missing: recorded before anything places it again. True when it is hidden as deleted,
    /// also once another caller has recorded that; false when the base is to be served again.
    fn found_deleted(&self, index: &Index, path: &str) -> Result<bool>;
}

pub trait Backend: Send + Sync {
    /// Fails with the instructions to enable the platform feature when it is missing.
    fn check(&self) -> Result<()>;
    /// Makes `root` (existing, empty) a virtualization root owned by `instance`.
    fn prepare(&self, root: &Path, instance: [u8; 16]) -> Result<()>;
    fn start(&self, root: &Path, instance: [u8; 16], provider: Arc<dyn Provider>) -> Result<Box<dyn Projection>>;
}

/// A running projection of one root.
pub trait Projection: Send + Sync {
    /// Never places `path`: reading the state of a virtual one must not make it a placeholder.
    fn state(&self, path: &str) -> Result<DiskState>;
    /// A folder is on disk at `path`; asks nothing of the provider.
    fn is_dir(&self, path: &str) -> bool;
    /// The folder at `path` is one the user made, not the provider's, changed or not.
    fn made_here(&self, path: &str) -> bool {
        matches!(self.state(path), Ok(DiskState::Changed))
    }
    /// Makes `path` a placeholder for `file`, if `allow` permits replacing what is there.
    fn update(&self, path: &str, file: &FileInfo, allow: Allow) -> Result<Outcome>;
    /// Removes `path` from disk, so it is whatever the provider says (possibly nothing).
    fn delete(&self, path: &str, allow: Allow) -> Result<Outcome>;
    /// If the disk holds exactly the bytes `expect` names at `path` (`None`: nothing), makes the
    /// path the provider's `file` (`None`: nothing); refused if it holds anything else. No save
    /// can land between the check and the change. Fails while another process has it open.
    fn replace_if(&self, path: &str, expect: Option<&str>, file: Option<&FileInfo>) -> Result<Outcome>;
    /// If the disk holds exactly the bytes `expect` names at the file `path`, writes `bytes`
    /// there as a file of the user's own; refused if it holds anything else. No save can land
    /// between the check and the write. Fails while another process has it open.
    fn write_if(&self, path: &str, expect: &str, bytes: &[u8]) -> Result<Outcome>;
    /// A placeholder something changed besides its bytes (attributes, a stream): a new view never
    /// holds one.
    fn dirty(&self, _path: &str) -> Result<bool> {
        Ok(false)
    }
    /// Each file and folder on disk, never one only projected, in the folders `into` accepts, and
    /// each such folder it could not list, with why. ProjFS notifies nothing when a placeholder
    /// only read gains an attribute, a stream or an mtime, so discard looks here.
    fn on_disk_entries(&self, into: &dyn Fn(&str) -> bool) -> (Vec<OnDiskEntry>, Vec<(String, String)>);
    /// Puts the placeholder at `path`, file or folder, back as the provider made it, reading none
    /// of its bytes; refused where it is not a placeholder whose bytes are the provider's.
    fn reset(&self, _path: &str) -> Result<Outcome> {
        Ok(Outcome::Refused)
    }
    /// Paths a backend without notifications found changed; ProjFS reports through `touched`.
    fn pending_touches(&self) -> Result<Vec<Touch>> {
        Ok(Vec::new())
    }
    /// Called after the base moves. ProjFS asks the provider on every listing, so needs nothing.
    fn base_changed(&self) -> Result<()> {
        Ok(())
    }
    /// A path never placed is not on disk: the provider serves the base's version there.
    fn serves_unplaced(&self) -> bool {
        false
    }
    /// The hydration log's state in memory; `None` when this backend keeps no log.
    fn hydration(&self) -> Option<crate::hydration::Live> {
        None
    }
    fn stop(&self);
}
