//! Test-only faults, armed by `NUC_FAILPOINT` (`name[=arg],...`) in the daemon's environment,
//! so a test can kill or fail the daemon between two steps that a real kill could split.
//! `hold` and `reached` signal through files in `NUC_FAILPOINT_DIR`.

use anyhow::{bail, Result};
use std::collections::HashSet;
use std::sync::{Mutex, OnceLock};

fn armed() -> &'static Vec<(String, Option<String>)> {
    static ARMED: OnceLock<Vec<(String, Option<String>)>> = OnceLock::new();
    ARMED.get_or_init(|| {
        let spec = std::env::var("NUC_FAILPOINT").unwrap_or_default();
        spec.split(',')
            .filter(|s| !s.is_empty())
            .map(|s| match s.split_once('=') {
                Some((name, arg)) => (name.to_string(), Some(arg.to_string())),
                None => (s.to_string(), None),
            })
            .collect()
    })
}

/// Whether `name` is armed for `arg`; an entry without `=arg` matches every arg.
pub fn hit(name: &str, arg: &str) -> bool {
    armed().iter().any(|(n, a)| n == name && a.as_deref().is_none_or(|a| a == arg))
}

/// Ends the process at once, as a kill or a power cut would. Not `process::exit`: inside a
/// ProjFS callback its DLL detach can wait for that same callback, and the process hangs.
pub fn exit(name: &str, arg: &str) {
    if hit(name, arg) {
        eprintln!("failpoint {name} {arg}: exiting");
        #[cfg(windows)]
        unsafe {
            use windows_sys::Win32::System::Threading::{GetCurrentProcess, TerminateProcess};
            TerminateProcess(GetCurrentProcess(), 86);
        }
        std::process::exit(86);
    }
}

/// Fails every time it is reached for `arg`.
pub fn fail_while(name: &str, arg: &str) -> Result<()> {
    if hit(name, arg) {
        bail!("failpoint {name} {arg}");
    }
    Ok(())
}

/// Fails the first time it is reached for `arg`, then passes.
pub fn fail_once(name: &str, arg: &str) -> Result<()> {
    static FIRED: Mutex<Option<HashSet<(String, String)>>> = Mutex::new(None);
    if !hit(name, arg) {
        return Ok(());
    }
    let mut fired = FIRED.lock().unwrap_or_else(|e| e.into_inner());
    if fired.get_or_insert_with(HashSet::new).insert((name.to_string(), arg.to_string())) {
        bail!("failpoint {name} {arg}");
    }
    Ok(())
}

fn signal_file(name: &str, suffix: &str) -> Option<std::path::PathBuf> {
    std::env::var_os("NUC_FAILPOINT_DIR").map(|dir| std::path::Path::new(&dir).join(format!("{name}.{suffix}")))
}

/// Holds this thread until the test releases it: creates `name.held`, then waits for
/// `name.release`. Gives up after a minute, so a test that never releases fails, not hangs.
pub fn hold(name: &str, arg: &str) {
    if !hit(name, arg) {
        return;
    }
    let (Some(held), Some(release)) = (signal_file(name, "held"), signal_file(name, "release")) else { return };
    let _ = std::fs::write(held, arg);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    while !release.exists() && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

/// `hold`, the first time any thread gets here for `arg`.
pub fn hold_once(name: &str, arg: &str) {
    static HELD: Mutex<Option<HashSet<(String, String)>>> = Mutex::new(None);
    if !hit(name, arg) {
        return;
    }
    let first = HELD.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(HashSet::new).insert((name.to_string(), arg.to_string()));
    if first {
        hold(name, arg);
    }
}

/// Adds a line to `name.reached` each time this thread gets here.
pub fn reached(name: &str, arg: &str) {
    if !hit(name, arg) {
        return;
    }
    if let Some(file) = signal_file(name, "reached") {
        use std::io::Write;
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(file) {
            let _ = writeln!(f, "{arg}");
        }
    }
}
