//! `nuc cat-file --batch` and `--batch-check`: git cat-file's batch output over Nucleus. A name
//! resolves in the tree at a line and its bytes come from the machine's object cache, so a
//! view's folder is never opened and nothing in it is fetched.

use crate::cache::Cache;
use crate::daemon::DaemonClient;
use crate::view::{find_marker, view_prefix};
use anyhow::{anyhow, bail, Context, Result};
use nucleus_server::client::Client;
use nucleus_server::store::Refusal;
use std::collections::HashMap;
use std::io::{BufRead, Write};
use std::path::Path;
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::{Arc, Condvar, Mutex};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Batch {
    /// `--batch`: header, bytes, newline.
    Contents,
    /// `--batch-check`: header only.
    Check,
}

#[derive(Clone, Copy, Debug)]
pub struct Options {
    pub batch: Batch,
    /// git's `--buffer`: flush only at the end, not after each object.
    pub buffer: bool,
}

pub struct Source {
    pub cache: Arc<Cache>,
    pub client: Client,
    /// What `HEAD` names: a view's base, or the server's latest when `None`.
    pub head: Option<i64>,
    /// The folder the command runs in, from the root of the tree; `./` paths start here.
    pub prefix: String,
}

impl Source {
    /// Inside a view, its server and base; elsewhere, `server()` and its latest line.
    pub fn here(home: &Path, server: impl FnOnce() -> Result<String>, cwd: &Path) -> Result<Source> {
        let cache = Cache::open(home)?;
        let Ok((root, id)) = find_marker(cwd) else {
            return Ok(Source { cache, client: Client::new(&server()?), head: None, prefix: String::new() });
        };
        let daemon = DaemonClient::ensure(home)?;
        let view = daemon.list()?.into_iter().find(|v| v.id == id).ok_or_else(|| anyhow!("view {id} is not registered"))?;
        let prefix = view_prefix(&root, cwd, ".")?;
        Ok(Source { cache, client: Client::new(&view.server), head: Some(view.base), prefix })
    }
}

/// Names read ahead of the answer being written, at each of the two stages.
const WINDOW: usize = 256;
/// Bytes of those objects, fetched or being fetched, before the loader waits for the writer.
const BUDGET: u64 = 64 << 20;

type Tree = HashMap<String, (String, u64)>;
type Fetched = Result<Result<Vec<u8>, String>>;
type Job = Box<dyn FnOnce(&Source) + Send>;

enum Slot {
    Missing(Vec<u8>),
    Known { sha: String, size: u64 },
    /// `size` bytes of the budget are held for it until it is written.
    Fetching { sha: String, size: u64, done: Receiver<Fetched> },
    Fatal(anyhow::Error),
}

/// A name resolved, before any of the budget is held for it.
enum Resolved {
    Ready(Slot),
    Sized { sha: String, size: u64 },
    /// A bare sha, whose size only the blob knows: a worker measures it first.
    Probed { name: Vec<u8>, sha: String, len: Receiver<Result<Result<u64, String>>> },
}

/// Bounds the bytes held for answers not yet written. One object larger than the whole budget
/// still goes through, alone.
#[derive(Default)]
struct Budget {
    used: Mutex<u64>,
    freed: Condvar,
}

impl Budget {
    fn take(&self, n: u64) {
        let mut used = self.used.lock().unwrap_or_else(|e| e.into_inner());
        while *used > 0 && *used + n > BUDGET {
            used = self.freed.wait(used).unwrap_or_else(|e| e.into_inner());
        }
        *used += n;
    }

    fn give(&self, n: u64) {
        *self.used.lock().unwrap_or_else(|e| e.into_inner()) -= n;
        self.freed.notify_all();
    }
}

/// Reads names from `input` until it ends and writes git's batch output for each, in order.
/// Misses are fetched by a pool of threads while earlier answers are written.
pub fn cat_file<R: BufRead + Send + 'static>(source: Arc<Source>, options: Options, input: R, out: &mut impl Write) -> Result<()> {
    let (jobs, queue) = mpsc::channel::<Job>();
    let queue = Arc::new(Mutex::new(queue));
    for _ in 0..workers() {
        let (source, queue) = (source.clone(), queue.clone());
        std::thread::spawn(move || loop {
            let job = queue.lock().unwrap_or_else(|e| e.into_inner()).recv();
            let Ok(job) = job else { return };
            job(&source);
        });
    }
    let (resolved, to_load) = mpsc::sync_channel::<Resolved>(WINDOW);
    let (slots, answers) = mpsc::sync_channel::<Slot>(WINDOW);
    let budget = Arc::new(Budget::default());
    let reader = Resolver { source: source.clone(), head: None, trees: HashMap::new() };
    let probes = jobs.clone();
    // Detached: a reader blocked on an open stdin must not hold up an error's exit.
    std::thread::spawn(move || reader.run(input, options, probes, resolved));
    let held = budget.clone();
    std::thread::spawn(move || load(to_load, options, jobs, slots, &held));
    for slot in answers {
        let size = match &slot {
            Slot::Fetching { size, .. } => *size,
            _ => 0,
        };
        write(out, slot, options)?;
        budget.give(size);
        if !options.buffer {
            out.flush()?;
        }
    }
    out.flush()?;
    Ok(())
}

