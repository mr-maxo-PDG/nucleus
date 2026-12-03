//! API mode: no daemon and no view, so these run on any machine.

mod common;

use common::{json, nuc, ok, stderr, TestServer};
use nucleus_server::store::sha256_hex;

#[test]
fn ls_lists_a_number_and_a_prefix() {
    let server = TestServer::start();
    server.land(0, &[("src/a.rs", Some(b"a")), ("src/b.rs", Some(b"b")), ("README", Some(b"r"))]);
    server.land(1, &[("src/c.rs", Some(b"c")), ("README", None)]);
    let home = tempfile::tempdir().unwrap();
    let ls = |args: &[&str]| ok(&nuc(home.path(), home.path(), Some(&server.addr), args));
    assert_eq!(ls(&["ls"]), "src/a.rs\nsrc/b.rs\nsrc/c.rs\n");
    assert_eq!(ls(&["ls", "--at", "1"]), "README\nsrc/a.rs\nsrc/b.rs\n");
    assert_eq!(ls(&["ls", "src/b"]), "src/b.rs\n");
    let entries = json(&nuc(home.path(), home.path(), Some(&server.addr), &["ls", "--json", "src/c"]));
    assert_eq!(entries[0]["sha256"], sha256_hex(b"c"));
    assert_eq!(entries[0]["number"], 2);
    let out = nuc(home.path(), home.path(), Some(&server.addr), &["ls", "--at", "9"]);
    assert!(!out.status.success());
    assert!(stderr(&out).contains("no line 9"), "{}", stderr(&out));
}

#[test]
fn cat_prints_bytes_at_a_number_through_the_cache() {
    let server = TestServer::start();
    let binary: Vec<u8> = (0..=255u8).cycle().take(70_000).collect();
    server.land(0, &[("bin/data", Some(&binary)), ("t.txt", Some(b"one"))]);
    server.land(1, &[("t.txt", Some(b"two"))]);
    let home = tempfile::tempdir().unwrap();
    let cat = |args: &[&str]| nuc(home.path(), home.path(), Some(&server.addr), args);
    assert_eq!(cat(&["cat", "bin/data"]).stdout, binary);
    assert_eq!(cat(&["cat", "t.txt"]).stdout, b"two");
    assert_eq!(cat(&["cat", "t.txt", "--at", "1"]).stdout, b"one");
    let missing = cat(&["cat", "nope.txt"]);
    assert!(!missing.status.success());
    assert!(stderr(&missing).contains("does not exist at 2"), "{}", stderr(&missing));
    assert_eq!(common::objects(home.path()).len(), 3);
}

#[test]
fn land_puts_removes_and_marks_executable() {
    let server = TestServer::start();
    server.land(0, &[("old.txt", Some(b"old")), ("keep.txt", Some(b"keep"))]);
    let home = tempfile::tempdir().unwrap();
    let local = home.path().join("local");
    std::fs::create_dir_all(&local).unwrap();
    std::fs::write(local.join("run"), b"#!/bin/sh\n").unwrap();
    std::fs::write(local.join("notes"), b"notes").unwrap();
    let run = format!("tools/run={}", local.join("run").display());
    let notes = format!("notes.txt={}", local.join("notes").display());
    let landed = json(&nuc(
        home.path(),
        home.path(),
        Some(&server.addr),
        &["land", "--built-on", "1", "-m", "add tools", "--put", &run, "--put", &notes, "--remove", "old.txt", "--exec", "tools/run", "--json"],
    ));
    assert_eq!((landed["number"].as_i64(), landed["already_landed"].as_bool()), (Some(2), Some(false)));
    let line = server.client().line(2).unwrap().unwrap();
    let files: Vec<(String, Option<String>, bool)> =
        line.files.iter().map(|f| (f.path.clone(), f.sha256.clone(), f.executable)).collect();
    assert_eq!(
        files,
        vec![
            ("notes.txt".to_string(), Some(sha256_hex(b"notes")), false),
            ("old.txt".into(), None, false),
            ("tools/run".into(), Some(sha256_hex(b"#!/bin/sh\n")), true),
        ]
    );
    assert_eq!((line.author.as_str(), line.why.as_str()), ("tester", "add tools"));
    let text = ok(&nuc(home.path(), home.path(), Some(&server.addr), &["land", "--built-on", "2", "-m", "again", "--put", &notes, "--author", "named"]));
    assert_eq!(text, "landed 3\n");
    assert_eq!(server.client().line(3).unwrap().unwrap().author, "named");
}

