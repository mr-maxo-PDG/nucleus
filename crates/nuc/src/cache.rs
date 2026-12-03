//! The machine's object cache: stored zstd frames by sha256, and trees by number.
//! Any process may read and add; only the daemon evicts.

use anyhow::{anyhow, bail, Context, Result};
use nucleus_server::client::Client;
use nucleus_server::store::{sha256_hex, Refusal, TreeEntry};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

const PLACE_ATTEMPTS: u32 = 20;
const STALE_TMP: Duration = Duration::from_secs(3600);

pub struct Cache {
    root: PathBuf,
    pinned: Mutex<HashMap<String, usize>>,
}

/// Keeps one object from eviction while it is being served.
pub struct Pin<'a> {
    cache: &'a Cache,
    sha: String,
}

impl Drop for Pin<'_> {
    fn drop(&mut self) {
        let mut pinned = self.cache.pinned.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(n) = pinned.get_mut(&self.sha) {
            *n -= 1;
            if *n == 0 {
                pinned.remove(&self.sha);
            }
        }
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Eviction {
    pub before: u64,
    pub after: u64,
    pub removed: usize,
    pub kept_pinned: usize,
}

impl Cache {
    pub fn open(root: &Path) -> Result<Arc<Self>> {
        for dir in ["objects", "trees", "tmp"] {
            fs::create_dir_all(root.join(dir)).with_context(|| format!("creating {}", root.join(dir).display()))?;
        }
        Ok(Arc::new(Self { root: root.to_path_buf(), pinned: Mutex::new(HashMap::new()) }))
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn object_path(&self, sha: &str) -> Result<PathBuf> {
        check_sha(sha)?;
        Ok(self.root.join("objects").join(&sha[..2]).join(sha))
    }

    pub fn pin(&self, sha: &str) -> Pin<'_> {
        *self.pinned.lock().unwrap_or_else(|e| e.into_inner()).entry(sha.to_string()).or_insert(0) += 1;
        Pin { cache: self, sha: sha.to_string() }
    }

    /// The bytes `sha` names, verified on every read; fetched from `client` if absent or damaged.
    pub fn read(&self, sha: &str, client: &Client) -> Result<Vec<u8>> {
        match self.get(sha, client)? {
            Ok(bytes) => Ok(bytes),
            Err(detail) => bail!("the server has no file {sha}: {detail}"),
        }
    }

    /// As `read`, with the server's not-found detail as the inner error.
    pub fn get(&self, sha: &str, client: &Client) -> Result<Result<Vec<u8>, String>> {
        self.get_as(sha, client, decode_from)
    }

    /// As `get`, but only the length: the bytes are verified as they stream and never held.
    pub fn len(&self, sha: &str, client: &Client) -> Result<Result<u64, String>> {
        self.get_as(sha, client, verified_len)
    }

    /// The stored frame streams from the server to a temporary file and is decoded from there, so
    /// it is never held whole in memory.
    fn get_as<T>(&self, sha: &str, client: &Client, decode: fn(&str, &mut dyn Read) -> Result<T>) -> Result<Result<T, String>> {
        let _pin = self.pin(sha);
        if let Some(value) = self.local_as(sha, decode)? {
            return Ok(Ok(value));
        }
        let dest = self.object_path(sha)?;
        let tmp = self.tmp_path()?;
        let fetched = (|| {
            let mut file = File::create(&tmp).with_context(|| format!("writing {}", tmp.display()))?;
            match client.get_stored_to(sha, &mut file)? {
                Ok(_) => {}
                Err(Refusal::NotFound { detail }) => return Ok(Err(detail)),
                Err(refusal) => bail!("the server refused {sha}: {refusal:?}"),
            }
            drop(file);
            let value = decode(sha, &mut File::open(&tmp)?)?;
            self.place_file(&tmp, &dest, |existing| File::open(existing).is_ok_and(|mut f| verified_len(sha, &mut f).is_ok()))?;
            Ok(Ok(value))
        })();
        let _ = fs::remove_file(&tmp);
        fetched
    }

    /// The verified bytes if the object is here and intact. A damaged copy is removed.
    pub fn read_local(&self, sha: &str) -> Result<Option<Vec<u8>>> {
        self.local_as(sha, decode_from)
    }

    fn local_as<T>(&self, sha: &str, decode: fn(&str, &mut dyn Read) -> Result<T>) -> Result<Option<T>> {
        let path = self.object_path(sha)?;
        let mut frame = match File::open(&path) {
            Ok(frame) => frame,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        };
        let decoded = decode(sha, &mut frame);
        drop(frame);
        match decoded {
            Ok(value) => {
                touch(&path);
                Ok(Some(value))
            }
            Err(_) => {
                let _ = fs::remove_file(&path);
                Ok(None)
            }
        }
    }

    /// Verifies `frame` decompresses to the bytes `sha` names before it becomes visible.
    pub fn add_stored(&self, sha: &str, frame: &[u8]) -> Result<Vec<u8>> {
        let bytes = decode_verified(sha, frame)?;
        let dest = self.object_path(sha)?;
        self.place(frame, &dest, |existing| fs::read(existing).is_ok_and(|b| decode_verified(sha, &b).is_ok()))?;
        Ok(bytes)
    }

    /// The tree at `number`, cached compressed; the server is asked only on a miss.
    /// Filed under the server's address: two logs share line numbers, not trees.
    pub fn tree(&self, number: i64, client: &Client) -> Result<Result<Vec<TreeEntry>, Refusal>> {
        let server: String = client.addr().chars().map(|c| if c.is_ascii_alphanumeric() || c == '.' { c } else { '_' }).collect();
        let dir = self.root.join("trees").join(server);
        fs::create_dir_all(&dir)?;
        let path = dir.join(number.to_string());
        if let Ok(frame) = fs::read(&path) {
            let parsed = zstd::decode_all(frame.as_slice())
                .ok()
                .and_then(|json| serde_json::from_slice::<Vec<TreeEntry>>(&json).ok());
            if let Some(tree) = parsed {
                touch(&path);
                return Ok(Ok(tree));
            }
            let _ = fs::remove_file(&path);
        }
        let tree = match client.tree(number)? {
            Ok(tree) => tree,
            Err(refusal) => return Ok(Err(refusal)),
        };
        let frame = zstd::encode_all(serde_json::to_vec(&tree)?.as_slice(), zstd::DEFAULT_COMPRESSION_LEVEL)?;
        self.place(&frame, &path, |existing| fs::read(existing).is_ok_and(|b| b == frame))?;
        Ok(Ok(tree))
    }

    fn tmp_path(&self) -> Result<PathBuf> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let name = format!("{}-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed), crate::config::random_hex(4)?);
        Ok(self.root.join("tmp").join(name))
    }

    /// Writes to a private temporary file and renames it into place.
    fn place(&self, bytes: &[u8], dest: &Path, intact: impl Fn(&Path) -> bool) -> Result<()> {
        let tmp = self.tmp_path()?;
        fs::write(&tmp, bytes).with_context(|| format!("writing {}", tmp.display()))?;
        let result = self.place_file(&tmp, dest, intact);
        let _ = fs::remove_file(&tmp);
        result
    }

    /// Renames `tmp` to `dest`. Another process may be placing the same name, or Windows may
    /// refuse while a reader has it open; an intact copy already there counts as success.
    fn place_file(&self, tmp: &Path, dest: &Path, intact: impl Fn(&Path) -> bool) -> Result<()> {
        fs::create_dir_all(dest.parent().ok_or_else(|| anyhow!("no parent"))?)?;
        let mut attempt = 0;
        loop {
            match fs::rename(tmp, dest) {
                Ok(()) => return Ok(()),
                Err(e) => {
                    if intact(dest) {
                        return Ok(());
                    }
                    attempt += 1;
                    if attempt >= PLACE_ATTEMPTS {
                        return Err(anyhow::Error::from(e).context(format!("placing {}", dest.display())));
                    }
                    std::thread::sleep(Duration::from_millis(5 * u64::from(attempt)));
                }
            }
        }
    }

    /// Bytes held in objects and trees.
    pub fn usage(&self) -> Result<u64> {
        Ok(self.entries()?.iter().map(|e| e.len).sum())
    }

    /// When over `limit`, removes the least recently read entries until at most 90% of it
    /// is used. Pinned objects stay even if that leaves the cache over its target.
    pub fn evict(&self, limit: u64) -> Result<Eviction> {
        let mut entries = self.entries()?;
        let before: u64 = entries.iter().map(|e| e.len).sum();
        let mut report = Eviction { before, after: before, ..Default::default() };
        if before <= limit {
            return Ok(report);
        }
        let target = limit / 10 * 9;
        entries.sort_by_key(|e| e.used);
        for entry in entries {
            if report.after <= target {
                break;
            }
            if let Some(sha) = &entry.sha {
                if self.pinned.lock().unwrap_or_else(|e| e.into_inner()).contains_key(sha) {
                    report.kept_pinned += 1;
                    continue;
                }
            }
            if fs::remove_file(&entry.path).is_ok() {
                report.after -= entry.len;
                report.removed += 1;
            }
        }
        Ok(report)
    }

    /// Removes temporary files a killed process left behind.
    pub fn clear_stale_tmp(&self) -> Result<()> {
        for entry in fs::read_dir(self.root.join("tmp"))? {
            let entry = entry?;
            let old = entry
                .metadata()
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.elapsed().ok())
                .is_some_and(|age| age > STALE_TMP);
            if old {
                let _ = fs::remove_file(entry.path());
            }
        }
        Ok(())
    }

    fn entries(&self) -> Result<Vec<Entry>> {
        let mut out = Vec::new();
        let mut add = |path: PathBuf, sha: Option<String>| {
            if let Ok(meta) = fs::metadata(&path) {
                if meta.is_file() {
                    let used = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
                    out.push(Entry { path, sha, len: meta.len(), used });
                }
            }
        };
        for shard in read_dir_or_empty(&self.root.join("objects"))? {
            for object in read_dir_or_empty(&shard)? {
                let sha = object.file_name().and_then(|n| n.to_str()).map(str::to_string);
                add(object, sha);
            }
        }
        for server in read_dir_or_empty(&self.root.join("trees"))? {
            // A flat trees/<number> is from before trees were filed by server; it is never read, only evicted.
            if server.is_file() {
                add(server, None);
                continue;
            }
            for tree in read_dir_or_empty(&server)? {
                add(tree, None);
            }
        }
        Ok(out)
    }
}

