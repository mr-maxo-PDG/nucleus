//! A log of what a view fetched and for whom: one line per hydration and per placeholder in
//! `<view>/.nuc/hydrations.jsonl`. Log-only: it never blocks or changes a read. Its use is the
//! deploy gate, which compares the hydrated paths with what a session's transcript read.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{sync_channel, SyncSender, TrySendError};

pub const FILE: &str = "hydrations.jsonl";
const DEFAULT_CAPACITY: usize = 4096;

/// Who asked: the process that opened the path, and its parent.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Asker {
    pub pid: u32,
    /// Basename of the opener's image; empty when the kernel gave none.
    pub image: String,
    pub ppid: u32,
    pub parent: String,
    /// The opener's ancestors, nearest first (`ppid` first), read while they ran: the shell between a
    /// session and the command it ran has usually exited before anyone else can ask. Older logs lack it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub chain: Vec<u32>,
    /// The command lines of the opener and its chain, by pid, on the first row this log writes for each
    /// running process: which shell a command ran in, Claude Code's tool shell or a hook's. Older logs lack it.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty", deserialize_with = "pid_keyed")]
    pub command_lines: BTreeMap<u32, String>,
}

/// Under `#[serde(flatten)]` a map's keys arrive as strings that serde will not parse as integers, so
/// every row with the field would fail to parse and `read` would skip it.
fn pid_keyed<'de, D: serde::Deserializer<'de>>(d: D) -> Result<BTreeMap<u32, String>, D::Error> {
    let by_text = BTreeMap::<String, String>::deserialize(d)?;
    by_text.into_iter().map(|(k, v)| k.parse().map(|k| (k, v)).map_err(serde::de::Error::custom)).collect()
}

/// How many ancestors a chain holds: a session's claude.exe sits a few levels above its commands.
pub const CHAIN_DEPTH: usize = 12;
/// The most bytes of one command line a row holds.
pub const LINE_CAP: usize = 4096;

/// Chains already read, and processes whose command line was written, by pid and start time, so a
/// burst of reads from one process walks once and a process's command line is read once.
#[derive(Default)]
pub struct Chains {
    known: std::sync::Mutex<Known>,
    walks: AtomicU64,
}

#[derive(Default)]
struct Known {
    chains: std::collections::HashMap<(u32, u64), Vec<u32>>,
    lined: std::collections::HashSet<(u32, u64)>,
}

impl Chains {
    fn get(&self, pid: u32, created: u64, ppid: u32) -> (Vec<u32>, BTreeMap<u32, String>) {
        let mut known = self.known.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(chain) = known.chains.get(&(pid, created)) {
            return (chain.clone(), BTreeMap::new());
        }
        if known.chains.len() >= 4096 || known.lined.len() >= 4096 {
            *known = Known::default();
        }
        self.walks.fetch_add(1, Ordering::Relaxed);
        let steps = walk(ppid, created);
        let mut lines = BTreeMap::new();
        for (p, started) in std::iter::once((pid, Some(created))).chain(steps.iter().copied()) {
            if let Some(started) = started {
                if known.lined.insert((p, started)) {
                    // Empty where it cannot be read: a reader drops what it knew of an exited process at this pid.
                    lines.insert(p, command_line(p).map(capped).unwrap_or_default());
                }
            }
        }
        let chain: Vec<u32> = steps.into_iter().map(|(p, _)| p).collect();
        known.chains.insert((pid, created), chain.clone());
        (chain, lines)
    }
}

/// `ppid` and the ancestors above it, up to `CHAIN_DEPTH`, each with its start time while it runs.
/// Windows keeps a parent's pid after the parent exits, so a pid started after its child has been
/// reused and ends the chain unlisted.
fn walk(ppid: u32, created: u64) -> Vec<(u32, Option<u64>)> {
    let (mut chain, mut next, mut child_created) = (Vec::new(), ppid, created);
    while next != 0 && chain.len() < CHAIN_DEPTH {
        match identity(next) {
            Some((started, _)) if started > child_created => break,
            Some((started, parent)) => {
                chain.push((next, Some(started)));
                (next, child_created) = (parent, started);
            }
            None => {
                chain.push((next, None));
                break;
            }
        }
    }
    chain
}

