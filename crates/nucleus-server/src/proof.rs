//! The three proofs on the spec. Each drives a real server process over real HTTP.

use crate::client::Client;
use crate::store::{FileChange, LandRequest, Landed, Refusal, Store};
use anyhow::{anyhow, bail, ensure, Context, Result};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Barrier, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub struct Server {
    child: Child,
    pub addr: String,
}

impl Server {
    pub fn start(bin: &Path, data: &Path) -> Result<Self> {
        Self::start_with(bin, data, &[])
    }

    pub fn start_with(bin: &Path, data: &Path, extra: &[&str]) -> Result<Self> {
        let mut child = Command::new(bin)
            .args(["serve", "--bind", "127.0.0.1:0", "--data"])
            .arg(data)
            .args(extra)
            .stdout(Stdio::piped())
            .spawn()
            .with_context(|| format!("starting {}", bin.display()))?;
        let stdout = child.stdout.take().ok_or_else(|| anyhow!("no stdout"))?;
        let mut first = String::new();
        BufReader::new(stdout).read_line(&mut first)?;
        let addr = first
            .trim()
            .strip_prefix("listening on ")
            .ok_or_else(|| anyhow!("unexpected first line: {first:?}"))?
            .to_string();
        Ok(Self { child, addr })
    }

    /// SIGKILL on Linux, TerminateProcess on Windows: the server gets no chance to tidy up.
    pub fn kill(&mut self) -> Result<()> {
        self.child.kill()?;
        self.child.wait()?;
        Ok(())
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

// Never reuses a folder, so pointing a proof at a real log cannot touch it.
fn fresh_dir(parent: &Path, name: &str) -> Result<PathBuf> {
    let dir = parent.join(name);
    ensure!(!dir.exists(), "{} already exists; proofs only run in a new folder", dir.display());
    fs::create_dir_all(&dir)?;
    Ok(dir)
}

fn verify_offline(data: &Path) -> Result<crate::store::VerifyReport> {
    let report = Store::open(data)?.verify(true)?;
    ensure!(report.problems.is_empty(), "the log failed verification: {:#?}", report.problems);
    Ok(report)
}

fn percentile(sorted: &[Duration], p: usize) -> u128 {
    sorted.get(sorted.len().saturating_sub(1) * p / 100).map_or(0, |d| d.as_millis())
}

#[derive(Debug, Serialize)]
pub struct ManyAgentsReport {
    pub agents: usize,
    pub changes: usize,
    pub lost: usize,
    pub gaps: usize,
    pub elapsed_ms: u128,
    pub changes_per_second: f64,
    pub land_p50_ms: u128,
    pub land_p99_ms: u128,
}

/// 50 agents, 250 changes at once: none lost, no gaps.
pub fn many_agents(bin: &Path, parent: &Path, agents: usize, each: usize) -> Result<ManyAgentsReport> {
    let data = fresh_dir(parent, "many-agents")?;
    let mut server = Server::start(bin, &data)?;
    let client = Client::new(&server.addr);
    let acked: Mutex<Vec<(i64, String, String)>> = Mutex::default();
    let timings: Mutex<Vec<Duration>> = Mutex::default();

    let start = Instant::now();
    thread::scope(|scope| -> Result<()> {
        let handles: Vec<_> = (0..agents)
            .map(|a| {
                let (client, acked, timings) = (client.clone(), &acked, &timings);
                scope.spawn(move || -> Result<()> {
                    for c in 0..each {
                        let path = format!("proof/agent-{a}/change-{c}.txt");
                        let content = format!("agent {a} change {c}\n");
                        let sha256 = client.put_file(content.as_bytes())?;
                        let built_on = client.latest()?;
                        let req = LandRequest {
                            built_on,
                            author: format!("agent-{a}"),
                            why: format!("change {c}"),
                            files: vec![FileChange::put(path.clone(), sha256, false)],
                            request_id: None,
                            require_latest: false,
                        };
                        let began = Instant::now();
                        let landed = client.land(&req)?.map_err(|r| anyhow!("{r:?}"))?;
                        timings.lock().unwrap().push(began.elapsed());
                        acked.lock().unwrap().push((landed.number, path, content));
                    }
                    Ok(())
                })
            })
            .collect();
        for handle in handles {
            handle.join().map_err(|_| anyhow!("agent panicked"))??;
        }
        Ok(())
    })?;
    let elapsed = start.elapsed();

    let total = agents * each;
    let acked = acked.into_inner().unwrap();
    let numbers: BTreeSet<i64> = acked.iter().map(|(n, _, _)| *n).collect();
    let expected: BTreeSet<i64> = (1..=total as i64).collect();
    let lost = total - acked.len() + expected.difference(&numbers).count();
    let lines = client.log(0, total as i64 + 1)?;
    let on_log: Vec<i64> = lines.iter().map(|l| l.number).collect();
    let gaps = on_log.windows(2).filter(|w| w[1] != w[0] + 1).count();
    ensure!(lost == 0, "{lost} changes lost");
    ensure!(gaps == 0, "{gaps} gaps in the numbers");
    ensure!(on_log.len() == total, "{} lines on the log, expected {total}", on_log.len());
    for (number, path, content) in &acked {
        let at_number = client.read(path, Some(*number))?.map_err(|r| anyhow!("{r:?}"))?;
        ensure!(at_number == content.as_bytes(), "{path} wrong at {number}");
        let now = client.read(path, None)?.map_err(|r| anyhow!("{r:?}"))?;
        ensure!(now == content.as_bytes(), "{path} wrong at latest");
        let before = client.read(path, Some(number - 1))?;
        ensure!(before.is_err(), "{path} exists before the line that added it");
    }

    server.kill()?;
    verify_offline(&data)?;

    let mut timings = timings.into_inner().unwrap();
    timings.sort();
    Ok(ManyAgentsReport {
        agents,
        changes: total,
        lost,
        gaps,
        elapsed_ms: elapsed.as_millis(),
        changes_per_second: total as f64 / elapsed.as_secs_f64(),
        land_p50_ms: percentile(&timings, 50),
        land_p99_ms: percentile(&timings, 99),
    })
}

#[derive(Debug, Serialize)]
pub struct SameFileReport {
    pub rounds: usize,
    pub agents_per_round: usize,
    pub landed: usize,
    pub refused: usize,
}

/// Same file, same moment: exactly one lands, and every other agent is told who moved it.
pub fn same_file(bin: &Path, parent: &Path, rounds: usize, agents: usize) -> Result<SameFileReport> {
    let data = fresh_dir(parent, "same-file")?;
    let mut server = Server::start(bin, &data)?;
    let client = Client::new(&server.addr);
    let path = "proof/shared.txt";
    let (mut landed_total, mut refused_total) = (0, 0);

    for round in 0..rounds {
        let base = client.latest()?;
        let barrier = Barrier::new(agents);
        // Uploaded here because a failure once agents wait at the barrier would strand the rest.
        let uploads: Vec<(String, String)> = (0..agents)
            .map(|a| {
                let content = format!("round {round} agent {a}\n");
                let sha256 = client.put_file(content.as_bytes())?;
                Ok((content, sha256))
            })
            .collect::<Result<_>>()?;
        let results: Vec<(String, Result<Landed, Refusal>)> = thread::scope(|scope| -> Result<_> {
            let handles: Vec<_> = uploads
                .iter()
                .cloned()
                .enumerate()
                .map(|(a, (content, sha256))| {
                    let (client, barrier) = (client.clone(), &barrier);
                    scope.spawn(move || -> Result<(String, Result<Landed, Refusal>)> {
                        barrier.wait();
                        let req = LandRequest {
                            built_on: base,
                            author: format!("agent-{a}"),
                            why: format!("round {round}"),
                            files: vec![FileChange::put(path, sha256, false)],
                            request_id: None,
                            require_latest: false,
                        };
                        Ok((content, client.land(&req)?))
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|h| h.join().map_err(|_| anyhow!("agent panicked"))?)
                .collect()
        })?;

        let winners: Vec<_> = results
            .iter()
            .filter_map(|(content, r)| r.as_ref().ok().map(|l| (content, l.number)))
            .collect();
        ensure!(winners.len() == 1, "round {round}: {} agents landed", winners.len());
        let (winning_content, number) = winners[0];
        ensure!(number == base + 1, "round {round}: landed as {number} on base {base}");
        for (_, result) in &results {
            match result {
                Ok(_) => landed_total += 1,
                Err(Refusal::Moved { moved, latest }) => {
                    refused_total += 1;
                    ensure!(*latest == number, "round {round}: refusal says latest {latest}");
                    ensure!(
                        moved.len() == 1 && moved[0].path == path && moved[0].number == number,
                        "round {round}: refusal names the wrong change: {moved:?}"
                    );
                }
                Err(other) => bail!("round {round}: unexpected refusal {other:?}"),
            }
        }
        let now = client.read(path, None)?.map_err(|r| anyhow!("{r:?}"))?;
        ensure!(now == winning_content.as_bytes(), "round {round}: the winner's contents are not live");
    }

    server.kill()?;
    let report = verify_offline(&data)?;
    ensure!(report.lines == rounds as i64, "{} lines for {rounds} rounds", report.lines);
    Ok(SameFileReport { rounds, agents_per_round: agents, landed: landed_total, refused: refused_total })
}

#[derive(Debug, Serialize)]
pub struct KillReport {
    pub kills: usize,
    pub kills_with_a_landing_in_flight: usize,
    pub acknowledged: usize,
    pub in_flight: usize,
    pub in_flight_had_landed: usize,
    pub lines: i64,
    pub half_landed: usize,
}

struct Attempt {
    req: LandRequest,
    contents: BTreeMap<String, String>,
}

/// Each change touches this many files, so a half-landed one has fewer.
const FILES_PER_CHANGE: usize = 3;

fn make_attempt(writer: usize, seq: usize, client: &Client, built_on: i64) -> Result<Attempt> {
    let id = format!("kill-{writer}-{seq}-{}", clock_nanos());
    let mut files = Vec::new();
    let mut contents = BTreeMap::new();
    for f in 0..FILES_PER_CHANGE {
        let path = format!("proof/writer-{writer}/{id}/{f}.txt");
        let content = format!("{id} file {f}\n");
        files.push(FileChange::put(path.clone(), client.put_file(content.as_bytes())?, false));
        contents.insert(path, content);
    }
    Ok(Attempt {
        req: LandRequest {
            built_on,
            author: format!("writer-{writer}"),
            why: id.clone(),
            files,
            request_id: Some(id),
            require_latest: false,
        },
        contents,
    })
}

fn clock_nanos() -> u128 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos())
}

/// Kill the server mid-write: nothing half-landed, nothing acknowledged is lost.
pub fn kill_mid_write(bin: &Path, parent: &Path, kills: usize, writers: usize) -> Result<KillReport> {
    let data = fresh_dir(parent, "kill-mid-write")?;
    let mut acknowledged: Vec<(i64, Attempt)> = Vec::new();
    let (mut in_flight_total, mut in_flight_landed, mut kills_in_flight) = (0, 0, 0);

    for round in 0..kills {
        let mut server = Server::start(bin, &data)?;
        let client = Client::new(&server.addr);
        let acked: Mutex<Vec<(i64, Attempt)>> = Mutex::default();
        let in_flight: Mutex<Vec<Attempt>> = Mutex::default();

        let killing = AtomicBool::new(false);
        let landing = AtomicUsize::new(0);
        let landed_count = AtomicUsize::new(0);

        let stalled = thread::scope(|scope| -> Result<bool> {
            for writer in 0..writers {
                let (client, acked, in_flight) = (client.clone(), &acked, &in_flight);
                let (killing, landing, landed_count) = (&killing, &landing, &landed_count);
                scope.spawn(move || {
                    for seq in 0.. {
                        let prepared = client
                            .latest()
                            .and_then(|built_on| make_attempt(writer, seq, &client, built_on));
                        let attempt = match prepared {
                            Ok(attempt) => attempt,
                            Err(_) if killing.load(Ordering::SeqCst) => return,
                            Err(e) => panic!("failed before the kill: {e:#}"),
                        };
                        landing.fetch_add(1, Ordering::SeqCst);
                        let result = client.land(&attempt.req);
                        landing.fetch_sub(1, Ordering::SeqCst);
                        match result {
                            Ok(Ok(landed)) => {
                                landed_count.fetch_add(1, Ordering::SeqCst);
                                acked.lock().unwrap().push((landed.number, attempt));
                            }
                            Ok(Err(refusal)) => panic!("unexpected refusal: {refusal:?}"),
                            // No answer, only after the kill: this landing was in flight.
                            // A 500 is not that: it means the server broke while still alive.
                            Err(e) if e.is::<ureq::Error>() && killing.load(Ordering::SeqCst) => {
                                in_flight.lock().unwrap().push(attempt);
                                return;
                            }
                            Err(e) => panic!("landing failed before the kill: {e:#}"),
                        }
                    }
                });
            }
            let target = 5 + (clock_nanos() % 60) as usize;
            let deadline = Instant::now() + Duration::from_secs(60);
            let stalled = loop {
                let ready = landed_count.load(Ordering::SeqCst) >= target
                    && landing.load(Ordering::SeqCst) > 0;
                if ready {
                    break false;
                }
                if Instant::now() > deadline {
                    break true;
                }
                thread::sleep(Duration::from_micros(200));
            };
            killing.store(true, Ordering::SeqCst);
            server.kill()?;
            Ok(stalled)
        })?;
        ensure!(!stalled, "kill {round}: the writers never reached the kill point");

        let in_flight = in_flight.into_inner().unwrap();
        acknowledged.extend(acked.into_inner().unwrap());
        if !in_flight.is_empty() {
            kills_in_flight += 1;
        }

        // Read straight off the disk, before anything could tidy up.
        {
            let store = Store::open(&data)?;
            let report = store.verify(true)?;
            ensure!(report.problems.is_empty(), "kill {round}: {:#?}", report.problems);
            for line in store.log(0, None, i64::MAX).map_err(|e| anyhow!("{e}"))? {
                ensure!(
                    line.files.len() == FILES_PER_CHANGE,
                    "kill {round}: line {} has {} of {FILES_PER_CHANGE} files",
                    line.number,
                    line.files.len()
                );
            }
        }

        // A client with no answer resends: it lands once, or was already whole.
        let server = Server::start(bin, &data)?;
        let client = Client::new(&server.addr);
        for attempt in in_flight {
            in_flight_total += 1;
            let landed = client.land(&attempt.req)?.map_err(|r| anyhow!("{r:?}"))?;
            if landed.already_landed {
                in_flight_landed += 1;
            }
            acknowledged.push((landed.number, attempt));
        }
        for (number, attempt) in &acknowledged {
            let line = client.line(*number)?.map_err(|r| anyhow!("{r:?}"))?;
            ensure!(line.request_id == attempt.req.request_id, "line {number} holds another change");
        }
        drop(server);
    }

    ensure!(kills_in_flight > 0, "no kill caught a landing in flight, so this proved nothing");

    let server = Server::start(bin, &data)?;
    let client = Client::new(&server.addr);
    let latest = client.latest()?;
    let lines = client.log(0, latest + 1)?;
    ensure!(lines.len() as i64 == latest, "{} lines, latest {latest}", lines.len());
    let ids: BTreeSet<_> = lines.iter().map(|l| l.request_id.clone()).collect();
    ensure!(ids.len() == lines.len(), "a change landed twice");
    let half_landed = lines.iter().filter(|l| l.files.len() != FILES_PER_CHANGE).count();
    ensure!(half_landed == 0, "{half_landed} half-landed lines");
    for (number, attempt) in &acknowledged {
        for (path, content) in &attempt.contents {
            let bytes = client.read(path, Some(*number))?.map_err(|r| anyhow!("{path}: {r:?}"))?;
            ensure!(bytes == content.as_bytes(), "{path} wrong at {number}");
        }
    }
    drop(server);
    verify_offline(&data)?;

    Ok(KillReport {
        kills,
        kills_with_a_landing_in_flight: kills_in_flight,
        acknowledged: acknowledged.len(),
        in_flight: in_flight_total,
        in_flight_had_landed: in_flight_landed,
        lines: latest,
        half_landed,
    })
}