#[test]
fn a_refused_land_prints_the_refusal_and_exits_nonzero() {
    let server = TestServer::start();
    server.land(0, &[("a.txt", Some(b"1"))]);
    server.land(1, &[("a.txt", Some(b"2"))]);
    let home = tempfile::tempdir().unwrap();
    let file = home.path().join("a");
    std::fs::write(&file, b"late").unwrap();
    let put = format!("a.txt={}", file.display());
    let args = ["land", "--built-on", "1", "-m", "late", "--put", &put];
    let out = nuc(home.path(), home.path(), Some(&server.addr), &[&args[..], &["--json"]].concat());
    assert!(!out.status.success());
    let refusal: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!((refusal["error"].as_str(), refusal["latest"].as_i64()), (Some("moved"), Some(2)));
    assert_eq!(refusal["moved"][0]["path"], "a.txt");
    let out = nuc(home.path(), home.path(), Some(&server.addr), &args);
    assert!(!out.status.success());
    assert!(stderr(&out).contains("changed since then: a.txt (at 2)"), "{}", stderr(&out));

    let bad = format!("../x={}", file.display());
    let out = nuc(home.path(), home.path(), Some(&server.addr), &["land", "--built-on", "2", "-m", "w", "--put", &bad, "--json"]);
    assert!(!out.status.success());
    let refusal: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(refusal["error"], "invalid");
    assert_eq!(server.client().latest().unwrap(), 2);
}

#[test]
fn land_checks_its_arguments_before_sending_anything() {
    let server = TestServer::start();
    let home = tempfile::tempdir().unwrap();
    let file = home.path().join("f");
    std::fs::write(&file, b"x").unwrap();
    let put = format!("f.txt={}", file.display());
    let run = |args: &[&str]| nuc(home.path(), home.path(), Some(&server.addr), args);
    let out = run(&["land", "--built-on", "0", "-m", "w", "--put", &put, "--exec", "other"]);
    assert!(stderr(&out).contains("--exec other names no --put"), "{}", stderr(&out));
    let out = run(&["land", "--built-on", "0", "-m", "w", "--put", "no-equals-sign"]);
    assert!(stderr(&out).contains("<path>=<localfile>"), "{}", stderr(&out));
    let out = std::process::Command::new(common::NUC)
        .args(["land", "--built-on", "0", "-m", "w", "--put", &put, "--server", &server.addr])
        .env("NUC_HOME", home.path())
        .env_remove("NUC_AUTHOR")
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&out.stderr).contains("no author"));
    assert_eq!(server.client().latest().unwrap(), 0);
}

