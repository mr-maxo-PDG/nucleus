//! Backups of the log to a bucket. Stored files go up first, under their fingerprint; a
//! snapshot of the log goes up last, so every snapshot in the bucket can be restored whole.
//! Nothing in the bucket is ever replaced: each snapshot gets a new name.

use crate::store::{Store, VerifyReport};
use anyhow::{anyhow, bail, Context, Result};
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Object names, relative to the bucket's prefix.
pub const FILES: &str = "files/";
pub const LOGS: &str = "logs/";
const SNAPSHOT_SUFFIX: &str = ".sqlite3.zst";
const WORKERS: usize = 8;

const REFERENCED: &str = "SELECT sha256 FROM change_files WHERE sha256 IS NOT NULL
     UNION SELECT union_merged_from FROM change_files WHERE union_merged_from IS NOT NULL";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Put {
    Created,
    Exists,
}

pub trait Bucket: Sync {
    /// Every object name that starts with `prefix`.
    fn list(&self, prefix: &str) -> Result<Vec<String>>;
    /// Creates `name` from the file at `src`. Never replaces an object that exists.
    fn put_new(&self, name: &str, src: &Path) -> Result<Put>;
    /// Writes the object `name` to `dest`.
    fn get(&self, name: &str, dest: &Path) -> Result<()>;
}

/// `gs://bucket/prefix` is Cloud Storage; anything else is a local folder.
pub fn open_bucket(url: &str) -> Result<Box<dyn Bucket>> {
    match url.strip_prefix("gs://") {
        Some(rest) => {
            let (bucket, prefix) = rest.split_once('/').unwrap_or((rest, ""));
            Ok(Box::new(GcsBucket::new(bucket, prefix)?))
        }
        None => Ok(Box::new(DirBucket::new(url))),
    }
}

/// A bucket in a local folder.
pub struct DirBucket {
    root: PathBuf,
}

impl DirBucket {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    fn walk(&self, dir: &Path, rel: &str, out: &mut Vec<String>) -> Result<()> {
        let entries = match fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e.into()),
        };
        for entry in entries {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if rel.is_empty() && name == ".tmp" {
                continue;
            }
            let child = format!("{rel}{name}");
            if entry.file_type()?.is_dir() {
                self.walk(&entry.path(), &format!("{child}/"), out)?;
            } else {
                out.push(child);
            }
        }
        Ok(())
    }
}

impl Bucket for DirBucket {
    fn list(&self, prefix: &str) -> Result<Vec<String>> {
        let mut out = Vec::new();
        self.walk(&self.root, "", &mut out)?;
        out.retain(|n| n.starts_with(prefix));
        out.sort();
        Ok(out)
    }

    fn put_new(&self, name: &str, src: &Path) -> Result<Put> {
        let dest = self.root.join(name);
        let tmp_dir = self.root.join(".tmp");
        fs::create_dir_all(&tmp_dir)?;
        fs::create_dir_all(dest.parent().ok_or_else(|| anyhow!("no parent for {name}"))?)?;
        let tmp = tmp_dir.join(unique());
        fs::copy(src, &tmp)?;
        // Opened for writing: Windows refuses to flush a read-only handle (os error 5).
        OpenOptions::new().write(true).open(&tmp)?.sync_all()?;
        // A hard link fails if the name exists, so a complete object appears or nothing changes.
        let result = match fs::hard_link(&tmp, &dest) {
            Ok(()) => Ok(Put::Created),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(Put::Exists),
            Err(e) => Err(e.into()),
        };
        let _ = fs::remove_file(&tmp);
        result
    }

    fn get(&self, name: &str, dest: &Path) -> Result<()> {
        match fs::copy(self.root.join(name), dest) {
            Ok(_) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => bail!("no object {name} in the bucket"),
            Err(e) => Err(e.into()),
        }
    }
}

const STORAGE: &str = "https://storage.googleapis.com";
const METADATA_TOKEN: &str = "http://metadata.google.internal/computeMetadata/v1/instance/service-accounts/default/token";

/// Cloud Storage through its JSON API, by `curl`. The token comes from `NUCLEUS_GCS_TOKEN`
/// if set (for example `gcloud auth print-access-token`), else from the VM's service account.
pub struct GcsBucket {
    bucket: String,
    prefix: String,
    storage: String,
    token_url: String,
    token: Mutex<Option<(String, Instant)>>,
}