/// `text` within `LINE_CAP` bytes. The middle goes: a shell's wrapper is at the start and end of its line.
fn capped(text: String) -> String {
    if text.len() <= LINE_CAP {
        return text;
    }
    let (mut head, mut tail) = (LINE_CAP / 2 - 2, text.len() - (LINE_CAP / 2 - 2));
    while !text.is_char_boundary(head) {
        head -= 1;
    }
    while !text.is_char_boundary(tail) {
        tail += 1;
    }
    format!("{}\u{2026}{}", &text[..head], &text[tail..])
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum Record {
    Hydrate {
        ts: i64,
        path: String,
        offset: u64,
        bytes: u64,
        #[serde(flatten)]
        asker: Asker,
    },
    Placeholder {
        ts: i64,
        path: String,
        #[serde(flatten)]
        asker: Asker,
    },
    /// `count` records were lost before this line: the channel was full, or the file unwritable.
    Dropped { ts: i64, count: u64 },
    /// A log began writing: its first line. Losses still in memory belong to `instance`, and only
    /// the daemon running it can report them (`Live`).
    Start { ts: i64, instance: String },
}

impl Record {
    pub fn asker(&self) -> Option<&Asker> {
        match self {
            Record::Hydrate { asker, .. } | Record::Placeholder { asker, .. } => Some(asker),
            Record::Dropped { .. } | Record::Start { .. } => None,
        }
    }

    pub fn path(&self) -> Option<&str> {
        match self {
            Record::Hydrate { path, .. } | Record::Placeholder { path, .. } => Some(path),
            Record::Dropped { .. } | Record::Start { .. } => None,
        }
    }
}

/// What a running log has not put on disk: records queued for the writer, and losses whose
/// `dropped` line is not written yet. A kill loses both, so a checker trusts a log only while
/// the instance that started it reports zero.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Live {
    pub instance: String,
    pub unrecorded: u64,
}

pub fn now_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64)
}

/// The log of one view. Records go through a bounded channel to a writer thread; a full channel
/// drops the record and counts it, so the callback never waits on the disk.
pub struct Log {
    tx: SyncSender<Record>,
    dropped: std::sync::Arc<AtomicU64>,
    queued: std::sync::Arc<AtomicU64>,
    instance: String,
    chains: Chains,
}

impl Log {
    /// `None` when `NUC_HYDRATION_LOG=off`. `NUC_HYDRATION_LOG_CAPACITY` sizes the channel (tests).
    pub fn start(root: &Path) -> Option<Log> {
        if std::env::var_os("NUC_HYDRATION_LOG").is_some_and(|v| v.eq_ignore_ascii_case("off")) {
            return None;
        }
        static STARTS: AtomicU64 = AtomicU64::new(0);
        let instance = format!("{}-{}-{}", std::process::id(), now_ms(), STARTS.fetch_add(1, Ordering::SeqCst));
        let capacity = std::env::var("NUC_HYDRATION_LOG_CAPACITY").ok().and_then(|v| v.parse().ok()).unwrap_or(DEFAULT_CAPACITY);
        let (tx, rx) = sync_channel::<Record>(capacity.max(1));
        let dropped = std::sync::Arc::new(AtomicU64::new(0));
        let queued = std::sync::Arc::new(AtomicU64::new(0));
        let file = root.join(crate::view::index::MARKER_DIR).join(FILE);
        let (counter, pending, start) = (dropped.clone(), queued.clone(), Record::Start { ts: now_ms(), instance: instance.clone() });
        std::thread::Builder::new()
            .name("hydration-log".into())
            .spawn(move || {
                crate::failpoint::hold("hold-hydration-writer", "");
                let mut writer = Writer::new(file, counter);
                writer.start = Some(start);
                while let Ok(first) = rx.recv() {
                    let mut batch = vec![first];
                    batch.extend(rx.try_iter());
                    writer.write(&mut batch);
                    pending.fetch_sub(batch.len() as u64, Ordering::SeqCst);
                }
            })
            .ok()?;
        Some(Log { tx, dropped, queued, instance, chains: Chains::default() })
    }