/// In input order, so the writer's next object never waits behind budget held for later ones.
fn load(resolved: Receiver<Resolved>, options: Options, jobs: mpsc::Sender<Job>, slots: SyncSender<Slot>, budget: &Budget) {
    for item in resolved {
        let slot = match item {
            Resolved::Ready(slot) => slot,
            Resolved::Sized { sha, size } => fetch(&jobs, budget, sha, size),
            Resolved::Probed { name, sha, len } => match len.recv() {
                Err(_) => Slot::Fatal(anyhow!("reading {sha}: the worker stopped")),
                Ok(Err(e)) => Slot::Fatal(e),
                Ok(Ok(Err(_))) => Slot::Missing(name),
                Ok(Ok(Ok(size))) if options.batch == Batch::Check => Slot::Known { sha, size },
                Ok(Ok(Ok(size))) => fetch(&jobs, budget, sha, size),
            },
        };
        let fatal = matches!(slot, Slot::Fatal(_));
        if slots.send(slot).is_err() || fatal {
            return;
        }
    }
}

fn fetch(jobs: &mpsc::Sender<Job>, budget: &Budget, sha: String, size: u64) -> Slot {
    budget.take(size);
    let (done, wait) = mpsc::sync_channel(1);
    let wanted = sha.clone();
    let job: Job = Box::new(move |source| {
        let _ = done.send(source.cache.get(&wanted, &source.client).with_context(|| format!("reading {wanted}")));
    });
    if jobs.send(job).is_err() {
        return Slot::Fatal(anyhow!("reading {sha}: the workers stopped"));
    }
    Slot::Fetching { sha, size, done: wait }
}

fn write(out: &mut impl Write, slot: Slot, options: Options) -> Result<()> {
    match slot {
        Slot::Missing(name) => missing(out, &name)?,
        Slot::Known { sha, size } => writeln!(out, "{sha} blob {size}")?,
        Slot::Fetching { sha, done, .. } => {
            let bytes = match done.recv().map_err(|_| anyhow!("reading {sha}: the worker stopped"))?? {
                Ok(bytes) => bytes,
                Err(detail) => bail!("the server has no file {sha}, which a tree or an earlier read named: {detail}"),
            };
            writeln!(out, "{sha} blob {}", bytes.len())?;
            if options.batch == Batch::Contents {
                out.write_all(&bytes)?;
                out.write_all(b"\n")?;
            }
        }
        Slot::Fatal(e) => return Err(e),
    }
    Ok(())
}

/// git's text for a name that resolves to no object.
fn missing(out: &mut impl Write, name: &[u8]) -> std::io::Result<()> {
    out.write_all(name)?;
    out.write_all(b" missing\n")
}

fn workers() -> usize {
    std::thread::available_parallelism().map_or(4, |n| n.get()).clamp(4, 16)
}

enum Target {
    Missing,
    Blob { sha: String, size: Option<u64> },
}

struct Resolver {
    source: Arc<Source>,
    head: Option<i64>,
    /// `None` for a line the server does not have.
    trees: HashMap<i64, Option<Arc<Tree>>>,
}

