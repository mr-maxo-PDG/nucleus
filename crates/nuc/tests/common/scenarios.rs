//! View scenarios run against a daemon hosting either the platform backend (ProjFS, started by
//! the CLI on demand) or the plain test double (served from this test process).

use super::{json, nuc, objects, ok, stderr, TestServer};
use nucleus_server::store::sha256_hex;
use std::path::{Path, PathBuf};
use std::sync::Arc;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Plain,
    Platform,
}

pub struct Fixture {
    pub server: TestServer,
    pub home: tempfile::TempDir,
    pub work: tempfile::TempDir,
    kind: Kind,
    plain: Option<nuc::daemon::Handle>,
}

impl Fixture {
    pub fn new(kind: Kind) -> Self {
        let mut f = Fixture {
            server: TestServer::start(),
            home: tempfile::tempdir().unwrap(),
            work: tempfile::tempdir().unwrap(),
            kind,
            plain: None,
        };
        f.start();
        f
    }

    pub fn start(&mut self) {
        if let Kind::Plain = self.kind {
            let backend = Arc::new(nuc::view::plain::Plain);
            self.plain = Some(nuc::daemon::serve(self.home.path(), backend).unwrap());
        }
    }

    /// Ends the daemon the way a crash would for the platform; the plain one stops in-process.
    pub fn stop(&mut self) {
        match self.kind {
            Kind::Plain => self.plain.take().unwrap().stop().unwrap(),
            Kind::Platform => kill_daemon(self.home.path()),
        }
    }

    pub fn dir(&self, name: &str) -> PathBuf {
        self.work.path().join(name)
    }

    pub fn nuc(&self, cwd: &Path, args: &[&str]) -> std::process::Output {
        nuc(self.home.path(), cwd, Some(&self.server.addr), args)
    }

    /// Platform only: kills the daemon and runs `args`, which starts a new one armed with
    /// `failpoint` (see `nuc::failpoint`).
    pub fn nuc_failing(&mut self, cwd: &Path, args: &[&str], failpoint: &str) -> std::process::Output {
        assert_eq!(self.kind, Kind::Platform, "a plain daemon runs in the test process");
        self.stop();
        let dir = self.home.path().to_str().unwrap();
        super::nuc_env(self.home.path(), cwd, Some(&self.server.addr), args, &[("NUC_FAILPOINT", failpoint), ("NUC_FAILPOINT_DIR", dir)])
    }

    /// Waits for the daemon to create `name` in the failpoint signal folder.
    pub fn await_signal(&self, name: &str) {
        self.await_lines(name, 0);
    }

    /// Waits for `name` in the failpoint signal folder to have at least `count` lines.
    pub fn await_lines(&self, name: &str, count: usize) {
        let file = self.home.path().join(name);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        while !file.exists() || self.signal_lines(name) < count {
            assert!(std::time::Instant::now() < deadline, "the daemon never signalled {name} ({count})");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    /// Lines the daemon has added to `name` in the failpoint signal folder.
    pub fn signal_lines(&self, name: &str) -> usize {
        std::fs::read_to_string(self.home.path().join(name)).map(|s| s.lines().count()).unwrap_or(0)
    }

    pub fn release(&self, name: &str) {
        std::fs::write(self.home.path().join(format!("{name}.release")), b"").unwrap();
    }

    /// After renaming `from` to `to`: ProjFS reports the source with the rename.
    pub fn renamed(&self, root: &Path, from: &str, to: &str) {
        if let Kind::Plain = self.kind {
            nuc::view::plain::event(root, &nuc::view::plain::Event::Renamed(from.into(), to.into())).unwrap();
        }
    }

    /// Creates a view in `work/<name>` and returns its root.
    pub fn view(&self, name: &str, at: Option<i64>) -> PathBuf {
        let root = self.dir(name);
        let mut args = vec!["view".to_string(), root.to_string_lossy().into_owned(), "--json".into()];
        if let Some(at) = at {
            args.extend(["--at".into(), at.to_string()]);
        }
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let info = json(&self.nuc(self.work.path(), &args));
        assert_eq!(info["running"], true, "{info}");
        root
    }

    pub fn status(&self, root: &Path) -> serde_json::Value {
        json(&self.nuc(root, &["status", "--json"]))
    }

    /// After a rename onto `path`: ProjFS can leave the placeholder carrying the source's identity.
    pub fn moved_onto(&self, root: &Path, path: &str) {
        if let Kind::Plain = self.kind {
            nuc::view::plain::event(root, &nuc::view::plain::Event::MovedOnto(path.into())).unwrap();
        }
    }

    /// Plain only: a save of `path` lands between the view's check of it and its change to it.
    pub fn edit_before_change(&self, root: &Path, path: &str, contents: &str) {
        let event = nuc::view::plain::Event::EditBeforeChange(path.into(), contents.into());
        nuc::view::plain::event(root, &event).unwrap();
    }

    /// Keeps `path` open so a sync cannot replace it, until the guard drops.
    pub fn hold_open(&self, root: &Path, path: &str) -> Box<dyn std::any::Any> {
        match self.kind {
            Kind::Plain => {
                use nuc::view::plain::{event, Event};
                event(root, &Event::Lock(path.into())).unwrap();
                struct Unlock(PathBuf, String);
                impl Drop for Unlock {
                    fn drop(&mut self) {
                        event(&self.0, &Event::Unlock(self.1.clone())).unwrap();
                    }
                }
                Box::new(Unlock(root.to_path_buf(), path.to_string()))
            }
            Kind::Platform => open_exclusively(&root.join(path)),
        }
    }

    /// Whether the folder at `path` is the provider's, and not one the user made, into which
    /// ProjFS projects nothing.
    pub fn provider_folder(&self, root: &Path, path: &str) -> bool {
        match self.kind {
            Kind::Plain => {
                let state: serde_json::Value = serde_json::from_slice(&std::fs::read(root.join(".nuc/plain.json")).unwrap()).unwrap();
                state["dirs"].as_array().unwrap().iter().any(|d| d.as_str().unwrap().eq_ignore_ascii_case(path))
            }
            Kind::Platform => root.join(path).is_dir() && !is_full(root, path),
        }
    }
}

#[cfg(windows)]
fn is_full(root: &Path, rel: &str) -> bool {
    nuc::view::projfs::is_full(root, rel).unwrap()
}

/// ProjFS: something is on disk at `path`, as opposed to only in the projection.
#[cfg(windows)]
fn on_disk(root: &Path, rel: &str) -> bool {
    nuc::view::projfs::on_disk(root, rel).unwrap().is_some()
}

#[cfg(not(windows))]
fn on_disk(_root: &Path, _rel: &str) -> bool {
    unreachable!("the platform backend is Windows-only")
}

/// ProjFS: `rel` is a placeholder whose contents were never read.
#[cfg(windows)]
fn unread_placeholder(root: &Path, rel: &str) -> bool {
    use windows_sys::Win32::Storage::ProjectedFileSystem::PRJ_FILE_STATE_PLACEHOLDER;
    nuc::view::projfs::on_disk(root, rel).unwrap() == Some(PRJ_FILE_STATE_PLACEHOLDER)
}

#[cfg(not(windows))]
fn unread_placeholder(_root: &Path, _rel: &str) -> bool {
    unreachable!("the platform backend is Windows-only")
}

#[cfg(not(windows))]
fn is_full(_root: &Path, _rel: &str) -> bool {
    unreachable!("the platform backend is Windows-only")
}

#[cfg(windows)]
fn open_exclusively(path: &Path) -> Box<dyn std::any::Any> {
    use std::os::windows::fs::OpenOptionsExt;
    Box::new(std::fs::File::options().read(true).share_mode(0).open(path).unwrap())
}

#[cfg(not(windows))]
fn open_exclusively(_path: &Path) -> Box<dyn std::any::Any> {
    unreachable!("the platform backend is Windows-only")
}

/// Shared for reading only, so a sync cannot replace `path` but the view can still read it.
#[cfg(windows)]
fn open_sharing_reads(path: &Path) -> Box<dyn std::any::Any> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ;
    Box::new(std::fs::File::options().read(true).share_mode(FILE_SHARE_READ).open(path).unwrap())
}

#[cfg(not(windows))]
fn open_sharing_reads(_path: &Path) -> Box<dyn std::any::Any> {
    unreachable!("the platform backend is Windows-only")
}

impl Drop for Fixture {
    fn drop(&mut self) {
        match self.kind {
            Kind::Plain => {
                if let Some(h) = self.plain.take() {
                    let _ = h.stop();
                }
            }
            Kind::Platform => {
                // Once its provider is gone ProjFS will not delete a projected folder, which
                // would leave the work dir behind in %TEMP%.
                let clear = |work: &Path| {
                    let entries: Vec<_> = std::fs::read_dir(work).into_iter().flatten().flatten().collect();
                    entries.iter().filter(|e| std::fs::remove_dir_all(e.path()).is_err()).count() == 0
                };
                clear(self.work.path());
                kill_daemon(self.home.path());
                // The emptied root stays held for a moment after the daemon dies.
                for _ in 0..20 {
                    if clear(self.work.path()) {
                        break;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(100));
                }
            }
        }
        if std::thread::panicking() {
            keep_for_a_failure(self.home.path());
        }
    }
}

/// daemon.log holds what tracing a lost change needs: the daemon's pid, each notification, and
/// what a submit that found nothing had touched.
pub fn daemon_log_traces_notifications_and_an_empty_submit() {
    let f = Fixture::new(Kind::Platform);
    f.server.land(0, &[("a.txt", Some(b"a"))]);
    let root = f.view("v", None);
    std::fs::write(root.join("a.txt"), b"a").unwrap();
    assert!(refused_submit(&f, &root, "nothing").contains("nothing to submit"));
    let log = std::fs::read_to_string(f.home.path().join("daemon.log")).unwrap();
    let info: nuc::daemon::DaemonInfo =
        serde_json::from_str(&std::fs::read_to_string(f.home.path().join("daemon.json")).unwrap()).unwrap();
    assert!(log.contains(&format!(" daemon pid {} exe ", info.pid)), "{log}");
    assert!(log.contains(" notify 1024 a.txt\n") || log.contains(" notify 1024 a.txt\r\n"), "{log}");
    assert!(log.contains("nothing to submit; 1 touched") && log.contains("  touched a.txt (dir false"), "{log}");
}

/// On a first run NUC_HOME does not exist yet, and whichever command starts the daemon makes it.
pub fn a_first_run_makes_its_home() {
    let f = Fixture::new(Kind::Platform);
    f.server.land(0, &[("a.txt", Some(b"a"))]);
    let homes = [f.home.path().join("new").join("views-first"), f.home.path().join("new").join("view-first")];
    struct Kill<'a>(&'a [PathBuf]);
    impl Drop for Kill<'_> {
        fn drop(&mut self) {
            self.0.iter().for_each(|home| kill_daemon(home));
        }
    }
    let _kill = Kill(&homes);
    let views = nuc(&homes[0], f.work.path(), Some(&f.server.addr), &["views", "--json"]);
    assert_eq!(json(&views), serde_json::json!([]));
    let root = f.dir("v");
    let args = ["view", root.to_str().unwrap(), "--json"];
    let info = json(&nuc(&homes[1], f.work.path(), Some(&f.server.addr), &args));
    assert_eq!(info["running"], true, "{info}");
    assert_eq!(std::fs::read(root.join("a.txt")).unwrap(), b"a");
}

/// A failing test keeps its daemon.log and view db after its fixture is gone.
pub fn a_failing_test_keeps_its_daemon_log() {
    let failed = std::panic::catch_unwind(|| {
        let f = Fixture::new(Kind::Platform);
        f.server.land(0, &[("a.txt", Some(b"a"))]);
        f.view("v", None);
        panic!("failing on purpose");
    });
    assert!(failed.is_err());
    let test = std::thread::current().name().unwrap().replace("::", "-");
    let target = Path::new(env!("CARGO_TARGET_TMPDIR")).parent().unwrap();
    let kept = target.join("nuc-failures").join(format!("{test}-{}", std::process::id()));
    let log = std::fs::read_to_string(kept.join("daemon.log")).unwrap_or_default();
    let db = kept.join("views.sqlite").exists();
    let _ = std::fs::remove_dir_all(&kept);
    assert!(log.contains(" daemon pid ") && db, "nothing kept in {}", kept.display());
}

/// Copies a failing test's daemon.log and view db out of its home, which is deleted next.
fn keep_for_a_failure(home: &Path) {
    let test = std::thread::current().name().unwrap_or("test").replace("::", "-");
    let target = Path::new(env!("CARGO_TARGET_TMPDIR")).parent().unwrap();
    let kept = target.join("nuc-failures").join(format!("{test}-{}", std::process::id()));
    if std::fs::create_dir_all(&kept).is_err() {
        return;
    }
    let db = ["views.sqlite", "views.sqlite-wal", "views.sqlite-shm"].map(|n| home.join("views").join(n));
    let db_size: u64 = db.iter().filter_map(|p| std::fs::metadata(p).ok()).map(|m| m.len()).sum();
    let small = db_size < 64 << 20;
    for from in std::iter::once(home.join("daemon.log")).chain(db.into_iter().filter(|_| small)) {
        if let Some(name) = from.file_name() {
            let _ = std::fs::copy(&from, kept.join(name));
        }
    }
    eprintln!("daemon.log and the view db kept in {}", kept.display());
}

fn kill_daemon(home: &Path) {
    let Ok(text) = std::fs::read_to_string(home.join("daemon.json")) else { return };
    let info: nuc::daemon::DaemonInfo = serde_json::from_str(&text).unwrap();
    end_daemon(info.pid);
}

/// Ends the daemon `pid` and waits for it to exit: one still dying holds its views when the next
/// starts. The pid may since belong to another program, so only a nuc.exe is ended.
#[cfg(windows)]
fn end_daemon(pid: u32) {
    use windows_sys::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
    use windows_sys::Win32::System::Threading::{
        OpenProcess, QueryFullProcessImageNameW, TerminateProcess, WaitForSingleObject, PROCESS_NAME_WIN32,
        PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE,
    };
    unsafe {
        let access = PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE | PROCESS_TERMINATE;
        let process = OpenProcess(access, 0, pid);
        if process.is_null() {
            return;
        }
        let mut name = [0u16; 1024];
        let mut len = name.len() as u32;
        let named = QueryFullProcessImageNameW(process, PROCESS_NAME_WIN32, name.as_mut_ptr(), &mut len) != 0;
        let image = String::from_utf16_lossy(&name[..len as usize]).to_lowercase();
        if named && image.ends_with("\\nuc.exe") {
            TerminateProcess(process, 1);
            let waited = WaitForSingleObject(process, 30_000);
            CloseHandle(process);
            // From a drop during a test's panic, a second panic would abort the whole binary.
            if waited != WAIT_OBJECT_0 && std::thread::panicking() {
                eprintln!("the daemon {pid} did not exit");
            } else {
                assert_eq!(waited, WAIT_OBJECT_0, "the daemon {pid} did not exit");
            }
        } else {
            CloseHandle(process);
        }
    }
}

#[cfg(not(windows))]
fn end_daemon(_pid: u32) {
    unreachable!("the platform backend is Windows-only")
}

/// Changes as (path, change, executable), sorted.
fn changes(status: &serde_json::Value) -> Vec<(String, String, bool)> {
    let mut out: Vec<_> = status["changes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| (c["path"].as_str().unwrap().to_string(), c["change"].as_str().unwrap().to_string(), c["executable"].as_bool().unwrap()))
        .collect();
    out.sort();
    out
}

fn names(dir: &Path) -> Vec<String> {
    let mut out: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n != ".nuc")
        .collect();
    out.sort();
    out
}

fn big() -> Vec<u8> {
    (0..3 * 1024 * 1024 + 17).map(|i: u32| (i.wrapping_mul(2654435761) >> 13) as u8).collect()
}

pub fn reads_and_lists(kind: Kind) {
    let f = Fixture::new(kind);
    let big = big();
    f.server.land(0, &[("dir/a.txt", Some(b"alpha")), ("dir/sub/big.bin", Some(&big)), ("top.txt", Some(b"top"))]);
    let root = f.view("v", None);
    assert_eq!(std::fs::read(root.join("dir/a.txt")).unwrap(), b"alpha");
    assert_eq!(std::fs::read(root.join("dir/sub/big.bin")).unwrap(), big);
    assert_eq!(std::fs::read(root.join("DIR/A.TXT")).unwrap(), b"alpha");
    assert_eq!(names(&root), ["dir", "top.txt"]);
    assert_eq!(names(&root.join("dir")), ["a.txt", "sub"]);
    assert_eq!(std::fs::metadata(root.join("dir/sub/big.bin")).unwrap().len(), big.len() as u64);
    assert_eq!(changes(&f.status(&root)), []);
    let views = json(&f.nuc(f.work.path(), &["views", "--json"]));
    assert_eq!(views.as_array().unwrap().len(), 1);
}

pub fn status_then_submit_lands_exactly_those(kind: Kind) {
    let f = Fixture::new(kind);
    let c = f.server.client();
    let sha = c.put_file(b"#!/bin/sh\n").unwrap();
    let req = nucleus_server::store::LandRequest {
        built_on: 0,
        author: "other".into(),
        why: "w".into(),
        files: vec![nucleus_server::store::FileChange::put("run.sh", sha, true)],
        request_id: None,
        require_latest: false,
    };
    c.land(&req).unwrap().unwrap();
    f.server.land(1, &[("a.txt", Some(b"a")), ("b.txt", Some(b"b")), ("c.txt", Some(b"c"))]);
    let root = f.view("v", None);

    std::fs::write(root.join("a.txt"), b"a, edited").unwrap();
    std::fs::create_dir_all(root.join("new")).unwrap();
    std::fs::write(root.join("new/n.txt"), b"fresh").unwrap();
    std::fs::remove_file(root.join("b.txt")).unwrap();
    std::fs::write(root.join("run.sh"), b"#!/bin/sh\necho\n").unwrap();
    std::fs::write(root.join("c.txt"), b"c").unwrap();

    let status = f.status(&root);
    assert_eq!(status["base"], 2);
    let expected = vec![
        ("a.txt".to_string(), "modified".to_string(), false),
        ("b.txt".into(), "removed".into(), false),
        ("new/n.txt".into(), "added".into(), false),
        ("run.sh".into(), "modified".into(), true),
    ];
    assert_eq!(changes(&status), expected);

    let answer = json(&f.nuc(&root, &["submit", "-m", "four changes", "--json"]));
    assert_eq!(answer["result"], "landed", "{answer}");
    let number = answer["landed"]["number"].as_i64().unwrap();
    assert_eq!(number, 3);
    let line = c.line(number).unwrap().unwrap();
    let mut landed: Vec<(String, Option<String>, bool)> =
        line.files.iter().map(|f| (f.path.clone(), f.sha256.clone(), f.executable)).collect();
    landed.sort();
    assert_eq!(
        landed,
        vec![
            ("a.txt".to_string(), Some(sha256_hex(b"a, edited")), false),
            ("b.txt".into(), None, false),
            ("new/n.txt".into(), Some(sha256_hex(b"fresh")), false),
            ("run.sh".into(), Some(sha256_hex(b"#!/bin/sh\necho\n")), true),
        ]
    );
    assert_eq!((line.author.as_str(), line.why.as_str(), line.built_on), ("tester", "four changes", 2));

    let after = f.status(&root);
    assert_eq!((after["base"].as_i64(), changes(&after)), (Some(3), vec![]));
    assert_eq!(std::fs::read(root.join("a.txt")).unwrap(), b"a, edited");
    assert!(!root.join("b.txt").exists());
}

pub fn sync_applies_another_writer_and_keeps_conflicts(kind: Kind) {
    let f = Fixture::new(kind);
    f.server.land(0, &[("a.txt", Some(b"a1")), ("b.txt", Some(b"b1")), ("gone.txt", Some(b"g")), ("keep.txt", Some(b"k"))]);
    let root = f.view("v", None);
    assert_eq!(std::fs::read(root.join("a.txt")).unwrap(), b"a1");
    std::fs::write(root.join("b.txt"), b"b, mine").unwrap();
    f.server.land(1, &[("a.txt", Some(b"a2")), ("b.txt", Some(b"b2")), ("gone.txt", None), ("fresh/f.txt", Some(b"f"))]);

    let report = json(&f.nuc(&root, &["sync", "--json"]));
    assert_eq!((report["from"].as_i64(), report["to"].as_i64()), (Some(1), Some(2)));
    assert_eq!(report["conflicts"], serde_json::json!(["b.txt"]), "{report}");
    assert_eq!(report["failed"], serde_json::json!([]), "{report}");
    assert_eq!(std::fs::read(root.join("a.txt")).unwrap(), b"a2");
    assert_eq!(std::fs::read(root.join("b.txt")).unwrap(), b"b, mine");
    assert_eq!(std::fs::read(root.join("fresh/f.txt")).unwrap(), b"f");
    assert_eq!(std::fs::read(root.join("keep.txt")).unwrap(), b"k");
    assert!(!root.join("gone.txt").exists());
    assert_eq!(names(&root), ["a.txt", "b.txt", "fresh", "keep.txt"]);
    let status = f.status(&root);
    assert_eq!((status["base"].as_i64(), changes(&status)), (Some(2), vec![("b.txt".into(), "modified".into(), false)]));
}

pub fn a_refused_submit_leaves_the_view_untouched(kind: Kind) {
    let f = Fixture::new(kind);
    f.server.land(0, &[("a.txt", Some(b"a1"))]);
    let root = f.view("v", None);
    std::fs::write(root.join("a.txt"), b"mine").unwrap();
    f.server.land(1, &[("a.txt", Some(b"theirs"))]);
    let out = f.nuc(&root, &["submit", "-m", "late", "--json"]);
    assert!(!out.status.success());
    let answer: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!((answer["result"].as_str(), answer["refusal"]["error"].as_str()), (Some("refused"), Some("moved")), "{answer}");
    let status = f.status(&root);
    assert_eq!((status["base"].as_i64(), changes(&status)), (Some(1), vec![("a.txt".into(), "modified".into(), false)]));
    assert_eq!(std::fs::read(root.join("a.txt")).unwrap(), b"mine");
    assert_eq!(f.server.client().latest().unwrap(), 2);
}

pub fn a_restarted_daemon_serves_reads_and_catches_edits_made_while_down(kind: Kind) {
    let mut f = Fixture::new(kind);
    f.server.land(0, &[("a.txt", Some(b"a")), ("b.txt", Some(b"b")), ("c.txt", Some(b"c")), ("d.txt", Some(b"d"))]);
    let root = f.view("v", None);
    assert_eq!(std::fs::read(root.join("a.txt")).unwrap(), b"a");
    assert_eq!(std::fs::read(root.join("b.txt")).unwrap(), b"b");
    assert_eq!(std::fs::read(root.join("c.txt")).unwrap(), b"c");
    std::fs::write(root.join("a.txt"), b"edited before the stop").unwrap();
    f.stop();
    std::fs::remove_file(root.join("c.txt")).unwrap();
    let mut expected = vec![("a.txt".to_string(), "modified".to_string(), false)];
    match kind {
        // ProjFS refuses writes while no provider runs.
        Kind::Platform => assert_eq!(std::fs::write(root.join("b.txt"), b"x").unwrap_err().raw_os_error(), Some(369)),
        Kind::Plain => {
            std::fs::write(root.join("b.txt"), b"edited while down").unwrap();
            expected.push(("b.txt".into(), "modified".into(), false));
        }
    }
    expected.push(("c.txt".into(), "removed".into(), false));
    f.start();
    assert_eq!(changes(&f.status(&root)), expected);
    assert!(!root.join("c.txt").exists());
    assert_eq!(std::fs::read(root.join("d.txt")).unwrap(), b"d");
    assert_eq!(std::fs::read(root.join("a.txt")).unwrap(), b"edited before the stop");
}

pub fn two_views_share_one_object_per_blob(kind: Kind) {
    let f = Fixture::new(kind);
    f.server.land(0, &[("a.txt", Some(b"shared")), ("b.txt", Some(b"other"))]);
    let one = f.view("one", None);
    let two = f.view("two", None);
    assert_eq!(std::fs::read(one.join("a.txt")).unwrap(), b"shared");
    assert_eq!(std::fs::read(two.join("a.txt")).unwrap(), b"shared");
    let sha = sha256_hex(b"shared");
    let copies = objects(f.home.path()).iter().filter(|p| p.file_name().unwrap() == sha.as_str()).count();
    assert_eq!(copies, 1);
    let views = json(&f.nuc(f.work.path(), &["views", "--json"]));
    assert_eq!(views.as_array().unwrap().len(), 2);
}

pub fn unview_refuses_unsubmitted_changes_and_leaves_files(kind: Kind) {
    let f = Fixture::new(kind);
    f.server.land(0, &[("a.txt", Some(b"a"))]);
    let root = f.view("v", None);
    std::fs::write(root.join("a.txt"), b"mine").unwrap();
    let dir = root.to_string_lossy().into_owned();
    let out = f.nuc(f.work.path(), &["unview", &dir]);
    assert!(!out.status.success());
    assert!(stderr(&out).contains("a.txt"), "{}", stderr(&out));
    ok(&f.nuc(f.work.path(), &["unview", &dir, "--force"]));
    assert_eq!(std::fs::read(root.join("a.txt")).unwrap(), b"mine");
    assert!(!root.join(".nuc").join("view").exists());
    let views = json(&f.nuc(f.work.path(), &["views", "--json"]));
    assert_eq!(views.as_array().unwrap().len(), 0);
}

pub fn a_view_needs_an_empty_folder(kind: Kind) {
    let f = Fixture::new(kind);
    f.server.land(0, &[("a.txt", Some(b"a"))]);
    let full = f.dir("full");
    std::fs::create_dir_all(&full).unwrap();
    std::fs::write(full.join("x"), b"x").unwrap();
    let out = f.nuc(f.work.path(), &["view", &full.to_string_lossy()]);
    assert!(!out.status.success());
    assert!(stderr(&out).contains("empty"), "{}", stderr(&out));
    let root = f.view("older", Some(0));
    assert_eq!(names(&root), Vec::<String>::new());
    let out = f.nuc(&root, &["status"]);
    assert_eq!(ok(&out).trim(), "base 0");
}

fn behind(status: &serde_json::Value) -> Vec<String> {
    status["behind"].as_array().unwrap().iter().map(|p| p.as_str().unwrap().to_string()).collect()
}

fn mtime(path: &Path) -> std::time::SystemTime {
    std::fs::metadata(path).unwrap().modified().unwrap()
}

pub fn deleted_and_renamed_folders_show_their_files(kind: Kind) {
    let f = Fixture::new(kind);
    f.server.land(0, &[("dir/a.txt", Some(b"a")), ("dir/b.txt", Some(b"b")), ("other/c.txt", Some(b"c")), ("keep.txt", Some(b"k"))]);
    let root = f.view("v", None);
    assert_eq!(std::fs::read(root.join("dir/a.txt")).unwrap(), b"a");
    std::fs::remove_dir_all(root.join("dir")).unwrap();
    let renamed = std::fs::rename(root.join("other"), root.join("moved"));
    let mut expected = vec![("dir/a.txt".to_string(), "removed".to_string(), false), ("dir/b.txt".into(), "removed".into(), false)];
    match kind {
        // ProjFS refuses to rename a folder it projects, however it is asked.
        Kind::Platform => assert_eq!(renamed.unwrap_err().raw_os_error(), Some(50)),
        Kind::Plain => {
            renamed.unwrap();
            expected.push(("moved/c.txt".into(), "added".into(), false));
            expected.push(("other/c.txt".into(), "removed".into(), false));
        }
    }
    assert_eq!(changes(&f.status(&root)), expected);
}

pub fn a_rename_onto_a_tracked_file_is_seen(kind: Kind) {
    let f = Fixture::new(kind);
    f.server.land(0, &[("a.txt", Some(b"A")), ("b.txt", Some(b"B"))]);
    let root = f.view("v", None);
    assert_eq!(std::fs::read(root.join("a.txt")).unwrap(), b"A");
    assert_eq!(std::fs::read(root.join("b.txt")).unwrap(), b"B");
    std::fs::rename(root.join("a.txt"), root.join("b.txt")).unwrap();
    f.moved_onto(&root, "b.txt");
    assert_eq!(std::fs::read(root.join("b.txt")).unwrap(), b"A");
    assert_eq!(
        changes(&f.status(&root)),
        vec![("a.txt".to_string(), "removed".to_string(), false), ("b.txt".into(), "modified".into(), false)]
    );
}

pub fn a_file_a_sync_cannot_update_stays_behind_until_it_can(kind: Kind) {
    let f = Fixture::new(kind);
    f.server.land(0, &[("a.txt", Some(b"a1")), ("b.txt", Some(b"b1"))]);
    let root = f.view("v", None);
    assert_eq!(std::fs::read(root.join("a.txt")).unwrap(), b"a1");
    assert_eq!(std::fs::read(root.join("b.txt")).unwrap(), b"b1");
    let held = f.hold_open(&root, "a.txt");
    f.server.land(1, &[("a.txt", Some(b"a2")), ("b.txt", Some(b"b2"))]);
    let report = json(&f.nuc(&root, &["sync", "--json"]));
    let failed: Vec<&str> = report["failed"].as_array().unwrap().iter().map(|x| x["path"].as_str().unwrap()).collect();
    assert_eq!(failed, ["a.txt"], "{report}");
    assert_eq!(std::fs::read(root.join("b.txt")).unwrap(), b"b2");
    let status = f.status(&root);
    assert_eq!((changes(&status), behind(&status)), (vec![], vec!["a.txt".to_string()]), "{status}");

    std::fs::write(root.join("new.txt"), b"n").unwrap();
    let answer = json(&f.nuc(&root, &["submit", "-m", "only the new file", "--json"]));
    let number = answer["landed"]["number"].as_i64().unwrap();
    let line = f.server.client().line(number).unwrap().unwrap();
    let paths: Vec<&str> = line.files.iter().map(|x| x.path.as_str()).collect();
    assert_eq!(paths, ["new.txt"], "an older version must never be sent back");

    drop(held);
    let status = f.status(&root);
    assert_eq!((changes(&status), behind(&status)), (vec![], vec![]), "{status}");
    assert_eq!(std::fs::read(root.join("a.txt")).unwrap(), b"a2");
}

pub fn a_synced_file_gets_a_newer_timestamp_and_others_keep_theirs(kind: Kind) {
    let mut f = Fixture::new(kind);
    f.server.land(0, &[("a.txt", Some(b"a1")), ("b.txt", Some(b"b"))]);
    let root = f.view("v", None);
    let (a0, b0) = (mtime(&root.join("a.txt")), mtime(&root.join("b.txt")));
    assert_eq!(a0, b0, "both arrived with the view");
    assert_eq!(std::fs::read(root.join("a.txt")).unwrap(), b"a1");
    std::thread::sleep(std::time::Duration::from_millis(50));
    let before_sync = std::time::SystemTime::now();
    f.server.land(1, &[("a.txt", Some(b"a2"))]);
    ok(&f.nuc(&root, &["sync"]));
    assert_eq!(std::fs::read(root.join("a.txt")).unwrap(), b"a2");
    let a1 = mtime(&root.join("a.txt"));
    assert!(a1 + std::time::Duration::from_millis(5) >= before_sync, "a build must see the synced file as newer");
    assert!(a1 > a0);
    assert_eq!(mtime(&root.join("b.txt")), b0);
    f.stop();
    f.start();
    assert_eq!(changes(&f.status(&root)), []);
    assert_eq!((mtime(&root.join("a.txt")), mtime(&root.join("b.txt"))), (a1, b0), "stable across a restart");
}

pub fn a_new_empty_folder_stays_watched(kind: Kind) {
    let f = Fixture::new(kind);
    f.server.land(0, &[("a.txt", Some(b"a"))]);
    let root = f.view("v", None);
    std::fs::create_dir(root.join("fresh")).unwrap();
    assert_eq!(changes(&f.status(&root)), []);
    std::fs::write(root.join("fresh/f.txt"), b"f").unwrap();
    assert_eq!(changes(&f.status(&root)), vec![("fresh/f.txt".to_string(), "added".to_string(), false)]);
}

pub fn a_folder_removed_upstream_keeps_untracked_files(kind: Kind) {
    let f = Fixture::new(kind);
    f.server.land(0, &[("dir/x.txt", Some(b"x")), ("keep.txt", Some(b"k"))]);
    let root = f.view("v", None);
    assert_eq!(std::fs::read(root.join("dir/x.txt")).unwrap(), b"x");
    std::fs::write(root.join("dir/mine.txt"), b"mine").unwrap();
    f.server.land(1, &[("dir/x.txt", None)]);
    let report = json(&f.nuc(&root, &["sync", "--json"]));
    assert_eq!(report["removed"], serde_json::json!(["dir/x.txt"]), "{report}");
    assert!(!root.join("dir/x.txt").exists());
    assert_eq!(std::fs::read(root.join("dir/mine.txt")).unwrap(), b"mine");
    assert_eq!(changes(&f.status(&root)), vec![("dir/mine.txt".to_string(), "added".to_string(), false)]);
}

/// Plain only: no real writer can be timed into the gap between the view's check and its change.
pub fn a_save_racing_a_submit_is_kept() {
    let f = Fixture::new(Kind::Plain);
    f.server.land(0, &[("a.txt", Some(b"a1"))]);
    let root = f.view("v", None);
    std::fs::write(root.join("a.txt"), b"mine").unwrap();
    f.edit_before_change(&root, "a.txt", "mine, saved again");
    let answer = json(&f.nuc(&root, &["submit", "-m", "mine", "--json"]));
    assert_eq!(answer["result"], "landed", "{answer}");
    assert_eq!(std::fs::read(root.join("a.txt")).unwrap(), b"mine, saved again");
    let status = f.status(&root);
    assert_eq!((status["base"].as_i64(), changes(&status)), (Some(2), vec![("a.txt".into(), "modified".into(), false)]));
}