    /// Never blocks: a full channel loses the record to the count.
    pub fn record(&self, record: Record) {
        self.queued.fetch_add(1, Ordering::SeqCst);
        if let Err(TrySendError::Full(_) | TrySendError::Disconnected(_)) = self.tx.try_send(record) {
            self.dropped.fetch_add(1, Ordering::SeqCst);
            self.queued.fetch_sub(1, Ordering::SeqCst);
        }
    }

    /// Counted before it is sent and uncounted after it is written or added to `dropped`, so it
    /// can read high for an instant, never low.
    pub fn live(&self) -> Live {
        let queued = self.queued.load(Ordering::SeqCst);
        Live { instance: self.instance.clone(), unrecorded: queued + self.dropped.load(Ordering::SeqCst) }
    }

    pub fn hydrate(&self, path: &str, offset: u64, bytes: u64, pid: u32, image: &str) {
        let asker = asker(pid, image, &self.chains);
        self.record(Record::Hydrate { ts: now_ms(), path: path.to_string(), offset, bytes, asker });
    }

    pub fn placeholder(&self, path: &str, pid: u32, image: &str) {
        let asker = asker(pid, image, &self.chains);
        self.record(Record::Placeholder { ts: now_ms(), path: path.to_string(), asker });
    }
}

/// The parent pid and chain are read here, on the caller's thread: a `cmd /c type` is gone before the
/// writer could look. The parent's name is not: the writer fills `parent`.
fn asker(pid: u32, image: &str, chains: &Chains) -> Asker {
    let (ppid, (chain, command_lines)) = match identity(pid) {
        Some((created, ppid)) => (ppid, chains.get(pid, created, ppid)),
        None => (parent_pid(pid).unwrap_or(0), Default::default()),
    };
    Asker { pid, image: image.to_string(), ppid, parent: String::new(), chain, command_lines }
}

struct Writer {
    path: PathBuf,
    file: Option<std::io::BufWriter<std::fs::File>>,
    dropped: std::sync::Arc<AtomicU64>,
    complained: bool,
    /// Kept until a write lands: a new view's marker folder is made after its log starts.
    start: Option<Record>,
}

impl Writer {
    fn new(path: PathBuf, dropped: std::sync::Arc<AtomicU64>) -> Writer {
        Writer { path, file: None, dropped, complained: false, start: None }
    }

    fn write(&mut self, batch: &mut [Record]) {
        crate::failpoint::hold("hold-hydration-write", "");
        for record in batch.iter_mut() {
            if let Record::Hydrate { asker, .. } | Record::Placeholder { asker, .. } = record {
                asker.parent = image_name(asker.ppid).unwrap_or_default();
            }
        }
        if let Err(e) = self.try_write(batch) {
            self.file = None;
            self.dropped.fetch_add(batch.len() as u64, Ordering::SeqCst);
            if !std::mem::replace(&mut self.complained, true) {
                eprintln!("hydration log {}: {e:#}", self.path.display());
            }
        }
    }

    /// The count leaves the counter only once its line and the batch are on disk, so a failed
    /// write keeps every earlier loss.
    fn try_write(&mut self, batch: &[Record]) -> Result<()> {
        if self.file.is_none() {
            let f = std::fs::OpenOptions::new().append(true).create(true).open(&self.path)?;
            self.file = Some(std::io::BufWriter::new(f));
        }
        let file = self.file.as_mut().unwrap();
        if let Some(start) = &self.start {
            serde_json::to_writer(&mut *file, start)?;
            file.write_all(b"\n")?;
        }
        let lost = self.dropped.load(Ordering::SeqCst);
        if lost > 0 {
            serde_json::to_writer(&mut *file, &Record::Dropped { ts: now_ms(), count: lost })?;
            file.write_all(b"\n")?;
        }
        for record in batch {
            serde_json::to_writer(&mut *file, record)?;
            file.write_all(b"\n")?;
        }
        file.flush()?;
        self.start = None;
        self.dropped.fetch_sub(lost, Ordering::SeqCst);
        Ok(())
    }
}