impl Resolver {
    fn run(mut self, mut input: impl BufRead, options: Options, jobs: mpsc::Sender<Job>, resolved: SyncSender<Resolved>) {
        let mut line = Vec::new();
        loop {
            line.clear();
            match input.read_until(b'\n', &mut line) {
                Ok(0) => return,
                Ok(_) => {}
                Err(e) => {
                    let _ = resolved.send(Resolved::Ready(Slot::Fatal(anyhow!(e).context("reading names from stdin"))));
                    return;
                }
            }
            // As git's strbuf_getline: the newline goes, and a CR before it.
            if line.last() == Some(&b'\n') {
                line.pop();
                if line.last() == Some(&b'\r') {
                    line.pop();
                }
            }
            // git takes the name as a C string, so a NUL ends it.
            if let Some(nul) = line.iter().position(|&b| b == 0) {
                line.truncate(nul);
            }
            let item = match self.resolve(&line) {
                Err(e) => Resolved::Ready(Slot::Fatal(e)),
                Ok(Target::Missing) => Resolved::Ready(Slot::Missing(line.clone())),
                Ok(Target::Blob { sha, size: Some(size) }) if options.batch == Batch::Check => Resolved::Ready(Slot::Known { sha, size }),
                Ok(Target::Blob { sha, size: Some(size) }) => Resolved::Sized { sha, size },
                Ok(Target::Blob { sha, size: None }) => {
                    let (done, len) = mpsc::sync_channel(1);
                    let wanted = sha.clone();
                    let job: Job = Box::new(move |source| {
                        let _ = done.send(source.cache.len(&wanted, &source.client).with_context(|| format!("reading {wanted}")));
                    });
                    if jobs.send(job).is_err() {
                        return;
                    }
                    Resolved::Probed { name: line.clone(), sha, len }
                }
            };
            let fatal = matches!(item, Resolved::Ready(Slot::Fatal(_)));
            if resolved.send(item).is_err() || fatal {
                return;
            }
        }
    }

    fn resolve(&mut self, name: &[u8]) -> Result<Target> {
        let Ok(name) = std::str::from_utf8(name) else { return Ok(Target::Missing) };
        if name.len() == 64 && name.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Ok(Target::Blob { sha: name.to_ascii_lowercase(), size: None });
        }
        let Some((rev, path)) = name.split_once(':') else { return Ok(Target::Missing) };
        let number = match rev {
            "HEAD" => self.head()?,
            n if !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()) => match n.parse() {
                Ok(n) => n,
                Err(_) => return Ok(Target::Missing),
            },
            _ => return Ok(Target::Missing),
        };
        let path = self.path(path)?;
        let Some(tree) = self.tree(number)? else { return Ok(Target::Missing) };
        Ok(match tree.get(&path) {
            Some((sha, size)) => Target::Blob { sha: sha.clone(), size: Some(*size) },
            None => Target::Missing,
        })
    }

    fn head(&mut self) -> Result<i64> {
        if let Some(head) = self.head.or(self.source.head) {
            return Ok(head);
        }
        let latest = self.source.client.latest().context("asking the server for its latest line")?;
        self.head = Some(latest);
        Ok(latest)
    }

    fn tree(&mut self, number: i64) -> Result<Option<Arc<Tree>>> {
        if let Some(tree) = self.trees.get(&number) {
            return Ok(tree.clone());
        }
        let tree = match self.source.cache.tree(number, &self.source.client).with_context(|| format!("reading the tree at {number}"))? {
            Ok(entries) => Some(Arc::new(entries.into_iter().map(|e| (e.path, (e.sha256, e.size))).collect())),
            Err(Refusal::NotFound { .. }) => None,
            Err(refusal) => bail!("the tree at {number}: {}", crate::api::describe(&refusal)),
        };
        self.trees.insert(number, tree.clone());
        Ok(tree)
    }

    /// git's `<rev>:<path>`: from the root, except that `./` and `../` start at the folder the
    /// command runs in and are normalized, as git's prefix_path does.
    fn path(&self, path: &str) -> Result<String> {
        let relative = path == "." || path == ".." || path.starts_with("./") || path.starts_with("../");
        if !relative {
            return Ok(path.to_string());
        }
        let mut parts: Vec<&str> = self.source.prefix.split('/').filter(|s| !s.is_empty()).collect();
        for part in path.split('/') {
            match part {
                "" | "." => {}
                ".." => {
                    if parts.pop().is_none() {
                        bail!("'{path}' is outside the repository");
                    }
                }
                part => parts.push(part),
            }
        }
        let mut out = parts.join("/");
        if path.ends_with('/') && !out.is_empty() {
            out.push('/');
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn the_budget_holds_the_reader_until_the_writer_frees_bytes() {
        let budget = Arc::new(Budget::default());
        budget.take(BUDGET + 1);
        let (taken, done) = mpsc::channel();
        let other = budget.clone();
        std::thread::spawn(move || {
            other.take(1);
            taken.send(()).unwrap();
        });
        assert!(done.recv_timeout(Duration::from_millis(300)).is_err(), "taken past the budget");
        budget.give(BUDGET + 1);
        done.recv_timeout(Duration::from_secs(30)).expect("never released");
        budget.take(BUDGET - 1);
        assert_eq!(*budget.used.lock().unwrap(), BUDGET);
    }
}