pub fn upstream_changes_reach_a_folder_made_here(kind: Kind) {
    let f = Fixture::new(kind);
    f.server.land(0, &[("a.txt", Some(b"a"))]);
    let root = f.view("v", None);
    std::fs::create_dir(root.join("new")).unwrap();
    std::fs::write(root.join("new/n.txt"), b"n1").unwrap();
    let answer = json(&f.nuc(&root, &["submit", "-m", "a folder", "--json"]));
    assert_eq!(answer["result"], "landed", "{answer}");
    assert_eq!(changes(&f.status(&root)), []);
    f.server.land(2, &[("new/n.txt", Some(b"n2")), ("new/m.txt", Some(b"m"))]);
    let report = json(&f.nuc(&root, &["sync", "--json"]));
    assert_eq!((report["conflicts"].clone(), report["failed"].clone()), (serde_json::json!([]), serde_json::json!([])), "{report}");
    assert_eq!(std::fs::read(root.join("new/n.txt")).unwrap(), b"n2");
    assert_eq!(std::fs::read(root.join("new/m.txt")).unwrap(), b"m");
    assert_eq!(changes(&f.status(&root)), []);
}

#[derive(Clone, Copy, Debug)]
pub enum Deleted {
    File,
    FileInFolder,
    Folder,
}

/// ProjFS lets a placeholder be deleted while no provider runs and keeps no tombstone for it.
pub fn a_delete_made_while_the_daemon_is_down_is_kept(kind: Kind, what: Deleted) {
    let mut f = Fixture::new(kind);
    let files: [(&str, Option<&[u8]>); 5] = [
        ("a.txt", Some(b"a")),
        ("dir/x.txt", Some(b"x")),
        ("dir/y.txt", Some(b"y")),
        ("dir/sub/z.txt", Some(b"z")),
        ("keep.txt", Some(b"k")),
    ];
    f.server.land(0, &files);
    let root = f.view("v", None);
    // dir/y.txt is left for the provider alone: never opened, so never placed on disk.
    for p in ["a.txt", "dir/x.txt", "dir/sub/z.txt"] {
        assert!(!std::fs::read(root.join(p)).unwrap().is_empty());
    }
    f.stop();
    let (removed, left_in_root, left_in_dir): (&[&str], &[&str], &[&str]) = match what {
        Deleted::File => {
            std::fs::remove_file(root.join("a.txt")).unwrap();
            (&["a.txt"], &["dir", "keep.txt"], &["sub", "x.txt", "y.txt"])
        }
        Deleted::FileInFolder => {
            std::fs::remove_file(root.join("dir/x.txt")).unwrap();
            (&["dir/x.txt"], &["a.txt", "dir", "keep.txt"], &["sub", "y.txt"])
        }
        Deleted::Folder => {
            // remove_dir_all lists through the stopped provider and fails with 369; rd does not.
            let rd = std::process::Command::new("cmd").args(["/c", "rd", "/s", "/q", "dir"]).current_dir(&root).output().unwrap();
            assert!(rd.status.success() && !names(&root).contains(&"dir".to_string()), "{}", stderr(&rd));
            (&["dir/sub/z.txt", "dir/x.txt", "dir/y.txt"], &["a.txt", "keep.txt"], &[])
        }
    };
    let gone = |root: &Path| {
        for p in removed {
            assert!(!root.join(p).exists(), "{p} came back");
        }
        assert_eq!(names(root), left_in_root);
        if !left_in_dir.is_empty() {
            assert_eq!(names(&root.join("dir")), left_in_dir);
        }
    };
    f.start();
    let out = f.nuc(&root, &["status", "--json"]);
    if kind == Kind::Platform {
        assert!(stderr(&out).contains("the daemon was not running"), "{}", stderr(&out));
    }
    let expected: Vec<_> = removed.iter().map(|p| (p.to_string(), "removed".to_string(), false)).collect();
    assert_eq!(changes(&json(&out)), expected);
    gone(&root);

    let answer = json(&f.nuc(&root, &["submit", "-m", "deleted while down", "--json"]));
    assert_eq!(answer["result"], "landed", "{answer}");
    let line = f.server.client().line(2).unwrap().unwrap();
    let mut landed: Vec<(&str, Option<&str>)> = line.files.iter().map(|x| (x.path.as_str(), x.sha256.as_deref())).collect();
    landed.sort();
    assert_eq!(landed, removed.iter().map(|p| (*p, None)).collect::<Vec<_>>());
    let after = f.status(&root);
    assert_eq!((after["base"].as_i64(), changes(&after)), (Some(2), vec![]));
    gone(&root);
    assert_eq!(std::fs::read(root.join("keep.txt")).unwrap(), b"k");

    // Once the base no longer has it, the path is not hidden from what arrives later. Plain
    // hides nothing, and keeps a landed folder deletion's tombstone as ProjFS does.
    if kind == Kind::Platform {
        f.server.land(2, &[(removed[0], Some(b"back"))]);
        ok(&f.nuc(&root, &["sync"]));
        assert_eq!(std::fs::read(root.join(removed[0])).unwrap(), b"back");
    }
}

/// A submit turns each file it landed back into the provider's. Left recorded as on disk, the
/// next start would take them for deleted.
pub fn a_restart_after_a_submit_shows_no_phantom_removals(kind: Kind) {
    let mut f = Fixture::new(kind);
    f.server.land(0, &[("a.txt", Some(b"a")), ("dir/b.txt", Some(b"b"))]);
    let root = f.view("v", None);
    std::fs::write(root.join("a.txt"), b"mine").unwrap();
    std::fs::write(root.join("dir/b.txt"), b"mine too").unwrap();
    let answer = json(&f.nuc(&root, &["submit", "-m", "two edits", "--json"]));
    assert_eq!(answer["result"], "landed", "{answer}");
    f.stop();
    f.start();
    assert_eq!(changes(&f.status(&root)), []);
    assert_eq!(std::fs::read(root.join("a.txt")).unwrap(), b"mine");
    assert_eq!(std::fs::read(root.join("dir/b.txt")).unwrap(), b"mine too");
}

/// Plain only: ProjFS gives no way to make reading a path's state fail on demand. A path that
/// cannot be checked is reported, and the view keeps running.
pub fn a_path_that_cannot_be_checked_is_reported() {
    use nuc::view::plain::{FAIL_STATE, STOPPED};
    let mut f = Fixture::new(Kind::Plain);
    f.server.land(0, &[("a.txt", Some(b"a"))]);
    let root = f.view("v", None);
    std::fs::write(root.join("a.txt"), b"mine").unwrap();
    f.stop();
    let marker = root.join(".nuc");
    std::fs::remove_file(marker.join(STOPPED)).unwrap();
    std::fs::write(marker.join(FAIL_STATE), b"").unwrap();
    f.start();
    assert!(!marker.join(STOPPED).exists(), "one path stopped the whole view");
    let status = f.status(&root);
    let failed: Vec<&str> = status["failed"].as_array().unwrap().iter().map(|x| x["path"].as_str().unwrap()).collect();
    assert_eq!(failed, ["a.txt"], "{status}");
    assert!(refused_submit(&f, &root, "mine").contains("could not check a.txt"));
    std::fs::remove_file(marker.join(FAIL_STATE)).unwrap();
    let status = f.status(&root);
    assert_eq!((changes(&status), status["failed"].clone()), (vec![("a.txt".to_string(), "modified".to_string(), false)], serde_json::json!([])));
}

/// Plain only, like the above: a view whose start fails as a whole is stopped.
pub fn a_view_that_fails_to_start_is_stopped() {
    use nuc::view::plain::STOPPED;
    let mut f = Fixture::new(Kind::Plain);
    f.server.land(0, &[("a.txt", Some(b"a"))]);
    let root = f.view("v", None);
    f.stop();
    let marker = root.join(".nuc");
    std::fs::remove_file(marker.join(STOPPED)).unwrap();
    // A sync to resume from a tree the server does not have.
    let id = std::fs::read_to_string(marker.join("view")).unwrap().trim().to_string();
    let db = rusqlite::Connection::open(f.home.path().join("views/views.sqlite")).unwrap();
    db.execute("UPDATE views SET moving_from=99 WHERE id=?1", [&id]).unwrap();
    drop(db);
    f.start();
    assert!(marker.join(STOPPED).exists(), "the projection of a view that failed to start was left running");
    let out = f.nuc(&root, &["status"]);
    assert!(!out.status.success() && stderr(&out).contains("not running"), "{}", stderr(&out));
}

/// What a submit lands, as (path, sha256) sorted.
fn landed(f: &Fixture, number: i64) -> Vec<(String, Option<String>)> {
    let line = f.server.client().line(number).unwrap().unwrap();
    let mut out: Vec<_> = line.files.iter().map(|x| (x.path.clone(), x.sha256.clone())).collect();
    out.sort();
    out
}

fn submit(f: &Fixture, root: &Path, why: &str) -> i64 {
    let answer = json(&f.nuc(root, &["submit", "-m", why, "--json"]));
    assert_eq!(answer["result"], "landed", "{answer}");
    answer["landed"]["number"].as_i64().unwrap()
}

/// `folder` (`dir`, or `top/dir` with a sibling that stays) is deleted here and the removal
/// lands; then another writer adds a file under the same name.
pub fn a_folder_deleted_and_landed_takes_files_added_later(kind: Kind, nested: bool) {
    let f = Fixture::new(kind);
    let (folder, file) = if nested { ("top/dir", "top/dir/sub/x.txt") } else { ("dir", "dir/x.txt") };
    f.server.land(0, &[(file, Some(b"x")), ("top/keep.txt", Some(b"k"))]);
    let root = f.view("v", None);
    assert_eq!(std::fs::read(root.join(file)).unwrap(), b"x");
    std::fs::remove_dir_all(root.join(folder)).unwrap();
    assert_eq!(landed(&f, submit(&f, &root, "drop the folder")), [(file.to_string(), None)]);
    assert_eq!(changes(&f.status(&root)), []);

    f.server.land(2, &[(file, Some(b"theirs"))]);
    let report = json(&f.nuc(&root, &["sync", "--json"]));
    assert_eq!((report["conflicts"].clone(), report["failed"].clone()), (serde_json::json!([]), serde_json::json!([])), "{report}");
    assert_eq!(std::fs::read(root.join(file)).unwrap(), b"theirs");
    assert!(f.provider_folder(&root, folder), "{folder} came back as a folder the user made");
    assert_eq!(changes(&f.status(&root)), []);

    std::fs::write(root.join("top/keep.txt"), b"k2").unwrap();
    assert_eq!(landed(&f, submit(&f, &root, "unrelated")), [("top/keep.txt".to_string(), Some(sha256_hex(b"k2")))]);
    assert_eq!(std::fs::read(root.join(file)).unwrap(), b"theirs");
}

/// Another writer adds a file under a folder deleted here, before the deletion is submitted.
pub fn a_file_added_under_a_folder_deleted_here_arrives(kind: Kind, while_down: bool) {
    let mut f = Fixture::new(kind);
    f.server.land(0, &[("dir/x.txt", Some(b"x")), ("keep.txt", Some(b"k"))]);
    let root = f.view("v", None);
    assert_eq!(std::fs::read(root.join("dir/x.txt")).unwrap(), b"x");
    if while_down {
        f.stop();
        let rd = std::process::Command::new("cmd").args(["/c", "rd", "/s", "/q", "dir"]).current_dir(&root).output().unwrap();
        assert!(rd.status.success(), "{}", stderr(&rd));
        f.start();
    } else {
        std::fs::remove_dir_all(root.join("dir")).unwrap();
    }
    f.server.land(1, &[("dir/new.txt", Some(b"theirs"))]);
    let report = json(&f.nuc(&root, &["sync", "--json"]));
    assert_eq!((report["conflicts"].clone(), report["failed"].clone()), (serde_json::json!([]), serde_json::json!([])), "{report}");
    assert_eq!(std::fs::read(root.join("dir/new.txt")).unwrap(), b"theirs");
    assert!(!root.join("dir/x.txt").exists());
    assert_eq!(changes(&f.status(&root)), [("dir/x.txt".to_string(), "removed".to_string(), false)]);

    assert_eq!(landed(&f, submit(&f, &root, "drop x")), [("dir/x.txt".to_string(), None)]);
    assert_eq!(changes(&f.status(&root)), []);
    assert_eq!(std::fs::read(root.join("dir/new.txt")).unwrap(), b"theirs");
}

/// ProjFS only: deleting a file of the user's own left nothing to hide the upstream one of
/// that name, and once read, a deletion of it while the daemon is down is kept.
pub fn an_upstream_file_on_a_tombstone_is_kept_deleted_while_down() {
    let mut f = Fixture::new(Kind::Platform);
    f.server.land(0, &[("a.txt", Some(b"a"))]);
    let root = f.view("v", None);
    std::fs::write(root.join("new.txt"), b"mine").unwrap();
    std::fs::remove_file(root.join("new.txt")).unwrap();
    f.server.land(1, &[("new.txt", Some(b"theirs"))]);
    let report = json(&f.nuc(&root, &["sync", "--json"]));
    assert_eq!(report["conflicts"], serde_json::json!([]), "{report}");
    assert_eq!(std::fs::read(root.join("new.txt")).unwrap(), b"theirs");
    f.stop();
    std::fs::remove_file(root.join("new.txt")).unwrap();
    f.start();
    assert_eq!(changes(&f.status(&root)), [("new.txt".to_string(), "removed".to_string(), false)]);
    assert!(!root.join("new.txt").exists());
}

fn conflicts(status: &serde_json::Value) -> Vec<String> {
    status["conflicts"].as_array().unwrap().iter().map(|x| x.as_str().unwrap().to_string()).collect()
}

/// The newest tree's entry for `path`: (sha256, executable).
fn tip(f: &Fixture, path: &str) -> Option<(String, bool)> {
    let c = f.server.client();
    let tree = c.tree(c.latest().unwrap()).unwrap().unwrap();
    tree.into_iter().find(|e| e.path == path).map(|e| (e.sha256, e.executable))
}

fn refused_submit(f: &Fixture, root: &Path, why: &str) -> String {
    let out = f.nuc(root, &["submit", "-m", why, "--json"]);
    assert!(!out.status.success(), "submit was not refused: {}", String::from_utf8_lossy(&out.stdout));
    stderr(&out)
}

/// A path deleted while the daemon was down, then made again, is the user's file again.
pub fn a_file_deleted_while_down_and_made_again_is_kept(restored: bool) {
    let mut f = Fixture::new(Kind::Platform);
    f.server.land(0, &[("a.txt", Some(b"a")), ("keep.txt", Some(b"k"))]);
    let root = f.view("v", None);
    assert_eq!(std::fs::read(root.join("a.txt")).unwrap(), b"a");
    f.stop();
    std::fs::remove_file(root.join("a.txt")).unwrap();
    f.start();
    assert_eq!(changes(&f.status(&root)), [("a.txt".to_string(), "removed".to_string(), false)]);
    if restored {
        std::fs::write(root.join("a.txt"), b"a").unwrap();
        assert_eq!(changes(&f.status(&root)), []);
        f.server.land(1, &[("a.txt", Some(b"a2"))]);
        ok(&f.nuc(&root, &["sync"]));
        assert_eq!(std::fs::read(root.join("a.txt")).unwrap(), b"a2");
    } else {
        std::fs::write(root.join("a.txt"), b"mine").unwrap();
        assert_eq!(changes(&f.status(&root)), [("a.txt".to_string(), "modified".to_string(), false)]);
        submit(&f, &root, "made again");
    }
    let kept = if restored { b"a2".as_slice() } else { b"mine".as_slice() };
    f.stop();
    f.start();
    assert_eq!(changes(&f.status(&root)), []);
    assert_eq!(std::fs::read(root.join("a.txt")).unwrap(), kept);
    std::fs::write(root.join("keep.txt"), b"k2").unwrap();
    assert_eq!(landed(&f, submit(&f, &root, "unrelated")), [("keep.txt".to_string(), Some(sha256_hex(b"k2")))]);
    assert_eq!(tip(&f, "a.txt").map(|t| t.0), Some(sha256_hex(kept)));
}

/// A file a sync could not replace, then saved, holds an edit of the older version.
pub fn a_behind_file_saved_after_the_sync_is_a_conflict(kind: Kind) {
    let f = Fixture::new(kind);
    f.server.land(0, &[("a.txt", Some(b"line1\n"))]);
    let root = f.view("v", None);
    assert_eq!(std::fs::read(root.join("a.txt")).unwrap(), b"line1\n");
    let save: Box<dyn FnOnce()> = match kind {
        Kind::Platform => editor_save(&root.join("a.txt"), b"line1\nMINE\n"),
        Kind::Plain => {
            let held = f.hold_open(&root, "a.txt");
            let path = root.join("a.txt");
            Box::new(move || {
                std::fs::write(path, b"line1\nMINE\n").unwrap();
                drop(held);
            })
        }
    };
    f.server.land(1, &[("a.txt", Some(b"line1\nTHEIRS\n"))]);
    let report = json(&f.nuc(&root, &["sync", "--json"]));
    assert_eq!(report["failed"][0]["path"], "a.txt", "{report}");
    save();
    let status = f.status(&root);
    assert_eq!((conflicts(&status), behind(&status)), (vec!["a.txt".to_string()], vec![]), "{status}");
    assert!(refused_submit(&f, &root, "mine").contains("conflict"));
    assert_eq!(tip(&f, "a.txt").unwrap().0, sha256_hex(b"line1\nTHEIRS\n"));
    let report = json(&f.nuc(&root, &["sync", "--json"]));
    assert_eq!(report["conflicts"], serde_json::json!(["a.txt"]), "{report}");
    assert_eq!(conflicts(&f.status(&root)), ["a.txt"]);
    resolve(&f, &root, &["a.txt"]);
    let mine = landed(&f, submit(&f, &root, "mine, having seen theirs"));
    assert_eq!(mine, [("a.txt".to_string(), Some(sha256_hex(b"line1\nMINE\n")))]);
}

/// An editor holding `path` with no sharing; the closure saves `bytes` through that handle.
#[cfg(windows)]
fn editor_save(path: &Path, bytes: &'static [u8]) -> Box<dyn FnOnce()> {
    use std::io::{Seek, Write};
    use std::os::windows::fs::OpenOptionsExt;
    let mut editor = std::fs::File::options().read(true).write(true).share_mode(0).open(path).unwrap();
    Box::new(move || {
        editor.set_len(0).unwrap();
        editor.rewind().unwrap();
        editor.write_all(bytes).unwrap();
    })
}

#[cfg(not(windows))]
fn editor_save(_path: &Path, _bytes: &'static [u8]) -> Box<dyn FnOnce()> {
    unreachable!("the platform backend is Windows-only")
}

/// A sync killed midway is resumed at start; its conflicts must still reach the user.
pub fn a_conflict_of_a_resumed_sync_is_reported(kind: Kind) {
    let mut f = Fixture::new(kind);
    f.server.land(0, &[("a.txt", Some(b"a1")), ("b.txt", Some(b"b1"))]);
    let root = f.view("v", None);
    std::fs::write(root.join("b.txt"), b"mine").unwrap();
    assert_eq!(changes(&f.status(&root)), [("b.txt".to_string(), "modified".to_string(), false)]);
    f.server.land(1, &[("b.txt", Some(b"theirs"))]);
    f.stop();
    // What a kill between begin_move and finish_move leaves.
    let id = std::fs::read_to_string(root.join(".nuc/view")).unwrap().trim().to_string();
    let db = rusqlite::Connection::open(f.home.path().join("views/views.sqlite")).unwrap();
    db.execute("UPDATE views SET base=2, moving_from=1 WHERE id=?1", [&id]).unwrap();
    db.execute("INSERT OR IGNORE INTO arrivals(view, number, at_ms) VALUES(?1, 2, 0)", [&id]).unwrap();
    drop(db);
    f.start();
    let status = f.status(&root);
    assert_eq!(conflicts(&status), ["b.txt"], "{status}");
    assert!(refused_submit(&f, &root, "mine").contains("conflict"));
    let report = json(&f.nuc(&root, &["sync", "--json"]));
    assert_eq!(report["conflicts"], serde_json::json!(["b.txt"]), "{report}");
    assert_eq!(conflicts(&f.status(&root)), ["b.txt"]);
    assert_eq!(std::fs::read(root.join("b.txt")).unwrap(), b"mine");
}

/// A renamed file keeps its executable bit.
pub fn a_renamed_executable_stays_executable(kind: Kind) {
    let f = Fixture::new(kind);
    let sha = land_executable(&f, "run.sh");
    let root = f.view("v", None);
    std::fs::rename(root.join("run.sh"), root.join("go.sh")).unwrap();
    f.renamed(&root, "run.sh", "go.sh");
    assert_eq!(
        changes(&f.status(&root)),
        [("go.sh".to_string(), "added".to_string(), true), ("run.sh".into(), "removed".into(), false)]
    );
    submit(&f, &root, "rename");
    assert_eq!((tip(&f, "go.sh"), tip(&f, "run.sh")), (Some((sha, true)), None));
}

/// Lands `path` as an executable script on an empty server; returns its sha256.
fn land_executable(f: &Fixture, path: &str) -> String {
    let c = f.server.client();
    let sha = c.put_file(b"#!/bin/sh\necho hi\n").unwrap();
    let req = nucleus_server::store::LandRequest {
        built_on: 0,
        author: "other".into(),
        why: "w".into(),
        files: vec![nucleus_server::store::FileChange::put(path, sha.clone(), true)],
        request_id: None,
        require_latest: false,
    };
    c.land(&req).unwrap().unwrap();
    sha
}

/// ProjFS only, as is the next: the plain double reports no folder renames. An executable moved
/// into a folder made here keeps its bit when that folder is renamed. (ProjFS refuses to rename
/// a folder of the base.)
pub fn an_executable_in_a_renamed_folder_made_here_stays_executable() {
    let f = Fixture::new(Kind::Platform);
    let sha = land_executable(&f, "run.sh");
    let root = f.view("v", None);
    std::fs::create_dir_all(root.join("tools/sub")).unwrap();
    std::fs::rename(root.join("run.sh"), root.join("tools/sub/run.sh")).unwrap();
    std::fs::rename(root.join("tools"), root.join("bin")).unwrap();
    let expected = vec![("bin/sub/run.sh".to_string(), "added".to_string(), true), ("run.sh".into(), "removed".into(), false)];
    assert_eq!(changes(&f.status(&root)), expected);
    submit(&f, &root, "move");
    assert_eq!((tip(&f, "bin/sub/run.sh"), tip(&f, "run.sh")), (Some((sha, true)), None));
}

/// A file made where a renamed executable was deleted is a new file, not the executable.
pub fn a_file_made_where_a_renamed_one_was_deleted_is_new() {
    let f = Fixture::new(Kind::Platform);
    land_executable(&f, "run.sh");
    let root = f.view("v", None);
    std::fs::rename(root.join("run.sh"), root.join("go.sh")).unwrap();
    let removed = ("run.sh".to_string(), "removed".to_string(), false);
    assert_eq!(changes(&f.status(&root)), [("go.sh".to_string(), "added".to_string(), true), removed.clone()]);
    std::fs::remove_file(root.join("go.sh")).unwrap();
    std::fs::write(root.join("go.sh"), b"just some notes\n").unwrap();
    assert_eq!(changes(&f.status(&root)), [("go.sh".to_string(), "added".to_string(), false), removed]);
}

/// ProjFS only, as is the next: the plain double writes every file at each move, so a missing
/// blob fails the whole sync there. A file upstream adds to a folder made here, whose bytes
/// cannot be fetched at first.
pub fn a_failed_fetch_into_a_folder_made_here_leaves_nothing() {
    let f = Fixture::new(Kind::Platform);
    f.server.land(0, &[("a.txt", Some(b"a"))]);
    let root = f.view("v", None);
    std::fs::create_dir(root.join("new")).unwrap();
    std::fs::write(root.join("new/n.txt"), b"n1").unwrap();
    submit(&f, &root, "a folder");
    f.server.land(2, &[("new/m.txt", Some(b"their content"))]);
    let blob = f.server.blob(&sha256_hex(b"their content"));
    let saved = std::fs::read(&blob).unwrap();
    std::fs::remove_file(&blob).unwrap();
    let report = json(&f.nuc(&root, &["sync", "--json"]));
    assert_eq!(report["failed"][0]["path"], "new/m.txt", "{report}");
    assert!(!root.join("new/m.txt").exists(), "a file was made without its bytes");
    // Never here, so neither removed nor behind.
    let status = f.status(&root);
    let missing: Vec<&str> = status["missing"].as_array().unwrap().iter().map(|x| x.as_str().unwrap()).collect();
    assert_eq!((changes(&status), behind(&status), missing), (vec![], vec![], vec!["new/m.txt"]), "{status}");
    std::fs::write(root.join("a.txt"), b"a2").unwrap();
    assert_eq!(landed(&f, submit(&f, &root, "unrelated")), [("a.txt".to_string(), Some(sha256_hex(b"a2")))]);
    std::fs::write(&blob, saved).unwrap();
    let status = f.status(&root);
    assert_eq!((changes(&status), behind(&status), conflicts(&status)), (vec![], vec![], vec![]), "{status}");
    assert_eq!(std::fs::read(root.join("new/m.txt")).unwrap(), b"their content");
    std::fs::write(root.join("a.txt"), b"a3").unwrap();
    assert_eq!(landed(&f, submit(&f, &root, "unrelated")), [("a.txt".to_string(), Some(sha256_hex(b"a3")))]);
}

/// As above, under a folder deleted here.
pub fn a_failed_fetch_under_a_folder_deleted_here_arrives_later() {
    let f = Fixture::new(Kind::Platform);
    f.server.land(0, &[("dir/x.txt", Some(b"x")), ("keep.txt", Some(b"k"))]);
    let root = f.view("v", None);
    assert_eq!(std::fs::read(root.join("dir/x.txt")).unwrap(), b"x");
    std::fs::remove_dir_all(root.join("dir")).unwrap();
    f.server.land(1, &[("dir/new.txt", Some(b"theirs"))]);
    let blob = f.server.blob(&sha256_hex(b"theirs"));
    let saved = std::fs::read(&blob).unwrap();
    std::fs::remove_file(&blob).unwrap();
    let report = json(&f.nuc(&root, &["sync", "--json"]));
    assert_eq!(report["failed"][0]["path"], "dir/new.txt", "{report}");
    std::fs::write(&blob, saved).unwrap();
    let status = f.status(&root);
    let removed = vec![("dir/x.txt".to_string(), "removed".to_string(), false)];
    assert_eq!((changes(&status), behind(&status)), (removed, vec![]), "{status}");
    assert_eq!(std::fs::read(root.join("dir/new.txt")).unwrap(), b"theirs");
}

/// Killed between deleting a landed file through its handle and clearing the tombstone.
pub fn a_kill_inside_a_submit_leaves_the_landed_file() {
    let mut f = Fixture::new(Kind::Platform);
    f.server.land(0, &[("a.txt", Some(b"a")), ("b.txt", Some(b"b"))]);
    let root = f.view("v", None);
    std::fs::write(root.join("a.txt"), b"mine").unwrap();
    let out = f.nuc_failing(&root, &["submit", "-m", "mine", "--json"], "exit-after-handle-delete=a.txt");
    assert!(!out.status.success(), "the daemon was not killed: {}", String::from_utf8_lossy(&out.stdout));
    assert_eq!(tip(&f, "a.txt").unwrap().0, sha256_hex(b"mine"), "landed before the kill");
    f.stop();
    let status = f.status(&root);
    assert_eq!((status["base"].as_i64(), changes(&status), conflicts(&status)), (Some(2), vec![], vec![]), "{status}");
    assert_eq!(std::fs::read(root.join("a.txt")).unwrap(), b"mine");
}

/// A view of a.txt and `path`, killed on the user's first read of `path` after recording it as
/// placed and before ProjFS wrote it; left stopped.
fn killed_while_placing(f: &mut Fixture, path: &str) -> PathBuf {
    f.server.land(0, &[("a.txt", Some(b"a")), (path, Some(b"c"))]);
    let root = f.view("v", None);
    ok(&f.nuc_failing(&root, &["status"], &format!("exit-after-placing={path}")));
    assert!(!on_disk(&root, path), "{path} was placed before anyone read it");
    assert!(std::fs::read(root.join(path)).is_err(), "the daemon was not killed");
    f.stop();
    root
}

/// After a kill while placing (A7), what is missing may be a deletion nobody made, so the base
/// is served again and the conflict holds submit; resolved unedited, nothing lands for it.
pub fn a_kill_while_placing_serves_the_base_until_resolved() {
    let mut f = Fixture::new(Kind::Platform);
    let root = killed_while_placing(&mut f, "c.txt");
    let status = f.status(&root);
    assert_eq!((changes(&status), conflicts(&status)), (vec![], vec!["c.txt".to_string()]), "{status}");
    f.server.land(1, &[("c.txt", Some(b"c2"))]);
    let report = json(&f.nuc(&root, &["sync", "--json"]));
    assert_eq!(report["conflicts"], serde_json::json!(["c.txt"]), "{report}");
    assert_eq!(std::fs::read(root.join("c.txt")).unwrap(), b"c2");
    std::fs::write(root.join("a.txt"), b"a, edited").unwrap();
    assert!(refused_submit(&f, &root, "mine").contains("c.txt"));
    assert_eq!(resolve(&f, &root, &["c.txt"]), ["c.txt"]);
    assert_eq!(landed(&f, submit(&f, &root, "mine")), [("a.txt".to_string(), Some(sha256_hex(b"a, edited")))]);
    assert_eq!(tip(&f, "c.txt").map(|t| t.0), Some(sha256_hex(b"c2")));
}

/// The same, killed again after the restart records the conflict and before it forgets the
/// placement: the next start still has the conflict, and serves the base.
pub fn a_kill_while_recording_a_kill_while_placing_keeps_the_conflict() {
    let mut f = Fixture::new(Kind::Platform);
    let root = killed_while_placing(&mut f, "c.txt");
    let out = f.nuc_failing(&root, &["status"], "exit-before-forgetting-placement=c.txt");
    assert!(!out.status.success(), "the daemon was not killed");
    f.stop();
    let status = f.status(&root);
    assert_eq!((changes(&status), conflicts(&status)), (vec![], vec!["c.txt".to_string()]), "{status}");
    assert_eq!(std::fs::read(root.join("c.txt")).unwrap(), b"c");
    std::fs::write(root.join("a.txt"), b"a, edited").unwrap();
    assert!(refused_submit(&f, &root, "mine").contains("c.txt"));
}

/// A view whose folder d was placed but never confirmed, over d/x.txt placed and confirmed;
/// both deleted while stopped, then started again.
fn unconfirmed_folder_over_a_deleted_file(f: &mut Fixture) -> PathBuf {
    f.server.land(0, &[("d/x.txt", Some(b"x")), ("keep.txt", Some(b"k"))]);
    let root = f.view("v", None);
    f.stop();
    ok(&f.nuc_failing(&root, &["status"], "fail-confirm-placing=d"));
    assert_eq!(std::fs::read(root.join("d/x.txt")).unwrap(), b"x");
    f.stop();
    std::fs::remove_file(root.join("d/x.txt")).unwrap();
    std::fs::remove_dir(root.join("d")).unwrap();
    f.start();
    root
}

/// Each path takes its own rule (review10 a3): the folder is served again in conflict, the file
/// is a removal, and once the folder is resolved the removal lands. An upstream add after that
/// arrives.
pub fn a_file_deleted_in_a_folder_never_confirmed_is_a_removal() {
    let mut f = Fixture::new(Kind::Platform);
    let root = unconfirmed_folder_over_a_deleted_file(&mut f);
    let status = f.status(&root);
    let removed = vec![("d/x.txt".to_string(), "removed".to_string(), false)];
    assert_eq!((changes(&status), conflicts(&status)), (removed, vec!["d".to_string()]), "{status}");
    assert!(std::fs::read(root.join("d/x.txt")).is_err(), "d/x.txt came back");
    assert!(refused_submit(&f, &root, "drop it").contains("nuc resolve"));
    resolve(&f, &root, &["d"]);
    assert_eq!(landed(&f, submit(&f, &root, "drop it")), [("d/x.txt".to_string(), None)]);
    let n = f.server.client().latest().unwrap();
    f.server.land(n, &[("d/x.txt", Some(b"x, theirs"))]);
    let report = json(&f.nuc(&root, &["sync", "--json"]));
    assert_eq!(report["conflicts"], serde_json::json!([]), "{report}");
    assert_eq!(std::fs::read(root.join("d/x.txt")).unwrap(), b"x, theirs");
    assert_eq!((changes(&f.status(&root)), conflicts(&f.status(&root))), (vec![], vec![]));
}

/// The same, changed upstream before the removal lands (review10 a3b): a conflict on the file.
pub fn a_file_deleted_in_a_folder_never_confirmed_conflicts_with_an_upstream_change() {
    let mut f = Fixture::new(Kind::Platform);
    let root = unconfirmed_folder_over_a_deleted_file(&mut f);
    assert_eq!(conflicts(&f.status(&root)), ["d"]);
    f.server.land(1, &[("d/x.txt", Some(b"x, theirs"))]);
    let report = json(&f.nuc(&root, &["sync", "--json"]));
    assert_eq!(report["conflicts"], serde_json::json!(["d", "d/x.txt"]), "{report}");
    let status = f.status(&root);
    let removed = vec![("d/x.txt".to_string(), "removed".to_string(), false)];
    assert_eq!((changes(&status), conflicts(&status)), (removed, vec!["d".to_string(), "d/x.txt".to_string()]), "{status}");
    resolve(&f, &root, &["d", "d/x.txt"]);
    assert_eq!(landed(&f, submit(&f, &root, "drop it")), [("d/x.txt".to_string(), None)]);
}

/// The same, then deleted by the user: resolving lands the deletion.
pub fn a_deletion_after_a_kill_while_placing_lands_once_resolved() {
    let mut f = Fixture::new(Kind::Platform);
    let root = killed_while_placing(&mut f, "c.txt");
    assert_eq!(conflicts(&f.status(&root)), ["c.txt"]);
    std::fs::remove_file(root.join("c.txt")).unwrap();
    let status = f.status(&root);
    let removed = vec![("c.txt".to_string(), "removed".to_string(), false)];
    assert_eq!((changes(&status), conflicts(&status)), (removed, vec!["c.txt".to_string()]), "{status}");
    resolve(&f, &root, &["c.txt"]);
    assert_eq!(landed(&f, submit(&f, &root, "drop it")), [("c.txt".to_string(), None)]);
    assert_eq!(tip(&f, "c.txt"), None);
}