/// The last component of an NT or Win32 image path.
pub fn basename(image: &str) -> &str {
    image.rsplit(['\\', '/']).next().unwrap_or(image)
}

#[cfg(windows)]
struct Process(windows_sys::Win32::Foundation::HANDLE);

#[cfg(windows)]
impl Process {
    /// A limited-query handle: microseconds, where a Toolhelp snapshot of every process is ~40 ms.
    fn open(pid: u32) -> Option<Process> {
        use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};
        let h = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        (!h.is_null()).then_some(Process(h))
    }
}

#[cfg(windows)]
impl Drop for Process {
    fn drop(&mut self) {
        unsafe { windows_sys::Win32::Foundation::CloseHandle(self.0) };
    }
}

/// `pid`'s parent pid, asked of the process itself, not of a snapshot of all of them.
#[cfg(windows)]
pub fn parent_pid(pid: u32) -> Option<u32> {
    basic_parent(&Process::open(pid)?)
}

/// A live `pid`'s start time (100 ns ticks since 1601) and parent pid.
#[cfg(windows)]
pub fn identity(pid: u32) -> Option<(u64, u32)> {
    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::System::Threading::GetProcessTimes;
    let process = Process::open(pid)?;
    let zero = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
    let (mut created, mut exited, mut kernel, mut user) = (zero, zero, zero, zero);
    let ok = unsafe { GetProcessTimes(process.0, &mut created, &mut exited, &mut kernel, &mut user) };
    if ok == 0 {
        return None;
    }
    let started = (u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime);
    Some((started, basic_parent(&process)?))
}

#[cfg(windows)]
#[repr(C)]
struct BasicInformation {
    exit_status: i32,
    peb: *mut std::ffi::c_void,
    affinity: usize,
    priority: i32,
    pid: usize,
    parent_pid: usize,
}

#[cfg(windows)]
fn basic_parent(process: &Process) -> Option<u32> {
    basic(process).map(|info| info.parent_pid as u32)
}

#[cfg(windows)]
fn basic(process: &Process) -> Option<BasicInformation> {
    use windows_sys::Wdk::System::Threading::{NtQueryInformationProcess, ProcessBasicInformation};
    let mut info: BasicInformation = unsafe { std::mem::zeroed() };
    let mut len = 0u32;
    let status = unsafe {
        NtQueryInformationProcess(
            process.0,
            ProcessBasicInformation,
            (&mut info as *mut BasicInformation).cast(),
            std::mem::size_of::<BasicInformation>() as u32,
            &mut len,
        )
    };
    (status >= 0).then_some(info)
}

/// A live `pid`'s command line, from its PEB's process parameters; `None` where it cannot be read.
#[cfg(all(windows, target_pointer_width = "64"))]
pub fn command_line(pid: u32) -> Option<String> {
    use std::ffi::c_void;
    use windows_sys::Win32::System::Diagnostics::Debug::ReadProcessMemory;
    use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_VM_READ};
    #[repr(C)]
    struct UnicodeString {
        length: u16,
        maximum: u16,
        buffer: usize,
    }
    let h = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_VM_READ, 0, pid) };
    if h.is_null() {
        return None;
    }
    let process = Process(h);
    let read = |at: usize, out: *mut c_void, len: usize| {
        let mut got = 0usize;
        (unsafe { ReadProcessMemory(process.0, at as *const c_void, out, len, &mut got) } != 0 && got == len).then_some(())
    };
    let peb = basic(&process)?.peb as usize;
    // x64 offsets: PEB.ProcessParameters, then RTL_USER_PROCESS_PARAMETERS.CommandLine.
    let mut params = 0usize;
    read(peb + 0x20, (&mut params as *mut usize).cast(), 8)?;
    let mut text = UnicodeString { length: 0, maximum: 0, buffer: 0 };
    read(params + 0x70, (&mut text as *mut UnicodeString).cast(), std::mem::size_of::<UnicodeString>())?;
    let mut units = vec![0u16; usize::from(text.length) / 2];
    read(text.buffer, units.as_mut_ptr().cast(), units.len() * 2)?;
    Some(String::from_utf16_lossy(&units))
}