#[test]
fn the_server_comes_from_the_flag_the_environment_or_the_config_file() {
    let server = TestServer::start();
    server.land(0, &[("a.txt", Some(b"a"))]);
    let home = tempfile::tempdir().unwrap();
    let out = nuc(home.path(), home.path(), None, &["ls"]);
    assert!(stderr(&out).contains("no server"), "{}", stderr(&out));
    assert_eq!(ok(&nuc(home.path(), home.path(), None, &["ls", "--server", &server.addr])), "a.txt\n");
    std::fs::write(home.path().join("config.json"), format!(r#"{{"server": "{}"}}"#, server.addr)).unwrap();
    assert_eq!(ok(&nuc(home.path(), home.path(), None, &["ls"])), "a.txt\n");
    let out = nuc(home.path(), home.path(), Some("127.0.0.1:1"), &["ls"]);
    assert!(!out.status.success(), "NUC_SERVER wins over the config file");
}

/// The files of nucleus-server's `nul_shapes`: a NUL in a context line, before the first
/// match, past the first 64 KiB, and in a multi-line match.
fn nul_shapes() -> Vec<(&'static str, Vec<u8>)> {
    let filler = |head: &[u8], tail: &[u8]| [head, &b"hay hay hay hay hay hay hay hay hay hay hay hay\n".repeat(1500), tail].concat();
    vec![
        ("one.bin", b"needle\0binary\nneedle again\n".to_vec()),
        ("two.bin", b"x needle\nhay\nneedle\0mid\nhay\nneedle tail\nneedle end\n".to_vec()),
        ("late2.bin", filler(b"needle a\n", b"needle\0late\nneedle after\nhay\nneedle last\n")),
        ("after.bin", b"hay\n\0\nneedle only after\n".to_vec()),
        ("ctxnul.bin", b"a\nneedle one\nhay\0x\nb\nneedle two\n".to_vec()),
        ("mlnul.bin", b"needle\0\nhay needle\nz\nneedle hay\n".to_vec()),
        ("bigctx.bin", filler(b"needle a\n", b"needle b\nhay\0ctx\nneedle c\nneedle d\n")),
        ("startnul.bin", b"\0needle\nneedle\n".to_vec()),
    ]
}

static RG_CHECKED: std::sync::OnceLock<Result<(), String>> = std::sync::OnceLock::new();

/// `rg` from PATH, once it has said it is 15.2.0: the oracle below is that version's output, and
/// another would grade nuc grep against itself.
fn rg() -> std::process::Command {
    if let Err(e) = RG_CHECKED.get_or_init(|| rg_is_15_2_0("rg")) {
        panic!("{e}");
    }
    std::process::Command::new("rg")
}

fn rg_is_15_2_0(program: &str) -> Result<(), String> {
    let fix = "cargo install ripgrep --version 15.2.0 --locked";
    let out = std::process::Command::new(program)
        .arg("--version")
        .output()
        .map_err(|e| format!("this oracle needs ripgrep 15.2.0 on PATH ({e}): {fix}"))?;
    let first = String::from_utf8_lossy(&out.stdout).lines().next().unwrap_or_default().to_string();
    match first.split_whitespace().nth(1) {
        Some("15.2.0") => Ok(()),
        _ => Err(format!("this oracle grades against ripgrep 15.2.0, and {program} --version says {first:?}: {fix}")),
    }
}

#[cfg(windows)]
#[test]
fn the_rg_oracle_refuses_any_ripgrep_but_15_2_0() {
    let dir = tempfile::tempdir().unwrap();
    for version in ["14.1.1", "15.2.1", "15.20.0"] {
        let fake = dir.path().join(format!("rg-{version}.bat"));
        std::fs::write(&fake, format!("@echo ripgrep {version} (rev 0123456789)\r\n")).unwrap();
        let refused = rg_is_15_2_0(fake.to_str().unwrap()).expect_err(version);
        assert!(refused.contains("15.2.0") && refused.contains(version), "{refused}");
    }
    rg();
    assert_eq!(RG_CHECKED.get(), Some(&Ok(())));
}

/// rg's text output for a file given with a NUL stops at the first line after it, printing a
/// `--` and its note only where they came first; nuc grep prints the same and exits as rg does.
#[test]
fn grep_prints_and_exits_as_rg_on_a_file_given_with_a_nul() {
    let server = TestServer::start();
    let files = nul_shapes();
    server.land(0, &files.iter().map(|(p, b)| (*p, Some(b.as_slice()))).collect::<Vec<_>>());
    let home = tempfile::tempdir().unwrap();
    let disk = tempfile::tempdir().unwrap();
    for (p, b) in &files {
        std::fs::write(disk.path().join(p), b).unwrap();
    }
    let flag_sets: [&[&str]; 6] = [&[], &["-C", "1"], &["-A", "1"], &["-B", "2"], &["-U"], &["-U", "-C", "1"]];
    let mut compared = 0;
    for (path, _) in &files {
        for pattern in ["needle", "hay", "needle|hay", "x|b|ctx", "needle\nhay"] {
            for flags in flag_sets {
                if pattern.contains('\n') && !flags.contains(&"-U") {
                    continue;
                }
                let theirs = rg()
                    .current_dir(disk.path())
                    .args(["--no-config", "-n", "--with-filename"])
                    .args(flags)
                    .args(["-e", pattern, path])
                    .output()
                    .expect("this test needs ripgrep on PATH: cargo install ripgrep");
                let args: Vec<&str> = [&["grep", "-n"][..], flags, &[pattern, path]].concat();
                let ours = nuc(home.path(), home.path(), Some(&server.addr), &args);
                let label = format!("{path} {pattern:?} {flags:?}: {}", stderr(&ours));
                assert_eq!(String::from_utf8_lossy(&ours.stdout), String::from_utf8_lossy(&theirs.stdout), "{label}");
                assert_eq!(ours.status.code(), theirs.status.code(), "{label}");
                compared += 1;
            }
        }
    }
    assert_eq!(compared, 208);
}