/// The same in a folder start could not list: the user's read, through the open hook before
/// any command checks it, gets the base, and the conflict holds.
pub fn a_kill_while_placing_found_by_an_open_serves_the_base() {
    let mut f = Fixture::new(Kind::Platform);
    let root = killed_while_placing(&mut f, "d/e/c.txt");
    let denied = Unlistable::new(&root.join("d/e"));
    f.status(&root);
    drop(denied);
    assert_eq!(std::fs::read(root.join("d/e/c.txt")).unwrap(), b"c");
    let status = f.status(&root);
    assert_eq!((changes(&status), conflicts(&status)), (vec![], vec!["d/e/c.txt".to_string()]), "{status}");
    std::fs::write(root.join("a.txt"), b"a, edited").unwrap();
    assert!(refused_submit(&f, &root, "mine").contains("d/e/c.txt"));
    resolve(&f, &root, &["d/e/c.txt"]);
    assert_eq!(landed(&f, submit(&f, &root, "mine")), [("a.txt".to_string(), Some(sha256_hex(b"a, edited")))]);
    assert_eq!(tip(&f, "d/e/c.txt").map(|t| t.0), Some(sha256_hex(b"c")));
}

/// The same, then changed upstream by a sync that cannot look into its folder: nothing of the
/// user's is there, so it is served from the new base, never reported behind.
pub fn a_kill_while_placing_takes_a_sync_it_could_not_check() {
    let mut f = Fixture::new(Kind::Platform);
    let root = killed_while_placing(&mut f, "d/e/c.txt");
    assert_eq!(conflicts(&f.status(&root)), ["d/e/c.txt"]);
    f.server.land(1, &[("d/e/c.txt", Some(b"c2"))]);
    let denied = Unlistable::new(&root.join("d/e"));
    let report = json(&f.nuc(&root, &["sync", "--json"]));
    assert_eq!(report["failed"][0]["path"], "d/e/c.txt", "{report}");
    let status = f.status(&root);
    assert_eq!(status["behind"], serde_json::json!([]), "{status}");
    drop(denied);
    let status = f.status(&root);
    assert_eq!((status["behind"].clone(), conflicts(&status)), (serde_json::json!([]), vec!["d/e/c.txt".to_string()]), "{status}");
    assert_eq!(std::fs::read(root.join("d/e/c.txt")).unwrap(), b"c2");
}

/// x.txt deleted while stopped and then upstream, then synced (killed `killed_at` after the base
/// moves, and resumed by a restart); then another writer adds it again (review12 g9, g9c).
fn a_hidden_path_dropped_by_a_sync_comes_back_when_added_again(killed_at: Option<&str>) {
    let mut f = Fixture::new(Kind::Platform);
    f.server.land(0, &[("x.txt", Some(b"x")), ("keep.txt", Some(b"k"))]);
    let root = f.view("v", None);
    assert_eq!(std::fs::read(root.join("x.txt")).unwrap(), b"x");
    f.stop();
    std::fs::remove_file(root.join("x.txt")).unwrap();
    assert_eq!(changes(&f.status(&root)), [("x.txt".to_string(), "removed".to_string(), false)]);
    f.server.land(1, &[("x.txt", None)]);
    match killed_at {
        Some(failpoint) => {
            assert!(!f.nuc_failing(&root, &["sync", "--json"], failpoint).status.success(), "the daemon was not killed");
            f.stop();
        }
        None => {
            json(&f.nuc(&root, &["sync", "--json"]));
        }
    }
    let status = f.status(&root);
    assert_eq!((status["base"].as_i64(), changes(&status)), (Some(2), vec![]), "{status}");
    f.server.land(2, &[("x.txt", Some(b"theirs, new"))]);
    let report = json(&f.nuc(&root, &["sync", "--json"]));
    assert_eq!((report["failed"].clone(), report["conflicts"].clone()), (serde_json::json!([]), serde_json::json!([])), "{report}");
    assert_eq!(std::fs::read(root.join("x.txt")).unwrap(), b"theirs, new");
    assert_eq!(changes(&f.status(&root)), []);
}

/// A sync killed after it moves the base and before it forgets hidden paths the base dropped:
/// the restart's resume forgets them.
pub fn a_sync_killed_before_forgetting_hidden_paths_forgets_them_on_resume() {
    a_hidden_path_dropped_by_a_sync_comes_back_when_added_again(Some("exit-before-forget-hidden"));
}

/// Control: the same sync, not killed.
pub fn a_sync_forgets_hidden_paths_the_base_dropped() {
    a_hidden_path_dropped_by_a_sync_comes_back_when_added_again(None);
}

/// Control: a placement confirmed and then deleted while stopped is a deletion, with no conflict.
pub fn a_confirmed_placement_deleted_while_stopped_is_a_deletion() {
    let mut f = Fixture::new(Kind::Platform);
    f.server.land(0, &[("a.txt", Some(b"a")), ("c.txt", Some(b"c"))]);
    let root = f.view("v", None);
    assert_eq!(std::fs::read(root.join("c.txt")).unwrap(), b"c");
    f.stop();
    std::fs::remove_file(root.join("c.txt")).unwrap();
    let status = f.status(&root);
    let removed = vec![("c.txt".to_string(), "removed".to_string(), false)];
    assert_eq!((changes(&status), conflicts(&status)), (removed, vec![]), "{status}");
    assert!(std::fs::read(root.join("c.txt")).is_err(), "c.txt came back");
    assert_eq!(landed(&f, submit(&f, &root, "drop it")), [("c.txt".to_string(), None)]);
}

/// A sync that fails before it is recorded leaves the base where it was.
pub fn a_sync_failing_to_start_moves_nothing() {
    let mut f = Fixture::new(Kind::Platform);
    f.server.land(0, &[("a.txt", Some(b"a1"))]);
    let root = f.view("v", None);
    f.server.land(1, &[("a.txt", Some(b"a2"))]);
    let out = f.nuc_failing(&root, &["sync"], "fail-begin-move");
    assert!(!out.status.success() && stderr(&out).contains("failpoint"), "{}", stderr(&out));
    let status = f.status(&root);
    assert_eq!((status["base"].as_i64(), changes(&status)), (Some(1), vec![]), "{status}");
    assert_eq!(std::fs::read(root.join("a.txt")).unwrap(), b"a1");
    ok(&f.nuc(&root, &["sync"]));
    assert_eq!(f.status(&root)["base"].as_i64(), Some(2));
    assert_eq!(std::fs::read(root.join("a.txt")).unwrap(), b"a2");
}

/// A rename onto a tracked file whose record failed to save is still seen after a restart.
pub fn a_touch_the_db_failed_to_record_survives_a_restart() {
    let mut f = Fixture::new(Kind::Platform);
    f.server.land(0, &[("a.txt", Some(b"A")), ("b.txt", Some(b"B"))]);
    let root = f.view("v", None);
    ok(&f.nuc_failing(&root, &["status"], "fail-touch-db=b.txt"));
    assert_eq!(std::fs::read(root.join("a.txt")).unwrap(), b"A");
    std::fs::rename(root.join("a.txt"), root.join("b.txt")).unwrap();
    let expected = vec![("a.txt".to_string(), "removed".to_string(), false), ("b.txt".into(), "modified".into(), false)];
    assert_eq!(changes(&f.status(&root)), expected);
    f.stop();
    assert_eq!(changes(&f.status(&root)), expected);
}

/// A touch arriving while status forgets the same path keeps its record.
pub fn a_touch_racing_an_untouch_survives_a_restart() {
    let mut f = Fixture::new(Kind::Platform);
    f.server.land(0, &[("a.txt", Some(b"A")), ("b.txt", Some(b"B"))]);
    let root = f.view("v", None);
    assert_eq!(std::fs::read(root.join("a.txt")).unwrap(), b"A");
    ok(&f.nuc_failing(&root, &["status"], "hold-untouch=b.txt,reach-touch=b.txt"));
    let mtime = std::fs::metadata(root.join("b.txt")).unwrap().modified().unwrap();
    std::fs::write(root.join("b.txt"), b"B").unwrap();
    // With its mtime back it is as nuc writes a file out, so status untouches it.
    std::fs::File::options().write(true).open(root.join("b.txt")).unwrap().set_modified(mtime).unwrap();
    let status = {
        let (home, root, server) = (f.home.path().to_path_buf(), root.clone(), f.server.addr.clone());
        std::thread::spawn(move || super::nuc(&home, &root, Some(&server), &["status", "--json"]))
    };
    f.await_signal("hold-untouch.held");
    let touches = f.signal_lines("reach-touch.reached");
    // The rename's first touch, of b.txt, waits for the lock the held untouch has, and so
    // does the rename.
    let rename = {
        let root = root.clone();
        std::thread::spawn(move || std::fs::rename(root.join("a.txt"), root.join("b.txt")).unwrap())
    };
    f.await_lines("reach-touch.reached", touches + 1);
    f.release("hold-untouch");
    rename.join().unwrap();
    assert_eq!(changes(&json(&status.join().unwrap())), []);
    let expected = vec![("a.txt".to_string(), "removed".to_string(), false), ("b.txt".into(), "modified".into(), false)];
    assert_eq!(changes(&f.status(&root)), expected);
    f.stop();
    assert_eq!(changes(&f.status(&root)), expected);
}

/// A folder tombstone a sync failed to clear is cleared later, before it hides anything.
pub fn a_folder_tombstone_left_by_a_failure_is_cleared_later() {
    let mut f = Fixture::new(Kind::Platform);
    f.server.land(0, &[("dir/x.txt", Some(b"x")), ("keep.txt", Some(b"k"))]);
    let root = f.view("v", None);
    assert_eq!(std::fs::read(root.join("dir/x.txt")).unwrap(), b"x");
    ok(&f.nuc_failing(&root, &["status"], "fail-folder-tombstone=dir"));
    std::fs::remove_dir_all(root.join("dir")).unwrap();
    let answer = json(&f.nuc(&root, &["submit", "-m", "drop the folder", "--json"]));
    assert_eq!(answer["sync"]["failed"][0]["path"], "dir", "{answer}");
    f.server.land(2, &[("dir/x.txt", Some(b"theirs"))]);
    let report = json(&f.nuc(&root, &["sync", "--json"]));
    let clean = (serde_json::json!([]), serde_json::json!([]));
    assert_eq!((report["conflicts"].clone(), report["failed"].clone()), clean, "{report}");
    assert_eq!(std::fs::read(root.join("dir/x.txt")).unwrap(), b"theirs");
    assert!(f.provider_folder(&root, "dir"), "dir came back as a folder the user made");
    assert_eq!(changes(&f.status(&root)), []);
}

/// ProjFS only: starting, status and sync put nothing on disk that nobody read. The view's own
/// record of what ProjFS placed is the witness: a check from here could place what it checks.
pub fn only_what_is_read_is_placed() {
    let mut f = Fixture::new(Kind::Platform);
    let files: [(&str, Option<&[u8]>); 4] =
        [("a.txt", Some(b"a")), ("dir/b.txt", Some(b"b")), ("dir/sub/c.txt", Some(b"c")), ("top/d.txt", Some(b"d"))];
    f.server.land(0, &files);
    let root = f.view("v", None);
    assert_eq!(std::fs::read(root.join("dir/b.txt")).unwrap(), b"b");
    f.stop();
    assert_eq!(changes(&f.status(&root)), []);
    assert_eq!(placed(&f), ["dir", "dir/b.txt"]);
    f.server.land(1, &[("a.txt", Some(b"a2")), ("dir/sub/c.txt", Some(b"c2")), ("e.txt", Some(b"e"))]);
    ok(&f.nuc(&root, &["sync"]));
    assert_eq!(changes(&f.status(&root)), []);
    assert_eq!(placed(&f), ["dir", "dir/b.txt"]);
    assert_eq!(std::fs::read(root.join("a.txt")).unwrap(), b"a2");
}

/// What the view has recorded ProjFS placing.
fn placed(f: &Fixture) -> Vec<String> {
    let db = rusqlite::Connection::open(f.home.path().join("views/views.sqlite")).unwrap();
    let mut stmt = db.prepare("SELECT path FROM placed ORDER BY path").unwrap();
    stmt.query_map([], |r| r.get(0)).unwrap().map(|r| r.unwrap()).collect()
}

/// ProjFS only: a sync leaves a path it found unchanged touched, and here that path is virtual
/// afterwards. The status that checks it does not place it.
pub fn a_touched_path_projected_by_a_sync_is_not_placed_by_status() {
    let f = Fixture::new(Kind::Platform);
    f.server.land(0, &[("a.txt", Some(b"a"))]);
    let root = f.view("v", None);
    // Deleting a file of the user's own the base lacks leaves no tombstone.
    std::fs::write(root.join("new.txt"), b"mine").unwrap();
    std::fs::remove_file(root.join("new.txt")).unwrap();
    f.server.land(1, &[("new.txt", Some(b"theirs"))]);
    ok(&f.nuc(&root, &["sync"]));
    assert_eq!(changes(&f.status(&root)), []);
    assert_eq!(placed(&f), Vec::<String>::new());
    assert_eq!(std::fs::read(root.join("new.txt")).unwrap(), b"theirs");
}

/// A file a kill left on its way in is removed when the view starts.
pub fn a_leftover_temporary_file_is_removed_at_start(kind: Kind) {
    let mut f = Fixture::new(kind);
    f.server.land(0, &[("a.txt", Some(b"a"))]);
    let root = f.view("v", None);
    let tmp = root.join(".nuc").join(nuc::view::TMP_DIR);
    std::fs::create_dir_all(&tmp).unwrap();
    std::fs::write(tmp.join("leftover"), b"half").unwrap();
    f.stop();
    f.start();
    assert_eq!(changes(&f.status(&root)), []);
    assert!(!tmp.join("leftover").exists(), "the leftover was kept");
}

/// A folder of the base replaced by a file of the same name: the folder's files are removed and
/// the file is added, and neither status nor a restart stops on it. Then, if `removed_upstream`,
/// another writer removes the folder's file too, and a sync takes that.
pub fn a_folder_replaced_by_a_file_is_both_changes(kind: Kind, removed_upstream: bool) {
    let mut f = Fixture::new(kind);
    f.server.land(0, &[("d/x.txt", Some(b"x")), ("keep.txt", Some(b"k"))]);
    let root = f.view("v", None);
    assert_eq!(std::fs::read(root.join("d/x.txt")).unwrap(), b"x");
    std::fs::remove_dir_all(root.join("d")).unwrap();
    std::fs::write(root.join("d"), b"now a file").unwrap();
    let mut expected = vec![("d".to_string(), "added".to_string(), false), ("d/x.txt".into(), "removed".into(), false)];
    let status = f.status(&root);
    assert_eq!((changes(&status), status["failed"].clone()), (expected.clone(), serde_json::json!([])), "{status}");
    f.stop();
    f.start();
    let status = f.status(&root);
    assert_eq!((changes(&status), status["failed"].clone()), (expected.clone(), serde_json::json!([])), "{status}");
    if removed_upstream {
        f.server.land(1, &[("d/x.txt", None)]);
        let report = json(&f.nuc(&root, &["sync", "--json"]));
        assert_eq!((report["conflicts"].clone(), report["failed"].clone()), (serde_json::json!([]), serde_json::json!([])), "{report}");
        expected.pop();
        assert_eq!(changes(&f.status(&root)), expected);
    }
    std::fs::write(root.join("keep.txt"), b"k2").unwrap();
    submit(&f, &root, "a file for a folder");
    assert_eq!((tip(&f, "d").map(|t| t.0), tip(&f, "d/x.txt")), (Some(sha256_hex(b"now a file")), None));
    assert_eq!(changes(&f.status(&root)), []);
    assert_eq!(std::fs::read(root.join("d")).unwrap(), b"now a file");
}

/// ProjFS only, as are the rest: a sync fails after recording a replacement and before making
/// it, and the user then deletes the file. The tombstone is the user's, so it stays.
pub fn a_tombstone_a_failed_replacement_did_not_make_is_kept() {
    let mut f = Fixture::new(Kind::Platform);
    f.server.land(0, &[("a.txt", Some(b"a1")), ("b.txt", Some(b"b1"))]);
    let root = f.view("v", None);
    std::fs::write(root.join("a.txt"), b"a1").unwrap();
    f.server.land(1, &[("a.txt", Some(b"a2"))]);
    let report = json(&f.nuc_failing(&root, &["sync", "--json"], "fail-after-pending=a.txt"));
    assert_eq!(report["failed"][0]["path"], "a.txt", "{report}");
    std::fs::remove_file(root.join("a.txt")).unwrap();
    let status = f.status(&root);
    let removed = vec![("a.txt".to_string(), "removed".to_string(), false)];
    assert_eq!((changes(&status), conflicts(&status)), (removed, vec!["a.txt".to_string()]), "{status}");
    assert!(std::fs::read(root.join("a.txt")).is_err(), "a.txt came back");
}

/// A file in a folder made here is swapped whole for its new version; killed in the middle,
/// the next start finishes the swap.
pub fn a_kill_inside_a_swap_is_finished_at_start() {
    let mut f = Fixture::new(Kind::Platform);
    f.server.land(0, &[("a.txt", Some(b"a"))]);
    let root = f.view("v", None);
    std::fs::create_dir(root.join("new")).unwrap();
    std::fs::write(root.join("new/n.txt"), b"n1").unwrap();
    submit(&f, &root, "a folder");
    f.server.land(2, &[("new/n.txt", Some(b"n2"))]);
    let out = f.nuc_failing(&root, &["sync", "--json"], "exit-after-handle-delete=new/n.txt");
    assert!(!out.status.success(), "the daemon was not killed: {}", String::from_utf8_lossy(&out.stdout));
    assert!(!root.join("new/n.txt").exists(), "killed before the new version was moved in");
    f.stop();
    let status = f.status(&root);
    assert_eq!((status["base"].as_i64(), changes(&status), conflicts(&status)), (Some(3), vec![], vec![]), "{status}");
    assert_eq!(std::fs::read(root.join("new/n.txt")).unwrap(), b"n2");
    let stashed = std::fs::read_dir(root.join(".nuc").join(nuc::view::STASH_DIR)).map(|d| d.count()).unwrap_or(0);
    assert_eq!(stashed, 0, "the old version was left in the stash");
}

/// A placement the view failed to record as done is recorded by the next command.
pub fn a_placement_that_failed_to_confirm_is_confirmed_later() {
    let mut f = Fixture::new(Kind::Platform);
    f.server.land(0, &[("a.txt", Some(b"a"))]);
    let root = f.view("v", None);
    ok(&f.nuc_failing(&root, &["status"], "fail-confirm-placing=a.txt"));
    assert_eq!(std::fs::read(root.join("a.txt")).unwrap(), b"a");
    assert_eq!(confirmed(&f, "a.txt"), Some(false));
    ok(&f.nuc(&root, &["status"]));
    assert_eq!(confirmed(&f, "a.txt"), Some(true));
}

fn confirmed(f: &Fixture, path: &str) -> Option<bool> {
    let db = rusqlite::Connection::open(f.home.path().join("views/views.sqlite")).unwrap();
    db.query_row("SELECT confirmed FROM placed WHERE path=?1", [path], |r| r.get(0)).ok()
}

/// A temporary file that cannot be removed is left for later and does not stop the view.
pub fn a_stuck_temporary_file_is_skipped_and_removed_later() {
    let mut f = Fixture::new(Kind::Platform);
    f.server.land(0, &[("a.txt", Some(b"a"))]);
    let root = f.view("v", None);
    let tmp = root.join(".nuc").join(nuc::view::TMP_DIR);
    std::fs::create_dir_all(&tmp).unwrap();
    std::fs::write(tmp.join("stuck"), b"half").unwrap();
    let held = open_exclusively(&tmp.join("stuck"));
    f.stop();
    let status = f.status(&root);
    assert_eq!(changes(&status), [], "{status}");
    assert!(tmp.join("stuck").exists());
    drop(held);
    ok(&f.nuc(&root, &["status"]));
    assert!(!tmp.join("stuck").exists(), "the stuck file was never removed");
}

/// A file added upstream under a folder the user replaced with a file cannot arrive, and is a
/// conflict rather than a removal of the user's.
pub fn an_upstream_file_under_a_file_made_over_its_folder_is_a_conflict() {
    let f = Fixture::new(Kind::Platform);
    f.server.land(0, &[("d/x.txt", Some(b"x")), ("keep.txt", Some(b"k"))]);
    let root = f.view("v", None);
    assert_eq!(std::fs::read(root.join("d/x.txt")).unwrap(), b"x");
    std::fs::remove_dir_all(root.join("d")).unwrap();
    std::fs::write(root.join("d"), b"now a file").unwrap();
    f.server.land(1, &[("d/new.txt", Some(b"theirs"))]);
    let report = json(&f.nuc(&root, &["sync", "--json"]));
    let expected = (serde_json::json!(["d/new.txt"]), serde_json::json!([]));
    assert_eq!((report["conflicts"].clone(), report["failed"].clone()), expected, "{report}");
    assert!(tip(&f, "d/new.txt").is_some());
}

/// As above, for a file a sync could not fetch into a folder made here, which the user then
/// replaced with a file: once it can be fetched, it is a conflict, not a removal.
pub fn a_missing_file_under_a_file_made_over_its_folder_is_a_conflict() {
    let f = Fixture::new(Kind::Platform);
    f.server.land(0, &[("a.txt", Some(b"a"))]);
    let root = f.view("v", None);
    std::fs::create_dir(root.join("new")).unwrap();
    std::fs::write(root.join("new/n.txt"), b"n1").unwrap();
    submit(&f, &root, "a folder");
    f.server.land(2, &[("new/m.txt", Some(b"their content"))]);
    let blob = f.server.blob(&sha256_hex(b"their content"));
    let saved = std::fs::read(&blob).unwrap();
    std::fs::remove_file(&blob).unwrap();
    let report = json(&f.nuc(&root, &["sync", "--json"]));
    assert_eq!(report["failed"][0]["path"], "new/m.txt", "{report}");
    std::fs::remove_dir_all(root.join("new")).unwrap();
    std::fs::write(root.join("new"), b"now a file").unwrap();
    std::fs::write(&blob, saved).unwrap();
    let status = f.status(&root);
    assert_eq!((conflicts(&status), behind(&status)), (vec!["new/m.txt".to_string()], vec![]), "{status}");
}

/// Denies the user listing `path` until dropped.
struct Unlistable(PathBuf);

impl Unlistable {
    fn new(path: &Path) -> Self {
        let user = std::env::var("USERNAME").unwrap();
        let out = std::process::Command::new("icacls").arg(path).args(["/deny", &format!("{user}:(RD)")]).output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stdout));
        Unlistable(path.to_path_buf())
    }
}

impl Drop for Unlistable {
    fn drop(&mut self) {
        let user = std::env::var("USERNAME").unwrap();
        let _ = std::process::Command::new("icacls").arg(&self.0).args(["/remove:d", &user]).output();
    }
}

fn failed_paths(status: &serde_json::Value) -> Vec<String> {
    let mut out: Vec<String> = status["failed"].as_array().unwrap().iter().map(|x| x["path"].as_str().unwrap().to_string()).collect();
    out.sort();
    out
}

/// A folder that cannot be looked into: every touched path under it, new files too, is reported
/// as not checked and checked again once it can be.
pub fn paths_under_an_unlistable_folder_are_reported() {
    let f = Fixture::new(Kind::Platform);
    f.server.land(0, &[("d/e/f.txt", Some(b"f")), ("keep.txt", Some(b"k"))]);
    let root = f.view("v", None);
    assert_eq!(std::fs::read(root.join("d/e/f.txt")).unwrap(), b"f");
    std::fs::write(root.join("d/e/new.txt"), b"mine").unwrap();
    std::fs::write(root.join("d/e/f.txt"), b"f2").unwrap();
    let denied = Unlistable::new(&root.join("d"));
    let status = f.status(&root);
    let unchecked = vec!["d/e/f.txt".to_string(), "d/e/new.txt".to_string()];
    assert_eq!((changes(&status), failed_paths(&status)), (vec![], unchecked), "{status}");
    drop(denied);
    let expected = vec![("d/e/f.txt".to_string(), "modified".to_string(), false), ("d/e/new.txt".into(), "added".into(), false)];
    let status = f.status(&root);
    assert_eq!((changes(&status), failed_paths(&status)), (expected, vec![]), "{status}");
}

/// An edit a sync cannot look at, to a file another writer changed, ends as a conflict.
pub fn an_edit_a_sync_cannot_look_at_is_not_overwritten() {
    let f = Fixture::new(Kind::Platform);
    f.server.land(0, &[("d/e/f.txt", Some(b"f1\n")), ("keep.txt", Some(b"k"))]);
    let root = f.view("v", None);
    std::fs::write(root.join("d/e/f.txt"), b"f1\nMINE\n").unwrap();
    f.server.land(1, &[("d/e/f.txt", Some(b"f1\nTHEIRS\n"))]);
    let denied = Unlistable::new(&root.join("d"));
    let report = json(&f.nuc(&root, &["sync", "--json"]));
    assert_eq!(report["failed"][0]["path"], "d/e/f.txt", "{report}");
    drop(denied);
    let status = f.status(&root);
    assert_eq!(conflicts(&status), ["d/e/f.txt"], "{status}");
    assert!(refused_submit(&f, &root, "mine").contains("conflict"));
    assert_eq!(tip(&f, "d/e/f.txt").unwrap().0, sha256_hex(b"f1\nTHEIRS\n"));
}

/// A sync that could not check a deleted file, which another writer changed, leaves it a
/// conflict instead of passing over it.
pub fn a_deletion_a_sync_could_not_check_is_a_conflict() {
    let mut f = Fixture::new(Kind::Platform);
    f.server.land(0, &[("a.txt", Some(b"a1")), ("keep.txt", Some(b"k"))]);
    let root = f.view("v", None);
    std::fs::remove_file(root.join("a.txt")).unwrap();
    f.server.land(1, &[("a.txt", Some(b"a2"))]);
    let report = json(&f.nuc_failing(&root, &["sync", "--json"], "fail-classify=a.txt"));
    assert_eq!(report["failed"][0]["path"], "a.txt", "{report}");
    let status = f.status(&root);
    let removed = vec![("a.txt".to_string(), "removed".to_string(), false)];
    assert_eq!((changes(&status), conflicts(&status)), (removed, vec!["a.txt".to_string()]), "{status}");
}

/// Beside an edit a sync cannot look at, a file nobody read that another writer changed is
/// simply the new version once it can be looked at: only the edit is a conflict.
pub fn a_file_never_read_beside_an_unchecked_edit_is_not_a_conflict() {
    let f = Fixture::new(Kind::Platform);
    f.server.land(0, &[("d/e/f.txt", Some(b"f1\n")), ("d/e/g.txt", Some(b"g1\n")), ("keep.txt", Some(b"k"))]);
    let root = f.view("v", None);
    std::fs::write(root.join("d/e/f.txt"), b"f1\nMINE\n").unwrap();
    f.server.land(1, &[("d/e/f.txt", Some(b"f1\nTHEIRS\n")), ("d/e/g.txt", Some(b"g2\n"))]);
    let denied = Unlistable::new(&root.join("d"));
    json(&f.nuc(&root, &["sync", "--json"]));
    drop(denied);
    let status = f.status(&root);
    assert_eq!((conflicts(&status), behind(&status)), (vec!["d/e/f.txt".to_string()], vec![]), "{status}");
    assert_eq!(std::fs::read(root.join("d/e/g.txt")).unwrap(), b"g2\n");
}

/// A folder that cannot be listed when the view starts, while another writer changes and adds
/// files in it that nobody here read: none of them is a conflict, behind or missing after.
pub fn files_never_read_in_a_folder_unlistable_at_start_are_not_conflicts() {
    let mut f = Fixture::new(Kind::Platform);
    f.server.land(0, &[("d/a.txt", Some(b"a1\n")), ("d/b.txt", Some(b"b1\n")), ("keep.txt", Some(b"k"))]);
    let root = f.view("v", None);
    assert_eq!(std::fs::read(root.join("d/a.txt")).unwrap(), b"a1\n");
    f.stop();
    let denied = Unlistable::new(&root.join("d"));
    f.status(&root);
    f.server.land(1, &[("d/b.txt", Some(b"b2\n")), ("d/c.txt", Some(b"c2\n")), ("keep.txt", Some(b"k2"))]);
    json(&f.nuc(&root, &["sync", "--json"]));
    drop(denied);
    let status = f.status(&root);
    let missing: Vec<&str> = status["missing"].as_array().unwrap().iter().map(|x| x.as_str().unwrap()).collect();
    assert_eq!((conflicts(&status), behind(&status), missing), (vec![], vec![], vec![]), "{status}");
    assert_eq!(std::fs::read(root.join("d/b.txt")).unwrap(), b"b2\n");
    assert_eq!(std::fs::read(root.join("d/c.txt")).unwrap(), b"c2\n");
}

/// A file another writer adds under a folder deleted here, which a sync could not check, still
/// arrives: the folder's tombstone hides it, so nothing serves it until the view writes it.
pub fn an_unchecked_file_under_a_folder_deleted_here_arrives() {
    let mut f = Fixture::new(Kind::Platform);
    f.server.land(0, &[("dir/x.txt", Some(b"x")), ("keep.txt", Some(b"k"))]);
    let root = f.view("v", None);
    assert_eq!(std::fs::read(root.join("dir/x.txt")).unwrap(), b"x");
    std::fs::remove_dir_all(root.join("dir")).unwrap();
    f.server.land(1, &[("dir/new.txt", Some(b"theirs"))]);
    let report = json(&f.nuc_failing(&root, &["sync", "--json"], "fail-classify=dir"));
    assert_eq!(report["failed"][0]["path"], "dir", "{report}");
    let status = f.status(&root);
    let removed = vec![("dir/x.txt".to_string(), "removed".to_string(), false)];
    assert_eq!((changes(&status), conflicts(&status), behind(&status)), (removed, vec![], vec![]), "{status}");
    assert_eq!(std::fs::read(root.join("dir/new.txt")).unwrap(), b"theirs");
}

/// An edit to d/e/f.txt a sync could not look at, deleted while the daemon was down, and a
/// restart (armed with `failpoint`) that cannot list d/e either; the guard keeps it unlistable.
fn deleted_while_down_in_an_unlistable_folder(f: &mut Fixture, failpoint: Option<&str>) -> (PathBuf, Unlistable) {
    f.server.land(0, &[("d/e/f.txt", Some(b"f1\n")), ("keep.txt", Some(b"k"))]);
    let root = f.view("v", None);
    std::fs::write(root.join("d/e/f.txt"), b"f1\nMINE\n").unwrap();
    f.server.land(1, &[("d/e/f.txt", Some(b"f1\nTHEIRS\n"))]);
    let denied = Unlistable::new(&root.join("d/e"));
    let report = json(&f.nuc(&root, &["sync", "--json"]));
    assert_eq!(report["failed"][0]["path"], "d/e/f.txt", "{report}");
    f.stop();
    std::fs::remove_file(root.join("d/e/f.txt")).unwrap();
    match failpoint {
        Some(failpoint) => {
            let out = f.nuc_failing(&root, &["status", "--json"], failpoint);
            assert!(out.status.success(), "{}", stderr(&out));
        }
        None => {
            f.status(&root);
        }
    }
    (root, denied)
}

const HOLD_BEFORE_FOUND_DELETED: &str = "hold-once-before-found-deleted=d/e/f.txt";
const HOLD_WHILE_RECORDING: &str = "hold-once-while-recording-deleted=d/e/f.txt";

/// Opens d/e/f.txt on another thread and waits until the daemon holds that open at `hold`.
fn open_held(f: &Fixture, root: &Path, hold: &str) -> std::thread::JoinHandle<std::io::Result<Vec<u8>>> {
    let path = root.join("d/e/f.txt");
    let held = std::thread::spawn(move || std::fs::read(path));
    f.await_signal(&format!("{hold}.held"));
    held
}