#[cfg(not(all(windows, target_pointer_width = "64")))]
pub fn command_line(_pid: u32) -> Option<String> {
    None
}

/// The image basename of a live `pid`; `None` once it has exited.
#[cfg(windows)]
pub fn image_name(pid: u32) -> Option<String> {
    use windows_sys::Win32::System::Threading::QueryFullProcessImageNameW;
    let process = Process::open(pid)?;
    let mut buf = [0u16; 1024];
    let mut len = buf.len() as u32;
    let ok = unsafe { QueryFullProcessImageNameW(process.0, 0, buf.as_mut_ptr(), &mut len) };
    (ok != 0).then(|| basename(&String::from_utf16_lossy(&buf[..len as usize])).to_string())
}

#[cfg(not(windows))]
pub fn parent_pid(_pid: u32) -> Option<u32> {
    None
}

#[cfg(not(windows))]
pub fn image_name(_pid: u32) -> Option<String> {
    None
}

#[cfg(not(windows))]
pub fn identity(_pid: u32) -> Option<(u64, u32)> {
    None
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Totals {
    pub hydrations: u64,
    pub bytes: u64,
    pub placeholders: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Summary {
    pub total: Totals,
    pub dropped: u64,
    pub by_image: BTreeMap<String, Totals>,
}

pub fn summarize(records: &[Record]) -> Summary {
    let mut s = Summary::default();
    for r in records {
        let image = r.asker().map(|a| if a.image.is_empty() { "?" } else { a.image.as_str() });
        let per = image.map(|i| s.by_image.entry(i.to_string()).or_default());
        match r {
            Record::Hydrate { bytes, .. } => {
                for t in [Some(&mut s.total), per].into_iter().flatten() {
                    t.hydrations += 1;
                    t.bytes += bytes;
                }
            }
            Record::Placeholder { .. } => {
                for t in [Some(&mut s.total), per].into_iter().flatten() {
                    t.placeholders += 1;
                }
            }
            Record::Dropped { count, .. } => s.dropped += count,
            Record::Start { .. } => {}
        }
    }
    s
}

/// Every record in the view's log, in order; a line that does not parse is skipped. Readable
/// while the daemon appends.
pub fn read(root: &Path) -> Result<Vec<Record>> {
    let path = root.join(crate::view::index::MARKER_DIR).join(FILE);
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    Ok(text.lines().filter_map(|l| serde_json::from_str(l).ok()).collect())
}

pub fn print(out: &mut impl Write, s: &Summary) -> std::io::Result<()> {
    writeln!(
        out,
        "hydrated {} ({} bytes), placeholders {}, dropped {}",
        s.total.hydrations, s.total.bytes, s.total.placeholders, s.dropped
    )?;
    for (image, t) in &s.by_image {
        writeln!(out, "{image}: hydrated {} ({} bytes), placeholders {}", t.hydrations, t.bytes, t.placeholders)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn asker(image: &str) -> Asker {
        Asker { pid: 1, image: image.into(), ppid: 0, parent: String::new(), chain: Vec::new(), ..Default::default() }
    }

    #[test]
    fn a_summary_totals_per_image_and_per_kind() {
        let records = vec![
            Record::Hydrate { ts: 0, path: "a".into(), offset: 0, bytes: 10, asker: asker("x.exe") },
            Record::Hydrate { ts: 0, path: "b".into(), offset: 0, bytes: 5, asker: asker("y.exe") },
            Record::Placeholder { ts: 0, path: "a".into(), asker: asker("x.exe") },
            Record::Placeholder { ts: 0, path: "c".into(), asker: asker("") },
            Record::Dropped { ts: 0, count: 3 },
        ];
        let s = summarize(&records);
        assert_eq!(s.total, Totals { hydrations: 2, bytes: 15, placeholders: 2 });
        assert_eq!(s.dropped, 3);
        assert_eq!(s.by_image["x.exe"], Totals { hydrations: 1, bytes: 10, placeholders: 1 });
        assert_eq!(s.by_image["y.exe"], Totals { hydrations: 1, bytes: 5, placeholders: 0 });
        assert_eq!(s.by_image["?"], Totals { hydrations: 0, bytes: 0, placeholders: 1 });
    }

    #[test]
    fn a_record_round_trips_with_kind_and_flattened_asker() {
        let r = Record::Hydrate { ts: 7, path: "d/e".into(), offset: 0, bytes: 3, asker: asker("cmd.exe") };
        let text = serde_json::to_string(&r).unwrap();
        assert!(text.contains("\"kind\":\"hydrate\"") && text.contains("\"image\":\"cmd.exe\""), "{text}");
        assert_eq!(serde_json::from_str::<Record>(&text).unwrap(), r);
        assert_eq!(basename(r"\Device\HarddiskVolume3\Windows\System32\cmd.exe"), "cmd.exe");
    }

    /// Not a check: the callback-side cost of 2000 records (a parent-pid query, then a try_send each).
    /// `cargo test -p nuc --lib -- --ignored callback_side --nocapture`
    #[test]
    #[ignore]
    fn callback_side_cost_of_2000_records() {
        let dir = std::env::temp_dir().join(format!("hydlog-{}", std::process::id()));
        std::fs::create_dir_all(dir.join(crate::view::index::MARKER_DIR)).unwrap();
        let log = Log::start(&dir).unwrap();
        let start = std::time::Instant::now();
        for i in 0..2000 {
            log.hydrate(&format!("d/f{i}.txt"), 0, 7, std::process::id(), "test.exe");
        }
        let took = start.elapsed();
        drop(log);
        for _ in 0..200 {
            if read(&dir).unwrap().len() == 2001 {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        println!("2000 records cost the callback thread {took:?} total, {:?} each", took / 2000);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A failed write adds its batch to the count without erasing what was counted before; the
    /// next good write puts the whole count on disk and only then clears it.
    #[test]
    fn a_failed_write_keeps_the_earlier_losses_and_the_next_write_reports_them_all() {
        let dir = std::env::temp_dir().join(format!("hydlog-writer-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("blocked")).unwrap();
        let dropped = std::sync::Arc::new(AtomicU64::new(5));
        let mut w = Writer::new(dir.join("blocked"), dropped.clone());
        w.start = Some(Record::Start { ts: 0, instance: "i".into() });
        let mut batch = vec![
            Record::Hydrate { ts: 0, path: "a".into(), offset: 0, bytes: 1, asker: asker("x.exe") },
            Record::Placeholder { ts: 0, path: "b".into(), asker: asker("x.exe") },
            Record::Dropped { ts: 0, count: 0 },
        ];
        w.write(&mut batch);
        assert_eq!(dropped.load(Ordering::SeqCst), 8, "5 counted before, 3 lost at the open");
        // An open file whose flush fails (a read-only handle): the loss is found after the count is taken.
        std::fs::write(dir.join("ro.jsonl"), b"").unwrap();
        w.file = Some(std::io::BufWriter::new(std::fs::File::open(dir.join("ro.jsonl")).unwrap()));
        let mut batch = vec![Record::Hydrate { ts: 0, path: "d".into(), offset: 0, bytes: 1, asker: asker("x.exe") }];
        w.write(&mut batch);
        assert_eq!(dropped.load(Ordering::SeqCst), 9, "8 counted before, 1 lost at the flush");
        w.path = dir.join("log.jsonl");
        let mut batch = vec![Record::Hydrate { ts: 1, path: "c".into(), offset: 0, bytes: 2, asker: asker("y.exe") }];
        w.write(&mut batch);
        assert_eq!(dropped.load(Ordering::SeqCst), 0);
        let mut batch = vec![Record::Hydrate { ts: 2, path: "e".into(), offset: 0, bytes: 2, asker: asker("y.exe") }];
        w.write(&mut batch);
        let text = std::fs::read_to_string(dir.join("log.jsonl")).unwrap();
        let records: Vec<Record> = text.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        assert_eq!(records[0], Record::Start { ts: 0, instance: "i".into() }, "the start line waits for the first write that lands");
        assert!(matches!(records[1], Record::Dropped { count: 9, .. }), "{records:?}");
        assert_eq!(records.len(), 4, "{records:?}");
        assert_eq!((records[2].path(), records[3].path()), (Some("c"), Some("e")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Every live pid, for the timing test: Toolhelp is fine here, it is what the callback must avoid.
    #[cfg(windows)]
    fn live_pids() -> Vec<u32> {
        use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
        use windows_sys::Win32::System::Diagnostics::ToolHelp::{
            CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
        };
        let mut pids = Vec::new();
        unsafe {
            let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
            assert_ne!(snap, INVALID_HANDLE_VALUE);
            let mut entry: PROCESSENTRY32W = std::mem::zeroed();
            entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
            let mut ok = Process32FirstW(snap, &mut entry);
            while ok != 0 {
                pids.push(entry.th32ProcessID);
                ok = Process32NextW(snap, &mut entry);
            }
            CloseHandle(snap);
        }
        pids
    }

    /// Each new pid used to pay a ~35 ms snapshot on the callback thread: 100 of them took 3.5 s.
    #[cfg(windows)]
    #[test]
    fn a_hundred_first_seen_pids_cost_the_callback_under_a_second() {
        // The newest 100: the first in a snapshot are system processes no user handle opens.
        let pids: Vec<u32> = live_pids().into_iter().filter(|&p| p != 0).rev().take(100).collect();
        assert!(pids.len() >= 50, "{} live pids", pids.len());
        let start = std::time::Instant::now();
        let chains = Chains::default();
        let askers: Vec<Asker> = pids.iter().map(|&p| super::asker(p, "x.exe", &chains)).collect();
        let took = start.elapsed();
        println!("{} first-seen pids cost the callback thread {took:?}, {:?} each", pids.len(), took / pids.len() as u32);
        let start = std::time::Instant::now();
        let read = pids.iter().filter_map(|&p| command_line(p)).count();
        println!("of which reading {read} command lines alone takes {:?}", start.elapsed());
        assert!(took < std::time::Duration::from_secs(1), "{} askers took {took:?}", pids.len());
        assert!(askers.iter().any(|a| a.ppid != 0), "no parent found for any of {} pids", pids.len());
    }

    #[cfg(windows)]
    #[test]
    fn this_process_has_a_parent_with_a_name() {
        let ppid = parent_pid(std::process::id()).unwrap();
        assert_ne!(ppid, 0);
        assert!(!image_name(ppid).unwrap().is_empty());
        assert_eq!(image_name(std::process::id()).unwrap(), std::env::current_exe().unwrap().file_name().unwrap().to_string_lossy());
    }

    #[cfg(windows)]
    #[test]
    fn a_chain_starts_at_the_parent_climbs_to_older_processes_and_is_walked_once_per_process() {
        let chains = Chains::default();
        let me = std::process::id();
        let first = super::asker(me, "x.exe", &chains);
        assert_eq!(first.chain.first(), Some(&first.ppid), "{first:?}");
        assert!(first.chain.len() >= 2 && first.chain.len() <= CHAIN_DEPTH, "{first:?}");
        let mut started = identity(me).unwrap().0;
        for &pid in &first.chain {
            if let Some((ancestor, _)) = identity(pid) {
                assert!(ancestor <= started, "{pid} started after its child: {first:?}");
                started = ancestor;
            }
        }
        for _ in 0..1000 {
            assert_eq!(super::asker(me, "x.exe", &chains).chain, first.chain);
        }
        assert_eq!(chains.walks.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn a_long_command_line_keeps_its_start_and_end_within_the_cap() {
        let long = format!("head{}tail\u{e9}", "x".repeat(10_000));
        let cut = capped(long);
        assert!(cut.len() <= LINE_CAP && cut.starts_with("headxx") && cut.ends_with("xxtail\u{e9}"), "{}", cut.len());
        assert_eq!(capped("short".into()), "short");
    }

    #[test]
    fn a_row_with_command_lines_reads_back() {
        let lines = BTreeMap::from([(7, "bash.exe -c \"x\"".to_string()), (12, "claude.exe".to_string())]);
        let row = Record::Hydrate { ts: 1, path: "a".into(), offset: 0, bytes: 2, asker: Asker { command_lines: lines, ..asker("x.exe") } };
        let text = serde_json::to_string(&row).unwrap();
        assert!(text.contains(r#""command_lines":{"7":"bash.exe -c \"x\"","12":"claude.exe"}"#), "{text}");
        assert_eq!(serde_json::from_str::<Record>(&text).unwrap(), row);
    }

    #[cfg(windows)]
    #[test]
    fn a_process_command_line_is_logged_on_its_first_row_only() {
        let chains = Chains::default();
        let me = std::process::id();
        let mine = command_line(me).expect("this process's command line");
        assert!(mine.contains("nuc"), "{mine}");
        let first = super::asker(me, "x.exe", &chains);
        assert_eq!(first.command_lines.get(&me), Some(&capped(mine)));
        assert_eq!(first.command_lines.get(&first.ppid), Some(&command_line(first.ppid).map(capped).unwrap_or_default()));
        assert!(first.command_lines.keys().all(|p| *p == me || first.chain.contains(p)), "{first:?}");
        assert!(super::asker(me, "x.exe", &chains).command_lines.is_empty(), "a known opener walks no more");
        let parent = super::asker(first.ppid, "y.exe", &chains);
        assert!(!parent.command_lines.contains_key(&first.ppid), "the parent's line was written with the child's row");
        assert!(parent.chain.starts_with(&first.chain[1..]), "{parent:?}");
        assert!(parent.chain.len() <= CHAIN_DEPTH);
        if first.chain.len() < CHAIN_DEPTH {
            assert_eq!(parent.chain.len(), first.chain.len() - 1, "{parent:?}");
        }
    }

    /// A protected process lets a limited handle read its start time but not its memory.
    #[cfg(windows)]
    #[test]
    fn a_command_line_that_cannot_be_read_is_logged_empty() {
        let pid = live_pids()
            .into_iter()
            .find(|&p| p != 0 && identity(p).is_some() && command_line(p).is_none())
            .expect("a live process whose start time reads and whose command line does not");
        let asker = super::asker(pid, "x.exe", &Chains::default());
        assert_eq!(asker.command_lines.get(&pid), Some(&String::new()), "{asker:?}");
    }

    #[test]
    fn a_record_without_a_chain_reads_and_writes_as_before() {
        let old = r#"{"kind":"hydrate","ts":1,"path":"a","offset":0,"bytes":2,"pid":3,"image":"x.exe","ppid":4,"parent":"y.exe"}"#;
        let r: Record = serde_json::from_str(old).unwrap();
        assert_eq!(r.asker().unwrap().chain, Vec::<u32>::new());
        assert_eq!(serde_json::to_string(&r).unwrap(), old);
        let mut a = asker("x.exe");
        a.chain = vec![4, 5];
        let text = serde_json::to_string(&Record::Placeholder { ts: 1, path: "a".into(), asker: a }).unwrap();
        assert!(text.ends_with(r#""parent":"","chain":[4,5]}"#), "{text}");
    }
}
