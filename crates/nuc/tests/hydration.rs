//! The hydration log of a ProjFS view: who fetched what. Windows only, as the backend is.
#![cfg(windows)]

mod common;

use common::scenarios::{Fixture, Kind};
use common::{json, nuc_env, ok};
use nuc::hydration::{read, Record};
use std::collections::BTreeSet;
use std::path::Path;

fn me() -> String {
    std::env::current_exe().unwrap().file_name().unwrap().to_string_lossy().into_owned()
}

/// Waits until the log holds `want` records of any kind, or fails.
fn await_records(root: &Path, want: usize) -> Vec<Record> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    loop {
        let records = read(root).unwrap_or_default();
        if records.len() >= want {
            return records;
        }
        assert!(std::time::Instant::now() < deadline, "the log holds {} records, wanted {want}: {records:?}", records.len());
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

fn hydrates(records: &[Record]) -> Vec<(&str, u64, u64)> {
    records
        .iter()
        .filter_map(|r| match r {
            Record::Hydrate { path, offset, bytes, .. } => Some((path.as_str(), *offset, *bytes)),
            _ => None,
        })
        .collect()
}

fn placeholders(records: &[Record]) -> BTreeSet<&str> {
    records.iter().filter_map(|r| matches!(r, Record::Placeholder { .. }).then(|| r.path().unwrap())).collect()
}

fn starts(records: &[Record]) -> Vec<&str> {
    records
        .iter()
        .filter_map(|r| match r {
            Record::Start { instance, .. } => Some(instance.as_str()),
            _ => None,
        })
        .collect()
}

/// Waits until `nuc status --hydrated` reports the log holding `unrecorded` records off disk, or
/// fails; returns its `live`.
fn await_live(f: &Fixture, root: &Path, unrecorded: u64) -> serde_json::Value {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    loop {
        let j = json(&f.nuc(root, &["status", "--hydrated", "--json"]));
        if j["live"]["unrecorded"] == unrecorded {
            assert!(j["live"]["instance"].is_string(), "{}", j["live"]);
            return j["live"].clone();
        }
        assert!(std::time::Instant::now() < deadline, "live {} ({}), wanted {unrecorded} unrecorded", j["live"], j["live_error"]);
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

#[test]
fn hydration_each_read_logs_one_hydrate_with_the_readers_image_and_a_listing_logs_placeholders() {
    let f = Fixture::new(Kind::Platform);
    let files: Vec<(String, Vec<u8>)> = (0..5).map(|i| (format!("src/f{i}.txt"), vec![b'a' + i as u8; 10 + i * 7])).collect();
    let mut landed: Vec<(&str, Option<&[u8]>)> = files.iter().map(|(p, b)| (p.as_str(), Some(b.as_slice()))).collect();
    landed.push(("other/x.txt", Some(b"xx")));
    landed.push(("other/y.txt", Some(b"yyy")));
    f.server.land(0, &landed);
    let root = f.view("v", None);
    for (path, bytes) in &files {
        assert_eq!(std::fs::read(root.join(path)).unwrap(), *bytes);
    }
    // The start line, 5 placeholders for the files, one for src, and 5 hydrations.
    let records = await_records(&root, 12);
    assert!(matches!(records[0], Record::Start { .. }), "{records:?}");
    assert_eq!(starts(&records).len(), 1, "{records:?}");
    let mut got = hydrates(&records);
    got.sort();
    let want: Vec<(&str, u64, u64)> = files.iter().map(|(p, b)| (p.as_str(), 0, b.len() as u64)).collect();
    assert_eq!(got, want);
    let placed = placeholders(&records);
    let mut want_placed: BTreeSet<&str> = files.iter().map(|(p, _)| p.as_str()).collect();
    want_placed.insert("src");
    assert_eq!(placed, want_placed);
    for r in &records[1..] {
        let asker = r.asker().unwrap();
        assert_eq!((asker.pid, asker.image.as_str()), (std::process::id(), me().as_str()), "{r:?}");
        assert_ne!(asker.ppid, 0, "{r:?}");
    }

    // A listing places the folder and hydrates nothing.
    let before = records.len();
    let listed: Vec<String> = std::fs::read_dir(root.join("other")).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
    assert_eq!(listed.len(), 2);
    let records = await_records(&root, before + 1);
    let after = &records[before..];
    assert_eq!(hydrates(after), Vec::<(&str, u64, u64)>::new(), "{after:?}");
    assert_eq!(placeholders(after), BTreeSet::from(["other"]));

    // nuc status --hydrated reads the log while the daemon is running.
    let text = ok(&f.nuc(&root, &["status", "--hydrated"]));
    let total_bytes: usize = files.iter().map(|(_, b)| b.len()).sum();
    assert!(text.starts_with(&format!("hydrated 5 ({total_bytes} bytes), placeholders 7, dropped 0\n")), "{text}");
    assert!(text.contains(&format!("{}: hydrated 5 ({total_bytes} bytes), placeholders 7\n", me())), "{text}");
    assert!(text.contains(&format!("log {}: ", starts(&records)[0])), "{text}");
    let live = await_live(&f, &root, 0);
    assert_eq!(live["instance"], starts(&records)[0]);
    let j = json(&f.nuc(&root, &["status", "--hydrated", "--json"]));
    assert_eq!(j["summary"]["total"]["hydrations"], 5);
    assert_eq!(j["summary"]["by_image"][me()]["bytes"], total_bytes);
    assert!(j["records"].as_array().unwrap().len() >= records.len());
    assert!(f.status(&root)["changes"].as_array().unwrap().is_empty(), "the log is inside the marker folder");
}

#[test]
fn hydration_an_unwritable_log_changes_no_read() {
    let f = Fixture::new(Kind::Platform);
    f.server.land(0, &[("a.txt", Some(b"alpha")), ("b.txt", Some(b"beta"))]);
    let root = f.view("v", None);
    // A folder where the log file goes: every open of it fails.
    std::fs::create_dir(root.join(".nuc").join(nuc::hydration::FILE)).unwrap();
    assert_eq!(std::fs::read(root.join("a.txt")).unwrap(), b"alpha");
    std::thread::sleep(std::time::Duration::from_millis(300));
    assert_eq!(std::fs::read(root.join("b.txt")).unwrap(), b"beta");
    assert!(root.join(".nuc").join(nuc::hydration::FILE).is_dir());
    assert!(f.status(&root)["changes"].as_array().unwrap().is_empty());
}

#[test]
fn hydration_a_full_channel_drops_and_counts_and_every_read_still_succeeds() {
    let f = Fixture::new(Kind::Platform);
    let files: Vec<(String, Vec<u8>)> = (0..6).map(|i| (format!("f{i}.txt"), vec![b'0' + i as u8; 4])).collect();
    let landed: Vec<(&str, Option<&[u8]>)> = files.iter().map(|(p, b)| (p.as_str(), Some(b.as_slice()))).collect();
    f.server.land(0, &landed);
    let root = f.dir("v");
    let home = f.home.path().to_str().unwrap().to_string();
    let env = [("NUC_FAILPOINT", "hold-hydration-writer"), ("NUC_FAILPOINT_DIR", home.as_str()), ("NUC_HYDRATION_LOG_CAPACITY", "2")];
    let info = json(&nuc_env(f.home.path(), f.work.path(), Some(&f.server.addr), &["view", root.to_str().unwrap(), "--json"], &env));
    assert_eq!(info["running"], true, "{info}");
    f.await_signal("hold-hydration-writer.held");
    for (path, bytes) in &files {
        assert_eq!(std::fs::read(root.join(path)).unwrap(), *bytes);
    }
    assert!(read(&root).unwrap().is_empty(), "nothing is written while the writer is held");
    // 6 placeholders + 6 hydrations happened; 2 fit, so 10 were dropped. All 12 are only in
    // memory, and the daemon says so.
    let live = await_live(&f, &root, 12);
    f.release("hold-hydration-writer");
    // The start line, then the 10 counted.
    let records = await_records(&root, 4);
    assert_eq!(records.len(), 4, "{records:?}");
    assert_eq!(starts(&records), [live["instance"].as_str().unwrap()], "{records:?}");
    assert!(matches!(records[1], Record::Dropped { count: 10, .. }), "{records:?}");
    assert!(records[2..].iter().all(|r| r.asker().is_some()), "{records:?}");
    await_live(&f, &root, 0);
    let j = json(&f.nuc(&root, &["status", "--hydrated", "--json"]));
    assert_eq!(j["summary"]["dropped"], 10);
}

#[test]
fn hydration_a_batch_the_writer_holds_stays_unrecorded_until_it_is_on_disk() {
    let f = Fixture::new(Kind::Platform);
    f.server.land(0, &[("a.txt", Some(b"alpha"))]);
    let root = f.dir("v");
    let home = f.home.path().to_str().unwrap().to_string();
    let env = [("NUC_FAILPOINT", "hold-hydration-write"), ("NUC_FAILPOINT_DIR", home.as_str())];
    let info = json(&nuc_env(f.home.path(), f.work.path(), Some(&f.server.addr), &["view", root.to_str().unwrap(), "--json"], &env));
    assert_eq!(info["running"], true, "{info}");
    assert_eq!(std::fs::read(root.join("a.txt")).unwrap(), b"alpha");
    // The writer has taken at least the placeholder off the channel and holds it unwritten.
    f.await_signal("hold-hydration-write.held");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    loop {
        let j = json(&f.nuc(&root, &["status", "--hydrated", "--json"]));
        assert!(j["records"].as_array().unwrap().is_empty(), "the held batch is not on disk: {j}");
        if j["live"]["unrecorded"].as_u64().is_some_and(|n| n >= 2) {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "live {} ({}): a placeholder and a hydration are in flight", j["live"], j["live_error"]);
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    f.release("hold-hydration-write");
    let records = await_records(&root, 3);
    assert_eq!(hydrates(&records), [("a.txt", 0, 5)], "{records:?}");
    await_live(&f, &root, 0);
}

#[test]
fn hydration_status_asks_the_daemon_before_it_reads_the_log() {
    let f = Fixture::new(Kind::Platform);
    f.server.land(0, &[("a.txt", Some(b"alpha")), ("b.txt", Some(b"beta"))]);
    let root = f.view("v", None);
    assert_eq!(std::fs::read(root.join("a.txt")).unwrap(), b"alpha");
    let before = await_records(&root, 3).len();
    await_live(&f, &root, 0);
    let home = f.home.path().to_str().unwrap().to_string();
    let env = [("NUC_FAILPOINT", "hold-between-live-and-read"), ("NUC_FAILPOINT_DIR", home.as_str())];
    let out = std::thread::scope(|s| {
        let status = s.spawn(|| nuc_env(f.home.path(), &root, Some(&f.server.addr), &["status", "--hydrated", "--json"], &env));
        f.await_signal("hold-between-live-and-read.held");
        // b.txt's records land after the daemon answered and before the log is read.
        assert_eq!(std::fs::read(root.join("b.txt")).unwrap(), b"beta");
        await_records(&root, before + 2);
        f.release("hold-between-live-and-read");
        status.join().unwrap()
    });
    let j = json(&out);
    assert_eq!(j["live"]["unrecorded"], 0, "{}", j["live"]);
    let hydrated: Vec<&str> = j["records"].as_array().unwrap().iter().filter(|r| r["kind"] == "hydrate").map(|r| r["path"].as_str().unwrap()).collect();
    assert_eq!(hydrated, ["a.txt", "b.txt"], "a zero from the daemon means the read holds every record taken before it");
}

#[test]
fn hydration_a_child_process_logs_its_image_and_this_process_as_its_parent() {
    let f = Fixture::new(Kind::Platform);
    f.server.land(0, &[("c.txt", Some(b"child"))]);
    let root = f.view("v", None);
    let out = std::process::Command::new("cmd").args(["/c", "type", "c.txt"]).current_dir(&root).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "child");
    let records = await_records(&root, 3);
    let hydrated: Vec<&Record> = records.iter().filter(|r| matches!(r, Record::Hydrate { .. })).collect();
    assert_eq!(hydrated.len(), 1, "{records:?}");
    let asker = hydrated[0].asker().unwrap();
    assert_eq!(asker.image.to_lowercase(), "cmd.exe", "{asker:?}");
    assert_eq!(asker.ppid, std::process::id(), "{asker:?}");
    assert_eq!(asker.parent, me(), "{asker:?}");
    assert_ne!(asker.pid, std::process::id());
}

#[test]
fn hydration_a_grandchild_carries_its_chain_through_a_shell_that_has_since_exited() {
    let f = Fixture::new(Kind::Platform);
    f.server.land(0, &[("g.txt", Some(b"grandchild"))]);
    let root = f.view("v", None);
    // The outer cmd waits on the inner one, which reads, and is gone once output() returns.
    let out = std::process::Command::new("cmd").args(["/c", "cmd", "/c", "type", "g.txt"]).current_dir(&root).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "grandchild");
    let records = await_records(&root, 3);
    let hydrated: Vec<&Record> = records.iter().filter(|r| matches!(r, Record::Hydrate { .. })).collect();
    assert_eq!(hydrated.len(), 1, "{records:?}");
    let asker = hydrated[0].asker().unwrap();
    assert_eq!(asker.image.to_lowercase(), "cmd.exe", "{asker:?}");
    assert_ne!(asker.ppid, std::process::id(), "the reader is the inner cmd: {asker:?}");
    assert_eq!(nuc::hydration::image_name(asker.ppid), None, "the outer cmd has exited: {asker:?}");
    assert_eq!(asker.chain[..2], [asker.ppid, std::process::id()], "{asker:?}");
    let me_parent = nuc::hydration::parent_pid(std::process::id()).unwrap();
    assert_eq!(asker.chain.get(2), Some(&me_parent), "{asker:?}");
}

#[test]
fn hydration_a_restarted_daemon_starts_a_second_log_and_reports_that_one() {
    let mut f = Fixture::new(Kind::Platform);
    f.server.land(0, &[("a.txt", Some(b"alpha")), ("b.txt", Some(b"beta"))]);
    let root = f.view("v", None);
    assert_eq!(std::fs::read(root.join("a.txt")).unwrap(), b"alpha");
    let first = await_records(&root, 3);
    let before = await_live(&f, &root, 0)["instance"].as_str().unwrap().to_string();
    assert_eq!(starts(&first), [before.as_str()]);
    f.stop();
    // The status starts a daemon, and with it a log whose instance differs from the killed one's.
    let after = await_live(&f, &root, 0)["instance"].as_str().unwrap().to_string();
    assert_ne!(after, before);
    assert_eq!(std::fs::read(root.join("b.txt")).unwrap(), b"beta");
    let records = await_records(&root, first.len() + 3);
    assert_eq!(starts(&records), [before.as_str(), after.as_str()], "{records:?}");
}

/// Not a check: prints the time of 2000 hydrations with the log on and off. Run it alone:
/// `cargo test -p nuc --test hydration -- --ignored overhead --nocapture`.
#[test]
#[ignore]
fn hydration_overhead_of_2000_hydrations_logged_and_not() {
    let n = 2000;
    let files: Vec<(String, Vec<u8>)> = (0..n).map(|i| (format!("d{}/f{i}.txt", i % 20), format!("file {i}\n").into_bytes())).collect();
    let time = |switch: &str| {
        let f = Fixture::new(Kind::Platform);
        let landed: Vec<(&str, Option<&[u8]>)> = files.iter().map(|(p, b)| (p.as_str(), Some(b.as_slice()))).collect();
        f.server.land(0, &landed);
        let root = f.dir("v");
        let env = [("NUC_HYDRATION_LOG", switch)];
        let info = json(&nuc_env(f.home.path(), f.work.path(), Some(&f.server.addr), &["view", root.to_str().unwrap(), "--json"], &env));
        assert_eq!(info["running"], true, "{info}");
        let start = std::time::Instant::now();
        for (path, bytes) in &files {
            assert_eq!(std::fs::read(root.join(path)).unwrap(), *bytes);
        }
        let took = start.elapsed();
        let logged = read(&root).unwrap().iter().filter(|r| matches!(r, Record::Hydrate { .. })).count();
        (took, logged)
    };
    for round in 0..2 {
        let (on, logged_on) = time("on");
        let (off, logged_off) = time("off");
        println!("round {round}: {n} hydrations: log on {:?} ({logged_on} logged), log off {:?} ({logged_off} logged)", on, off);
        assert_eq!(logged_off, 0);
    }
}