/// Runs a command's check while an open is held, and returns its status once it finishes.
fn status_while_held(f: &Fixture, root: &Path) -> serde_json::Value {
    let (home, server, cwd) = (f.home.path().to_path_buf(), f.server.addr.clone(), root.to_path_buf());
    let checking = std::thread::spawn(move || super::nuc(&home, &cwd, Some(&server), &["status", "--json"]));
    let start = std::time::Instant::now();
    while !checking.is_finished() && start.elapsed() < std::time::Duration::from_secs(30) {
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    assert!(checking.is_finished(), "the check did not finish while the open was held");
    json(&checking.join().unwrap())
}

/// The deletion is a conflict with the other writer's change, and the file does not come back.
fn assert_deleted_in_conflict(f: &Fixture, root: &Path) {
    let status = f.status(root);
    let removed = vec![("d/e/f.txt".to_string(), "removed".to_string(), false)];
    assert_eq!((changes(&status), conflicts(&status)), (removed, vec!["d/e/f.txt".to_string()]), "{status}");
    assert!(std::fs::read(root.join("d/e/f.txt")).is_err(), "the deleted file came back");
}

/// An edit a sync could not look at, deleted while the daemon was down, in a folder the restart
/// could not list either, once it can be looked at.
pub fn an_unchecked_edit_deleted_while_down_in_an_unlistable_folder_is_a_conflict() {
    let mut f = Fixture::new(Kind::Platform);
    let (root, denied) = deleted_while_down_in_an_unlistable_folder(&mut f, None);
    drop(denied);
    assert_deleted_in_conflict(&f, &root);
}

/// The same, opened by path while its folder still cannot be listed: denying the listing does
/// not deny the open, which must not bring it back.
pub fn a_deletion_not_yet_checked_is_not_brought_back_by_an_open() {
    let mut f = Fixture::new(Kind::Platform);
    let (root, denied) = deleted_while_down_in_an_unlistable_folder(&mut f, None);
    assert!(std::fs::read(root.join("d/e/f.txt")).is_err(), "the deleted file came back");
    drop(denied);
    assert_deleted_in_conflict(&f, &root);
}

/// The same, opened once the folder can be listed again but before any command checks it.
pub fn a_deletion_not_yet_checked_is_not_brought_back_by_an_open_after_listing_returns() {
    let mut f = Fixture::new(Kind::Platform);
    let (root, denied) = deleted_while_down_in_an_unlistable_folder(&mut f, None);
    drop(denied);
    assert!(std::fs::read(root.join("d/e/f.txt")).is_err(), "the deleted file came back");
    assert_deleted_in_conflict(&f, &root);
}

/// The same, opened twice at once after the folder can be listed again: the open that looks
/// second finds the first one's record, so neither brings the file back.
pub fn two_opens_racing_on_a_deletion_not_yet_checked_bring_nothing_back() {
    let mut f = Fixture::new(Kind::Platform);
    let (root, denied) = deleted_while_down_in_an_unlistable_folder(&mut f, Some(HOLD_BEFORE_FOUND_DELETED));
    drop(denied);
    let held = open_held(&f, &root, "hold-once-before-found-deleted");
    assert!(std::fs::read(root.join("d/e/f.txt")).is_err(), "the deleted file came back");
    f.release("hold-once-before-found-deleted");
    assert!(held.join().unwrap().is_err(), "the deleted file came back to the held open");
    assert_deleted_in_conflict(&f, &root);
}

/// The same, opened while a command's check records the deletion.
pub fn an_open_racing_the_check_of_a_deletion_brings_nothing_back() {
    let mut f = Fixture::new(Kind::Platform);
    let (root, denied) = deleted_while_down_in_an_unlistable_folder(&mut f, Some(HOLD_BEFORE_FOUND_DELETED));
    drop(denied);
    let held = open_held(&f, &root, "hold-once-before-found-deleted");
    let status = status_while_held(&f, &root);
    assert_eq!(conflicts(&status), ["d/e/f.txt"], "{status}");
    f.release("hold-once-before-found-deleted");
    assert!(held.join().unwrap().is_err(), "the deleted file came back to the held open");
    assert_deleted_in_conflict(&f, &root);
}

/// The same, opened again while the first open is midway through recording the deletion.
pub fn an_open_while_a_deletion_is_recorded_brings_nothing_back() {
    let mut f = Fixture::new(Kind::Platform);
    let (root, denied) = deleted_while_down_in_an_unlistable_folder(&mut f, Some(HOLD_WHILE_RECORDING));
    drop(denied);
    let held = open_held(&f, &root, "hold-once-while-recording-deleted");
    assert!(std::fs::read(root.join("d/e/f.txt")).is_err(), "the deleted file came back");
    f.release("hold-once-while-recording-deleted");
    assert!(held.join().unwrap().is_err(), "the deleted file came back to the held open");
    assert_deleted_in_conflict(&f, &root);
}

/// The same, checked by a command while an open is midway through recording the deletion.
pub fn a_check_while_a_deletion_is_recorded_brings_nothing_back() {
    let mut f = Fixture::new(Kind::Platform);
    let (root, denied) = deleted_while_down_in_an_unlistable_folder(&mut f, Some(HOLD_WHILE_RECORDING));
    drop(denied);
    let held = open_held(&f, &root, "hold-once-while-recording-deleted");
    let status = status_while_held(&f, &root);
    assert_eq!(conflicts(&status), ["d/e/f.txt"], "{status}");
    assert!(std::fs::read(root.join("d/e/f.txt")).is_err(), "the deleted file came back");
    f.release("hold-once-while-recording-deleted");
    assert!(held.join().unwrap().is_err(), "the deleted file came back to the held open");
    assert_deleted_in_conflict(&f, &root);
}

/// An edit a sync could not look at, in a folder deleted whole while the daemon was down under a
/// folder the restart could not list. Once that can be listed, the deleted folder's own check
/// still fails: the edit is not taken for up to date meanwhile, so it ends a deletion in conflict.
pub fn an_edit_under_a_folder_whose_check_fails_is_not_taken_for_up_to_date() {
    let mut f = Fixture::new(Kind::Platform);
    f.server.land(0, &[("d/e/f.txt", Some(b"f1\n")), ("d/e/h.txt", Some(b"h1\n")), ("d/g.txt", Some(b"g1\n")), ("keep.txt", Some(b"k"))]);
    let root = f.view("v", None);
    assert_eq!(std::fs::read(root.join("d/e/h.txt")).unwrap(), b"h1\n");
    assert_eq!(std::fs::read(root.join("d/g.txt")).unwrap(), b"g1\n");
    std::fs::write(root.join("d/e/f.txt"), b"f1\nMINE\n").unwrap();
    f.server.land(1, &[("d/e/f.txt", Some(b"f1\nTHEIRS\n"))]);
    let denied = Unlistable::new(&root.join("d/e"));
    let report = json(&f.nuc(&root, &["sync", "--json"]));
    assert_eq!(report["failed"][0]["path"], "d/e/f.txt", "{report}");
    drop(denied);
    f.stop();
    std::fs::remove_file(root.join("d/e/f.txt")).unwrap();
    std::fs::remove_file(root.join("d/e/h.txt")).unwrap();
    std::fs::remove_dir(root.join("d/e")).unwrap();
    let denied = Unlistable::new(&root.join("d"));
    let out = f.nuc_failing(&root, &["status", "--json"], "fail-check-unverified=d/e");
    assert!(out.status.success(), "{}", stderr(&out));
    drop(denied);
    let status = f.status(&root);
    assert_eq!(behind(&status), ["d/e/f.txt"], "{status}");
    f.stop();
    let status = f.status(&root);
    let removed: Vec<(String, String, bool)> = ["d/e/f.txt", "d/e/h.txt"].iter().map(|p| (p.to_string(), "removed".to_string(), false)).collect();
    let expected = (removed, vec!["d/e/f.txt".to_string()], Vec::<String>::new());
    assert_eq!((changes(&status), conflicts(&status), behind(&status)), expected, "{status}");
    assert!(std::fs::read(root.join("d/e/f.txt")).is_err(), "the deleted file came back");
}

/// An edit and a file only read, deleted while the daemon was down in a folder the restart could
/// not list; once it can, the edit still cannot be checked. It stays behind rather than being
/// taken for up to date, the other is found by the check alone (status opens only edits), and
/// both end as deletions in conflict with upstream's changes.
pub fn a_deletion_whose_check_fails_is_not_taken_for_up_to_date() {
    let mut f = Fixture::new(Kind::Platform);
    f.server.land(0, &[("d/e/f.txt", Some(b"f1\n")), ("d/e/h.txt", Some(b"h1\n")), ("keep.txt", Some(b"k"))]);
    let root = f.view("v", None);
    std::fs::write(root.join("d/e/f.txt"), b"f1\nMINE\n").unwrap();
    assert_eq!(std::fs::read(root.join("d/e/h.txt")).unwrap(), b"h1\n");
    f.server.land(1, &[("d/e/f.txt", Some(b"f1\nTHEIRS\n")), ("d/e/h.txt", Some(b"h1\nTHEIRS\n"))]);
    let denied = Unlistable::new(&root.join("d/e"));
    json(&f.nuc(&root, &["sync", "--json"]));
    f.stop();
    std::fs::remove_file(root.join("d/e/f.txt")).unwrap();
    std::fs::remove_file(root.join("d/e/h.txt")).unwrap();
    let out = f.nuc_failing(&root, &["status", "--json"], "fail-check-unverified=d/e/f.txt");
    assert!(out.status.success(), "{}", stderr(&out));
    drop(denied);
    let status = f.status(&root);
    let h = vec![("d/e/h.txt".to_string(), "removed".to_string(), false)];
    let (h_only, f_only) = (vec!["d/e/h.txt".to_string()], vec!["d/e/f.txt".to_string()]);
    assert_eq!((changes(&status), conflicts(&status), behind(&status)), (h, h_only, f_only), "{status}");
    f.stop();
    let status = f.status(&root);
    let both: Vec<(String, String, bool)> = ["d/e/f.txt", "d/e/h.txt"].iter().map(|p| (p.to_string(), "removed".to_string(), false)).collect();
    let names = vec!["d/e/f.txt".to_string(), "d/e/h.txt".to_string()];
    assert_eq!((changes(&status), conflicts(&status), behind(&status)), (both, names, vec![]), "{status}");
}

/// A file nobody read, which a sync could not check, read and edited after the sync: it was
/// served from the new base, so the edit is an ordinary change.
pub fn a_file_first_read_after_an_unchecked_sync_is_edited_on_the_new_version() {
    let f = Fixture::new(Kind::Platform);
    f.server.land(0, &[("d/e/f.txt", Some(b"f1\n")), ("d/e/g.txt", Some(b"g1\n")), ("keep.txt", Some(b"k"))]);
    let root = f.view("v", None);
    std::fs::write(root.join("d/e/f.txt"), b"f1\nMINE\n").unwrap();
    f.server.land(1, &[("d/e/f.txt", Some(b"f1\nTHEIRS\n")), ("d/e/g.txt", Some(b"g2\n"))]);
    let denied = Unlistable::new(&root.join("d"));
    json(&f.nuc(&root, &["sync", "--json"]));
    drop(denied);
    assert_eq!(std::fs::read(root.join("d/e/g.txt")).unwrap(), b"g2\n");
    std::fs::write(root.join("d/e/g.txt"), b"g2\nMINE ON THE NEW\n").unwrap();
    let status = f.status(&root);
    let expected = vec![("d/e/f.txt".to_string(), "modified".to_string(), false), ("d/e/g.txt".into(), "modified".into(), false)];
    assert_eq!((changes(&status), conflicts(&status)), (expected, vec!["d/e/f.txt".to_string()]), "{status}");
}

/// A file read before a sync that could not check it still holds the old version on disk; it
/// is brought up to date later, not taken for an edit.
pub fn a_read_file_a_sync_could_not_check_is_updated_later() {
    let f = Fixture::new(Kind::Platform);
    f.server.land(0, &[("d/e/f.txt", Some(b"f1\n")), ("d/e/g.txt", Some(b"g1\n")), ("keep.txt", Some(b"k"))]);
    let root = f.view("v", None);
    assert_eq!(std::fs::read(root.join("d/e/g.txt")).unwrap(), b"g1\n");
    std::fs::write(root.join("d/e/f.txt"), b"f1\nMINE\n").unwrap();
    f.server.land(1, &[("d/e/g.txt", Some(b"g2\n"))]);
    let denied = Unlistable::new(&root.join("d"));
    json(&f.nuc(&root, &["sync", "--json"]));
    drop(denied);
    let status = f.status(&root);
    let expected = vec![("d/e/f.txt".to_string(), "modified".to_string(), false)];
    assert_eq!((changes(&status), conflicts(&status), behind(&status)), (expected, vec![], vec![]), "{status}");
    assert_eq!(std::fs::read(root.join("d/e/g.txt")).unwrap(), b"g2\n");
}

/// A file made in a folder's old place after the folder was renamed is new.
pub fn a_file_made_where_a_renamed_folder_was_is_new() {
    let f = Fixture::new(Kind::Platform);
    land_executable(&f, "run.sh");
    let root = f.view("v", None);
    std::fs::create_dir(root.join("u")).unwrap();
    std::fs::rename(root.join("run.sh"), root.join("u/run.sh")).unwrap();
    std::fs::rename(root.join("u"), root.join("w")).unwrap();
    std::fs::create_dir(root.join("u")).unwrap();
    std::fs::write(root.join("u/run.sh"), b"just some notes\n").unwrap();
    let expected = vec![
        ("run.sh".to_string(), "removed".to_string(), false),
        ("u/run.sh".into(), "added".into(), false),
        ("w/run.sh".into(), "added".into(), true),
    ];
    assert_eq!(changes(&f.status(&root)), expected);
}

/// An editor saves a renamed executable by renaming a new file over it; the bit stays, as it
/// does for a file of the base saved that way.
pub fn a_renamed_executable_saved_by_renaming_over_it_stays_executable() {
    let f = Fixture::new(Kind::Platform);
    land_executable(&f, "run.sh");
    let root = f.view("v", None);
    std::fs::rename(root.join("run.sh"), root.join("go.sh")).unwrap();
    assert_eq!(changes(&f.status(&root)), [("go.sh".to_string(), "added".to_string(), true), ("run.sh".into(), "removed".into(), false)]);
    std::fs::write(root.join("go.sh.tmp"), b"#!/bin/sh\necho edited\n").unwrap();
    std::fs::rename(root.join("go.sh.tmp"), root.join("go.sh")).unwrap();
    assert_eq!(changes(&f.status(&root)), [("go.sh".to_string(), "added".to_string(), true), ("run.sh".into(), "removed".into(), false)]);
}

/// Ends the conflicts on `paths` and returns them as the view recorded them.
fn resolve(f: &Fixture, root: &Path, paths: &[&str]) -> Vec<String> {
    let args: Vec<&str> = ["resolve"].into_iter().chain(paths.iter().copied()).chain(["--json"]).collect();
    let resolved = json(&f.nuc(root, &args));
    resolved.as_array().unwrap().iter().map(|p| p.as_str().unwrap().to_string()).collect()
}

/// A resolve that fails; returns its error.
fn refused_resolve(f: &Fixture, root: &Path, paths: &[&str]) -> String {
    let args: Vec<&str> = ["resolve"].into_iter().chain(paths.iter().copied()).collect();
    let out = f.nuc(root, &args);
    assert!(!out.status.success(), "resolve was not refused: {}", String::from_utf8_lossy(&out.stdout));
    stderr(&out)
}

fn restart(f: &mut Fixture) {
    f.stop();
    f.start();
}

/// Edits b.txt here and lands another version of it upstream, then syncs: b.txt is in conflict.
fn edited_on_both_sides(f: &Fixture) -> PathBuf {
    f.server.land(0, &[("a.txt", Some(b"a1")), ("b.txt", Some(b"b1"))]);
    let root = f.view("v", None);
    std::fs::write(root.join("b.txt"), b"b, mine").unwrap();
    f.server.land(1, &[("b.txt", Some(b"b, theirs"))]);
    let report = json(&f.nuc(&root, &["sync", "--json"]));
    assert_eq!(report["conflicts"], serde_json::json!(["b.txt"]), "{report}");
    root
}

/// A conflict refuses every submit, through syncs, statuses and restarts, until it is resolved;
/// then what was on disk lands.
pub fn a_conflict_blocks_submit_until_resolved(kind: Kind) {
    let mut f = Fixture::new(kind);
    let root = edited_on_both_sides(&f);
    std::fs::write(root.join("new.txt"), b"n").unwrap();
    let refused = |f: &Fixture| {
        let why = refused_submit(f, &root, "mine");
        assert!(why.contains("b.txt") && why.contains("nuc resolve"), "{why}");
    };
    refused(&f);
    json(&f.nuc(&root, &["sync", "--json"]));
    refused(&f);
    assert_eq!(conflicts(&f.status(&root)), ["b.txt"]);
    refused(&f);
    restart(&mut f);
    assert_eq!(conflicts(&f.status(&root)), ["b.txt"]);
    refused(&f);
    assert_eq!(resolve(&f, &root, &["b.txt"]), ["b.txt"]);
    restart(&mut f);
    assert_eq!(conflicts(&f.status(&root)), Vec::<String>::new());
    let mine = landed(&f, submit(&f, &root, "mine, resolved"));
    assert_eq!(mine, [("b.txt".to_string(), Some(sha256_hex(b"b, mine"))), ("new.txt".to_string(), Some(sha256_hex(b"n")))]);
}

/// A conflict refuses the whole submit, not only its own path: here the file was set to the
/// other writer's version, so it is no change, and the unrelated file still waits.
pub fn a_conflict_blocks_a_submit_of_other_paths(kind: Kind) {
    let f = Fixture::new(kind);
    let root = edited_on_both_sides(&f);
    std::fs::write(root.join("b.txt"), b"b, theirs").unwrap();
    std::fs::write(root.join("new.txt"), b"n").unwrap();
    let status = f.status(&root);
    let added = vec![("new.txt".to_string(), "added".to_string(), false)];
    assert_eq!((changes(&status), conflicts(&status)), (added, vec!["b.txt".to_string()]), "{status}");
    assert!(refused_submit(&f, &root, "only the new file").contains("b.txt"));
    resolve(&f, &root, &["b.txt"]);
    assert_eq!(landed(&f, submit(&f, &root, "only the new file")), [("new.txt".to_string(), Some(sha256_hex(b"n")))]);
    assert_eq!(tip(&f, "b.txt").unwrap().0, sha256_hex(b"b, theirs"));
}

/// Resolving a path that is not in conflict is an error, and resolves nothing named with it.
pub fn resolving_a_path_not_in_conflict_changes_nothing(kind: Kind) {
    let f = Fixture::new(kind);
    let root = edited_on_both_sides(&f);
    assert!(refused_resolve(&f, &root, &["a.txt"]).contains("not in conflict"));
    assert!(refused_resolve(&f, &root, &["b.txt", "a.txt"]).contains("a.txt is not in conflict"));
    assert_eq!(conflicts(&f.status(&root)), ["b.txt"]);
    assert!(refused_submit(&f, &root, "mine").contains("b.txt"));
}

/// Resolve takes paths from the folder it runs in, with the platform's separator, and refuses
/// one outside the view.
pub fn resolve_takes_paths_from_the_current_folder(kind: Kind) {
    let f = Fixture::new(kind);
    let root = edited_on_both_sides_in_a_folder(&f);
    let d = root.join("d");
    assert!(refused_resolve(&f, &d, &["../../x.txt"]).contains("not a path inside the view"));
    assert_eq!(conflicts(&f.status(&root)), ["d/e/x.txt"]);
    let given = if cfg!(windows) { r"..\d\e\x.txt" } else { "../d/e/x.txt" };
    assert_eq!(resolve(&f, &d, &[given]), ["d/e/x.txt"]);
    let landed = landed(&f, submit(&f, &root, "mine"));
    assert_eq!(landed, [("d/e/x.txt".to_string(), Some(sha256_hex(b"x, mine")))]);
}

/// Resolving an edit deleted while the daemon was down lands the deletion.
pub fn resolving_a_deletion_against_a_change_lands_the_deletion() {
    let mut f = Fixture::new(Kind::Platform);
    let (root, denied) = deleted_while_down_in_an_unlistable_folder(&mut f, None);
    drop(denied);
    assert_eq!(conflicts(&f.status(&root)), ["d/e/f.txt"]);
    resolve(&f, &root, &["d/e/f.txt"]);
    assert_eq!(landed(&f, submit(&f, &root, "drop it")), [("d/e/f.txt".to_string(), None)]);
    assert_eq!((tip(&f, "d/e/f.txt"), tip(&f, "keep.txt").is_some()), (None, true));
}

/// Resolving a file another writer added under a folder the user replaced with a file (N8) lands
/// the user's file, and the folder's files go.
pub fn resolving_a_file_added_under_a_file_made_over_its_folder_lands_the_file() {
    let f = Fixture::new(Kind::Platform);
    f.server.land(0, &[("d/x.txt", Some(b"x")), ("keep.txt", Some(b"k"))]);
    let root = f.view("v", None);
    assert_eq!(std::fs::read(root.join("d/x.txt")).unwrap(), b"x");
    std::fs::remove_dir_all(root.join("d")).unwrap();
    std::fs::write(root.join("d"), b"now a file").unwrap();
    f.server.land(1, &[("d/new.txt", Some(b"theirs"))]);
    json(&f.nuc(&root, &["sync", "--json"]));
    assert_eq!(conflicts(&f.status(&root)), ["d/new.txt"]);
    resolve(&f, &root, &["d/new.txt"]);
    submit(&f, &root, "a file for the folder");
    let tips = (tip(&f, "d").map(|t| t.0), tip(&f, "d/x.txt"), tip(&f, "d/new.txt"), tip(&f, "keep.txt").is_some());
    assert_eq!(tips, (Some(sha256_hex(b"now a file")), None, None, true));
}

/// As above, for a file a sync could not fetch into a folder made here, which the user then
/// replaced with a file.
pub fn resolving_a_missing_file_under_a_file_made_over_its_folder_lands_the_file() {
    let f = Fixture::new(Kind::Platform);
    f.server.land(0, &[("a.txt", Some(b"a"))]);
    let root = f.view("v", None);
    std::fs::create_dir(root.join("new")).unwrap();
    std::fs::write(root.join("new/n.txt"), b"n1").unwrap();
    submit(&f, &root, "a folder");
    f.server.land(2, &[("new/m.txt", Some(b"their content"))]);
    let blob = f.server.blob(&sha256_hex(b"their content"));
    let saved = std::fs::read(&blob).unwrap();
    std::fs::remove_file(&blob).unwrap();
    let report = json(&f.nuc(&root, &["sync", "--json"]));
    assert_eq!(report["failed"][0]["path"], "new/m.txt", "{report}");
    std::fs::remove_dir_all(root.join("new")).unwrap();
    std::fs::write(root.join("new"), b"now a file").unwrap();
    std::fs::write(&blob, saved).unwrap();
    assert_eq!(conflicts(&f.status(&root)), ["new/m.txt"]);
    resolve(&f, &root, &["new/m.txt"]);
    submit(&f, &root, "a file for the folder");
    let tips = (tip(&f, "new").map(|t| t.0), tip(&f, "new/n.txt"), tip(&f, "new/m.txt"));
    assert_eq!(tips, (Some(sha256_hex(b"now a file")), None, None));
}

/// Resolving an edit to a file another writer renamed lands the edit at the old name beside
/// the renamed file.
pub fn resolving_an_edit_renamed_upstream_lands_the_edit() {
    let f = Fixture::new(Kind::Platform);
    f.server.land(0, &[("d/e/f.txt", Some(b"f1\n")), ("keep.txt", Some(b"k"))]);
    let root = f.view("v", None);
    std::fs::write(root.join("d/e/f.txt"), b"f1\nMINE\n").unwrap();
    f.server.land(1, &[("d/e/f.txt", None), ("d/e/g.txt", Some(b"f1\n"))]);
    let denied = Unlistable::new(&root.join("d"));
    json(&f.nuc(&root, &["sync", "--json"]));
    drop(denied);
    assert_eq!(conflicts(&f.status(&root)), ["d/e/f.txt"]);
    resolve(&f, &root, &["d/e/f.txt"]);
    submit(&f, &root, "mine, beside theirs");
    let tips = (tip(&f, "d/e/f.txt").map(|t| t.0), tip(&f, "d/e/g.txt").map(|t| t.0));
    assert_eq!(tips, (Some(sha256_hex(b"f1\nMINE\n")), Some(sha256_hex(b"f1\n"))));
}

/// Edits d/e/x.txt here and upstream, then syncs: d/e/x.txt is in conflict.
fn edited_on_both_sides_in_a_folder(f: &Fixture) -> PathBuf {
    f.server.land(0, &[("d/e/x.txt", Some(b"x1")), ("keep.txt", Some(b"k"))]);
    let root = f.view("v", None);
    std::fs::write(root.join("d/e/x.txt"), b"x, mine").unwrap();
    f.server.land(1, &[("d/e/x.txt", Some(b"x, theirs"))]);
    let report = json(&f.nuc(&root, &["sync", "--json"]));
    assert_eq!(report["conflicts"], serde_json::json!(["d/e/x.txt"]), "{report}");
    root
}

/// A conflict whose folder start could not list, and whose check still fails, is not resolved.
pub fn resolving_an_unverified_conflict_is_refused() {
    let mut f = Fixture::new(Kind::Platform);
    let root = edited_on_both_sides_in_a_folder(&f);
    f.stop();
    let denied = Unlistable::new(&root.join("d/e"));
    ok(&f.nuc_failing(&root, &["status"], "fail-check-unverified=d/e/x.txt"));
    drop(denied);
    assert!(refused_resolve(&f, &root, &["d/e/x.txt"]).contains("cannot be checked"));
    assert_eq!(conflicts(&f.status(&root)), ["d/e/x.txt"]);
}

/// A conflict the view cannot read now is not resolved; once it can, it is.
pub fn resolving_a_conflict_that_cannot_be_read_is_refused() {
    let f = Fixture::new(Kind::Platform);
    let root = edited_on_both_sides_in_a_folder(&f);
    let denied = Unlistable::new(&root.join("d"));
    assert!(refused_resolve(&f, &root, &["d/e/x.txt"]).contains("cannot be checked"));
    drop(denied);
    assert_eq!(conflicts(&f.status(&root)), ["d/e/x.txt"]);
    resolve(&f, &root, &["d/e/x.txt"]);
    assert_eq!(landed(&f, submit(&f, &root, "mine")), [("d/e/x.txt".to_string(), Some(sha256_hex(b"x, mine")))]);
}

/// Killed between resolving two paths: the first is resolved, the second still in conflict.
pub fn a_kill_inside_a_resolve_leaves_each_path_resolved_or_in_conflict() {
    let mut f = Fixture::new(Kind::Platform);
    f.server.land(0, &[("a.txt", Some(b"a1")), ("b.txt", Some(b"b1"))]);
    let root = f.view("v", None);
    std::fs::write(root.join("a.txt"), b"a, mine").unwrap();
    std::fs::write(root.join("b.txt"), b"b, mine").unwrap();
    f.server.land(1, &[("a.txt", Some(b"a, theirs")), ("b.txt", Some(b"b, theirs"))]);
    json(&f.nuc(&root, &["sync", "--json"]));
    let out = f.nuc_failing(&root, &["resolve", "a.txt", "b.txt"], "exit-after-resolve=a.txt");
    assert!(!out.status.success(), "the daemon was not killed");
    f.stop();
    assert_eq!(conflicts(&f.status(&root)), ["b.txt"]);
    let why = refused_submit(&f, &root, "mine");
    assert!(why.contains("b.txt") && !why.contains("a.txt"), "{why}");
    resolve(&f, &root, &["b.txt"]);
    let mine = landed(&f, submit(&f, &root, "mine"));
    assert_eq!(mine, [("a.txt".to_string(), Some(sha256_hex(b"a, mine"))), ("b.txt".to_string(), Some(sha256_hex(b"b, mine")))]);
}

/// The roots in views.sqlite, sorted.
fn registered_roots(f: &Fixture) -> Vec<String> {
    let db = rusqlite::Connection::open(f.home.path().join("views/views.sqlite")).unwrap();
    let mut stmt = db.prepare("SELECT root FROM views ORDER BY root").unwrap();
    stmt.query_map([], |r| r.get(0)).unwrap().map(|r| r.unwrap()).collect()
}

/// The roots in `views/roots.txt`, which the search guard reads instead of views.sqlite.
fn listed_roots(f: &Fixture) -> Vec<String> {
    std::fs::read_to_string(f.home.path().join("views/roots.txt")).unwrap().lines().map(String::from).collect()
}

/// A view killed after the roots file lists it and before its row is written: the file lists
/// one root more than the registry, never one fewer, until the next daemon rewrites it.
pub fn a_view_killed_before_its_row_is_written_stays_listed_until_restart() {
    let mut f = Fixture::new(Kind::Platform);
    f.server.land(0, &[("a.txt", Some(b"a"))]);
    f.view("kept", None);
    let root = f.dir("v").to_string_lossy().into_owned();
    let work = f.work.path().to_path_buf();
    let out = f.nuc_failing(&work, &["view", &root], "exit-before-view-row");
    assert!(!out.status.success(), "the daemon was not killed");
    let (registered, listed) = (registered_roots(&f), listed_roots(&f));
    assert_eq!(registered.len(), 1, "{registered:?}");
    assert!(listed.len() == 2 && registered.iter().all(|r| listed.contains(r)), "{listed:?} against {registered:?}");
    json(&f.nuc(f.work.path(), &["views", "--json"]));
    assert_eq!(listed_roots(&f), registered_roots(&f));
}

/// An unview killed after its row is gone and before the roots file is rewritten.
pub fn an_unview_killed_after_its_row_is_gone_stays_listed_until_restart() {
    let mut f = Fixture::new(Kind::Platform);
    f.server.land(0, &[("a.txt", Some(b"a"))]);
    let root = f.view("v", None).to_string_lossy().into_owned();
    let listed = listed_roots(&f);
    assert_eq!(listed, registered_roots(&f));
    let work = f.work.path().to_path_buf();
    let out = f.nuc_failing(&work, &["unview", &root], "exit-after-view-row-gone");
    assert!(!out.status.success(), "the daemon was not killed");
    assert_eq!((registered_roots(&f), listed_roots(&f)), (vec![], listed));
    json(&f.nuc(f.work.path(), &["views", "--json"]));
    assert_eq!(listed_roots(&f), Vec::<String>::new());
}

/// The view's touched rows, sorted.
fn touched_rows(f: &Fixture) -> Vec<String> {
    let db = rusqlite::Connection::open(f.home.path().join("views/views.sqlite")).unwrap();
    let mut stmt = db.prepare("SELECT path FROM touched ORDER BY path").unwrap();
    stmt.query_map([], |r| r.get(0)).unwrap().map(|r| r.unwrap()).collect()
}

/// Writes each (path, contents) into the view, making its folders.
fn write_all(root: &Path, files: &[(&str, &str)]) {
    for (path, contents) in files {
        let full = root.join(path);
        std::fs::create_dir_all(full.parent().unwrap()).unwrap();
        std::fs::write(full, contents).unwrap();
    }
}

/// Untracked paths a `.gitignore` matches are no changes, and an ignored folder made here is not
/// walked, at status or at start. As in git, a tracked file a rule matches is still a change, and
/// a negation re-includes. No `.gitignore` is placed to be read.
pub fn ignored_paths_the_base_lacks_are_not_changes(kind: Kind) {
    let mut f = Fixture::new(kind);
    let gitignore = b"[Ll]ibrary/\n[Oo]bj/\n[Tt]emp/\n*.csproj\n!Keep.csproj\nScreenshots/\n";
    f.server.land(
        0,
        &[
            (".gitignore", Some(gitignore)),
            ("Screenshots/a.png", Some(b"a")),
            ("Tracked.csproj", Some(b"t")),
            ("Tools/x/.gitignore", Some(b"bin/\n")),
            ("Tools/x/src.cs", Some(b"s")),
        ],
    );
    let root = f.view("v", None);
    // The plain double hashes the whole disk at every command, so only ProjFS gets Unity's size.
    let count = if kind == Kind::Platform { 60_000 } else { 300 };
    for i in 0..count {
        let dir = root.join(format!("Library/d{}", i / 100));
        if i % 100 == 0 {
            std::fs::create_dir_all(&dir).unwrap();
        }
        std::fs::write(dir.join(format!("f{i}")), b"x").unwrap();
    }
    let ignored = [
        ("obj/b", "b"),
        ("Temp/x", "x"),
        ("Gen.csproj", "g"),
        ("Tools/x/bin/out.dll", "o"),
        ("Tools/x/obj/c", "c"),
        ("Screenshots/new.png", "n"),
    ];
    write_all(&root, &ignored);
    // A walk into Library would fail here; the plain double lists everything itself, so cannot.
    let _denied = (kind == Kind::Platform).then(|| Unlistable::new(&root.join("Library")));
    // The first status also forgets each file ProjFS reported written into the ignored folders.
    let timed = || {
        let started = std::time::Instant::now();
        let status = f.status(&root);
        assert_eq!((changes(&status), failed_paths(&status)), (vec![], vec![]), "{status}");
        started.elapsed()
    };
    let (first, then) = (timed(), timed());
    eprintln!("status beside {count} ignored files under Library: {first:?}, then {then:?}");
    if kind == Kind::Platform {
        assert!(first < std::time::Duration::from_secs(20) && then < std::time::Duration::from_secs(2), "{first:?}, {then:?}");
    }
    assert!(refused_submit(&f, &root, "nothing").contains("nothing to submit"));
    let rows = touched_rows(&f);
    assert!(rows.contains(&"Library".to_string()) && !rows.iter().any(|p| p.starts_with("Library/")), "{rows:?}");
    if kind == Kind::Platform {
        assert!(!on_disk(&root, ".gitignore") && !on_disk(&root, "Tools/x/.gitignore"), "a .gitignore was placed");
    }

    f.stop();
    // ProjFS refuses writes while no provider runs; the start-up walk must find this edit.
    if kind == Kind::Plain {
        write_all(&root, &[("Screenshots/a.png", "a2")]);
    }
    f.start();
    ok(&f.nuc(f.work.path(), &["views", "--json"]));
    let rows = touched_rows(&f);
    assert!(!rows.iter().any(|p| p.starts_with("Library/")), "the start-up walk went into Library: {rows:?}");
    if kind == Kind::Platform {
        // Library is touched already, so a walk failing on it shows only in the log.
        let log = std::fs::read_to_string(f.home.path().join("daemon.log")).unwrap();
        assert!(!log.contains(": checking Library"), "the start-up walk went into Library");
    }
    if kind == Kind::Plain {
        assert!(rows.contains(&"Screenshots/a.png".to_string()), "{rows:?}");
    }

    write_all(&root, &[("Screenshots/a.png", "a2"), ("Tracked.csproj", "t2"), ("Keep.csproj", "k")]);
    let status = f.status(&root);
    let expected = vec![
        ("Keep.csproj".to_string(), "added".to_string(), false),
        ("Screenshots/a.png".into(), "modified".into(), false),
        ("Tracked.csproj".into(), "modified".into(), false),
    ];
    assert_eq!((changes(&status), failed_paths(&status)), (expected, vec![]), "{status}");
    let mine = landed(&f, submit(&f, &root, "tracked files"));
    let paths: Vec<&str> = mine.iter().map(|(p, _)| p.as_str()).collect();
    assert_eq!(paths, ["Keep.csproj", "Screenshots/a.png", "Tracked.csproj"]);
}

/// A `.gitignore` edit counts at the next status, with no restart: the files of a folder made
/// here that it stops ignoring show as added.
pub fn a_gitignore_edit_un_ignoring_a_folder_shows_its_files(kind: Kind) {
    let f = Fixture::new(kind);
    f.server.land(0, &[(".gitignore", Some(b"Library/\n*.log\n")), ("a.txt", Some(b"a"))]);
    let root = f.view("v", None);
    write_all(&root, &[("Library/a", "a"), ("Library/sub/b", "b"), ("Library/x.log", "x")]);
    assert_eq!(changes(&f.status(&root)), []);
    std::fs::write(root.join(".gitignore"), b"*.log\n").unwrap();
    let expected = vec![
        (".gitignore".to_string(), "modified".to_string(), false),
        ("Library/a".into(), "added".into(), false),
        ("Library/sub/b".into(), "added".into(), false),
    ];
    assert_eq!(changes(&f.status(&root)), expected);
}

/// Ignored files the base lacks are no unsubmitted changes, so unview needs no --force.
pub fn unview_leaves_ignored_files_without_force(kind: Kind) {
    let f = Fixture::new(kind);
    f.server.land(0, &[(".gitignore", Some(b"Library/\nobj/\n")), ("a.txt", Some(b"a"))]);
    let root = f.view("v", None);
    write_all(&root, &[("Library/a", "a"), ("obj/b", "b")]);
    ok(&f.nuc(f.work.path(), &["unview", &root.to_string_lossy()]));
    assert_eq!(std::fs::read(root.join("Library/a")).unwrap(), b"a");
    assert_eq!(std::fs::read(root.join("obj/b")).unwrap(), b"b");
    assert!(!root.join(".nuc").join("view").exists());
    assert_eq!(json(&f.nuc(f.work.path(), &["views", "--json"])).as_array().unwrap().len(), 0);
}

/// Whether `dir` lists `name`. Under a stopped ProjFS root a lookup of a missing name fails
/// with 369, so `exists()` would read false either way.
fn lists(dir: &Path, name: &str) -> bool {
    std::fs::read_dir(dir).unwrap().filter_map(|e| e.ok()).any(|e| e.file_name().eq_ignore_ascii_case(name))
}

/// Platform only: a daemon whose cwd is a view would hold it open after unview.
pub fn unview_releases_the_folder_while_its_daemon_runs(kind: Kind) {
    assert_eq!(kind, Kind::Platform, "a plain daemon runs in the test process");
    let mut f = Fixture::new(kind);
    f.server.land(0, &[("a.txt", Some(b"a"))]);
    let root = f.view("views/v", None);
    f.stop();
    ok(&f.nuc(&root, &["status"]));
    let info: nuc::daemon::DaemonInfo =
        serde_json::from_str(&std::fs::read_to_string(f.home.path().join("daemon.json")).unwrap()).unwrap();
    assert_eq!(std::fs::read(root.join("a.txt")).unwrap(), b"a");
    ok(&f.nuc(f.work.path(), &["unview", &root.to_string_lossy()]));
    let moved = f.dir("views/moved");
    std::fs::rename(&root, &moved).unwrap();
    // Not remove_dir_all: std's fails with 369 under a stopped ProjFS root holding a hydrated
    // file, where rm -rf, shutil.rmtree and Remove-Item succeed.
    std::fs::remove_file(moved.join("a.txt")).unwrap();
    std::fs::remove_dir(&moved).unwrap();
    std::fs::remove_dir(f.dir("views")).unwrap();
    let ping = nuc::daemon::DaemonClient::connect(f.home.path()).is_some();
    let now: nuc::daemon::DaemonInfo =
        serde_json::from_str(&std::fs::read_to_string(f.home.path().join("daemon.json")).unwrap()).unwrap();
    assert!(ping && now.pid == info.pid, "the daemon {} should still run", info.pid);
}

/// Platform only: a sync that places a file in a folder made here stages it in .nuc/tmp.
pub fn unview_leaves_no_marker_folder_after_a_sync_placed_files(kind: Kind) {
    assert_eq!(kind, Kind::Platform, "the plain backend keeps its own state in .nuc");
    let f = Fixture::new(kind);
    f.server.land(0, &[("a.txt", Some(b"a"))]);
    let root = f.view("v", None);
    write_all(&root, &[("new/n.txt", "n1")]);
    let answer = json(&f.nuc(&root, &["submit", "-m", "a folder", "--json"]));
    assert_eq!(answer["result"], "landed", "{answer}");
    f.server.land(2, &[("new/n.txt", Some(b"n2"))]);
    ok(&f.nuc(&root, &["sync"]));
    assert_eq!(std::fs::read(root.join("new/n.txt")).unwrap(), b"n2");
    assert!(lists(&root.join(".nuc"), "tmp"), "the sync staged nothing, so this proves nothing");
    ok(&f.nuc(f.work.path(), &["unview", &root.to_string_lossy()]));
    assert!(!lists(&root, ".nuc"));
    assert_eq!(std::fs::read(root.join("new/n.txt")).unwrap(), b"n2");
}

/// A stash holding files is the user's old bytes from an unfinished swap, so unview keeps it.
pub fn unview_keeps_a_stash_holding_files(kind: Kind) {
    let f = Fixture::new(kind);
    f.server.land(0, &[("a.txt", Some(b"a"))]);
    let root = f.view("v", None);
    write_all(&root, &[(".nuc/stash/old", "user bytes"), (".nuc/tmp/half", "staged")]);
    ok(&f.nuc(f.work.path(), &["unview", &root.to_string_lossy()]));
    let marker = root.join(".nuc");
    assert_eq!(std::fs::read(marker.join("stash/old")).unwrap(), b"user bytes");
    assert!(!lists(&marker, "tmp") && !lists(&marker, "view"));
}

/// A forced unview of a view that failed to start runs no status, yet still empties .nuc/tmp.
pub fn a_forced_unview_of_a_view_that_failed_to_start_empties_tmp(kind: Kind) {
    let mut f = Fixture::new(kind);
    f.server.land(0, &[("a.txt", Some(b"a"))]);
    let root = f.view("v", None);
    f.stop();
    let marker = root.join(".nuc");
    // A sync to resume from a tree the server does not have.
    let id = std::fs::read_to_string(marker.join("view")).unwrap().trim().to_string();
    let db = rusqlite::Connection::open(f.home.path().join("views/views.sqlite")).unwrap();
    db.execute("UPDATE views SET moving_from=99 WHERE id=?1", [&id]).unwrap();
    drop(db);
    f.start();
    let views = json(&f.nuc(f.work.path(), &["views", "--json"]));
    assert_eq!(views[0]["running"], false, "{views}");
    write_all(&marker, &[("tmp/half", "staged")]);
    ok(&f.nuc(f.work.path(), &["unview", &root.to_string_lossy(), "--force"]));
    match kind {
        Kind::Platform => assert!(!lists(&root, ".nuc")),
        Kind::Plain => assert!(!lists(&marker, "tmp") && !lists(&marker, "view")),
    }
}

/// Platform only: the daemon runs in its home, so a relative `NUC_HOME` handed on as given would
/// name a folder inside that home.
pub fn a_relative_home_reaches_the_daemon_it_starts(kind: Kind) {
    assert_eq!(kind, Kind::Platform, "a plain daemon runs in the test process");
    let f = Fixture::new(kind);
    f.server.land(0, &[("a.txt", Some(b"a"))]);
    let (parent, home) = (f.home.path().parent().unwrap(), Path::new(f.home.path().file_name().unwrap()));
    let root = f.dir("v");
    let info = json(&nuc(home, parent, Some(&f.server.addr), &["view", &root.to_string_lossy(), "--json"]));
    assert_eq!(info["running"], true, "{info}");
    assert!(f.home.path().join("daemon.json").exists());
    assert_eq!(std::fs::read(root.join("a.txt")).unwrap(), b"a");
}

/// What a `.gitignore` change un-ignores shows at the next status with no restart, also where
/// no touch is left to show it: a file in a base folder, a new file in a base folder a rule
/// matched, a folder the start-up walk skipped. A `.gitignore` a sync changes counts the same.
pub fn a_gitignore_change_shows_what_it_un_ignores_anywhere(kind: Kind) {
    let mut f = Fixture::new(kind);
    let first = f.server.land(
        0,
        &[
            (".gitignore", Some(b"*.log\nShots/\nobj/\n")),
            ("Shots/a.png", Some(b"a")),
            ("sub/.gitignore", Some(b"*.tmp\n")),
            ("sub/b.txt", Some(b"b")),
        ],
    );
    let root = f.view("v", None);
    write_all(&root, &[("x.log", "x"), ("keep.log", "k"), ("sub/y.log", "y"), ("sub/z.tmp", "z"), ("Shots/new.png", "n")]);
    if kind == Kind::Plain {
        // ProjFS refuses writes while no provider runs.
        f.stop();
        write_all(&root, &[("obj/b", "b")]);
        f.start();
    }
    if kind == Kind::Platform {
        // Opening it makes a placeholder whose bytes are still the provider's.
        std::fs::metadata(root.join("sub/.gitignore")).unwrap();
    }
    assert_eq!(changes(&f.status(&root)), []);
    if kind == Kind::Platform {
        assert!(unread_placeholder(&root, "sub/.gitignore"), "reading sub/.gitignore hydrated it");
    }

    f.server.land(first, &[("sub/.gitignore", Some(b"#\n"))]);
    ok(&f.nuc(&root, &["sync"]));
    assert_eq!(changes(&f.status(&root)), [("sub/z.tmp".to_string(), "added".to_string(), false)]);

    std::fs::write(root.join(".gitignore"), b"x.log\n").unwrap();
    let mut expected = vec![
        (".gitignore".to_string(), "modified".to_string(), false),
        ("Shots/new.png".into(), "added".into(), false),
        ("keep.log".into(), "added".into(), false),
        ("sub/y.log".into(), "added".into(), false),
        ("sub/z.tmp".into(), "added".into(), false),
    ];
    if kind == Kind::Plain {
        expected.push(("obj/b".into(), "added".into(), false));
        expected.sort();
    }
    assert_eq!(changes(&f.status(&root)), expected);
}

/// A second edit to a `.gitignore` that is still modified un-ignores more: each touch walks again.
pub fn a_second_gitignore_edit_shows_what_it_un_ignores(kind: Kind) {
    let f = Fixture::new(kind);
    f.server.land(0, &[(".gitignore", Some(b"*.log\n*.tmp\n")), ("a.txt", Some(b"a"))]);
    let root = f.view("v", None);
    write_all(&root, &[("x.log", "x"), ("y.tmp", "y")]);
    assert_eq!(changes(&f.status(&root)), []);
    std::fs::write(root.join(".gitignore"), b"*.log\n").unwrap();
    let gitignore = (".gitignore".to_string(), "modified".to_string(), false);
    let y = ("y.tmp".to_string(), "added".to_string(), false);
    assert_eq!(changes(&f.status(&root)), [gitignore.clone(), y.clone()]);
    std::fs::write(root.join(".gitignore"), b"#\n").unwrap();
    assert_eq!(changes(&f.status(&root)), [gitignore, ("x.log".to_string(), "added".to_string(), false), y]);
}

/// A tracked file cut to nothing is a change.
pub fn a_file_cut_to_nothing_is_modified(kind: Kind) {
    let f = Fixture::new(kind);
    f.server.land(0, &[("a.txt", Some(b"a"))]);
    let root = f.view("v", None);
    std::fs::write(root.join("a.txt"), b"").unwrap();
    assert_eq!(changes(&f.status(&root)), [("a.txt".to_string(), "modified".to_string(), false)]);
}

const LEDGER_ATTRIBUTES: &[u8] = b".coord/prov.jsonl merge=union\n.coord/events.md merge=union\n";

fn append(root: &Path, path: &str, row: &str) {
    let mut bytes = std::fs::read(root.join(path)).unwrap();
    bytes.extend_from_slice(row.as_bytes());
    std::fs::write(root.join(path), bytes).unwrap();
}

/// Two views append to `merge=union` ledgers and submit in turn: the second landing is union
/// merged by the server, and holds both rows.
pub fn union_ledgers_appended_by_two_views_land_with_both_rows(kind: Kind) {
    let f = Fixture::new(kind);
    let ledgers = [(".coord/prov.jsonl", "p0\n"), (".coord/events.md", "e0\n")];
    f.server.land(0, &[(".gitattributes", Some(LEDGER_ATTRIBUTES)), (ledgers[0].0, Some(b"p0\n")), (ledgers[1].0, Some(b"e0\n"))]);
    let (a, b) = (f.view("a", None), f.view("b", None));
    for (path, _) in ledgers {
        append(&a, path, "a\n");
        append(&b, path, "b\n");
    }
    submit(&f, &a, "a's rows");
    let answer = json(&f.nuc(&b, &["submit", "-m", "b's rows", "--json"]));
    assert_eq!(answer["result"], "landed", "{answer}");
    let mut merged: Vec<String> = serde_json::from_value(answer["landed"]["union_merged"].clone()).unwrap();
    merged.sort();
    assert_eq!(merged, [".coord/events.md", ".coord/prov.jsonl"]);
    for (path, first) in ledgers {
        let both = format!("{first}a\nb\n");
        assert_eq!(tip(&f, path).map(|t| t.0), Some(sha256_hex(both.as_bytes())), "{path}");
        assert_eq!(std::fs::read_to_string(b.join(path)).unwrap(), both, "{path}");
    }
    assert_eq!(changes(&f.status(&b)), []);
}

/// A submit refused over another path forces a sync. That sync union merges the ledger both
/// sides appended to, so resolving the other path and submitting again keeps every row.
pub fn a_union_ledger_is_merged_by_the_sync_a_refused_submit_needs(kind: Kind) {
    let f = Fixture::new(kind);
    let ledger = ".coord/prov.jsonl";
    f.server.land(0, &[(".gitattributes", Some(LEDGER_ATTRIBUTES)), (ledger, Some(b"p0\n")), ("other.txt", Some(b"o"))]);
    let (a, b) = (f.view("a", None), f.view("b", None));
    append(&a, ledger, "a\n");
    std::fs::write(a.join("other.txt"), b"o, a").unwrap();
    submit(&f, &a, "a's row");
    append(&b, ledger, "b\n");
    std::fs::write(b.join("other.txt"), b"o, b").unwrap();
    let out = f.nuc(&b, &["submit", "-m", "b's row", "--json"]);
    assert!(!out.status.success());
    let answer: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(answer["refusal"]["error"], "moved", "{answer}");

    let report = json(&f.nuc(&b, &["sync", "--json"]));
    // As a session does: every conflict resolved as it stands, then submitted.
    for path in report["conflicts"].as_array().unwrap() {
        ok(&f.nuc(&b, &["resolve", path.as_str().unwrap()]));
    }
    submit(&f, &b, "b's row, again");
    assert_eq!(tip(&f, ledger).map(|t| t.0), Some(sha256_hex(b"p0\nb\na\n")));
    assert_eq!((report["union_merged"].clone(), report["conflicts"].clone()), (serde_json::json!([ledger]), serde_json::json!(["other.txt"])), "{report}");
    assert_eq!(tip(&f, "other.txt").map(|t| t.0), Some(sha256_hex(b"o, b")));
}

/// Only what git would union merge is: a binary file, a file removed here, and a path a deeper
/// `.gitattributes` takes out of `merge=union` stay conflicts.
pub fn what_git_would_not_union_merge_stays_a_conflict(kind: Kind) {
    let f = Fixture::new(kind);
    f.server.land(
        0,
        &[
            (".gitattributes", Some(b"*.ledger merge=union\n")),
            ("sub/.gitattributes", Some(b"x.ledger -merge\n")),
            ("ok.ledger", Some(b"0\n")),
            ("bin.ledger", Some(b"0\0\n")),
            ("gone.ledger", Some(b"0\n")),
            ("sub/x.ledger", Some(b"0\n")),
        ],
    );
    let root = f.view("v", None);
    for path in ["ok.ledger", "bin.ledger", "sub/x.ledger"] {
        append(&root, path, "mine\n");
    }
    std::fs::remove_file(root.join("gone.ledger")).unwrap();
    f.server.land(1, &[("ok.ledger", Some(b"0\ntheirs\n")), ("bin.ledger", Some(b"0\0\ntheirs\n")), ("gone.ledger", Some(b"0\ntheirs\n")), ("sub/x.ledger", Some(b"0\ntheirs\n"))]);
    let report = json(&f.nuc(&root, &["sync", "--json"]));
    let mut conflicts: Vec<String> = serde_json::from_value(report["conflicts"].clone()).unwrap();
    conflicts.sort();
    assert_eq!(conflicts, ["bin.ledger", "gone.ledger", "sub/x.ledger"], "{report}");
    assert_eq!(report["union_merged"], serde_json::json!(["ok.ledger"]), "{report}");
    assert_eq!(std::fs::read(root.join("ok.ledger")).unwrap(), b"0\nmine\ntheirs\n");
    assert_eq!(std::fs::read(root.join("sub/x.ledger")).unwrap(), b"0\nmine\n");
    assert!(changes(&f.status(&root)).contains(&("ok.ledger".to_string(), "modified".to_string(), false)));
}

const EOL_ATTRIBUTES: &[u8] = b"* text=auto\n*.meta text eol=lf\n.coord/prov.jsonl merge=union\n";

/// What `git add` stores for `bytes` at `path` in a scratch repo holding `attributes` as its
/// `.gitattributes` and `base` in its index, with `core.autocrlf=false`.
fn git_stores(attributes: &[u8], path: &str, base: Option<&[u8]>, bytes: &[u8]) -> Vec<u8> {
    git_stores_over(None, attributes, path, base, bytes)
}

/// The same with `staged` as the index's `.gitattributes`, unlike the one on disk.
fn git_stores_over(staged: Option<&[u8]>, attributes: &[u8], path: &str, base: Option<&[u8]>, bytes: &[u8]) -> Vec<u8> {
    let repo = tempfile::tempdir().unwrap();
    let git = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .args(["-c", "core.autocrlf=false", "-c", "core.ignorecase=true", "-c", "core.safecrlf=false", "-c", "core.attributesFile="])
            .args(args)
            .current_dir(repo.path())
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        out.stdout
    };
    git(&["init", "-q", "."]);
    if let Some(staged) = staged {
        std::fs::write(repo.path().join(".gitattributes"), staged).unwrap();
        git(&["add", "--", ".gitattributes"]);
    }
    std::fs::write(repo.path().join(".gitattributes"), attributes).unwrap();
    let at = repo.path().join(path);
    std::fs::create_dir_all(at.parent().unwrap()).unwrap();
    if let Some(base) = base {
        std::fs::write(&at, base).unwrap();
        let sha = String::from_utf8(git(&["hash-object", "-w", "--no-filters", path])).unwrap();
        git(&["update-index", "--add", "--cacheinfo", &format!("100644,{},{path}", sha.trim())]);
    }
    std::fs::write(&at, bytes).unwrap();
    git(&["add", "--", path]);
    git(&["cat-file", "-p", &format!(":{path}")])
}