impl GcsBucket {
    pub fn new(bucket: &str, prefix: &str) -> Result<Self> {
        Self::with_endpoints(bucket, prefix, STORAGE, METADATA_TOKEN)
    }

    pub fn with_endpoints(bucket: &str, prefix: &str, storage: &str, token_url: &str) -> Result<Self> {
        if bucket.is_empty() {
            bail!("no bucket name");
        }
        let prefix = prefix.trim_matches('/');
        Ok(Self {
            bucket: bucket.into(),
            prefix: if prefix.is_empty() { String::new() } else { format!("{prefix}/") },
            storage: storage.trim_end_matches('/').into(),
            token_url: token_url.into(),
            token: Mutex::new(None),
        })
    }

    fn token(&self) -> Result<String> {
        if let Ok(token) = std::env::var("NUCLEUS_GCS_TOKEN") {
            return Ok(token);
        }
        let mut cached = self.token.lock().unwrap_or_else(|p| p.into_inner());
        if let Some((token, until)) = cached.as_ref() {
            if Instant::now() < *until {
                return Ok(token.clone());
            }
        }
        #[derive(Deserialize)]
        struct Token {
            access_token: String,
            expires_in: u64,
        }
        let (code, body) = curl(&["-H", "Metadata-Flavor: Google", &self.token_url], None, None)?;
        if code != 200 {
            bail!("token request answered {code}: {}", snippet(&body));
        }
        let token: Token = serde_json::from_slice(&body).context("reading the token")?;
        // Renew five minutes early, so a long upload never starts on a token about to lapse.
        let life = Duration::from_secs(token.expires_in.saturating_sub(300).max(30));
        *cached = Some((token.access_token.clone(), Instant::now() + life));
        Ok(token.access_token)
    }

    fn object_url(&self, name: &str) -> String {
        format!("{}/storage/v1/b/{}/o/{}", self.storage, self.bucket, encode(&format!("{}{name}", self.prefix)))
    }
}