struct Entry {
    path: PathBuf,
    sha: Option<String>,
    len: u64,
    used: SystemTime,
}

fn read_dir_or_empty(dir: &Path) -> Result<Vec<PathBuf>> {
    match fs::read_dir(dir) {
        Ok(entries) => Ok(entries.filter_map(|e| e.ok().map(|e| e.path())).collect()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(e.into()),
    }
}

/// The recency eviction reads. Failing to touch only makes the entry look older.
fn touch(path: &Path) {
    if let Ok(file) = File::options().write(true).open(path) {
        let _ = file.set_modified(SystemTime::now());
    }
}

pub fn decode_verified(sha: &str, frame: &[u8]) -> Result<Vec<u8>> {
    decode_from(sha, &mut &*frame)
}

fn decode_from(sha: &str, frame: &mut dyn Read) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    zstd::stream::read::Decoder::new(frame)?
        .read_to_end(&mut bytes)
        .with_context(|| format!("the stored frame for {sha} does not decompress"))?;
    let actual = sha256_hex(&bytes);
    if actual != sha {
        bail!("the stored frame for {sha} decompresses to {actual}; refused");
    }
    Ok(bytes)
}

/// As `decode_verified`, counting the bytes instead of keeping them.
fn verified_len(sha: &str, frame: &mut dyn Read) -> Result<u64> {
    struct Hashing(Sha256, u64);
    impl std::io::Write for Hashing {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.update(buf);
            self.1 += buf.len() as u64;
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut sink = Hashing(Sha256::new(), 0);
    std::io::copy(&mut zstd::stream::read::Decoder::new(frame)?, &mut sink)
        .with_context(|| format!("the stored frame for {sha} does not decompress"))?;
    let actual: String = sink.0.finalize().iter().map(|b| format!("{b:02x}")).collect();
    if actual != sha {
        bail!("the stored frame for {sha} decompresses to {actual}; refused");
    }
    Ok(sink.1)
}

fn check_sha(sha: &str) -> Result<()> {
    if sha.len() != 64 || !sha.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        bail!("{sha:?} is not a sha256");
    }
    Ok(())
}