/// A tool that saves CRLF (Python text mode on Windows) changes nothing git would store, so
/// status is clean; an edit saved CRLF lands what `git add` would store, CRLF kept where the
/// base already held it (git's safer autocrlf) and dropped where `eol=lf` says.
pub fn line_endings_follow_gitattributes_at_status_and_submit(kind: Kind) {
    let f = Fixture::new(kind);
    let base: [(&str, &[u8]); 4] = [("a.txt", b"x\ny\n"), ("b.meta", b"m\n"), ("crlf.txt", b"c\r\nd\r\n"), ("x.meta", b"q\r\n")];
    let mut files: Vec<(&str, Option<&[u8]>)> = vec![(".gitattributes", Some(EOL_ATTRIBUTES))];
    files.extend(base.iter().map(|(p, b)| (*p, Some(*b))));
    f.server.land(0, &files);
    let root = f.view("v", None);
    std::fs::write(root.join("a.txt"), b"x\r\ny\r\n").unwrap();
    std::fs::write(root.join("b.meta"), b"m\r\n").unwrap();
    assert_eq!(changes(&f.status(&root)), []);

    let edits: [(&str, &[u8]); 5] =
        [("a.txt", b"x\r\nz\r\n"), ("crlf.txt", b"c\r\ne\r\n"), ("x.meta", b"q\r\nr\r\n"), ("new.txt", b"n\r\n"), ("new.bin", b"\0\r\n")];
    for (path, bytes) in edits {
        std::fs::write(root.join(path), bytes).unwrap();
    }
    let m = |p: &str, c: &str| (p.to_string(), c.to_string(), false);
    assert_eq!(
        changes(&f.status(&root)),
        [m("a.txt", "modified"), m("crlf.txt", "modified"), m("new.bin", "added"), m("new.txt", "added"), m("x.meta", "modified")]
    );
    submit(&f, &root, "saved with CRLF");
    let landed: [(&str, &[u8]); 5] = [("a.txt", b"x\nz\n"), ("crlf.txt", b"c\r\ne\r\n"), ("x.meta", b"q\nr\n"), ("new.txt", b"n\n"), ("new.bin", b"\0\r\n")];
    for ((path, bytes), (_, expected)) in edits.iter().zip(landed) {
        let before = base.iter().find(|(p, _)| p == path).map(|(_, b)| *b);
        assert_eq!(git_stores(EOL_ATTRIBUTES, path, before, bytes), expected, "{path}: git");
        assert_eq!(tip(&f, path).map(|t| t.0), Some(sha256_hex(expected)), "{path}");
    }
    assert_eq!(changes(&f.status(&root)), []);
}

/// A file rewritten with CRLF and nothing else is unchanged, so an upstream change to it
/// arrives as to any clean file instead of conflicting.
pub fn a_line_ending_rewrite_takes_an_upstream_change(kind: Kind) {
    let f = Fixture::new(kind);
    f.server.land(0, &[(".gitattributes", Some(EOL_ATTRIBUTES)), ("a.txt", Some(b"x\ny\n"))]);
    let root = f.view("v", None);
    std::fs::write(root.join("a.txt"), b"x\r\ny\r\n").unwrap();
    assert_eq!(changes(&f.status(&root)), []);
    f.server.land(1, &[("a.txt", Some(b"x\ny\nw\n"))]);
    let report = json(&f.nuc(&root, &["sync", "--json"]));
    assert_eq!((report["updated"].clone(), report["conflicts"].clone()), (serde_json::json!(["a.txt"]), serde_json::json!([])), "{report}");
    assert_eq!(std::fs::read(root.join("a.txt")).unwrap(), b"x\ny\nw\n");
    assert_eq!(changes(&f.status(&root)), []);
}

/// A `merge=union` ledger one view saved with CRLF is merged as git would merge what it
/// commits, and the view then holds the landed version, not its own rows alone.
pub fn a_union_ledger_saved_with_crlf_is_merged(kind: Kind) {
    let f = Fixture::new(kind);
    let ledger = ".coord/prov.jsonl";
    f.server.land(0, &[(".gitattributes", Some(EOL_ATTRIBUTES)), (ledger, Some(b"p0\n"))]);
    let (a, b) = (f.view("a", None), f.view("b", None));
    append(&a, ledger, "a\n");
    std::fs::write(b.join(ledger), b"p0\r\nb\r\n").unwrap();
    submit(&f, &a, "a's row");
    let answer = json(&f.nuc(&b, &["submit", "-m", "b's row", "--json"]));
    assert_eq!(answer["result"], "landed", "{answer}");
    assert_eq!(tip(&f, ledger).map(|t| t.0), Some(sha256_hex(b"p0\na\nb\n")));
    assert_eq!(std::fs::read(b.join(ledger)).unwrap(), b"p0\na\nb\n");
    assert_eq!(changes(&f.status(&b)), []);

    // The same through a sync: b saves CRLF again, a lands first.
    append(&a, ledger, "a2\n");
    std::fs::write(b.join(ledger), b"p0\r\na\r\nb\r\nb2\r\n").unwrap();
    submit(&f, &a, "a's second row");
    let report = json(&f.nuc(&b, &["sync", "--json"]));
    assert_eq!((report["union_merged"].clone(), report["conflicts"].clone()), (serde_json::json!([ledger]), serde_json::json!([])), "{report}");
    // Ours first, as a sync's union merge puts them.
    assert_eq!(std::fs::read(b.join(ledger)).unwrap(), b"p0\na\nb\nb2\na2\n");
}

/// A file a CRLF rewrite left clean is checked again when a `.gitattributes` edit can make it a
/// change, as git compares every file against the rules it holds now.
pub fn an_attributes_edit_reaches_a_file_found_clean(kind: Kind) {
    let f = Fixture::new(kind);
    f.server.land(0, &[(".gitattributes", Some(b"* text=auto\n")), ("a.txt", Some(b"x\ny\n"))]);
    let root = f.view("v", None);
    std::fs::write(root.join("a.txt"), b"x\r\ny\r\n").unwrap();
    assert_eq!(changes(&f.status(&root)), []);
    std::fs::write(root.join(".gitattributes"), b"* -text\n").unwrap();
    let m = |p: &str, c: &str| (p.to_string(), c.to_string(), false);
    assert_eq!(changes(&f.status(&root)), [m(".gitattributes", "modified"), m("a.txt", "modified")]);
    submit(&f, &root, "binary now");
    assert_eq!(git_stores(b"* -text\n", "a.txt", Some(b"x\ny\n"), b"x\r\ny\r\n"), b"x\r\ny\r\n");
    assert_eq!(tip(&f, "a.txt").map(|t| t.0), Some(sha256_hex(b"x\r\ny\r\n")));
    assert_eq!(changes(&f.status(&root)), []);
}

/// The same when the `.gitattributes` edit arrives by sync.
pub fn an_upstream_attributes_change_reaches_a_file_found_clean(kind: Kind) {
    let f = Fixture::new(kind);
    f.server.land(0, &[(".gitattributes", Some(b"* text=auto\n")), ("a.txt", Some(b"x\ny\n")), ("b.txt", Some(b"p\n"))]);
    let root = f.view("v", None);
    std::fs::write(root.join("a.txt"), b"x\r\ny\r\n").unwrap();
    std::fs::write(root.join("b.txt"), b"p\r\n").unwrap();
    assert_eq!(changes(&f.status(&root)), []);
    f.server.land(1, &[(".gitattributes", Some(b"* -text\n")), ("a.txt", Some(b"x\ny\nw\n"))]);
    let report = json(&f.nuc(&root, &["sync", "--json"]));
    assert_eq!(report["conflicts"], serde_json::json!([]), "{report}");
    assert_eq!(std::fs::read(root.join("a.txt")).unwrap(), b"x\ny\nw\n");
    assert_eq!(changes(&f.status(&root)), [("b.txt".to_string(), "modified".to_string(), false)]);
    submit(&f, &root, "b as saved");
    assert_eq!(tip(&f, "b.txt").map(|t| t.0), Some(sha256_hex(b"p\r\n")));
}

/// A submit lands a deleted `.gitattributes` with the edits beside it, as `git add -A` does,
/// so its rules no longer apply to them.
pub fn a_deleted_gitattributes_no_longer_converts(kind: Kind) {
    let f = Fixture::new(kind);
    f.server.land(0, &[(".gitattributes", Some(b"* text=auto\n")), ("a.txt", Some(b"x\ny\n"))]);
    let root = f.view("v", None);
    std::fs::remove_file(root.join(".gitattributes")).unwrap();
    std::fs::write(root.join("a.txt"), b"x\r\nz\r\n").unwrap();
    let m = |p: &str, c: &str| (p.to_string(), c.to_string(), false);
    assert_eq!(changes(&f.status(&root)), [m(".gitattributes", "removed"), m("a.txt", "modified")]);
    submit(&f, &root, "no attributes");
    assert_eq!(tip(&f, "a.txt").map(|t| t.0), Some(sha256_hex(b"x\r\nz\r\n")));
    assert_eq!(tip(&f, ".gitattributes"), None);
}

/// A CRLF rewrite a sync could not replace still holds the older version, so it is brought up
/// to the base once it can be, not taken for an edit made while behind.
pub fn a_line_ending_rewrite_left_behind_is_updated(kind: Kind) {
    let f = Fixture::new(kind);
    f.server.land(0, &[(".gitattributes", Some(b"* text=auto\n")), ("a.txt", Some(b"x\ny\n"))]);
    let root = f.view("v", None);
    std::fs::write(root.join("a.txt"), b"x\r\ny\r\n").unwrap();
    assert_eq!(changes(&f.status(&root)), []);
    let held = f.hold_open(&root, "a.txt");
    f.server.land(1, &[("a.txt", Some(b"x\ny\nw\n"))]);
    let report = json(&f.nuc(&root, &["sync", "--json"]));
    assert_eq!(report["failed"][0]["path"], "a.txt", "{report}");
    drop(held);
    let status = f.status(&root);
    assert_eq!((changes(&status), conflicts(&status), behind(&status)), (vec![], vec![], vec![]), "{status}");
    assert_eq!(std::fs::read(root.join("a.txt")).unwrap(), b"x\ny\nw\n");
}

/// A `.gitattributes` a sync could not replace still holds the older rules, and a submit applies
/// those, as `git add` reads the working tree's file before the index's.
pub fn a_gitattributes_left_behind_keeps_its_rules(kind: Kind) {
    let f = Fixture::new(kind);
    let (old, new): (&[u8], &[u8]) = (b"* text=auto\n", b"* -text\n");
    f.server.land(0, &[(".gitattributes", Some(old)), ("a.txt", Some(b"x\ny\n"))]);
    let root = f.view("v", None);
    assert_eq!(std::fs::read(root.join(".gitattributes")).unwrap(), old);
    let held = match f.kind {
        Kind::Plain => f.hold_open(&root, ".gitattributes"),
        Kind::Platform => open_sharing_reads(&root.join(".gitattributes")),
    };
    f.server.land(1, &[(".gitattributes", Some(new))]);
    let report = json(&f.nuc(&root, &["sync", "--json"]));
    assert_eq!(report["failed"][0]["path"], ".gitattributes", "{report}");
    std::fs::write(root.join("a.txt"), b"x\r\nz\r\n").unwrap();
    let status = f.status(&root);
    let a = ("a.txt".to_string(), "modified".to_string(), false);
    assert_eq!((changes(&status), behind(&status)), (vec![a], vec![".gitattributes".to_string()]), "{status}");
    submit(&f, &root, "saved with CRLF");
    drop(held);
    assert_eq!(git_stores_over(Some(new), old, "a.txt", Some(b"x\ny\n"), b"x\r\nz\r\n"), b"x\nz\n");
    assert_eq!(tip(&f, "a.txt").map(|t| t.0), Some(sha256_hex(b"x\nz\n")));
    assert_eq!(tip(&f, ".gitattributes").map(|t| t.0), Some(sha256_hex(new)));
}

/// Keeps a sync from reading `path` until the guard drops: held with no sharing on ProjFS. A
/// plain double's hold blocks only changes, so there reading any path's state fails instead.
fn unreadable(f: &Fixture, root: &Path, path: &str) -> Box<dyn std::any::Any> {
    match f.kind {
        Kind::Platform => open_exclusively(&root.join(path)),
        Kind::Plain => {
            let fail = root.join(".nuc").join(nuc::view::plain::FAIL_STATE);
            std::fs::write(&fail, b"").unwrap();
            struct Readable(PathBuf);
            impl Drop for Readable {
                fn drop(&mut self) {
                    std::fs::remove_file(&self.0).unwrap();
                }
            }
            Box::new(Readable(fail))
        }
    }
}

/// A union merge is against the old base: what upstream cut from it stays cut, as
/// `git merge-file --union` merges it.
pub fn a_union_merge_keeps_what_upstream_cut_from_the_old_base(kind: Kind) {
    let f = Fixture::new(kind);
    let ledger = ".coord/prov.jsonl";
    f.server.land(0, &[(".gitattributes", Some(LEDGER_ATTRIBUTES)), (ledger, Some(b"zero\none\ntwo\n"))]);
    let root = f.view("v", None);
    append(&root, ledger, "mine\n");
    f.server.land(1, &[(ledger, Some(b"two\n"))]);
    let report = json(&f.nuc(&root, &["sync", "--json"]));
    assert_eq!((report["union_merged"].clone(), report["conflicts"].clone()), (serde_json::json!([ledger]), serde_json::json!([])), "{report}");
    assert_eq!(std::fs::read(root.join(ledger)).unwrap(), b"two\nmine\n");
    assert_eq!(changes(&f.status(&root)), [(ledger.to_string(), "modified".to_string(), false)]);
}

/// Which paths are `merge=union` is read from the new base: a sync that moves the attribute
/// from old.txt to new.txt merges new.txt and leaves old.txt a conflict.
pub fn a_union_merge_takes_the_attributes_of_the_new_base(kind: Kind) {
    let f = Fixture::new(kind);
    f.server.land(0, &[(".gitattributes", Some(b"old.txt merge=union\n")), ("old.txt", Some(b"0\n")), ("new.txt", Some(b"0\n"))]);
    let root = f.view("v", None);
    append(&root, "old.txt", "mine\n");
    append(&root, "new.txt", "mine\n");
    f.server.land(1, &[(".gitattributes", Some(b"new.txt merge=union\n")), ("old.txt", Some(b"0\ntheirs\n")), ("new.txt", Some(b"0\ntheirs\n"))]);
    let report = json(&f.nuc(&root, &["sync", "--json"]));
    assert_eq!((report["union_merged"].clone(), report["conflicts"].clone()), (serde_json::json!(["new.txt"]), serde_json::json!(["old.txt"])), "{report}");
    assert_eq!(std::fs::read(root.join("new.txt")).unwrap(), b"0\nmine\ntheirs\n");
    assert_eq!(std::fs::read(root.join("old.txt")).unwrap(), b"0\nmine\n");
}

/// Plain only, as `a_save_racing_a_submit_is_kept`: a save landing between the union merge's
/// check of the ledger and its write is kept, and the ledger is a conflict.
pub fn a_save_racing_a_union_merge_is_kept() {
    let f = Fixture::new(Kind::Plain);
    let ledger = ".coord/prov.jsonl";
    f.server.land(0, &[(".gitattributes", Some(LEDGER_ATTRIBUTES)), (ledger, Some(b"p0\n"))]);
    let root = f.view("v", None);
    append(&root, ledger, "mine\n");
    f.server.land(1, &[(ledger, Some(b"p0\ntheirs\n"))]);
    f.edit_before_change(&root, ledger, "p0\nmine\nsaved again\n");
    let report = json(&f.nuc(&root, &["sync", "--json"]));
    assert_eq!((report["union_merged"].clone(), report["conflicts"].clone()), (serde_json::json!([]), serde_json::json!([ledger])), "{report}");
    assert_eq!(std::fs::read(root.join(ledger)).unwrap(), b"p0\nmine\nsaved again\n");
}

/// x.ledger, `merge=union`, takes run.ledger's executable bit by a rename onto it here and
/// changes upstream without the bit. Returns the view.
fn executable_renamed_onto_a_union_ledger(f: &Fixture) -> PathBuf {
    land_executable(f, "run.ledger");
    f.server.land(1, &[(".gitattributes", Some(b"*.ledger merge=union\n")), ("x.ledger", Some(b"0\n"))]);
    let root = f.view("v", None);
    assert_eq!(std::fs::read(root.join("x.ledger")).unwrap(), b"0\n");
    std::fs::rename(root.join("run.ledger"), root.join("x.ledger")).unwrap();
    f.renamed(&root, "run.ledger", "x.ledger");
    assert!(changes(&f.status(&root)).contains(&("x.ledger".to_string(), "modified".to_string(), true)));
    f.server.land(2, &[("x.ledger", Some(b"0\ntheirs\n"))]);
    root
}