impl Bucket for GcsBucket {
    fn list(&self, prefix: &str) -> Result<Vec<String>> {
        #[derive(Deserialize)]
        struct Item {
            name: String,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Page {
            #[serde(default)]
            items: Vec<Item>,
            next_page_token: Option<String>,
        }
        let full = format!("{}{prefix}", self.prefix);
        let mut out = Vec::new();
        let mut page_token: Option<String> = None;
        loop {
            let mut url = format!(
                "{}/storage/v1/b/{}/o?prefix={}&fields={}",
                self.storage,
                self.bucket,
                encode(&full),
                encode("items(name),nextPageToken")
            );
            if let Some(t) = &page_token {
                url.push_str(&format!("&pageToken={}", encode(t)));
            }
            let (code, body) = curl(&[&url], Some(&self.token()?), None)?;
            if code != 200 {
                bail!("listing {full} answered {code}: {}", snippet(&body));
            }
            let page: Page = serde_json::from_slice(&body).context("reading a listing")?;
            for item in page.items {
                if let Some(name) = item.name.strip_prefix(&self.prefix) {
                    out.push(name.to_string());
                }
            }
            match page.next_page_token {
                Some(t) => page_token = Some(t),
                None => break,
            }
        }
        out.sort();
        Ok(out)
    }

    fn put_new(&self, name: &str, src: &Path) -> Result<Put> {
        // ifGenerationMatch=0 makes the write conditional on the name not existing.
        let url = format!(
            "{}/upload/storage/v1/b/{}/o?uploadType=media&ifGenerationMatch=0&name={}",
            self.storage,
            self.bucket,
            encode(&format!("{}{name}", self.prefix))
        );
        let src = src.to_str().ok_or_else(|| anyhow!("not a UTF-8 path: {}", src.display()))?;
        let args = ["-X", "POST", "-H", "Content-Type: application/octet-stream", "-T", src, &url];
        let (code, body) = curl(&args, Some(&self.token()?), None)?;
        match code {
            200 => Ok(Put::Created),
            412 => Ok(Put::Exists),
            _ => bail!("uploading {name} answered {code}: {}", snippet(&body)),
        }
    }

    fn get(&self, name: &str, dest: &Path) -> Result<()> {
        let tmp = dest.with_extension("part");
        let url = format!("{}?alt=media", self.object_url(name));
        let (code, _) = curl(&[&url], Some(&self.token()?), Some(&tmp))?;
        if code != 200 {
            let body = fs::read(&tmp).unwrap_or_default();
            let _ = fs::remove_file(&tmp);
            if code == 404 {
                bail!("no object {name} in the bucket");
            }
            bail!("downloading {name} answered {code}: {}", snippet(&body));
        }
        OpenOptions::new().write(true).open(&tmp)?.sync_all()?;
        fs::rename(&tmp, dest)?;
        Ok(())
    }
}

/// Runs curl and returns (status, body). The token travels on stdin, not in the arguments,
/// so other users on the machine cannot read it from the process list.
fn curl(args: &[&str], token: Option<&str>, body_to: Option<&Path>) -> Result<(u16, Vec<u8>)> {
    let mut cmd = Command::new("curl");
    cmd.args(["-sS", "--retry", "4", "--connect-timeout", "20", "--max-time", "1800", "--config", "-"]);
    match body_to {
        Some(path) => {
            cmd.arg("-o").arg(path).args(["-w", "%{http_code}"]);
        }
        None => {
            cmd.args(["-w", "\n%{http_code}"]);
        }
    }
    cmd.args(args).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = cmd.spawn().context("starting curl")?;
    {
        let mut stdin = child.stdin.take().ok_or_else(|| anyhow!("no stdin"))?;
        if let Some(token) = token {
            writeln!(stdin, "header = \"Authorization: Bearer {token}\"")?;
        }
    }
    let out = child.wait_with_output()?;
    if !out.status.success() {
        bail!("curl failed: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    let stdout = out.stdout;
    let split = stdout.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1);
    let code: u16 = std::str::from_utf8(&stdout[split..])?.trim().parse().context("reading curl's status")?;
    let body = stdout[..split.saturating_sub(1)].to_vec();
    Ok((code, body))
}

fn snippet(body: &[u8]) -> String {
    String::from_utf8_lossy(&body[..body.len().min(400)]).into_owned()
}

fn encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// What a snapshot covers: the last line and the number of release marks. Both only grow.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub struct Mark {
    pub latest: i64,
    pub releases: i64,
}

#[derive(Serialize, Deserialize, Debug)]
struct Last {
    to: String,
    mark: Mark,
    object: String,
}

#[derive(Serialize, Debug, PartialEq)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum Outcome {
    /// Nothing landed since the last backup; the bucket was not touched.
    Idle { latest: i64 },
    BackedUp { object: String, latest: i64, releases: i64, files: usize, sent: usize, seconds: f64 },
}

