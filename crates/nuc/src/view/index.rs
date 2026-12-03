//! One tree as a view projects it: files and the folders their paths imply,
//! looked up without regard to case as NTFS does.

use nucleus_server::store::TreeEntry;
use std::collections::{BTreeMap, HashMap};

/// The name of the folder in a view root that holds its marker; never projected or submitted.
pub const MARKER_DIR: &str = ".nuc";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Node {
    /// The tree's own spelling; empty for the root.
    pub path: String,
    pub name: String,
    pub file: Option<FileInfo>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileInfo {
    pub sha256: String,
    pub size: u64,
    pub executable: bool,
    /// When this machine's view first had this version: unix ms. Placeholders carry it as
    /// their timestamps, so a build that goes by mtime sees a synced file as new.
    pub time_ms: i64,
}

pub struct Index {
    pub number: i64,
    /// Folders' timestamp: when the view was created.
    pub dir_time_ms: i64,
    nodes: HashMap<String, Node>,
    children: HashMap<String, Vec<String>>,
    files: BTreeMap<String, FileInfo>,
}

pub use nucleus_server::ntfs::fold;

pub fn is_marker(path: &str) -> bool {
    let first = path.split('/').next().unwrap_or(path);
    first.eq_ignore_ascii_case(MARKER_DIR)
}

impl Index {
    /// `arrivals` is (number, unix ms) for each base the view has had, oldest first.
    pub fn build(number: i64, entries: &[TreeEntry], arrivals: &[(i64, i64)]) -> Self {
        let dir_time_ms = arrivals.first().map_or(0, |a| a.1);
        let mut index =
            Index { number, dir_time_ms, nodes: HashMap::new(), children: HashMap::new(), files: BTreeMap::new() };
        index.nodes.insert(String::new(), Node { path: String::new(), name: String::new(), file: None });
        for entry in entries {
            // The first base at or after the line that set this version is when it arrived here.
            let time_ms = arrivals
                .iter()
                .find(|(n, _)| *n >= entry.number)
                .or(arrivals.last())
                .map_or(0, |a| a.1);
            let info = FileInfo { sha256: entry.sha256.clone(), size: entry.size, executable: entry.executable, time_ms };
            index.files.insert(entry.path.clone(), info.clone());
            let mut parent = String::new();
            let segments: Vec<&str> = entry.path.split('/').collect();
            for (i, name) in segments.iter().enumerate() {
                let path = segments[..=i].join("/");
                let key = fold(&path);
                let last = i + 1 == segments.len();
                if !index.nodes.contains_key(&key) {
                    let file = if last { Some(info.clone()) } else { None };
                    index.nodes.insert(key.clone(), Node { path, name: (*name).to_string(), file });
                    index.children.entry(parent.clone()).or_default().push(key.clone());
                }
                parent = key;
            }
        }
        index
    }

    /// The node at `path` in any case; `""` is the root.
    pub fn lookup(&self, path: &str) -> Option<&Node> {
        if is_marker(path) {
            return None;
        }
        self.nodes.get(&fold(path.trim_matches('/')))
    }

    /// The folder's entries, unsorted; `None` if `dir` is not a folder here.
    pub fn children(&self, dir: &str) -> Option<Vec<&Node>> {
        let key = fold(dir.trim_matches('/'));
        let node = self.nodes.get(&key)?;
        if node.file.is_some() {
            return None;
        }
        Some(self.children.get(&key).map(|keys| keys.iter().filter_map(|k| self.nodes.get(k)).collect()).unwrap_or_default())
    }

    /// Files by their exact spelling.
    pub fn files(&self) -> &BTreeMap<String, FileInfo> {
        &self.files
    }

    /// The file at `path` in any case, with its canonical spelling.
    pub fn file(&self, path: &str) -> Option<(&str, &FileInfo)> {
        let node = self.lookup(path)?;
        node.file.as_ref().map(|f| (node.path.as_str(), f))
    }

    /// Whether `dir` is a folder of this tree, in any case.
    pub fn is_dir(&self, dir: &str) -> bool {
        self.lookup(dir).is_some_and(|n| n.file.is_none())
    }

    /// Every folder, canonical spelling, the root excluded.
    pub fn dirs(&self) -> Vec<&str> {
        self.nodes.values().filter(|n| n.file.is_none() && !n.path.is_empty()).map(|n| n.path.as_str()).collect()
    }

    /// Files under folder `dir` in any case.
    pub fn files_under(&self, dir: &str) -> Vec<&str> {
        let prefix = format!("{}/", fold(dir.trim_matches('/')));
        self.files.keys().filter(|p| fold(p).starts_with(&prefix)).map(String::as_str).collect()
    }
}