/// A union merge whose executable bit would not be theirs stays a conflict, keeping the bit the
/// rename brought.
pub fn a_union_merge_whose_bit_is_not_theirs_stays_a_conflict(kind: Kind) {
    let f = Fixture::new(kind);
    let root = executable_renamed_onto_a_union_ledger(&f);
    let report = json(&f.nuc(&root, &["sync", "--json"]));
    assert_eq!((report["union_merged"].clone(), report["conflicts"].clone()), (serde_json::json!([]), serde_json::json!(["x.ledger"])), "{report}");
    assert_eq!(std::fs::read(root.join("x.ledger")).unwrap(), b"#!/bin/sh\necho hi\n");
    assert!(changes(&f.status(&root)).contains(&("x.ledger".to_string(), "modified".to_string(), true)));
}

/// A union ledger edited here that a sync could not read is left behind. Once readable it is
/// merged as the sync would have merged it, against the version left behind: upstream's row is
/// kept and the p0 it cut stays cut (`git merge-file --union` with an empty base brings p0 back).
pub fn a_union_ledger_a_sync_could_not_read_is_merged_later(kind: Kind) {
    let f = Fixture::new(kind);
    let ledger = ".coord/prov.jsonl";
    f.server.land(0, &[(".gitattributes", Some(LEDGER_ATTRIBUTES)), (ledger, Some(b"p0\np1\n"))]);
    let root = f.view("v", None);
    append(&root, ledger, "mine\n");
    f.server.land(1, &[(ledger, Some(b"p1\ntheirs\n"))]);
    let held = unreadable(&f, &root, ledger);
    let report = json(&f.nuc(&root, &["sync", "--json"]));
    assert_eq!(report["failed"][0]["path"], ledger, "{report}");
    drop(held);
    let status = f.status(&root);
    let modified = vec![(ledger.to_string(), "modified".to_string(), false)];
    assert_eq!((changes(&status), conflicts(&status), behind(&status)), (modified, vec![], vec![]), "{status}");
    assert_eq!(std::fs::read(root.join(ledger)).unwrap(), b"p1\nmine\ntheirs\n");
    submit(&f, &root, "mine");
    assert_eq!(tip(&f, ledger).map(|t| t.0), Some(sha256_hex(b"p1\nmine\ntheirs\n")));
}

/// The same left behind: an executable bit a rename brought, unlike theirs, keeps it a conflict.
pub fn a_union_ledger_left_behind_whose_bit_is_not_theirs_stays_a_conflict(kind: Kind) {
    let f = Fixture::new(kind);
    let root = executable_renamed_onto_a_union_ledger(&f);
    let held = unreadable(&f, &root, "x.ledger");
    let report = json(&f.nuc(&root, &["sync", "--json"]));
    assert!(failed_paths(&report).contains(&"x.ledger".to_string()), "{report}");
    drop(held);
    let status = f.status(&root);
    assert_eq!((conflicts(&status), behind(&status)), (vec!["x.ledger".to_string()], vec![]), "{status}");
    assert!(changes(&status).contains(&("x.ledger".to_string(), "modified".to_string(), true)), "{status}");
    assert_eq!(std::fs::read(root.join("x.ledger")).unwrap(), b"#!/bin/sh\necho hi\n");
}

/// Lands `files` (path, bytes, executable) on `built_on`; returns the new number.
fn land_bits(f: &Fixture, built_on: i64, files: &[(&str, &[u8], bool)]) -> i64 {
    use nucleus_server::store::{FileChange, LandRequest};
    let c = f.server.client();
    let files = files.iter().map(|(path, bytes, x)| FileChange::put(*path, c.put_file(bytes).unwrap(), *x)).collect();
    let req = LandRequest { built_on, author: "other".into(), why: "w".into(), files, request_id: None, require_latest: false };
    c.land(&req).unwrap().unwrap().number
}

/// x.ledger (`merge=union`) and run.ledger, neither executable, are in the base; run.ledger is
/// renamed onto x.ledger here and `upstream` lands. Syncs, with x.ledger unreadable when
/// `left_behind`, then restarts the daemon so status reads what the db kept. Returns x.ledger's bytes,
/// what status then says, and x.ledger's bit once that is submitted.
fn sync_a_rename_onto_a_union_ledger(kind: Kind, left_behind: bool, upstream: &[(&str, &[u8], bool)]) -> (Vec<u8>, serde_json::Value, bool) {
    let mut f = Fixture::new(kind);
    land_bits(&f, 0, &[(".gitattributes", b"*.ledger merge=union\n", false), ("x.ledger", b"0\n", false), ("run.ledger", b"0\nr\n", false)]);
    let root = f.view("v", None);
    std::fs::rename(root.join("run.ledger"), root.join("x.ledger")).unwrap();
    f.renamed(&root, "run.ledger", "x.ledger");
    land_bits(&f, 1, upstream);
    if left_behind {
        let held = unreadable(&f, &root, "x.ledger");
        let report = json(&f.nuc(&root, &["sync", "--json"]));
        assert!(failed_paths(&report).contains(&"x.ledger".to_string()), "{report}");
        drop(held);
    } else {
        let report = json(&f.nuc(&root, &["sync", "--json"]));
        assert_eq!(report["union_merged"], serde_json::json!(["x.ledger"]), "{report}");
    }
    restart(&mut f);
    let status = f.status(&root);
    let outcome = serde_json::json!({ "changes": status["changes"], "conflicts": status["conflicts"], "behind": status["behind"] });
    let bytes = std::fs::read(root.join("x.ledger")).unwrap();
    submit(&f, &root, "rename");
    (bytes, outcome, tip(&f, "x.ledger").unwrap().1)
}

/// A rename that keeps the version left behind's bit, onto a union ledger whose bit upstream
/// flips, merges whether or not a sync left it behind: theirs is the only side changing the bit.
pub fn a_union_ledger_left_behind_merges_a_bit_upstream_flipped(kind: Kind) {
    let upstream: &[(&str, &[u8], bool)] = &[("x.ledger", b"0\ntheirs\n", true)];
    let synced = sync_a_rename_onto_a_union_ledger(kind, false, upstream);
    assert_eq!(synced.1["conflicts"], serde_json::json!([]), "{}", synced.1);
    assert_eq!(synced.0, b"0\nr\ntheirs\n");
    let x = synced.1["changes"].as_array().unwrap().iter().find(|c| c["path"] == "x.ledger").cloned();
    assert_eq!(x.map(|c| c["executable"].clone()), Some(serde_json::json!(true)), "{}", synced.1);
    assert!(synced.2, "the submit undid upstream's bit");
    assert_eq!(sync_a_rename_onto_a_union_ledger(kind, true, upstream), synced);
}

/// The same when upstream flips the rename source's bit instead: the rename brought the bit the
/// source had in the version left behind, the ledger's own, so it merges there too.
pub fn a_union_ledger_left_behind_takes_a_renamed_in_bit_from_the_version_left_behind(kind: Kind) {
    let upstream: &[(&str, &[u8], bool)] = &[("x.ledger", b"0\ntheirs\n", false), ("run.ledger", b"0\nr\n", true)];
    let synced = sync_a_rename_onto_a_union_ledger(kind, false, upstream);
    assert_eq!(synced.1["conflicts"], serde_json::json!([]), "{}", synced.1);
    assert_eq!(synced.0, b"0\nr\ntheirs\n");
    let x = synced.1["changes"].as_array().unwrap().iter().find(|c| c["path"] == "x.ledger").cloned();
    assert_eq!(x.map(|c| c["executable"].clone()), Some(serde_json::json!(false)), "{}", synced.1);
    assert!(!synced.2, "the submit took the source's bit in the new base");
    assert_eq!(sync_a_rename_onto_a_union_ledger(kind, true, upstream), synced);
}

/// A behind row from before 545d2dd kept no bits (NULL). Edited while behind, a ledger whose
/// bit both versions set merges as it did then: without a rename, theirs stands.
pub fn a_union_ledger_left_behind_by_an_older_nuc_merges_with_theirs_bit(kind: Kind) {
    let mut f = Fixture::new(kind);
    let ledger = ".coord/prov.jsonl";
    land_bits(&f, 0, &[(".gitattributes", LEDGER_ATTRIBUTES, false), (ledger, b"p0\np1\n", true)]);
    let root = f.view("v", None);
    append(&root, ledger, "mine\n");
    land_bits(&f, 1, &[(ledger, b"p1\ntheirs\n", true)]);
    let held = unreadable(&f, &root, ledger);
    let report = json(&f.nuc(&root, &["sync", "--json"]));
    assert_eq!(report["failed"][0]["path"], ledger, "{report}");
    drop(held);
    f.stop();
    let db = rusqlite::Connection::open(f.home.path().join("views/views.sqlite")).unwrap();
    let old_shape = db.execute("UPDATE behind SET executable=NULL, source=NULL, source_executable=NULL WHERE path=?1", [ledger]).unwrap();
    assert_eq!(old_shape, 1);
    drop(db);
    f.start();
    let status = f.status(&root);
    let modified = vec![(ledger.to_string(), "modified".to_string(), true)];
    assert_eq!((changes(&status), conflicts(&status), behind(&status)), (modified, vec![], vec![]), "{status}");
    assert_eq!(std::fs::read(root.join(ledger)).unwrap(), b"p1\nmine\ntheirs\n");
    submit(&f, &root, "mine");
    assert_eq!(tip(&f, ledger), Some((sha256_hex(b"p1\nmine\ntheirs\n"), true)));
}

/// A union ledger a sync can read but not write (held open sharing reads only) is left behind,
/// not made a conflict, and merged against the version left behind once it can be written, so
/// a submit keeps upstream's row and the p1 it cut stays cut, as `git merge-file --union` has it.
pub fn a_union_ledger_a_sync_could_not_write_is_merged_later(kind: Kind) {
    let f = Fixture::new(kind);
    let ledger = ".coord/prov.jsonl";
    f.server.land(0, &[(".gitattributes", Some(LEDGER_ATTRIBUTES)), (ledger, Some(b"p0\np1\n"))]);
    let root = f.view("v", None);
    append(&root, ledger, "mine\n");
    f.server.land(1, &[(ledger, Some(b"p1\ntheirs\n"))]);
    let held = match kind {
        Kind::Plain => f.hold_open(&root, ledger),
        Kind::Platform => open_sharing_reads(&root.join(ledger)),
    };
    let report = json(&f.nuc(&root, &["sync", "--json"]));
    assert_eq!((failed_paths(&report), report["conflicts"].clone()), (vec![ledger.to_string()], serde_json::json!([])), "{report}");
    drop(held);
    let status = f.status(&root);
    let modified = vec![(ledger.to_string(), "modified".to_string(), false)];
    assert_eq!((changes(&status), conflicts(&status), behind(&status)), (modified, vec![], vec![]), "{status}");
    assert_eq!(std::fs::read(root.join(ledger)).unwrap(), b"p1\nmine\ntheirs\n");
    submit(&f, &root, "mine");
    assert_eq!(tip(&f, ledger).map(|t| t.0), Some(sha256_hex(b"p1\nmine\ntheirs\n")));
}

fn out(o: &std::process::Output) -> Vec<String> {
    ok(o).split_terminator('\n').map(str::to_string).collect()
}

/// `nuc grep` in a view answers for the tree the view holds: the base from the server, except
/// paths changed here, whose bytes on disk are searched. A file never read stays unread.
pub fn grep_searches_the_base_and_the_views_own_edits(kind: Kind) {
    let f = Fixture::new(kind);
    f.server.land(0, &[
        ("edited.txt", Some(b"needle before\n")),
        ("dir/kept.txt", Some(b"hay\nneedle kept\n")),
        ("dir/unread.txt", Some(b"needle never read\n")),
        ("deleted.txt", Some(b"needle deleted\n")),
        ("renamed.txt", Some(b"needle renamed\n")),
        ("cleared.txt", Some(b"needle cleared\n")),
        ("bin.dat", Some(b"needle\0")),
    ]);
    let root = f.view("v", None);
    std::fs::write(root.join("edited.txt"), b"needle after\r\n").unwrap();
    std::fs::write(root.join("cleared.txt"), b"nothing\n").unwrap();
    std::fs::write(root.join("added.txt"), b"a needle added\n").unwrap();
    std::fs::remove_file(root.join("deleted.txt")).unwrap();
    std::fs::rename(root.join("renamed.txt"), root.join("dir/moved.txt")).unwrap();
    f.renamed(&root, "renamed.txt", "dir/moved.txt");
    if kind == Kind::Platform {
        // Opening it makes a placeholder whose bytes are still the provider's.
        std::fs::metadata(root.join("dir/unread.txt")).unwrap();
        assert!(unread_placeholder(&root, "dir/unread.txt"));
    }

    let found = json(&f.nuc(&root, &["grep", "needle", "--json"]));
    assert_eq!(found["at"], 1, "{found}");
    let lines: Vec<(String, u64, String)> = found["files"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|file| {
            file["matches"].as_array().unwrap().iter().map(move |m| {
                (file["path"].as_str().unwrap().to_string(), m["line"].as_u64().unwrap(), m["text"].as_str().unwrap().to_string())
            })
        })
        .collect();
    let expected = [
        ("added.txt", 1, "a needle added"),
        ("dir/kept.txt", 2, "needle kept"),
        ("dir/moved.txt", 1, "needle renamed"),
        ("dir/unread.txt", 1, "needle never read"),
        ("edited.txt", 1, "needle after\r"),
    ];
    let expected: Vec<(String, u64, String)> = expected.iter().map(|(p, n, t)| (p.to_string(), *n, t.to_string())).collect();
    assert_eq!(lines, expected, "{found}");

    let text = ["added.txt:1:a needle added", "dir/kept.txt:2:needle kept", "dir/moved.txt:1:needle renamed", "dir/unread.txt:1:needle never read", "edited.txt:1:needle after\r"];
    assert_eq!(out(&f.nuc(&root, &["grep", "needle"])), text);
    let dir = root.join("dir");
    assert_eq!(out(&f.nuc(&dir, &["grep", "needle"])), ["kept.txt:2:needle kept", "moved.txt:1:needle renamed", "unread.txt:1:needle never read"]);
    assert_eq!(out(&f.nuc(&dir, &["grep", "-c", "needle", "../edited.txt"])), ["../edited.txt:1"]);
    assert_eq!(out(&f.nuc(&root, &["grep", "-l", "-g", "!dir/", "needle"])), ["added.txt", "edited.txt"]);
    assert_eq!(out(&f.nuc(&root, &["grep", "-B", "1", "needle", "dir/kept.txt"])), ["dir/kept.txt-1-hay", "dir/kept.txt:2:needle kept"]);
    assert_eq!(out(&f.nuc(&root, &["grep", "needle", "bin.dat"])), ["bin.dat: binary file matches (found \"\\0\" byte around offset 6)"]);
    // rg's text output stops at the first match after the NUL; --json lists that match too.
    let given = json(&f.nuc(&root, &["grep", "needle", "bin.dat", "--json"]));
    let want = serde_json::json!([{"path": "bin.dat", "matches": [{"line": 1, "text": "needle\0", "context": false}], "binary": {"offset": 6, "stopped": false, "printed": 0}}]);
    assert_eq!(given["files"], want, "{given}");
    let none = f.nuc(&root, &["grep", "nowhere"]);
    assert_eq!((none.status.code(), none.stdout.len()), (Some(1), 0), "{}", stderr(&none));

    let base = ["cleared.txt", "deleted.txt", "dir/kept.txt", "dir/unread.txt", "edited.txt", "renamed.txt"];
    assert_eq!(out(&f.nuc(&root, &["grep", "-l", "needle", "--at", "1"])), base, "--at searches that line alone");
    assert_eq!(out(&f.nuc(f.work.path(), &["grep", "-l", "needle"])), base, "outside a view, the latest line");

    if kind == Kind::Platform {
        assert!(unread_placeholder(&root, "dir/unread.txt"), "grep read a file the view never changed");
    }
    let removed = |p: &str| (p.to_string(), "removed".to_string(), false);
    let status = f.status(&root);
    assert_eq!(
        changes(&status),
        [
            ("added.txt".to_string(), "added".to_string(), false),
            ("cleared.txt".into(), "modified".into(), false),
            removed("deleted.txt"),
            ("dir/moved.txt".into(), "added".into(), false),
            ("edited.txt".into(), "modified".into(), false),
            removed("renamed.txt"),
        ]
    );
}

fn discard(f: &Fixture, root: &Path) -> serde_json::Value {
    json(&f.nuc(root, &["discard", "--json"]))
}

fn listed(value: &serde_json::Value) -> Vec<String> {
    value.as_array().unwrap().iter().map(|p| p.as_str().unwrap().to_string()).collect()
}

/// A discard's removed, restored and failed paths.
fn undone(report: &serde_json::Value) -> (Vec<String>, Vec<String>, Vec<String>) {
    (listed(&report["removed"]), listed(&report["restored"]), failed_paths(report))
}

fn strings(paths: &[&str]) -> Vec<String> {
    paths.iter().map(|p| p.to_string()).collect()
}

fn assert_clean(status: &serde_json::Value, base: i64) {
    for key in ["changes", "behind", "conflicts", "missing", "failed"] {
        assert_eq!(status[key], serde_json::json!([]), "{key}: {status}");
    }
    assert_eq!(status["base"].as_i64(), Some(base), "{status}");
}

fn hidden_rows(f: &Fixture) -> Vec<String> {
    let db = rusqlite::Connection::open(f.home.path().join("views/views.sqlite")).unwrap();
    let mut stmt = db.prepare("SELECT path FROM hidden ORDER BY path").unwrap();
    stmt.query_map([], |r| r.get(0)).unwrap().map(|r| r.unwrap()).collect()
}

/// After a discard, the view at `root` holds what a new view `other` of `base` holds. On ProjFS,
/// checked before anything is read: each of `undone` is unread or not on disk. Then each folder
/// of the base is the provider's, each lists the same names, status is clean, and each file of
/// the base has the same bytes.
fn assert_as_fresh(f: &Fixture, root: &Path, base: i64, undone: &[&str], other: &str) {
    if f.kind == Kind::Platform {
        for p in undone {
            assert!(!on_disk(root, p) || unread_placeholder(root, p), "{p} is on disk and was read");
        }
    }
    let files = out(&f.nuc(f.work.path(), &["ls", "--at", &base.to_string()]));
    let mut folders = std::collections::BTreeSet::from([String::new()]);
    for file in &files {
        folders.extend(file.match_indices('/').map(|(i, _)| file[..i].to_string()));
    }
    for dir in folders.iter().filter(|d| !d.is_empty()) {
        assert!(f.provider_folder(root, dir), "{dir} is not the provider's folder");
    }
    let fresh = f.view(other, Some(base));
    for dir in &folders {
        assert_eq!(names(&root.join(dir)), names(&fresh.join(dir)), "the listing of {dir:?}");
    }
    assert_clean(&f.status(root), base);
    for file in &files {
        assert_eq!(std::fs::read(root.join(file)).unwrap(), std::fs::read(fresh.join(file)).unwrap(), "{file}");
    }
}

/// Every kind of change status reports is undone: an edit, a file and a folder's file deleted,
/// files and a folder made, a rename. With `crlf` the new file is saved with CRLF under
/// `* text=auto`, so the sha256 status reports is not that of the bytes on disk.
pub fn discard_undoes_added_modified_and_removed(kind: Kind, crlf: bool) {
    let f = Fixture::new(kind);
    let mut files: Vec<(&str, &[u8], bool)> =
        vec![("a.txt", b"a", false), ("b.txt", b"b", false), ("dir/c.txt", b"c", false), ("run.sh", b"#!/bin/sh\n", true)];
    if crlf {
        files.push((".gitattributes", b"* text=auto\n", false));
    }
    let base = land_bits(&f, 0, &files);
    let root = f.view("v", None);
    assert_eq!(std::fs::read(root.join("run.sh")).unwrap(), b"#!/bin/sh\n");
    std::fs::write(root.join("a.txt"), b"mine").unwrap();
    std::fs::remove_file(root.join("b.txt")).unwrap();
    std::fs::remove_file(root.join("dir/c.txt")).unwrap();
    std::fs::create_dir(root.join("new")).unwrap();
    std::fs::write(root.join("new/n.txt"), if crlf { b"n\r\n".as_slice() } else { b"n\n" }).unwrap();
    std::fs::write(root.join("top.txt"), b"top").unwrap();
    std::fs::rename(root.join("run.sh"), root.join("tool.sh")).unwrap();
    f.renamed(&root, "run.sh", "tool.sh");
    f.moved_onto(&root, "tool.sh");
    let m = |p: &str, c: &str, x: bool| (p.to_string(), c.to_string(), x);
    let expected = [
        m("a.txt", "modified", false),
        m("b.txt", "removed", false),
        m("dir/c.txt", "removed", false),
        m("new/n.txt", "added", false),
        m("run.sh", "removed", false),
        m("tool.sh", "added", true),
        m("top.txt", "added", false),
    ];
    assert_eq!(changes(&f.status(&root)), expected);
    let report = discard(&f, &root);
    let restored = ["a.txt", "b.txt", "dir/c.txt", "run.sh"];
    assert_eq!(undone(&report), (strings(&["new/n.txt", "tool.sh", "top.txt"]), strings(&restored), vec![]), "{report}");
    assert!(!root.join("new").exists(), "the folder made here was left");
    assert_as_fresh(&f, &root, base, &restored, "fresh");
    std::fs::write(root.join("run.sh"), b"#!/bin/sh\necho\n").unwrap();
    assert_eq!(changes(&f.status(&root)), [m("run.sh", "modified", true)]);
}

/// A file edited in a folder of the base goes back to the provider: nothing is written, and the
/// next read fetches the base's version.
pub fn discard_returns_a_modified_file_to_the_provider(kind: Kind) {
    let f = Fixture::new(kind);
    let base = f.server.land(0, &[("a.txt", Some(b"a")), ("b.txt", Some(b"b"))]);
    let root = f.view("v", None);
    assert_eq!(std::fs::read(root.join("a.txt")).unwrap(), b"a");
    std::fs::write(root.join("a.txt"), b"mine").unwrap();
    let report = discard(&f, &root);
    assert_eq!(undone(&report), (vec![], strings(&["a.txt"]), vec![]), "{report}");
    match kind {
        Kind::Platform => assert!(!on_disk(&root, "a.txt") && !is_full(&root, ""), "a.txt was written"),
        Kind::Plain => {
            let state: serde_json::Value = serde_json::from_slice(&std::fs::read(root.join(".nuc/plain.json")).unwrap()).unwrap();
            assert_eq!(state["files"][nuc::view::index::fold("a.txt")][1], sha256_hex(b"a"), "{state}");
        }
    }
    assert_eq!(std::fs::read(root.join("a.txt")).unwrap(), b"a");
    assert_as_fresh(&f, &root, base, &[], "fresh");
}

/// A folder deleted here is the provider's again, and none of its files is fetched to bring it back.
pub fn discard_clears_a_deleted_folder_without_hydrating_it(kind: Kind) {
    let f = Fixture::new(kind);
    let base = f.server.land(0, &[("dir/x.txt", Some(b"x")), ("dir/y.txt", Some(b"y")), ("keep.txt", Some(b"k"))]);
    let root = f.view("v", None);
    assert_eq!(std::fs::read(root.join("dir/x.txt")).unwrap(), b"x");
    std::fs::remove_dir_all(root.join("dir")).unwrap();
    let report = discard(&f, &root);
    assert_eq!(undone(&report), (vec![], strings(&["dir/x.txt", "dir/y.txt"]), vec![]), "{report}");
    if kind == Kind::Platform {
        assert!(!on_disk(&root, "dir/x.txt") && !on_disk(&root, "dir/y.txt"), "a file of dir was written");
    }
    assert!(f.provider_folder(&root, "dir"), "dir came back as a folder the user made");
    assert_as_fresh(&f, &root, base, &[], "fresh");
}

/// A delete made while the daemon was down is undone too: what was hidden is served again, and
/// nothing the user never read is placed to do it.
pub fn discard_restores_a_delete_made_while_the_daemon_was_down(kind: Kind, what: Deleted) {
    let mut f = Fixture::new(kind);
    let files: [(&str, Option<&[u8]>); 5] = [
        ("a.txt", Some(b"a")),
        ("dir/x.txt", Some(b"x")),
        ("dir/y.txt", Some(b"y")),
        ("dir/sub/z.txt", Some(b"z")),
        ("keep.txt", Some(b"k")),
    ];
    let base = f.server.land(0, &files);
    let root = f.view("v", None);
    for p in ["a.txt", "dir/x.txt", "dir/sub/z.txt"] {
        assert!(!std::fs::read(root.join(p)).unwrap().is_empty());
    }
    f.stop();
    let removed: &[&str] = match what {
        Deleted::File => {
            std::fs::remove_file(root.join("a.txt")).unwrap();
            &["a.txt"]
        }
        Deleted::FileInFolder => {
            std::fs::remove_file(root.join("dir/x.txt")).unwrap();
            &["dir/x.txt"]
        }
        Deleted::Folder => {
            let rd = std::process::Command::new("cmd").args(["/c", "rd", "/s", "/q", "dir"]).current_dir(&root).output().unwrap();
            assert!(rd.status.success(), "{}", stderr(&rd));
            &["dir/sub/z.txt", "dir/x.txt", "dir/y.txt"]
        }
    };
    f.start();
    let expected: Vec<_> = removed.iter().map(|p| (p.to_string(), "removed".to_string(), false)).collect();
    assert_eq!(changes(&f.status(&root)), expected);
    let report = discard(&f, &root);
    assert_eq!(undone(&report), (vec![], strings(removed), vec![]), "{report}");
    if kind == Kind::Platform {
        assert_eq!(hidden_rows(&f), Vec::<String>::new());
        assert!(!placed(&f).contains(&"dir/y.txt".to_string()), "a file never read was placed");
    }
    assert_clean(&f.status(&root), base);
    for (path, bytes) in files {
        assert_eq!(std::fs::read(root.join(path)).unwrap(), bytes.unwrap(), "{path}");
    }
    std::fs::write(root.join("keep.txt"), b"k2").unwrap();
    assert_eq!(landed(&f, submit(&f, &root, "unrelated")), [("keep.txt".to_string(), Some(sha256_hex(b"k2")))]);
}

/// A conflict ends with the change it was about, and the next submit is not refused over it.
pub fn discard_undoes_a_conflict_and_a_later_submit_lands(kind: Kind) {
    let f = Fixture::new(kind);
    let root = edited_on_both_sides(&f);
    let report = discard(&f, &root);
    assert_eq!(undone(&report), (vec![], strings(&["b.txt"]), vec![]), "{report}");
    assert_as_fresh(&f, &root, 2, &["b.txt"], "fresh");
    assert_eq!(std::fs::read(root.join("b.txt")).unwrap(), b"b, theirs");
    std::fs::write(root.join("c.txt"), b"c").unwrap();
    assert_eq!(landed(&f, submit(&f, &root, "after the discard")), [("c.txt".to_string(), Some(sha256_hex(b"c")))]);
}

/// A file another process holds open cannot be put back: it is reported and keeps its edit and,
/// with `conflicted`, its conflict. Once it is released, the next discard takes it.
pub fn discard_leaves_a_held_open_file_and_reports_it(kind: Kind, conflicted: bool) {
    let f = Fixture::new(kind);
    f.server.land(0, &[("a.txt", Some(b"a1")), ("b.txt", Some(b"b1"))]);
    let root = f.view("v", None);
    std::fs::write(root.join("a.txt"), b"mine").unwrap();
    let base = if conflicted {
        f.server.land(1, &[("a.txt", Some(b"theirs"))]);
        let report = json(&f.nuc(&root, &["sync", "--json"]));
        assert_eq!(report["conflicts"], serde_json::json!(["a.txt"]), "{report}");
        2
    } else {
        1
    };
    std::fs::write(root.join("b.txt"), b"mine too").unwrap();
    let held = f.hold_open(&root, "a.txt");
    let report = discard(&f, &root);
    assert_eq!(undone(&report), (vec![], strings(&["b.txt"]), strings(&["a.txt"])), "{report}");
    drop(held);
    assert_eq!(std::fs::read(root.join("a.txt")).unwrap(), b"mine");
    let status = f.status(&root);
    assert_eq!(changes(&status), [("a.txt".to_string(), "modified".to_string(), false)], "{status}");
    assert_eq!(conflicts(&status), if conflicted { strings(&["a.txt"]) } else { vec![] }, "{status}");
    let report = discard(&f, &root);
    assert_eq!(undone(&report), (vec![], strings(&["a.txt"]), vec![]), "{report}");
    assert_as_fresh(&f, &root, base, &["a.txt", "b.txt"], "fresh");
}

/// Files a sync left behind are put at the base as it is: an edit made to one is dropped, not
/// union merged with the base's version as status and sync would merge it.
pub fn discard_puts_a_behind_file_at_the_base_without_merging(kind: Kind) {
    let f = Fixture::new(kind);
    f.server.land(0, &[(".gitattributes", Some(b"ledger merge=union\n")), ("ledger", Some(b"r0\n")), ("b.txt", Some(b"b1"))]);
    let root = f.view("v", None);
    assert_eq!(std::fs::read(root.join("b.txt")).unwrap(), b"b1");
    append(&root, "ledger", "A\n");
    let held = (f.hold_open(&root, "ledger"), f.hold_open(&root, "b.txt"));
    f.server.land(1, &[("ledger", Some(b"r0\nB\n")), ("b.txt", Some(b"b2"))]);
    let report = json(&f.nuc(&root, &["sync", "--json"]));
    assert_eq!(failed_paths(&report), ["b.txt", "ledger"], "{report}");
    drop(held);
    let report = discard(&f, &root);
    assert_eq!(undone(&report), (vec![], strings(&["b.txt", "ledger"]), vec![]), "{report}");
    assert_eq!(std::fs::read(root.join("b.txt")).unwrap(), b"b2", "left behind");
    assert_eq!(std::fs::read(root.join("ledger")).unwrap(), b"r0\nB\n", "merged, not dropped");
    assert_as_fresh(&f, &root, 2, &[], "fresh");
}

/// A file renamed onto another of the same bytes is a change of the executable bit alone. Undone,
/// the bit it brought is forgotten too.
pub fn discard_forgets_a_renamed_in_executable_bit(kind: Kind) {
    let f = Fixture::new(kind);
    let base = land_bits(&f, 0, &[("run.sh", b"#!/bin/sh\n", true), ("tool.sh", b"#!/bin/sh\n", false)]);
    let root = f.view("v", None);
    for p in ["run.sh", "tool.sh"] {
        assert_eq!(std::fs::read(root.join(p)).unwrap(), b"#!/bin/sh\n");
    }
    std::fs::rename(root.join("run.sh"), root.join("tool.sh")).unwrap();
    f.renamed(&root, "run.sh", "tool.sh");
    f.moved_onto(&root, "tool.sh");
    let m = |p: &str, c: &str, x: bool| (p.to_string(), c.to_string(), x);
    assert_eq!(changes(&f.status(&root)), [m("run.sh", "removed", false), m("tool.sh", "modified", true)]);
    let report = discard(&f, &root);
    assert_eq!(undone(&report), (vec![], strings(&["run.sh", "tool.sh"]), vec![]), "{report}");
    assert_as_fresh(&f, &root, base, &["run.sh", "tool.sh"], "fresh");
    std::fs::write(root.join("tool.sh"), b"#!/bin/sh\necho\n").unwrap();
    assert_eq!(changes(&f.status(&root)), [m("tool.sh", "modified", false)]);
}

/// On a view with nothing to undo, discard opens nothing and the view keeps running.
pub fn discard_on_a_clean_view_does_nothing(kind: Kind) {
    let f = Fixture::new(kind);
    f.server.land(0, &[("a.txt", Some(b"a")), ("b.txt", Some(b"b"))]);
    let root = f.view("v", None);
    assert_eq!(std::fs::read(root.join("a.txt")).unwrap(), b"a");
    let id = std::fs::read_to_string(root.join(".nuc/view")).unwrap();
    let before = if kind == Kind::Platform { placed(&f) } else { vec![] };
    let report = discard(&f, &root);
    assert_eq!((undone(&report), report["base"].as_i64()), ((vec![], vec![], vec![]), Some(1)), "{report}");
    if kind == Kind::Platform {
        assert_eq!(placed(&f), before);
        assert!(!on_disk(&root, "b.txt"), "b.txt was placed");
    }
    assert_eq!(std::fs::read_to_string(root.join(".nuc/view")).unwrap(), id);
    let views = json(&f.nuc(f.work.path(), &["views", "--json"]));
    assert_eq!(views[0]["running"], true, "{views}");
    assert_eq!(ok(&f.nuc(&root, &["discard"])).trim_end(), "discarded against 1: 0 removed, 0 restored");
    assert_clean(&f.status(&root), 1);
}

/// Ignored files are no changes, so they stay, and so does the folder holding them. Empty
/// folders made here go, at any depth.
pub fn discard_leaves_ignored_files_and_their_folders(kind: Kind) {
    let f = Fixture::new(kind);
    f.server.land(0, &[(".gitignore", Some(b"build/\n")), ("a.txt", Some(b"a"))]);
    let root = f.view("v", None);
    write_all(&root, &[("build/x", "x"), ("new/y.txt", "y")]);
    std::fs::create_dir_all(root.join("new/empty/deeper")).unwrap();
    let report = discard(&f, &root);
    assert_eq!(undone(&report), (strings(&["new/y.txt"]), vec![], vec![]), "{report}");
    assert_eq!(std::fs::read(root.join("build/x")).unwrap(), b"x");
    assert_eq!(names(&root), [".gitignore", "a.txt", "build"]);
    assert_clean(&f.status(&root), 1);
    let report = discard(&f, &root);
    assert_eq!(undone(&report), (vec![], vec![], vec![]), "{report}");
    assert_eq!(std::fs::read(root.join("build/x")).unwrap(), b"x");
}