/// One backup of the log in `data` to `bucket`. `to` names the bucket in `state`,
/// which remembers what is already there between runs.
pub fn backup(data: &Path, bucket: &dyn Bucket, to: &str, state: &Path) -> Result<Outcome> {
    let started = Instant::now();
    fs::create_dir_all(state.join("tmp"))?;
    let lock = File::create(state.join("lock"))?;
    if lock.try_lock().is_err() {
        bail!("another backup is using {}", state.display());
    }
    for entry in fs::read_dir(state.join("tmp"))? {
        fs::remove_file(entry?.path())?;
    }

    let live = open_log(&data.join("log.sqlite3"))?;
    let last_path = state.join("last.json");
    let last: Option<Last> = match fs::read(&last_path) {
        Ok(bytes) => Some(serde_json::from_slice(&bytes).context("reading last.json")?),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e.into()),
    };
    let now = mark_of(&live)?;
    if let Some(last) = &last {
        if last.to == to && last.mark == now {
            return Ok(Outcome::Idle { latest: now.latest });
        }
    }

    let snapshot = state.join("tmp").join("snapshot.sqlite3");
    let snapshot_str = snapshot.to_str().ok_or_else(|| anyhow!("not a UTF-8 path: {}", snapshot.display()))?;
    live.execute("VACUUM INTO ?1", [snapshot_str]).context("snapshotting the log")?;
    drop(live);
    let (mark, shas) = {
        let snap = open_log(&snapshot)?;
        (mark_of(&snap)?, referenced(&snap)?)
    };

    let uploaded = Uploaded::load(state, to, bucket)?;
    let todo: Vec<&String> = shas.iter().filter(|s| !uploaded.has(s)).collect();
    let sent = AtomicUsize::new(0);
    parallel(&todo, |sha| {
        let path = data.join("files").join(&sha[..2]).join(sha.as_str());
        let actual = hash_stored(&path).with_context(|| format!("reading the stored copy of {sha}"))?;
        if actual != **sha {
            bail!("the stored copy of {sha} hashes to {actual}; a damaged copy is not backed up");
        }
        if bucket.put_new(&format!("{FILES}{sha}"), &path)? == Put::Created {
            sent.fetch_add(1, Ordering::Relaxed);
        }
        uploaded.add(sha)
    })?;

    let packed = state.join("tmp").join("snapshot.sqlite3.zst");
    {
        let mut encoder = zstd::stream::write::Encoder::new(File::create(&packed)?, zstd::DEFAULT_COMPRESSION_LEVEL)?;
        encoder.include_checksum(true)?;
        std::io::copy(&mut File::open(&snapshot)?, &mut encoder)?;
        encoder.finish()?.sync_all()?;
    }
    let object = format!("{LOGS}{}-{}{SNAPSHOT_SUFFIX}", stamp(now_ms()), mark.latest);
    if bucket.put_new(&object, &packed)? == Put::Exists {
        bail!("{object} is already in the bucket; it is not replaced");
    }

    let next = Last { to: to.into(), mark, object: object.clone() };
    let tmp = state.join("tmp").join("last.json");
    {
        let mut f = File::create(&tmp)?;
        f.write_all(&serde_json::to_vec_pretty(&next)?)?;
        f.sync_all()?;
    }
    fs::rename(&tmp, &last_path)?;
    let _ = fs::remove_file(&snapshot);
    let _ = fs::remove_file(&packed);
    Ok(Outcome::BackedUp {
        object,
        latest: mark.latest,
        releases: mark.releases,
        files: shas.len(),
        sent: sent.into_inner(),
        seconds: started.elapsed().as_secs_f64(),
    })
}

#[derive(Serialize, Debug)]
pub struct Restored {
    pub object: String,
    pub latest: i64,
    pub releases: i64,
    pub files: usize,
    pub seconds: f64,
    pub verify: VerifyReport,
}

/// Restores a snapshot (the newest if `object` is `None`) and every file it references
/// into the empty folder `into`, then verifies it, rehashing every file.
pub fn restore(bucket: &dyn Bucket, into: &Path, object: Option<&str>) -> Result<Restored> {
    let started = Instant::now();
    if into.exists() && fs::read_dir(into)?.next().is_some() {
        bail!("{} is not empty; restore only into a new folder", into.display());
    }
    let object = match object {
        Some(name) => name.to_string(),
        None => bucket
            .list(LOGS)?
            .into_iter()
            .filter(|n| n.ends_with(SNAPSHOT_SUFFIX))
            .max()
            .ok_or_else(|| anyhow!("the bucket holds no snapshot"))?,
    };
    fs::create_dir_all(into.join("files"))?;
    fs::create_dir_all(into.join("tmp"))?;
    let packed = into.join("tmp").join("snapshot.sqlite3.zst");
    bucket.get(&object, &packed)?;
    {
        let mut out = File::create(into.join("log.sqlite3"))?;
        zstd::stream::copy_decode(File::open(&packed)?, &mut out).context("unpacking the snapshot")?;
        out.sync_all()?;
    }
    fs::remove_file(&packed)?;

    let (mark, shas) = {
        let snap = open_log(&into.join("log.sqlite3"))?;
        (mark_of(&snap)?, referenced(&snap)?)
    };
    let refs: Vec<&String> = shas.iter().collect();
    parallel(&refs, |sha| {
        let dir = into.join("files").join(&sha[..2]);
        fs::create_dir_all(&dir)?;
        bucket.get(&format!("{FILES}{sha}"), &dir.join(sha.as_str()))
    })?;

    let verify = Store::open_existing(into)?.verify(true)?;
    Ok(Restored {
        object,
        latest: mark.latest,
        releases: mark.releases,
        files: shas.len(),
        seconds: started.elapsed().as_secs_f64(),
        verify,
    })
}

// Read-write without create: a read-only open of a WAL log fails when its -shm is absent.
fn open_log(path: &Path) -> Result<Connection> {
    if !path.is_file() {
        bail!("no log at {}", path.display());
    }
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
    conn.busy_timeout(Duration::from_secs(30))?;
    Ok(conn)
}