/// A file put where a folder of the base was is removed before the folder's files come back:
/// a tombstone under a file cannot be cleared.
pub fn discard_undoes_a_file_put_over_a_folder(kind: Kind) {
    let f = Fixture::new(kind);
    let base = f.server.land(0, &[("dir/x.txt", Some(b"x")), ("keep.txt", Some(b"k"))]);
    let root = f.view("v", None);
    assert_eq!(std::fs::read(root.join("dir/x.txt")).unwrap(), b"x");
    std::fs::remove_dir_all(root.join("dir")).unwrap();
    std::fs::write(root.join("dir"), b"now a file").unwrap();
    let m = |p: &str, c: &str| (p.to_string(), c.to_string(), false);
    assert_eq!(changes(&f.status(&root)), [m("dir", "added"), m("dir/x.txt", "removed")]);
    let report = discard(&f, &root);
    assert_eq!(undone(&report), (strings(&["dir"]), strings(&["dir/x.txt"]), vec![]), "{report}");
    assert_as_fresh(&f, &root, base, &["dir/x.txt"], "fresh");
    assert!(root.join("dir").is_dir());
}

/// An empty folder made where a deleted folder of the base was is removed, so the provider's
/// folder, and every file in it, is served again.
pub fn discard_removes_an_empty_folder_the_user_made_over_a_deleted_one(kind: Kind) {
    let f = Fixture::new(kind);
    let base = f.server.land(0, &[("dir/x.txt", Some(b"x")), ("dir/y.txt", Some(b"y")), ("keep.txt", Some(b"k"))]);
    let root = f.view("v", None);
    assert_eq!(std::fs::read(root.join("dir/x.txt")).unwrap(), b"x");
    std::fs::remove_dir_all(root.join("dir")).unwrap();
    std::fs::create_dir(root.join("dir")).unwrap();
    let m = |p: &str| (p.to_string(), "removed".to_string(), false);
    assert_eq!(changes(&f.status(&root)), [m("dir/x.txt"), m("dir/y.txt")]);
    let report = discard(&f, &root);
    assert_eq!(undone(&report), (vec![], strings(&["dir/x.txt", "dir/y.txt"]), vec![]), "{report}");
    assert_as_fresh(&f, &root, base, &["dir/x.txt", "dir/y.txt"], "fresh");
}

/// A folder made over a deleted one stays while it holds an ignored file, and the base's files
/// are put back into it (on ProjFS written whole: nothing is projected into a folder made here).
pub fn discard_keeps_a_folder_holding_an_ignored_file_but_restores_its_files(kind: Kind) {
    let f = Fixture::new(kind);
    let base = f.server.land(0, &[(".gitignore", Some(b"*.log\n")), ("dir/x.txt", Some(b"x")), ("keep.txt", Some(b"k"))]);
    let root = f.view("v", None);
    assert_eq!(std::fs::read(root.join("dir/x.txt")).unwrap(), b"x");
    std::fs::remove_dir_all(root.join("dir")).unwrap();
    std::fs::create_dir(root.join("dir")).unwrap();
    std::fs::write(root.join("dir/a.log"), b"log").unwrap();
    let report = discard(&f, &root);
    assert_eq!(undone(&report), (vec![], strings(&["dir/x.txt"]), vec![]), "{report}");
    assert_eq!(std::fs::read(root.join("dir/a.log")).unwrap(), b"log");
    assert_eq!(std::fs::read(root.join("dir/x.txt")).unwrap(), b"x");
    assert_clean(&f.status(&root), base);
}

/// A file deleted while the daemon runs comes back as a placeholder nobody has read.
pub fn discard_restores_a_file_deleted_while_running_as_a_placeholder(kind: Kind) {
    let f = Fixture::new(kind);
    let base = f.server.land(0, &[("dir/x.txt", Some(b"x")), ("dir/y.txt", Some(b"y"))]);
    let root = f.view("v", None);
    assert_eq!(std::fs::read(root.join("dir/x.txt")).unwrap(), b"x");
    std::fs::remove_file(root.join("dir/x.txt")).unwrap();
    let report = discard(&f, &root);
    assert_eq!(undone(&report), (vec![], strings(&["dir/x.txt"]), vec![]), "{report}");
    match kind {
        Kind::Platform => assert!(unread_placeholder(&root, "dir/x.txt"), "dir/x.txt is not an unread placeholder"),
        Kind::Plain => assert!(root.join("dir/x.txt").is_file()),
    }
    assert_as_fresh(&f, &root, base, &["dir/x.txt"], "fresh");
}

/// The gate's cycle: a slot is discarded, worked in, discarded again. Each round ends where the
/// base is, and discarding fetches nothing nobody read.
pub fn discard_twice_in_the_gate_shape(kind: Kind) {
    let f = Fixture::new(kind);
    let base = f.server.land(0, &[("a.txt", Some(b"a")), ("b.txt", Some(b"b")), ("c/d.txt", Some(b"d")), ("e.txt", Some(b"e"))]);
    let root = f.view("v", None);
    for round in 0..3 {
        let report = discard(&f, &root);
        assert_eq!(undone(&report), (vec![], vec![], vec![]), "round {round}: {report}");
        let mine = format!("mine {round}");
        write_all(&root, &[("new/n.txt", "n"), ("a.txt", &mine)]);
        std::fs::remove_file(root.join("b.txt")).unwrap();
        let report = discard(&f, &root);
        assert_eq!(undone(&report), (strings(&["new/n.txt"]), strings(&["a.txt", "b.txt"]), vec![]), "round {round}: {report}");
        if kind == Kind::Platform {
            let placed = placed(&f);
            assert!(!placed.iter().any(|p| p == "c/d.txt" || p == "e.txt"), "round {round}: {placed:?}");
        }
        assert_clean(&f.status(&root), base);
        assert_eq!(names(&root), ["a.txt", "b.txt", "c", "e.txt"], "round {round}");
    }
    assert_as_fresh(&f, &root, base, &["a.txt", "b.txt"], "fresh");
}

/// Plain, for the view that is not running (it fails to start as in
/// `a_view_that_fails_to_start_is_stopped`): discard is refused there and outside any view, and
/// nothing on disk changes.
pub fn discard_is_refused_outside_a_view_and_on_a_view_that_is_not_running() {
    use nuc::view::plain::STOPPED;
    let mut f = Fixture::new(Kind::Plain);
    f.server.land(0, &[("a.txt", Some(b"a"))]);
    let out = f.nuc(f.work.path(), &["discard"]);
    assert!(!out.status.success() && stderr(&out).contains("not inside a view"), "{}", stderr(&out));
    let root = f.view("v", None);
    std::fs::write(root.join("a.txt"), b"mine").unwrap();
    std::fs::write(root.join("new.txt"), b"new").unwrap();
    f.stop();
    let marker = root.join(".nuc");
    std::fs::remove_file(marker.join(STOPPED)).unwrap();
    let id = std::fs::read_to_string(marker.join("view")).unwrap().trim().to_string();
    let db = rusqlite::Connection::open(f.home.path().join("views/views.sqlite")).unwrap();
    db.execute("UPDATE views SET moving_from=99 WHERE id=?1", [&id]).unwrap();
    drop(db);
    f.start();
    let out = f.nuc(&root, &["discard"]);
    assert!(!out.status.success() && stderr(&out).contains("not running"), "{}", stderr(&out));
    assert_eq!(std::fs::read(root.join("a.txt")).unwrap(), b"mine");
    assert_eq!(std::fs::read(root.join("new.txt")).unwrap(), b"new");
}

/// ProjFS only, as are the rest. A sync killed between taking a file away and clearing its
/// tombstone is finished before anything is undone.
pub fn discard_finishes_a_half_done_change_first() {
    let mut f = Fixture::new(Kind::Platform);
    f.server.land(0, &[("a.txt", Some(b"a1")), ("b.txt", Some(b"b1"))]);
    let root = f.view("v", None);
    std::fs::write(root.join("a.txt"), b"a1").unwrap();
    std::fs::write(root.join("b.txt"), b"mine").unwrap();
    f.server.land(1, &[("a.txt", Some(b"a2"))]);
    let out = f.nuc_failing(&root, &["sync", "--json"], "exit-after-handle-delete=a.txt");
    assert!(!out.status.success(), "the daemon was not killed: {}", String::from_utf8_lossy(&out.stdout));
    f.stop();
    let report = discard(&f, &root);
    assert_eq!(undone(&report), (vec![], strings(&["b.txt"]), vec![]), "{report}");
    assert_as_fresh(&f, &root, 2, &["a.txt", "b.txt"], "fresh");
    assert_eq!(std::fs::read(root.join("a.txt")).unwrap(), b"a2");
}

/// A change a failure left half done, to a file now held open, is reported as unfinished and not
/// touched; once the file is released, the next discard finishes it and puts the base there.
pub fn discard_leaves_an_unfinished_change_it_cannot_check() {
    let mut f = Fixture::new(Kind::Platform);
    f.server.land(0, &[("a.txt", Some(b"a1"))]);
    let root = f.view("v", None);
    std::fs::write(root.join("a.txt"), b"a1").unwrap();
    f.server.land(1, &[("a.txt", Some(b"a2"))]);
    let report = json(&f.nuc_failing(&root, &["sync", "--json"], "fail-after-pending=a.txt"));
    assert_eq!(failed_paths(&report), ["a.txt"], "{report}");
    let held = f.hold_open(&root, "a.txt");
    let report = discard(&f, &root);
    assert_eq!(report["failed"], serde_json::json!([{"path": "a.txt", "error": "an earlier change is unfinished"}]), "{report}");
    drop(held);
    assert_eq!(std::fs::read(root.join("a.txt")).unwrap(), b"a1");
    let report = discard(&f, &root);
    assert_eq!(undone(&report), (vec![], strings(&["a.txt"]), vec![]), "{report}");
    assert_as_fresh(&f, &root, 2, &["a.txt"], "fresh");
}

/// A deleted folder's tombstone discard failed to clear stays pending, and the next command
/// clears it before it hides anything.
pub fn discard_retries_a_folder_tombstone_it_could_not_clear() {
    let mut f = Fixture::new(Kind::Platform);
    f.server.land(0, &[("dir/x.txt", Some(b"x")), ("keep.txt", Some(b"k"))]);
    let root = f.view("v", None);
    assert_eq!(std::fs::read(root.join("dir/x.txt")).unwrap(), b"x");
    ok(&f.nuc_failing(&root, &["status"], "fail-folder-tombstone=dir"));
    std::fs::remove_dir_all(root.join("dir")).unwrap();
    let report = discard(&f, &root);
    assert_eq!(undone(&report), (vec![], vec![], strings(&["dir"])), "{report}");
    assert_clean(&f.status(&root), 1);
    assert_eq!(std::fs::read(root.join("dir/x.txt")).unwrap(), b"x");
    assert!(f.provider_folder(&root, "dir"), "dir came back as a folder the user made");
}

/// A discard waits for a command already working on the view, and acts on what that leaves.
pub fn discard_waits_for_a_command_holding_the_view() {
    let mut f = Fixture::new(Kind::Platform);
    f.server.land(0, &[("a.txt", Some(b"A")), ("b.txt", Some(b"B"))]);
    let root = f.view("v", None);
    ok(&f.nuc_failing(&root, &["views"], "hold-status"));
    std::fs::write(root.join("a.txt"), b"mine").unwrap();
    std::fs::write(root.join("b.txt"), b"B").unwrap();
    let spawn = |args: &'static [&'static str]| {
        let (home, root, server) = (f.home.path().to_path_buf(), root.clone(), f.server.addr.clone());
        std::thread::spawn(move || super::nuc(&home, &root, Some(&server), args))
    };
    let status = spawn(&["status", "--json"]);
    f.await_signal("hold-status.held");
    let discarding = spawn(&["discard", "--json"]);
    // Ample for a discard nothing holds up to finish, as the CLI start alone takes most of a second.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !discarding.is_finished() && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    assert!(!discarding.is_finished(), "discard ran while status held the view");
    f.release("hold-status");
    let status = json(&status.join().unwrap());
    let report = json(&discarding.join().unwrap());
    assert_eq!(changes(&status), [("a.txt".to_string(), "modified".to_string(), false)], "{status}");
    assert_eq!(undone(&report), (vec![], strings(&["a.txt", "b.txt"]), vec![]), "{report}");
    assert_clean(&f.status(&root), 1);
}

/// A folder made where the base has a file: the file reads as removed, so status shows it, and
/// discard puts it back once the folder is gone.
pub fn discard_puts_back_a_file_a_folder_was_made_over(kind: Kind) {
    let f = Fixture::new(kind);
    let base = f.server.land(0, &[("x", Some(b"x")), ("k.txt", Some(b"k"))]);
    let root = f.view("v", None);
    assert_eq!(std::fs::read(root.join("x")).unwrap(), b"x");
    std::fs::remove_file(root.join("x")).unwrap();
    std::fs::create_dir(root.join("x")).unwrap();
    std::fs::write(root.join("x/y"), b"y").unwrap();
    let m = |p: &str, c: &str| (p.to_string(), c.to_string(), false);
    assert_eq!(changes(&f.status(&root)), [m("x", "removed"), m("x/y", "added")]);
    let report = discard(&f, &root);
    assert_eq!(undone(&report), (strings(&["x/y"]), strings(&["x"]), vec![]), "{report}");
    assert_as_fresh(&f, &root, base, &["x"], "fresh");
}

fn junction(link: &Path, target: &Path) {
    let made = std::process::Command::new("cmd").args(["/c", "mklink", "/J"]).arg(link).arg(target).output().unwrap();
    assert!(made.status.success(), "{}", stderr(&made));
}

/// A junction made in the view is one added path that nuc does not look through, with
/// `over_folder` where a deleted folder of the base was. Submit refuses it; discard removes the
/// link itself and leaves what it points at alone.
pub fn discard_removes_a_junction_but_not_what_it_points_at(kind: Kind, over_folder: bool) {
    let f = Fixture::new(kind);
    let base = f.server.land(0, &[("a.txt", Some(b"a")), ("d/x.txt", Some(b"x"))]);
    let root = f.view("v", None);
    let outside = tempfile::tempdir().unwrap();
    std::fs::write(outside.path().join("precious.txt"), b"keep me").unwrap();
    std::fs::write(outside.path().join("x.txt"), b"not the base's").unwrap();
    let link = if over_folder { "d" } else { "link" };
    if over_folder {
        assert_eq!(std::fs::read(root.join("d/x.txt")).unwrap(), b"x");
        std::fs::remove_dir_all(root.join("d")).unwrap();
    }
    junction(&root.join(link), outside.path());
    let m = |p: &str, c: &str| (p.to_string(), c.to_string(), false);
    let expected = if over_folder { vec![m("d", "added"), m("d/x.txt", "removed")] } else { vec![m("link", "added")] };
    let status = f.status(&root);
    assert_eq!(changes(&status), expected, "{status}");
    let out = f.nuc(&root, &["submit", "-m", "a link", "--json"]);
    assert!(!out.status.success() && stderr(&out).contains("is a link"), "{}", stderr(&out));
    let report = discard(&f, &root);
    let restored = if over_folder { strings(&["d/x.txt"]) } else { vec![] };
    assert_eq!(undone(&report), (strings(&[link]), restored, vec![]), "{report}");
    assert_eq!(std::fs::read(outside.path().join("precious.txt")).unwrap(), b"keep me");
    assert_eq!(std::fs::read(outside.path().join("x.txt")).unwrap(), b"not the base's");
    let still_a_link = std::fs::symlink_metadata(root.join(link)).is_ok_and(|m| m.file_type().is_symlink());
    assert!(!still_a_link, "the link was left");
    assert_as_fresh(&f, &root, base, &[], "fresh");
}

#[cfg(windows)]
fn hold_folder(path: &Path) -> Box<dyn std::any::Any> {
    use std::os::windows::fs::OpenOptionsExt;
    const SHARE_READ_WRITE: u32 = 3;
    const BACKUP_SEMANTICS: u32 = 0x0200_0000;
    Box::new(std::fs::File::options().read(true).share_mode(SHARE_READ_WRITE).custom_flags(BACKUP_SEMANTICS).open(path).unwrap())
}

#[cfg(not(windows))]
fn hold_folder(_path: &Path) -> Box<dyn std::any::Any> {
    unreachable!("held folders are modelled on Windows only")
}

/// An empty folder made here that another process holds open cannot be removed. Status cannot
/// see a folder, so the report is what says so; once it is released, the next discard removes it.
pub fn discard_reports_an_empty_folder_it_cannot_remove(kind: Kind) {
    let f = Fixture::new(kind);
    let base = f.server.land(0, &[("a.txt", Some(b"a"))]);
    let root = f.view("v", None);
    std::fs::create_dir(root.join("e")).unwrap();
    let held = hold_folder(&root.join("e"));
    let report = discard(&f, &root);
    assert_eq!(undone(&report), (vec![], vec![], strings(&["e"])), "{report}");
    drop(held);
    assert!(root.join("e").is_dir());
    let report = discard(&f, &root);
    assert_eq!(undone(&report), (vec![], vec![], vec![]), "{report}");
    assert_as_fresh(&f, &root, base, &[], "fresh");
}

/// Plain only: ProjFS refuses anything made in a view whose daemon is down. Empty folders made
/// meanwhile are found at start, so discard removes them.
pub fn discard_removes_empty_folders_made_while_the_daemon_was_down() {
    let mut f = Fixture::new(Kind::Plain);
    let base = f.server.land(0, &[("a.txt", Some(b"a")), ("d/b.txt", Some(b"b"))]);
    let root = f.view("v", None);
    f.stop();
    std::fs::create_dir_all(root.join("e/sub")).unwrap();
    std::fs::create_dir(root.join("d/e2")).unwrap();
    f.start();
    let report = discard(&f, &root);
    assert_eq!(undone(&report), (vec![], vec![], vec![]), "{report}");
    assert_as_fresh(&f, &root, base, &[], "fresh");
}

#[cfg(windows)]
fn open_for_reading(path: &Path) -> Box<dyn std::any::Any> {
    use std::os::windows::fs::OpenOptionsExt;
    const SHARE_READ: u32 = 1;
    Box::new(std::fs::File::options().read(true).share_mode(SHARE_READ).open(path).unwrap())
}

#[cfg(not(windows))]
fn open_for_reading(_path: &Path) -> Box<dyn std::any::Any> {
    unreachable!("the platform backend is Windows-only")
}

/// ProjFS. A file another process has open for reading can be read, so status lists it, but not
/// taken away: putting it back fails, and discard reports that error and leaves the edit.
pub fn discard_reports_a_file_it_can_read_but_not_replace() {
    let f = Fixture::new(Kind::Platform);
    f.server.land(0, &[("a.txt", Some(b"a")), ("b.txt", Some(b"b"))]);
    let root = f.view("v", None);
    std::fs::write(root.join("a.txt"), b"mine").unwrap();
    std::fs::write(root.join("b.txt"), b"mine too").unwrap();
    let held = open_for_reading(&root.join("a.txt"));
    let m = |p: &str| (p.to_string(), "modified".to_string(), false);
    let status = f.status(&root);
    assert_eq!(changes(&status), [m("a.txt"), m("b.txt")], "{status}");
    let report = discard(&f, &root);
    assert_eq!(undone(&report), (vec![], strings(&["b.txt"]), strings(&["a.txt"])), "{report}");
    assert!(report["failed"][0]["error"].as_str().unwrap().contains("with no sharing"), "{report}");
    drop(held);
    assert_eq!(std::fs::read(root.join("a.txt")).unwrap(), b"mine");
    let report = discard(&f, &root);
    assert_eq!(undone(&report), (vec![], strings(&["a.txt"]), vec![]), "{report}");
    assert_as_fresh(&f, &root, 1, &["a.txt", "b.txt"], "fresh");
}

/// Each file and folder under `dir`, as "path=sha256", "path/" or "path@" for a link, sorted.
fn tree_of(dir: &Path) -> Vec<String> {
    fn walk(dir: &Path, rel: &str, out: &mut Vec<String>) {
        for e in std::fs::read_dir(dir.join(rel)).unwrap() {
            let e = e.unwrap();
            let name = e.file_name().to_string_lossy().into_owned();
            let r = if rel.is_empty() { name } else { format!("{rel}/{name}") };
            let kind = e.file_type().unwrap();
            if kind.is_symlink() {
                out.push(format!("{r}@"));
            } else if kind.is_dir() {
                out.push(format!("{r}/"));
                walk(dir, &r, out);
            } else {
                out.push(format!("{r}={}", sha256_hex(&std::fs::read(dir.join(&r)).unwrap())));
            }
        }
    }
    let mut out = Vec::new();
    walk(dir, "", &mut out);
    out.sort();
    out
}

/// A folder outside every view, holding files and folders a link into a view would show.
fn outside_folder() -> (tempfile::TempDir, Vec<String>) {
    let o = tempfile::tempdir().unwrap();
    std::fs::write(o.path().join("precious.txt"), b"keep me").unwrap();
    std::fs::write(o.path().join("x.txt"), b"not the base's").unwrap();
    std::fs::write(o.path().join("k.txt"), b"k").unwrap();
    std::fs::create_dir_all(o.path().join("s")).unwrap();
    std::fs::write(o.path().join("s/z.txt"), b"outside z").unwrap();
    std::fs::create_dir_all(o.path().join("sub")).unwrap();
    std::fs::create_dir_all(o.path().join("empty")).unwrap();
    let tree = tree_of(o.path());
    (o, tree)
}

/// Holds the link at `path` itself open, so it cannot be removed.
#[cfg(windows)]
fn hold_link(path: &Path) -> Box<dyn std::any::Any> {
    use std::os::windows::fs::OpenOptionsExt;
    const SHARE_READ_WRITE: u32 = 3;
    const BACKUP_SEMANTICS_AND_OPEN_REPARSE_POINT: u32 = 0x0220_0000;
    Box::new(std::fs::File::options().read(true).share_mode(SHARE_READ_WRITE).custom_flags(BACKUP_SEMANTICS_AND_OPEN_REPARSE_POINT).open(path).unwrap())
}

#[cfg(not(windows))]
fn hold_link(_path: &Path) -> Box<dyn std::any::Any> {
    unreachable!("junctions are Windows-only")
}

fn set_read_only(path: &Path, on: bool) {
    let mut permissions = std::fs::metadata(path).unwrap().permissions();
    permissions.set_readonly(on);
    std::fs::set_permissions(path, permissions).unwrap();
}

/// A file renamed to another case is, as a case-sensitive checkout sees it, the base's file
/// removed and another added, also at the next status. Discard puts the base's spelling back.
pub fn discard_puts_back_a_file_renamed_to_another_case(kind: Kind) {
    let f = Fixture::new(kind);
    let base = f.server.land(0, &[("Foo.txt", Some(b"foo")), ("k.txt", Some(b"k"))]);
    let root = f.view("v", None);
    assert_eq!(std::fs::read(root.join("Foo.txt")).unwrap(), b"foo");
    std::fs::rename(root.join("Foo.txt"), root.join("foo.txt")).unwrap();
    f.renamed(&root, "Foo.txt", "foo.txt");
    let m = |p: &str, c: &str| (p.to_string(), c.to_string(), false);
    for _ in 0..2 {
        let status = f.status(&root);
        assert_eq!(changes(&status), [m("Foo.txt", "removed"), m("foo.txt", "added")], "{status}");
        assert_eq!(status["changes"][1]["sha256"], sha256_hex(b"foo"), "{status}");
    }
    let report = discard(&f, &root);
    assert_eq!(undone(&report), (strings(&["foo.txt"]), strings(&["Foo.txt"]), vec![]), "{report}");
    assert_as_fresh(&f, &root, base, &["Foo.txt"], "fresh");
}

/// A case rename lands as git records it: the old spelling removed, the new one added, and the
/// view is clean at the new base.
pub fn a_case_rename_lands_as_a_removal_and_an_addition(kind: Kind) {
    case_rename_lands(kind, "Foo.txt", "foo.txt");
}

pub fn a_non_ascii_case_rename_lands_as_a_removal_and_an_addition(kind: Kind) {
    case_rename_lands(kind, "\u{C4}.txt", "\u{E4}.txt");
}

fn case_rename_lands(kind: Kind, from: &str, to: &str) {
    let f = Fixture::new(kind);
    f.server.land(0, &[(from, Some(b"foo")), ("k.txt", Some(b"k"))]);
    let root = f.view("v", None);
    assert_eq!(std::fs::read(root.join(from)).unwrap(), b"foo");
    std::fs::rename(root.join(from), root.join(to)).unwrap();
    f.renamed(&root, from, to);
    let m = |p: &str, c: &str| (p.to_string(), c.to_string(), false);
    assert_eq!(changes(&f.status(&root)), [m(from, "removed"), m(to, "added")]);
    let number = submit(&f, &root, "a case rename");
    assert_eq!(landed(&f, number), [(from.to_string(), None), (to.to_string(), Some(sha256_hex(b"foo")))]);
    assert_clean(&f.status(&root), number);
    let mut expected = vec![to.to_string(), "k.txt".to_string()];
    expected.sort();
    assert_eq!(names(&root), expected);
    assert_eq!(std::fs::read(root.join(to)).unwrap(), b"foo");
}

/// Listed by lowercase, as before the NTFS fold, which is uppercase: `[\]^_` sort before letters.
pub fn status_lists_changes_by_their_lowercase(kind: Kind) {
    let f = Fixture::new(kind);
    f.server.land(0, &[("k.txt", Some(b"k"))]);
    let root = f.view("v", None);
    for p in ["ab.md", "a_b.md", "a[b.md", "aZ.md", "a^.md"] {
        std::fs::write(root.join(p), b"x").unwrap();
    }
    let listed: Vec<String> = f.status(&root)["changes"].as_array().unwrap().iter().map(|c| c["path"].as_str().unwrap().to_string()).collect();
    assert_eq!(listed, ["a[b.md", "a^.md", "a_b.md", "ab.md", "aZ.md"]);
}

/// Pairs `char::to_lowercase` merges and NTFS keeps apart: each new name is a new file beside
/// the base's, which stays, and lands as one.
pub fn names_ntfs_keeps_apart_are_separate_files(kind: Kind) {
    let pairs = [
        ("docs/k.md", "docs/\u{212A}.md"),
        ("docs/\u{DF}.md", "docs/\u{1E9E}.md"),
        ("docs/\u{3C9}.md", "docs/\u{2126}.md"),
        ("docs/\u{AB70}.md", "docs/\u{13A0}.md"),
        ("docs/\u{10428}.md", "docs/\u{10400}.md"),
    ];
    let f = Fixture::new(kind);
    let mut base: Vec<(&str, Option<&[u8]>)> = pairs.iter().map(|(old, _)| (*old, Some(&b"base"[..]))).collect();
    base.push(("k.txt", Some(b"k")));
    f.server.land(0, &base);
    let root = f.view("v", None);
    for (old, new) in pairs {
        assert_eq!(std::fs::read(root.join(old)).unwrap(), b"base");
        std::fs::write(root.join(new), b"new").unwrap();
        assert_eq!(std::fs::read(root.join(old)).unwrap(), b"base", "{new} replaced {old}");
    }
    let m = |p: &str, c: &str| (p.to_string(), c.to_string(), false);
    let mut expected: Vec<_> = pairs.iter().map(|(_, new)| m(new, "added")).collect();
    expected.sort();
    assert_eq!(changes(&f.status(&root)), expected);
    let number = submit(&f, &root, "names NTFS keeps apart");
    let mut added: Vec<_> = pairs.iter().map(|(_, new)| (new.to_string(), Some(sha256_hex(b"new")))).collect();
    added.sort();
    assert_eq!(landed(&f, number), added);
    assert_clean(&f.status(&root), number);
    let tree = f.server.client().tree(number).unwrap().unwrap();
    for (old, _) in pairs {
        assert!(tree.iter().any(|e| e.path == old), "{old} left the tree");
    }
    let mut on_disk: Vec<String> = pairs.iter().flat_map(|(old, new)| [*old, *new]).map(|p| p.trim_start_matches("docs/").to_string()).collect();
    on_disk.sort();
    assert_eq!(names(&root.join("docs")), on_disk);
}

/// Plain only: ProjFS refuses to rename a folder to another case. Each file under one renamed so
/// is removed under the base's spelling and added under the new one; discard puts the base's
/// folder back.
pub fn discard_puts_back_a_folder_renamed_to_another_case() {
    let f = Fixture::new(Kind::Plain);
    let base = f.server.land(0, &[("D/x.txt", Some(b"x")), ("k.txt", Some(b"k"))]);
    let root = f.view("v", None);
    std::fs::rename(root.join("D"), root.join("d")).unwrap();
    f.renamed(&root, "D", "d");
    let m = |p: &str, c: &str| (p.to_string(), c.to_string(), false);
    let status = f.status(&root);
    assert_eq!(changes(&status), [m("D/x.txt", "removed"), m("d/x.txt", "added")], "{status}");
    let report = discard(&f, &root);
    assert_eq!(undone(&report), (strings(&["d/x.txt"]), strings(&["D/x.txt"]), vec![]), "{report}");
    assert_as_fresh(&f, &root, base, &[], "fresh");
}

/// A base file written with its own bytes and made read-only is no change, so status shows none,
/// but discard clears the bit, so the file can be written over as a new view's can.
pub fn discard_clears_a_read_only_bit(kind: Kind) {
    let f = Fixture::new(kind);
    let base = f.server.land(0, &[("a.txt", Some(b"a")), ("k.txt", Some(b"k"))]);
    let root = f.view("v", None);
    std::fs::write(root.join("a.txt"), b"a").unwrap();
    set_read_only(&root.join("a.txt"), true);
    assert_clean(&f.status(&root), base);
    let report = discard(&f, &root);
    assert_eq!(undone(&report), (vec![], strings(&["a.txt"]), vec![]), "{report}");
    assert!(!std::fs::metadata(root.join("a.txt")).unwrap().permissions().readonly());
    std::fs::write(root.join("a.txt"), b"overlay").unwrap();
    let report = discard(&f, &root);
    assert_eq!(undone(&report), (vec![], strings(&["a.txt"]), vec![]), "{report}");
    assert_as_fresh(&f, &root, base, &["a.txt"], "fresh");
}

/// As above with the file only read, never written. On ProjFS setting the bit raises no
/// notification, so discard finds the placeholder by looking at what is on disk.
pub fn discard_clears_a_read_only_bit_on_an_unwritten_file(kind: Kind) {
    let f = Fixture::new(kind);
    let base = f.server.land(0, &[("a.txt", Some(b"a")), ("k.txt", Some(b"k"))]);
    let root = f.view("v", None);
    assert_eq!(std::fs::read(root.join("a.txt")).unwrap(), b"a");
    set_read_only(&root.join("a.txt"), true);
    assert_clean(&f.status(&root), base);
    let report = discard(&f, &root);
    assert_eq!(undone(&report), (vec![], strings(&["a.txt"]), vec![]), "{report}");
    assert!(!std::fs::metadata(root.join("a.txt")).unwrap().permissions().readonly());
    std::fs::write(root.join("a.txt"), b"overlay").unwrap();
    let report = discard(&f, &root);
    assert_eq!(undone(&report), (vec![], strings(&["a.txt"]), vec![]), "{report}");
    assert_as_fresh(&f, &root, base, &["a.txt"], "fresh");
}

/// ProjFS. Base files that hold the base's bytes but not as a new view holds them (rewritten
/// with the same bytes, then perhaps given a second stream or a hidden bit; an older mtime) are
/// no change, so status shows none, also when asked twice; discard puts each back unread.
pub fn discard_resets_base_files_changed_but_for_their_bytes() {
    let f = Fixture::new(Kind::Platform);
    let names = ["a.txt", "b.txt", "c.txt", "d.txt"];
    let base = f.server.land(0, &[("a.txt", Some(b"a")), ("b.txt", Some(b"b")), ("c.txt", Some(b"c")), ("d.txt", Some(b"d")), ("k.txt", Some(b"k"))]);
    let root = f.view("v", None);
    for name in names {
        assert!(!std::fs::read(root.join(name)).unwrap().is_empty());
    }
    std::fs::write(root.join("a.txt"), b"a").unwrap();
    std::fs::write(root.join("b.txt"), b"b").unwrap();
    std::fs::write(root.join("b.txt:extra"), b"stream").unwrap();
    let old = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000);
    std::fs::File::options().write(true).open(root.join("c.txt")).unwrap().set_modified(old).unwrap();
    std::fs::write(root.join("d.txt"), b"d").unwrap();
    let hidden = std::process::Command::new("attrib").arg("+h").arg(root.join("d.txt")).output().unwrap();
    assert!(hidden.status.success(), "{}", stderr(&hidden));
    assert_clean(&f.status(&root), base);
    assert_clean(&f.status(&root), base);
    let report = discard(&f, &root);
    assert_eq!(undone(&report), (vec![], strings(&names), vec![]), "{report}");
    assert!(std::fs::read(root.join("b.txt:extra")).is_err(), "the stream was left");
    assert_as_fresh(&f, &root, base, &names, "fresh");
}

/// A junction made where the base has a file is that file removed and a link added: submit
/// refuses it as it refuses any link, and discard removes the link, never what it points at,
/// and puts the file back.
pub fn discard_removes_a_junction_made_over_a_file(kind: Kind) {
    let f = Fixture::new(kind);
    let base = f.server.land(0, &[("x", Some(b"x")), ("k.txt", Some(b"k"))]);
    let root = f.view("v", None);
    let (outside, before) = outside_folder();
    assert_eq!(std::fs::read(root.join("x")).unwrap(), b"x");
    std::fs::remove_file(root.join("x")).unwrap();
    junction(&root.join("x"), outside.path());
    let m = |p: &str, c: &str| (p.to_string(), c.to_string(), false);
    let status = f.status(&root);
    assert_eq!(changes(&status), [m("x", "added"), m("x", "removed")], "{status}");
    assert!(refused_submit(&f, &root, "a link over a file").contains("is a link"));
    assert_eq!(f.server.client().latest().unwrap(), base);
    let report = discard(&f, &root);
    assert_eq!(undone(&report), (strings(&["x"]), strings(&["x"]), vec![]), "{report}");
    assert_eq!(tree_of(outside.path()), before);
    assert_as_fresh(&f, &root, base, &["x"], "fresh");
}

/// Folders made in a base folder and seen by a command, then the folder swapped for a junction
/// another process holds open: discard reports the link and acts on nothing through it, folders
/// of the same names included; released, the next discard removes it.
pub fn discard_acts_on_nothing_through_a_link_it_could_not_remove(kind: Kind) {
    let f = Fixture::new(kind);
    let base = f.server.land(0, &[("a.txt", Some(b"a")), ("d/x.txt", Some(b"x"))]);
    let root = f.view("v", None);
    let (outside, before) = outside_folder();
    assert_eq!(std::fs::read(root.join("d/x.txt")).unwrap(), b"x");
    std::fs::create_dir(root.join("d/sub")).unwrap();
    std::fs::create_dir(root.join("d/empty")).unwrap();
    f.status(&root);
    std::fs::remove_dir_all(root.join("d")).unwrap();
    junction(&root.join("d"), outside.path());
    let held = hold_link(&root.join("d"));
    let report = discard(&f, &root);
    assert_eq!(undone(&report), (vec![], vec![], strings(&["d"])), "{report}");
    assert_eq!(tree_of(outside.path()), before);
    drop(held);
    let report = discard(&f, &root);
    assert_eq!(undone(&report), (strings(&["d"]), strings(&["d/x.txt"]), vec![]), "{report}");
    assert_eq!(tree_of(outside.path()), before);
    assert_as_fresh(&f, &root, base, &[], "fresh");
}

/// ProjFS. A folder discard could not check is left as it is, with every folder under it, even an
/// empty one of the user's; the next discard removes them.
pub fn discard_leaves_folders_under_a_path_it_could_not_check() {
    let mut f = Fixture::new(Kind::Platform);
    let base = f.server.land(0, &[("a.txt", Some(b"a"))]);
    let root = f.view("v", None);
    std::fs::create_dir_all(root.join("u/v")).unwrap();
    let report = json(&f.nuc_failing(&root, &["discard", "--json"], "fail-classify=u"));
    assert_eq!(undone(&report), (vec![], vec![], strings(&["u"])), "{report}");
    assert!(root.join("u/v").is_dir(), "a folder under one discard could not check was removed");
    let report = discard(&f, &root);
    assert_eq!(undone(&report), (vec![], vec![], vec![]), "{report}");
    assert_as_fresh(&f, &root, base, &[], "fresh");
}

/// Files outside the view hardlinked into it, over base files and as a new one: discard, and a
/// sync over one holding the base's bytes, put new files in their place and never write through
/// a link, so every file outside keeps its bytes.
pub fn discard_and_sync_never_write_through_a_hardlink(kind: Kind) {
    let f = Fixture::new(kind);
    let base = f.server.land(0, &[("a.txt", Some(b"a")), ("d/x.txt", Some(b"x")), ("k.txt", Some(b"k"))]);
    let root = f.view("v", None);
    let (outside, before) = outside_folder();
    let o = outside.path();
    assert_eq!(std::fs::read(root.join("a.txt")).unwrap(), b"a");
    assert_eq!(std::fs::read(root.join("d/x.txt")).unwrap(), b"x");
    std::fs::remove_file(root.join("a.txt")).unwrap();
    std::fs::hard_link(o.join("x.txt"), root.join("a.txt")).unwrap();
    std::fs::remove_file(root.join("d/x.txt")).unwrap();
    std::fs::hard_link(o.join("precious.txt"), root.join("d/x.txt")).unwrap();
    std::fs::hard_link(o.join("s/z.txt"), root.join("h.txt")).unwrap();
    let m = |p: &str, c: &str| (p.to_string(), c.to_string(), false);
    let status = f.status(&root);
    assert_eq!(changes(&status), [m("a.txt", "modified"), m("d/x.txt", "modified"), m("h.txt", "added")], "{status}");
    let report = discard(&f, &root);
    assert_eq!(undone(&report), (strings(&["h.txt"]), strings(&["a.txt", "d/x.txt"]), vec![]), "{report}");
    assert_eq!(tree_of(o), before);
    assert_as_fresh(&f, &root, base, &[], "fresh");
    std::fs::remove_file(root.join("k.txt")).unwrap();
    std::fs::hard_link(o.join("k.txt"), root.join("k.txt")).unwrap();
    let next = f.server.land(base, &[("k.txt", Some(b"k2")), ("a.txt", Some(b"a2"))]);
    let report = json(&f.nuc(&root, &["sync", "--json"]));
    let outcome = (report["to"].as_i64(), report["conflicts"].clone(), report["failed"].clone());
    assert_eq!(outcome, (Some(next), serde_json::json!([]), serde_json::json!([])), "{report}");
    assert_eq!(std::fs::read(root.join("k.txt")).unwrap(), b"k2");
    assert_eq!(tree_of(o), before);
}

/// A union merge puts the merged file in place of the local one, never writing through it, so a
/// file outside the view hardlinked to it keeps its bytes.
pub fn a_union_merge_never_writes_through_a_hardlink(kind: Kind) {
    let f = Fixture::new(kind);
    let path = "notes.txt";
    f.server.land(0, &[(".gitattributes", Some(b"notes.txt merge=union\n")), (path, Some(b"n0\n"))]);
    let root = f.view("v", None);
    let outside = tempfile::tempdir().unwrap();
    std::fs::write(outside.path().join(path), b"n0\nmine\n").unwrap();
    assert_eq!(std::fs::read(root.join(path)).unwrap(), b"n0\n");
    std::fs::remove_file(root.join(path)).unwrap();
    std::fs::hard_link(outside.path().join(path), root.join(path)).unwrap();
    f.server.land(1, &[(path, Some(b"n0\ntheirs\n"))]);
    let report = json(&f.nuc(&root, &["sync", "--json"]));
    assert_eq!(report["union_merged"], serde_json::json!([path]), "{report}");
    assert_eq!(std::fs::read(root.join(path)).unwrap(), b"n0\nmine\ntheirs\n");
    assert_eq!(std::fs::read(outside.path().join(path)).unwrap(), b"n0\nmine\n");
}

/// Plain only: ProjFS refuses a link made while its daemon is down. A base folder swapped for a
/// junction meanwhile: start never lists what the junction points at, so it finds the link, and
/// nothing under it from such a listing (d/y.txt, which the outside folder lacks).
pub fn start_never_lists_a_folder_through_a_link() {
    let mut f = Fixture::new(Kind::Plain);
    f.server.land(0, &[("a.txt", Some(b"a")), ("d/x.txt", Some(b"x")), ("d/y.txt", Some(b"y")), ("d/s/z.txt", Some(b"z"))]);
    let root = f.view("v", None);
    assert_clean(&f.status(&root), 1);
    let (outside, before) = outside_folder();
    f.stop();
    std::fs::remove_dir_all(root.join("d")).unwrap();
    junction(&root.join("d"), outside.path());
    f.start();
    assert_eq!(touched_rows(&f), ["d"]);
    assert_eq!(tree_of(outside.path()), before);
}

/// ProjFS: placeholders only read, then given a second stream or a hidden bit. Neither raises a
/// notification, so discard finds them by looking at what is on disk.
pub fn discard_resets_unwritten_placeholders_given_a_stream_or_attribute() {
    let f = Fixture::new(Kind::Platform);
    let base = f.server.land(0, &[("b.txt", Some(b"b")), ("d.txt", Some(b"d")), ("k.txt", Some(b"k"))]);
    let root = f.view("v", None);
    for name in ["b.txt", "d.txt"] {
        assert!(!std::fs::read(root.join(name)).unwrap().is_empty());
    }
    std::fs::write(root.join("b.txt:extra"), b"stream").unwrap();
    let hidden = std::process::Command::new("attrib").arg("+h").arg(root.join("d.txt")).output().unwrap();
    assert!(hidden.status.success(), "{}", stderr(&hidden));
    assert_clean(&f.status(&root), base);
    let report = discard(&f, &root);
    assert_eq!(undone(&report), (vec![], strings(&["b.txt", "d.txt"]), vec![]), "{report}");
    assert!(std::fs::read(root.join("b.txt:extra")).is_err(), "the stream was left");
    assert_as_fresh(&f, &root, base, &["b.txt", "d.txt"], "fresh");
}

/// ProjFS. A base folder whose files were read is swapped for a junction while the daemon runs,
/// then the daemon is killed: the next start never lists through the junction, so hides nothing
/// under it the folder it points at lacks (d/y.txt). Discard then puts the folder back.
pub fn start_never_lists_through_a_link_for_files_placed_under_it() {
    let mut f = Fixture::new(Kind::Platform);
    let base = f.server.land(0, &[("a.txt", Some(b"a")), ("d/x.txt", Some(b"x")), ("d/y.txt", Some(b"y"))]);
    let root = f.view("v", None);
    for p in ["d/x.txt", "d/y.txt"] {
        assert!(!std::fs::read(root.join(p)).unwrap().is_empty());
    }
    let (outside, before) = outside_folder();
    std::fs::remove_dir_all(root.join("d")).unwrap();
    junction(&root.join("d"), outside.path());
    f.stop();
    let status = f.status(&root);
    assert_eq!(hidden_rows(&f), Vec::<String>::new(), "{status}");
    let report = discard(&f, &root);
    assert_eq!(report["failed"], serde_json::json!([]), "{report}");
    assert_eq!(tree_of(outside.path()), before);
    assert_clean(&f.status(&root), base);
    assert_eq!(std::fs::read(root.join("d/y.txt")).unwrap(), b"y");
}

/// ProjFS. A union merge killed once the user's file is moved aside and before the merged one is
/// in: the next start puts the user's file back, so the merge is made again over it, and leaves
/// nothing in the stash.
pub fn a_kill_inside_a_merge_puts_the_old_file_back() {
    let mut f = Fixture::new(Kind::Platform);
    let path = "notes.txt";
    f.server.land(0, &[(".gitattributes", Some(b"notes.txt merge=union\n")), (path, Some(b"n0\n"))]);
    let root = f.view("v", None);
    std::fs::write(root.join(path), b"n0\nmine\n").unwrap();
    f.server.land(1, &[(path, Some(b"n0\ntheirs\n"))]);
    let out = f.nuc_failing(&root, &["sync", "--json"], "exit-after-handle-delete=notes.txt");
    assert!(!out.status.success(), "the daemon was not killed: {}", String::from_utf8_lossy(&out.stdout));
    let stashed = || std::fs::read_dir(root.join(".nuc").join(nuc::view::STASH_DIR)).map(|d| d.count()).unwrap_or(0);
    assert_eq!(stashed(), 1, "killed before the old file was moved aside");
    f.stop();
    let status = f.status(&root);
    assert_eq!(std::fs::read(root.join(path)).unwrap(), b"n0\nmine\ntheirs\n", "{status}");
    assert_eq!(conflicts(&status), Vec::<String>::new(), "{status}");
    assert_eq!(stashed(), 0, "the old version was left in the stash");
}

/// ProjFS. A read-only file in a folder made here is swapped whole for its new version by a sync:
/// the old one is moved to the stash and then deleted from it, read-only bit and all.
pub fn a_read_only_file_swapped_out_leaves_nothing_in_the_stash() {
    let f = Fixture::new(Kind::Platform);
    f.server.land(0, &[("a.txt", Some(b"a"))]);
    let root = f.view("v", None);
    std::fs::create_dir(root.join("new")).unwrap();
    std::fs::write(root.join("new/n.txt"), b"n1").unwrap();
    submit(&f, &root, "a folder");
    set_read_only(&root.join("new/n.txt"), true);
    f.server.land(2, &[("new/n.txt", Some(b"n2"))]);
    let report = json(&f.nuc(&root, &["sync", "--json"]));
    assert_eq!(report["failed"], serde_json::json!([]), "{report}");
    assert_eq!(std::fs::read(root.join("new/n.txt")).unwrap(), b"n2", "{report}");
    let stashed = std::fs::read_dir(root.join(".nuc").join(nuc::view::STASH_DIR)).map(|d| d.count()).unwrap_or(0);
    assert_eq!(stashed, 0, "the old version was left in the stash");
}

/// ProjFS: how many paths the hydration log holds, once it has recorded everything.
fn hydration_records(f: &Fixture, root: &Path) -> usize {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    loop {
        let v = json(&f.nuc(root, &["status", "--hydrated", "--json"]));
        if v["live"]["unrecorded"].as_u64() == Some(0) {
            return v["records"].as_array().unwrap().len();
        }
        assert!(std::time::Instant::now() < deadline, "the hydration log never caught up: {v}");
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

#[cfg(windows)]
fn attributes(path: &Path) -> u32 {
    use std::os::windows::fs::MetadataExt;
    std::fs::symlink_metadata(path).unwrap().file_attributes()
}

#[cfg(not(windows))]
fn attributes(_path: &Path) -> u32 {
    unreachable!("attributes are Windows-only")
}

/// Adds `bits` (FILE_ATTRIBUTE_*) to what `path` has.
#[cfg(windows)]
fn add_attributes(path: &Path, bits: u32) {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::SetFileAttributesW;
    // Of what GetFileAttributes reports, only these can be passed back.
    let settable = attributes(path) & (0x1 | 0x2 | 0x4 | 0x20 | 0x100 | 0x1000 | 0x2000);
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
    assert!(unsafe { SetFileAttributesW(wide.as_ptr(), settable | bits) } != 0, "{}", std::io::Error::last_os_error());
}

#[cfg(not(windows))]
fn add_attributes(_path: &Path, _bits: u32) {
    unreachable!("attributes are Windows-only")
}

/// Sets `path`'s mtime through a handle that may only write attributes, so a placeholder is
/// neither read nor written.
#[cfg(windows)]
fn set_mtime_only(path: &Path, mtime: std::time::SystemTime) {
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_WRITE_ATTRIBUTES: u32 = 0x100;
    std::fs::OpenOptions::new().access_mode(FILE_WRITE_ATTRIBUTES).open(path).unwrap().set_modified(mtime).unwrap();
}

#[cfg(not(windows))]
fn set_mtime_only(_path: &Path, _mtime: std::time::SystemTime) {
    unreachable!("the platform backend is Windows-only")
}

/// Runs a Windows tool on `path`, which must succeed.
fn run_on(tool: &[&str], path: &Path) {
    let out = std::process::Command::new(tool[0]).args(&tool[1..]).arg(path).output().unwrap();
    assert!(out.status.success(), "{tool:?}: {}{}", String::from_utf8_lossy(&out.stdout), stderr(&out));
}

/// Attributes a new view's files and folders never have (read-only, hidden, system, temporary,
/// sparse, compressed, offline, not indexed).
const OWN_ATTRIBUTES: u32 = 0x1 | 0x2 | 0x4 | 0x100 | 0x200 | 0x800 | 0x1000 | 0x2000;

/// The named streams of `path`, file or folder.
#[cfg(windows)]
fn named_streams(path: &Path) -> Vec<String> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::Storage::FileSystem::{FindClose, FindFirstStreamW, FindNextStreamW, FindStreamInfoStandard, WIN32_FIND_STREAM_DATA};
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
    let mut data = WIN32_FIND_STREAM_DATA::default();
    let found = unsafe { FindFirstStreamW(wide.as_ptr(), FindStreamInfoStandard, &mut data as *mut _ as *mut std::ffi::c_void, 0) };
    if found == INVALID_HANDLE_VALUE {
        return Vec::new();
    }
    let mut out = Vec::new();
    loop {
        let len = data.cStreamName.iter().position(|&c| c == 0).unwrap();
        let name = String::from_utf16_lossy(&data.cStreamName[..len]);
        if name != "::$DATA" {
            out.push(name);
        }
        if unsafe { FindNextStreamW(found, &mut data as *mut _ as *mut std::ffi::c_void) } == 0 {
            break;
        }
    }
    unsafe { FindClose(found) };
    out
}

#[cfg(not(windows))]
fn named_streams(_path: &Path) -> Vec<String> {
    unreachable!("named streams are Windows-only")
}

/// A new file in a base folder nobody read, and a file of another such folder renamed to
/// another case. Each makes its folder a dirty placeholder, which is still the provider's
/// folder: discard removes both files and leaves both folders.
pub fn discard_keeps_base_folders_a_file_was_added_to(kind: Kind) {
    let f = Fixture::new(kind);
    let base = f.server.land(0, &[("a.txt", Some(b"a")), ("d/x.txt", Some(b"x")), ("d/y.txt", Some(b"y")), ("e/z.txt", Some(b"z"))]);
    let root = f.view("v", None);
    std::fs::write(root.join("d/new.txt"), b"new").unwrap();
    std::fs::rename(root.join("e/z.txt"), root.join("e/Z.txt")).unwrap();
    f.renamed(&root, "e/z.txt", "e/Z.txt");
    let report = discard(&f, &root);
    assert_eq!(undone(&report), (strings(&["d/new.txt", "e/Z.txt"]), strings(&["e/z.txt"]), vec![]), "{report}");
    assert_as_fresh(&f, &root, base, &["e/z.txt"], "fresh");
}

/// ProjFS. A base folder discard leaves a dirty placeholder (a file was written into it) or
/// resets in place (made hidden), since files of each are on disk: a sync that drops every file
/// of both removes both, as a new view at that base has neither.
pub fn a_sync_removes_a_dropped_folder_discard_left_changed() {
    let f = Fixture::new(Kind::Platform);
    let files: [(&str, Option<&[u8]>); 4] = [("a.txt", Some(b"a")), ("d/x.txt", Some(b"x")), ("d/y.txt", Some(b"y")), ("h/z.txt", Some(b"z"))];
    let base = f.server.land(0, &files);
    let root = f.view("v", None);
    assert_eq!(std::fs::read(root.join("d/x.txt")).unwrap(), b"x");
    assert_eq!(std::fs::read(root.join("h/z.txt")).unwrap(), b"z");
    std::fs::write(root.join("d/new.txt"), b"new").unwrap();
    run_on(&["attrib", "+h"], &root.join("h"));
    let report = discard(&f, &root);
    assert_eq!(undone(&report), (strings(&["d/new.txt"]), strings(&["h"]), vec![]), "{report}");
    assert_clean(&f.status(&root), base);
    let next = f.server.land(base, &[("d/x.txt", None), ("d/y.txt", None), ("h/z.txt", None)]);
    let report = json(&f.nuc(&root, &["sync", "--json"]));
    assert_eq!((report["to"].as_i64(), report["failed"].clone()), (Some(next), serde_json::json!([])), "{report}");
    assert_eq!(names(&root), ["a.txt"]);
    assert_as_fresh(&f, &root, next, &[], "fresh");
}

/// Base folders given an attribute or a stream: one with files on disk, one under it, one never
/// opened. Status shows no change; discard takes each back to what a new view holds and reports
/// it. On ProjFS the one never opened is the provider's clean placeholder again.
pub fn discard_resets_base_folders_given_attributes_or_streams(kind: Kind) {
    let f = Fixture::new(kind);
    let base = f.server.land(0, &[("a.txt", Some(b"a")), ("d/x.txt", Some(b"x")), ("d/s/y.txt", Some(b"y")), ("e/z.txt", Some(b"z"))]);
    let root = f.view("v", None);
    assert_eq!(std::fs::read(root.join("d/x.txt")).unwrap(), b"x");
    run_on(&["attrib", "+h"], &root.join("d"));
    run_on(&["attrib", "+r"], &root.join("d").join("s"));
    run_on(&["attrib", "+h", "+s"], &root.join("e"));
    std::fs::write(format!("{}:extra", root.join("d").display()), b"folder stream").unwrap();
    assert_eq!(named_streams(&root.join("d")), [":extra:$DATA"]);
    assert_clean(&f.status(&root), base);
    let report = discard(&f, &root);
    assert_eq!(undone(&report), (vec![], strings(&["d", "d/s", "e"]), vec![]), "{report}");
    for dir in [root.join("d"), root.join("d").join("s"), root.join("e")] {
        assert_eq!(attributes(&dir) & OWN_ATTRIBUTES, 0, "{}", dir.display());
        assert_eq!(named_streams(&dir), Vec::<String>::new(), "{}", dir.display());
    }
    if kind == Kind::Platform {
        assert!(unread_placeholder(&root, "e"), "e is not the provider's clean placeholder");
    }
    let report = discard(&f, &root);
    assert_eq!(undone(&report), (vec![], vec![], vec![]), "{report}");
    assert_as_fresh(&f, &root, base, &[], "fresh");
}

/// While the daemon is down, changes ProjFS keeps no mark of: a stream on a file only read, an
/// older mtime on one only placed. Discard finds and resets both, reading neither.
pub fn discard_resets_files_changed_while_the_daemon_was_down(kind: Kind) {
    let mut f = Fixture::new(kind);
    let base = f.server.land(0, &[("b.txt", Some(b"b")), ("c.txt", Some(b"c")), ("k.txt", Some(b"k"))]);
    let root = f.view("v", None);
    assert_eq!(std::fs::read(root.join("b.txt")).unwrap(), b"b");
    let placed = std::fs::symlink_metadata(root.join("c.txt")).unwrap().modified().unwrap();
    assert_clean(&f.status(&root), base);
    f.stop();
    // ProjFS fails the write, the provider being down, but the stream is made.
    let _ = std::fs::write(root.join("b.txt:s"), b"s");
    assert_eq!(named_streams(&root.join("b.txt")), [":s:$DATA"]);
    set_mtime_only(&root.join("c.txt"), std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000));
    f.start();
    assert_clean(&f.status(&root), base);
    let report = discard(&f, &root);
    assert_eq!(undone(&report), (vec![], strings(&["b.txt", "c.txt"]), vec![]), "{report}");
    assert_eq!(named_streams(&root.join("b.txt")), Vec::<String>::new());
    assert_eq!(std::fs::symlink_metadata(root.join("c.txt")).unwrap().modified().unwrap(), placed);
    assert_as_fresh(&f, &root, base, &["b.txt", "c.txt"], "fresh");
}

/// Base files given attributes a new view's files never have, some only read and some written
/// again with their own bytes and mtime: sparse, compressed, temporary, not indexed. Status shows
/// no change; discard puts each back as a new view holds it.
pub fn discard_resets_base_files_given_attributes_a_new_view_lacks(kind: Kind) {
    let f = Fixture::new(kind);
    let names = ["a.txt", "b.txt", "c.txt", "d.txt", "e.txt", "g.txt", "k.txt"];
    let contents: Vec<(String, Vec<u8>)> = names.iter().map(|n| (n.to_string(), format!("{n} content\n").into_bytes())).collect();
    let files: Vec<(&str, Option<&[u8]>)> = contents.iter().map(|(p, b)| (p.as_str(), Some(b.as_slice()))).collect();
    let base = f.server.land(0, &files);
    let root = f.view("v", None);
    for (name, bytes) in &contents[..6] {
        assert_eq!(&std::fs::read(root.join(name)).unwrap(), bytes);
    }
    for (name, bytes) in contents.iter().filter(|(n, _)| ["a.txt", "d.txt", "g.txt"].contains(&n.as_str())) {
        let mtime = std::fs::symlink_metadata(root.join(name)).unwrap().modified().unwrap();
        std::fs::write(root.join(name), bytes).unwrap();
        std::fs::File::options().write(true).open(root.join(name)).unwrap().set_modified(mtime).unwrap();
    }
    run_on(&["fsutil", "sparse", "setflag"], &root.join("a.txt"));
    run_on(&["compact", "/c", "/q"], &root.join("b.txt"));
    add_attributes(&root.join("c.txt"), 0x100);
    run_on(&["compact", "/c", "/q"], &root.join("d.txt"));
    add_attributes(&root.join("e.txt"), 0x2000);
    add_attributes(&root.join("g.txt"), 0x2000);
    let set: Vec<u32> = names[..6].iter().map(|n| attributes(&root.join(n)) & OWN_ATTRIBUTES).collect();
    assert_eq!(set, [0x200, 0x800, 0x100, 0x800, 0x2000, 0x2000]);
    assert_clean(&f.status(&root), base);
    let report = discard(&f, &root);
    assert_eq!(undone(&report), (vec![], strings(&names[..6]), vec![]), "{report}");
    for name in &names[..6] {
        assert_eq!(attributes(&root.join(name)) & OWN_ATTRIBUTES, 0, "{name}");
    }
    assert_as_fresh(&f, &root, base, &names[..6], "fresh");
}

/// A base file swapped for a hardlink to a file outside the view with the same bytes and mtime:
/// no change, but a write to it would reach the outside file. Discard puts a new file in its
/// place, so the next write stays in the view.
pub fn discard_replaces_a_base_file_hardlinked_with_its_own_bytes(kind: Kind) {
    let f = Fixture::new(kind);
    let base = f.server.land(0, &[("a.txt", Some(b"a")), ("k.txt", Some(b"k"))]);
    let root = f.view("v", None);
    let outside = tempfile::tempdir().unwrap();
    let o = outside.path().join("a.txt");
    let mtime = std::fs::symlink_metadata(root.join("a.txt")).unwrap().modified().unwrap();
    std::fs::write(&o, b"a").unwrap();
    std::fs::File::options().write(true).open(&o).unwrap().set_modified(mtime).unwrap();
    std::fs::remove_file(root.join("a.txt")).unwrap();
    std::fs::hard_link(&o, root.join("a.txt")).unwrap();
    assert_clean(&f.status(&root), base);
    let report = discard(&f, &root);
    assert_eq!(undone(&report), (vec![], strings(&["a.txt"]), vec![]), "{report}");
    assert_eq!(std::fs::read(&o).unwrap(), b"a");
    std::fs::write(root.join("a.txt"), b"overlay").unwrap();
    assert_eq!(std::fs::read(&o).unwrap(), b"a", "the write reached the file outside");
    let report = discard(&f, &root);
    assert_eq!(undone(&report), (vec![], strings(&["a.txt"]), vec![]), "{report}");
    assert_as_fresh(&f, &root, base, &["a.txt"], "fresh");
}

/// ProjFS. Placeholders never read, given an older mtime, a read-only bit or a stream: discard
/// puts each back without reading it, so the hydration log gains nothing.
pub fn discard_resets_unread_placeholders_without_hydrating_them() {
    let f = Fixture::new(Kind::Platform);
    let base = f.server.land(0, &[("a.txt", Some(b"a")), ("b.txt", Some(b"b")), ("c.txt", Some(b"c")), ("k.txt", Some(b"k"))]);
    let root = f.view("v", None);
    set_mtime_only(&root.join("a.txt"), std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000));
    run_on(&["attrib", "+r"], &root.join("b.txt"));
    std::fs::write(root.join("c.txt:s"), b"s").unwrap();
    for name in ["a.txt", "b.txt", "c.txt"] {
        assert!(!is_hydrated(&root, name), "{name} was hydrated");
    }
    let before = hydration_records(&f, &root);
    let report = discard(&f, &root);
    assert_eq!(undone(&report), (vec![], strings(&["a.txt", "b.txt", "c.txt"]), vec![]), "{report}");
    assert_eq!(hydration_records(&f, &root), before, "discard hydrated a placeholder");
    assert_as_fresh(&f, &root, base, &["a.txt", "b.txt", "c.txt"], "fresh");
}

/// ProjFS: `rel` is on disk with the provider's bytes in it.
#[cfg(windows)]
fn is_hydrated(root: &Path, rel: &str) -> bool {
    use windows_sys::Win32::Storage::ProjectedFileSystem::{PRJ_FILE_STATE_FULL, PRJ_FILE_STATE_HYDRATED_PLACEHOLDER};
    nuc::view::projfs::on_disk(root, rel).unwrap().is_some_and(|s| s & (PRJ_FILE_STATE_HYDRATED_PLACEHOLDER | PRJ_FILE_STATE_FULL) != 0)
}

#[cfg(not(windows))]
fn is_hydrated(_root: &Path, _rel: &str) -> bool {
    unreachable!("the platform backend is Windows-only")
}

/// Files discard wrote whole into a folder the user made over a base folder, then, unwritten,
/// given a stream, a hidden bit and an older mtime: nothing reports them, and discard finds and
/// replaces each.
pub fn discard_resets_files_it_wrote_whole_once_changed_but_for_their_bytes(kind: Kind) {
    let f = Fixture::new(kind);
    let base = f.server.land(0, &[("a.txt", Some(b"a")), ("d/x.txt", Some(b"x")), ("d/y.txt", Some(b"y")), ("d/z.txt", Some(b"z"))]);
    let root = f.view("v", None);
    std::fs::remove_dir_all(root.join("d")).unwrap();
    std::fs::create_dir(root.join("d")).unwrap();
    std::fs::write(root.join("d/x.txt"), b"mine").unwrap();
    let report = discard(&f, &root);
    assert_eq!(undone(&report), (vec![], strings(&["d/x.txt", "d/y.txt", "d/z.txt"]), vec![]), "{report}");
    assert_clean(&f.status(&root), base);
    std::fs::write(format!("{}:s", root.join("d").join("x.txt").display()), b"s").unwrap();
    run_on(&["attrib", "+h"], &root.join("d").join("y.txt"));
    let old = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000);
    std::fs::File::options().write(true).open(root.join("d/z.txt")).unwrap().set_modified(old).unwrap();
    assert_clean(&f.status(&root), base);
    let report = discard(&f, &root);
    assert_eq!(undone(&report), (vec![], strings(&["d/x.txt", "d/y.txt", "d/z.txt"]), vec![]), "{report}");
    assert_eq!(named_streams(&root.join("d").join("x.txt")), Vec::<String>::new());
    assert_eq!(attributes(&root.join("d").join("y.txt")) & OWN_ATTRIBUTES, 0);
    let report = discard(&f, &root);
    assert_eq!(undone(&report), (vec![], vec![], vec![]), "{report}");
}

/// Plain only. A base folder holding a folder the user made, seen by a status, then swapped for
/// a junction to an outside folder that has a folder of that name, and the junction ignored by
/// a `.gitignore` edit, so discard leaves it. Nothing it removes is reached through the link.
pub fn discard_never_takes_a_folder_through_an_ignored_link_for_the_users() {
    let f = Fixture::new(Kind::Plain);
    f.server.land(0, &[(".gitignore", Some(b"*.log\n")), ("a.txt", Some(b"a")), ("d/x.txt", Some(b"x"))]);
    let root = f.view("v", None);
    std::fs::create_dir(root.join("d/sub")).unwrap();
    f.status(&root);
    let outside = tempfile::tempdir().unwrap();
    std::fs::create_dir(outside.path().join("sub")).unwrap();
    std::fs::write(outside.path().join("x.txt"), b"outside").unwrap();
    let before = tree_of(outside.path());
    std::fs::remove_dir_all(root.join("d")).unwrap();
    junction(&root.join("d"), outside.path());
    std::fs::write(root.join(".gitignore"), b"*.log\nd\n").unwrap();
    discard(&f, &root);
    assert_eq!(tree_of(outside.path()), before);
}

/// ProjFS. A union merge killed with the user's file moved aside: the next start puts it back,
/// but a file made at the path meanwhile is never replaced. It is merged as the user's, the
/// moved file stays in the stash, and the path is reported as a conflict.
pub fn a_file_made_while_a_merge_is_undone_is_kept() {
    let mut f = Fixture::new(Kind::Platform);
    let path = "notes.txt";
    f.server.land(0, &[(".gitattributes", Some(b"notes.txt merge=union\n")), (path, Some(b"n0\n"))]);
    let root = f.view("v", None);
    std::fs::write(root.join(path), b"n0\nmine\n").unwrap();
    f.server.land(1, &[(path, Some(b"n0\ntheirs\n"))]);
    let out = f.nuc_failing(&root, &["sync", "--json"], "exit-after-handle-delete=notes.txt");
    assert!(!out.status.success(), "the daemon was not killed: {}", String::from_utf8_lossy(&out.stdout));
    f.stop();
    let (home, at, server) = (f.home.path().to_path_buf(), root.clone(), f.server.addr.clone());
    let status = std::thread::spawn(move || {
        let dir = home.to_str().unwrap().to_string();
        let env = [("NUC_FAILPOINT", "hold-unstash=notes.txt"), ("NUC_FAILPOINT_DIR", dir.as_str())];
        super::nuc_env(&home, &at, Some(server.as_str()), &["status", "--json"], &env)
    });
    f.await_signal("hold-unstash.held");
    std::fs::write(root.join(path), b"made meanwhile").unwrap();
    f.release("hold-unstash");
    let status = json(&status.join().unwrap());
    assert_eq!(std::fs::read(root.join(path)).unwrap(), b"made meanwhile\nn0\ntheirs\n", "{status}");
    assert_eq!(conflicts(&status), [path], "{status}");
    let stashed: Vec<Vec<u8>> = std::fs::read_dir(root.join(".nuc").join(nuc::view::STASH_DIR)).unwrap().map(|e| std::fs::read(e.unwrap().path()).unwrap()).collect();
    assert_eq!(stashed, [b"n0\nmine\n".to_vec()]);
}

pub fn a_pre_submit_hook_grades_exactly_what_lands(kind: Kind) {
    let f = Fixture::new(kind);
    f.server.land(0, &[("a.txt", Some(b"a")), (".nuc-hooks/pre-submit", Some(b"#!/bin/sh\necho graded\nexit 7\n"))]);
    let root = f.view("v", None);
    std::fs::write(root.join("a.txt"), b"mine").unwrap();
    let out = f.nuc(&root, &["submit", "-m", "m", "--json"]);
    let err = stderr(&out);
    assert!(!out.status.success() && err.contains("refused the submit (exit 7)") && err.contains("graded"), "{err}");
    assert_eq!(f.server.client().latest().unwrap(), 1);

    std::fs::write(root.join(".nuc-hooks/pre-submit"), b"#!/bin/sh\nprintf late > a.txt\n").unwrap();
    let out = f.nuc(&root, &["submit", "-m", "m", "--json"]);
    let err = stderr(&out);
    assert!(!out.status.success() && err.contains("a.txt changed after the pre-submit hook graded the view"), "{err}");
    assert_eq!(f.server.client().latest().unwrap(), 1);

    std::fs::write(root.join(".nuc-hooks/pre-submit"), b"#!/bin/sh\necho graded\n").unwrap();
    let out = f.nuc(&root, &["submit", "-m", "m", "--json"]);
    assert!(stderr(&out).contains("graded"), "{}", stderr(&out));
    let answer = json(&out);
    assert_eq!(answer["result"], "landed", "{answer}");
    let line = f.server.client().line(2).unwrap().unwrap();
    let a = line.files.iter().find(|x| x.path == "a.txt").unwrap();
    assert_eq!(a.sha256.as_deref(), Some(sha256_hex(b"late").as_str()));
}