fn mark_of(conn: &Connection) -> Result<Mark> {
    Ok(conn.query_row(
        "SELECT (SELECT COALESCE(MAX(number), 0) FROM changes), (SELECT COUNT(*) FROM releases)",
        [],
        |r| Ok(Mark { latest: r.get(0)?, releases: r.get(1)? }),
    )?)
}

fn referenced(conn: &Connection) -> Result<Vec<String>> {
    let mut stmt = conn.prepare(REFERENCED)?;
    let shas: Vec<String> = stmt.query_map([], |r| r.get(0))?.collect::<Result<_, _>>()?;
    for sha in &shas {
        if !is_sha(sha) {
            bail!("the log references {sha:?}, which is not a sha256");
        }
    }
    Ok(shas)
}

fn is_sha(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Fingerprints already in the bucket, kept between runs so a backup lists the bucket only
/// when this file is missing. A line is added only after the bucket confirmed the object.
struct Uploaded {
    known: HashSet<String>,
    file: Mutex<File>,
}

impl Uploaded {
    fn load(state: &Path, to: &str, bucket: &dyn Bucket) -> Result<Self> {
        let key: String = Sha256::digest(to.as_bytes()).iter().take(8).map(|b| format!("{b:02x}")).collect();
        let path = state.join(format!("uploaded-{key}"));
        let known: HashSet<String> = match fs::read_to_string(&path) {
            Ok(text) => text.lines().filter(|l| is_sha(l)).map(String::from).collect(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let known: HashSet<String> = bucket
                    .list(FILES)?
                    .into_iter()
                    .filter_map(|n| n.strip_prefix(FILES).map(String::from))
                    .filter(|n| is_sha(n))
                    .collect();
                let tmp = state.join("tmp").join("uploaded");
                let mut f = File::create(&tmp)?;
                for sha in &known {
                    writeln!(f, "{sha}")?;
                }
                f.sync_all()?;
                fs::rename(&tmp, &path)?;
                known
            }
            Err(e) => return Err(e.into()),
        };
        let file = OpenOptions::new().append(true).open(&path)?;
        Ok(Self { known, file: Mutex::new(file) })
    }

    fn has(&self, sha: &str) -> bool {
        self.known.contains(sha)
    }

    fn add(&self, sha: &str) -> Result<()> {
        let mut f = self.file.lock().unwrap_or_else(|p| p.into_inner());
        writeln!(f, "{sha}")?;
        Ok(())
    }
}

/// Runs `job` over `items` on a few threads and returns the first error.
fn parallel<T: Sync>(items: &[T], job: impl Fn(&T) -> Result<()> + Sync) -> Result<()> {
    let next = AtomicUsize::new(0);
    let failed = AtomicBool::new(false);
    let first_error: Mutex<Option<anyhow::Error>> = Mutex::new(None);
    std::thread::scope(|s| {
        for _ in 0..WORKERS.min(items.len()) {
            s.spawn(|| {
                while !failed.load(Ordering::Relaxed) {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let Some(item) = items.get(i) else { break };
                    if let Err(e) = job(item) {
                        failed.store(true, Ordering::Relaxed);
                        first_error.lock().unwrap_or_else(|p| p.into_inner()).get_or_insert(e);
                    }
                }
            });
        }
    });
    match first_error.into_inner().unwrap_or_else(|p| p.into_inner()) {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

fn hash_stored(path: &Path) -> Result<String> {
    let mut reader = zstd::stream::read::Decoder::new(File::open(path)?)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 1 << 16];
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            return Ok(hasher.finalize().iter().map(|b| format!("{b:02x}")).collect());
        }
        hasher.update(&buf[..n]);
    }
}

fn now_ms() -> u128 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis())
}

fn unique() -> String {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    format!("{}-{}-{}", std::process::id(), now_ms(), NEXT.fetch_add(1, Ordering::Relaxed))
}

/// UTC time as `YYYYMMDDTHHMMSS.mmmZ`, so snapshot names sort by when they were taken.
pub fn stamp(ms: u128) -> String {
    let secs = (ms / 1000) as i64;
    let millis = ms % 1000;
    let (days, sod) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    // Days to civil date: Howard Hinnant's algorithm.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}{m:02}{d:02}T{:02}{:02}{:02}.{millis:03}Z", sod / 3600, sod % 3600 / 60, sod % 60)
}
