use nucleus_server::ntfs::lowercase_fold;
use nucleus_server::store::{
    sha256_hex, Failure, FileChange, LandRequest, Landed, Refusal, RevertRequest, ServeLock, Store,
};
use rusqlite::Connection;
use std::path::Path;
use tempfile::TempDir;

fn store() -> (TempDir, Store) {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path()).unwrap();
    (dir, store)
}

fn add(store: &Store, path: &str, content: &str) -> FileChange {
    let sha = store.put_blob(content.as_bytes()).unwrap();
    FileChange { path: path.into(), sha256: Some(sha), executable: false, union_merged_from: None }
}

fn remove(path: &str) -> FileChange {
    FileChange { path: path.into(), sha256: None, executable: false, union_merged_from: None }
}

fn req(built_on: i64, files: Vec<FileChange>) -> LandRequest {
    LandRequest { built_on, author: "a".into(), why: "w".into(), files, request_id: None, require_latest: false }
}

fn refused<T: std::fmt::Debug>(result: Result<T, Failure>) -> Refusal {
    match result {
        Err(Failure::Refused(refusal)) => refusal,
        other => panic!("expected a refusal, got {other:?}"),
    }
}

fn number(result: Result<Landed, Failure>) -> i64 {
    result.unwrap().number
}

fn sha_at(store: &Store, path: &str, at: i64) -> Option<String> {
    store.file_at(path, Some(at)).unwrap().map(|f| f.sha256)
}

#[test]
fn lines_are_numbered_from_one_and_files_read_at_any_number() {
    let (_d, s) = store();
    let v1 = add(&s, "a.txt", "one");
    let v2 = add(&s, "a.txt", "two");
    assert_eq!(number(s.land(req(0, vec![v1.clone()]))), 1);
    assert_eq!(number(s.land(req(1, vec![v2.clone()]))), 2);
    assert_eq!(s.latest().unwrap(), 2);
    assert_eq!(sha_at(&s, "a.txt", 0), None);
    assert_eq!(sha_at(&s, "a.txt", 1), v1.sha256);
    assert_eq!(sha_at(&s, "a.txt", 2), v2.sha256);
    let at_two = s.file_at("a.txt", None).unwrap().unwrap();
    assert_eq!((at_two.sha256, at_two.number), (v2.sha256.unwrap(), 2));
}

#[test]
fn a_file_changed_since_built_on_is_refused_and_named() {
    let (_d, s) = store();
    s.land(req(0, vec![add(&s, "a.txt", "one")])).unwrap();
    s.land(req(1, vec![add(&s, "b.txt", "other")])).unwrap();
    let r = refused(s.land(req(0, vec![add(&s, "a.txt", "two"), add(&s, "c.txt", "new")])));
    assert_eq!(
        r,
        Refusal::Moved {
            moved: vec![nucleus_server::store::MovedFile { path: "a.txt".into(), number: 1 }],
            latest: 2
        }
    );
    // The refused change left nothing behind, including its other file.
    assert_eq!(s.latest().unwrap(), 2);
    assert_eq!(sha_at(&s, "c.txt", 2), None);
}

#[test]
fn a_stale_built_on_is_fine_when_its_files_did_not_move() {
    let (_d, s) = store();
    s.land(req(0, vec![add(&s, "a.txt", "one")])).unwrap();
    assert_eq!(number(s.land(req(0, vec![add(&s, "b.txt", "two")]))), 2);
}

#[test]
fn built_on_the_future_is_refused() {
    let (_d, s) = store();
    assert!(matches!(refused(s.land(req(5, vec![add(&s, "a", "x")]))), Refusal::Invalid { .. }));
}

#[test]
fn contents_must_be_uploaded_first() {
    let (_d, s) = store();
    let sha = sha256_hex(b"never uploaded");
    let r = refused(s.land(req(0, vec![FileChange { path: "a".into(), sha256: Some(sha.clone()), executable: false, union_merged_from: None }])));
    assert_eq!(r, Refusal::MissingFiles { missing: vec![sha] });
    assert_eq!(s.latest().unwrap(), 0);
}

#[test]
fn bad_paths_and_empty_changes_are_refused() {
    let (_d, s) = store();
    for path in ["", "/abs", "a/", "a//b", "../x", "a/../b", "a/./b", "a\\b", "a\nb"] {
        let f = FileChange { path: path.into(), sha256: add(&s, "ok", "x").sha256, executable: false, union_merged_from: None };
        assert!(matches!(refused(s.land(req(0, vec![f]))), Refusal::Invalid { .. }), "{path:?}");
    }
    assert!(matches!(refused(s.land(req(0, vec![]))), Refusal::Invalid { .. }));
    let twice = vec![add(&s, "a", "1"), add(&s, "a", "2")];
    assert!(matches!(refused(s.land(req(0, twice))), Refusal::Invalid { .. }));
}

#[test]
fn a_fingerprint_cannot_escape_the_files_folder() {
    let (_d, s) = store();
    assert!(s.blob_file("../../../etc/passwd").is_err());
    assert!(s.blob_writer("../../evil").is_err());
    assert!(s.blob_file(&"A".repeat(64)).is_err());
}

#[test]
fn an_upload_with_the_wrong_fingerprint_is_refused() {
    let (dir, s) = store();
    let mut w = s.blob_writer(&sha256_hex(b"expected")).unwrap();
    w.write(b"something else").unwrap();
    assert!(matches!(refused(w.finish()), Refusal::Invalid { .. }));
    assert_eq!(std::fs::read_dir(dir.path().join("tmp")).unwrap().count(), 0);
    assert!(!s.blob_file(&sha256_hex(b"expected")).unwrap().exists());
}

#[test]
fn removing_a_file_that_does_not_exist_is_refused() {
    let (_d, s) = store();
    assert!(matches!(refused(s.land(req(0, vec![remove("nope")]))), Refusal::Invalid { .. }));
}

#[test]
fn removal_shows_at_later_numbers_only() {
    let (_d, s) = store();
    s.land(req(0, vec![add(&s, "a", "x"), add(&s, "b", "y")])).unwrap();
    s.land(req(1, vec![remove("a")])).unwrap();
    assert!(sha_at(&s, "a", 1).is_some());
    assert_eq!(sha_at(&s, "a", 2), None);
    let paths = |at| s.tree(Some(at)).unwrap().into_iter().map(|e| e.path).collect::<Vec<_>>();
    assert_eq!(paths(1), ["a", "b"]);
    assert_eq!(paths(2), ["b"]);
}

#[test]
fn reading_a_number_that_does_not_exist_yet_is_refused() {
    let (_d, s) = store();
    assert!(matches!(refused(s.file_at("a", Some(1))), Refusal::NotFound { .. }));
    assert!(matches!(refused(s.tree(Some(-1))), Refusal::NotFound { .. }));
}

#[test]
fn a_path_cannot_be_both_a_file_and_a_folder() {
    let (_d, s) = store();
    s.land(req(0, vec![add(&s, "dir/file", "x")])).unwrap();
    let r = refused(s.land(req(1, vec![add(&s, "dir", "y")])));
    assert!(matches!(r, Refusal::PathClash { .. }), "{r:?}");
    let r = refused(s.land(req(1, vec![add(&s, "dir/file/deeper", "y")])));
    assert!(matches!(r, Refusal::PathClash { .. }), "{r:?}");
    let r = refused(s.land(req(1, vec![add(&s, "n", "y"), add(&s, "n/m", "z")])));
    assert!(matches!(r, Refusal::PathClash { .. }), "{r:?}");
    // A sibling whose name only starts the same is not inside the folder.
    s.land(req(1, vec![add(&s, "dir0", "y"), add(&s, "dir.txt", "z")])).unwrap();
    // Replacing the folder with a file works when the same change removes what was in it.
    s.land(req(2, vec![remove("dir/file"), add(&s, "dir", "now a file")])).unwrap();
    assert!(s.verify(true).unwrap().problems.is_empty());
}

#[test]
fn a_retry_with_the_same_request_id_returns_the_original_line() {
    let (_d, s) = store();
    let mut r = req(0, vec![add(&s, "a", "x")]);
    r.request_id = Some("once".into());
    assert_eq!(s.land(r.clone()).unwrap(), Landed { number: 1, already_landed: false, union_merged: vec![] });
    s.land(req(1, vec![add(&s, "a", "y")])).unwrap();
    assert_eq!(s.land(r.clone()).unwrap(), Landed { number: 1, already_landed: true, union_merged: vec![] });
    assert_eq!(s.latest().unwrap(), 2);

    r.files = vec![add(&s, "b", "different")];
    assert_eq!(
        refused(s.land(r)),
        Refusal::RequestIdReused { request_id: "once".into(), number: 1 }
    );
}

#[test]
fn author_and_why_are_refused_only_as_git_would_refuse_them() {
    let (_d, s) = store();
    let with = |author: &str, why: &str| LandRequest { author: author.into(), why: why.into(), ..req(0, vec![add(&s, "a", "x")]) };
    for (author, why) in [("a\0b", "w"), ("a", "w\0"), ("<>", "w"), ("\u{1}<>", "w")] {
        assert!(matches!(refused(s.land(with(author, why))), Refusal::Invalid { .. }), "{author:?} {why:?}");
    }
    s.land(with("Max\rP <m@x\n>", "one\r\n\ttwo\u{1b}[31m")).unwrap();
    let revert = |author: &str, why: &str| RevertRequest { number: 1, author: author.into(), why: why.into(), request_id: None };
    assert!(matches!(refused(s.revert(revert("a\0", "w"))), Refusal::Invalid { .. }));
    assert!(matches!(refused(s.revert(revert("<>", "w"))), Refusal::Invalid { .. }));
    assert!(matches!(refused(s.revert(revert("a", "w\0"))), Refusal::Invalid { .. }));
    s.revert(revert("a", "undo\r\n")).unwrap();
    assert!(matches!(refused(s.mark_release("r", 1, "o\0")), Refusal::Invalid { .. }));
    assert!(matches!(refused(s.mark_release("r", 1, "<>")), Refusal::Invalid { .. }));
}

fn undo(number: i64) -> RevertRequest {
    RevertRequest { number, author: "a".into(), why: "undo".into(), request_id: None }
}

#[test]
fn revert_adds_a_line_that_restores_every_file() {
    let (_d, s) = store();
    let keep = add(&s, "edited", "before");
    let gone = add(&s, "removed", "still here");
    s.land(req(0, vec![keep.clone(), gone.clone()])).unwrap();
    s.land(req(1, vec![add(&s, "edited", "after"), remove("removed"), add(&s, "added", "new")]))
        .unwrap();

    assert_eq!(number(s.revert(undo(2))), 3);
    assert_eq!(sha_at(&s, "edited", 3), keep.sha256);
    assert_eq!(sha_at(&s, "removed", 3), gone.sha256);
    assert_eq!(sha_at(&s, "added", 3), None);

    // History stays: the reverted line is still there, and readable.
    let line = s.line(3).unwrap();
    assert_eq!(line.reverts, Some(2));
    assert_eq!(s.line(2).unwrap().files.len(), 3);
    assert!(sha_at(&s, "added", 2).is_some());
    assert!(s.verify(true).unwrap().problems.is_empty());
}

#[test]
fn revert_is_refused_when_a_file_changed_since() {
    let (_d, s) = store();
    s.land(req(0, vec![add(&s, "a", "1")])).unwrap();
    s.land(req(1, vec![add(&s, "a", "2")])).unwrap();
    s.land(req(2, vec![add(&s, "a", "3")])).unwrap();
    assert!(matches!(refused(s.revert(undo(2))), Refusal::Moved { .. }));
    assert_eq!(s.latest().unwrap(), 3);
    assert!(matches!(refused(s.revert(undo(99))), Refusal::NotFound { .. }));
}

#[test]
fn a_revert_can_itself_be_reverted() {
    let (_d, s) = store();
    let v1 = add(&s, "a", "1");
    let v2 = add(&s, "a", "2");
    s.land(req(0, vec![v1.clone()])).unwrap();
    s.land(req(1, vec![v2.clone()])).unwrap();
    s.revert(undo(2)).unwrap();
    assert_eq!(sha_at(&s, "a", 3), v1.sha256);
    s.revert(undo(3)).unwrap();
    assert_eq!(sha_at(&s, "a", 4), v2.sha256);
}

#[test]
fn a_changelog_runs_from_the_last_release_to_this_one() {
    let (_d, s) = store();
    for i in 0..5 {
        s.land(req(i, vec![add(&s, &format!("f{i}"), "x")])).unwrap();
    }
    s.mark_release("first", 2, "owner").unwrap();
    s.mark_release("second", 5, "owner").unwrap();

    let first = s.changelog("first").unwrap();
    assert_eq!(first.since_release, None);
    assert_eq!(first.lines.iter().map(|l| l.number).collect::<Vec<_>>(), [1, 2]);

    let second = s.changelog("second").unwrap();
    assert_eq!(second.since_release.as_deref(), Some("first"));
    assert_eq!(second.lines.iter().map(|l| l.number).collect::<Vec<_>>(), [3, 4, 5]);

    assert!(matches!(refused(s.changelog("third")), Refusal::NotFound { .. }));
}

#[test]
fn release_marks_are_permanent_and_cannot_go_backwards() {
    let (_d, s) = store();
    for i in 0..3 {
        s.land(req(i, vec![add(&s, &format!("f{i}"), "x")])).unwrap();
    }
    assert!(matches!(refused(s.mark_release("r", 9, "o")), Refusal::Invalid { .. }));
    assert!(matches!(refused(s.mark_release("r", 0, "o")), Refusal::Invalid { .. }));
    assert!(matches!(refused(s.mark_release("a/b", 1, "o")), Refusal::Invalid { .. }));
    s.mark_release("r", 2, "o").unwrap();
    assert_eq!(s.mark_release("r", 2, "o").unwrap().number, 2);
    assert!(matches!(refused(s.mark_release("r", 3, "o")), Refusal::ReleaseExists { .. }));
    assert!(matches!(refused(s.mark_release("older", 1, "o")), Refusal::Invalid { .. }));
}

#[test]
fn the_log_itself_rejects_rewrites() {
    let (dir, s) = store();
    s.land(req(0, vec![add(&s, "a", "x")])).unwrap();
    s.mark_release("r", 1, "o").unwrap();
    let conn = Connection::open(dir.path().join("log.sqlite3")).unwrap();
    for sql in [
        "UPDATE changes SET why='rewritten'",
        "DELETE FROM changes",
        "UPDATE change_files SET sha256=NULL",
        "DELETE FROM change_files",
        "UPDATE releases SET number=0",
        "DELETE FROM releases",
    ] {
        assert!(conn.execute(sql, []).is_err(), "{sql}");
    }
}

#[test]
fn verify_catches_damage() {
    let (dir, s) = store();
    let f = add(&s, "a", "x");
    s.land(req(0, vec![f.clone()])).unwrap();
    assert!(s.verify(true).unwrap().problems.is_empty());

    let blob = s.blob_file(f.sha256.as_ref().unwrap()).unwrap();
    let stored = std::fs::read(&blob).unwrap();
    std::fs::write(&blob, "tampered").unwrap();
    assert!(!s.verify(true).unwrap().problems.is_empty());
    std::fs::remove_file(&blob).unwrap();
    assert!(!s.verify(false).unwrap().problems.is_empty());
    std::fs::write(&blob, &stored).unwrap();
    assert!(s.verify(true).unwrap().problems.is_empty());

    let conn = Connection::open(dir.path().join("log.sqlite3")).unwrap();
    conn.execute("DELETE FROM tree", []).unwrap();
    assert!(!s.verify(false).unwrap().problems.is_empty());
}

#[test]
fn the_log_survives_reopening() {
    let dir = tempfile::tempdir().unwrap();
    {
        let s = Store::open(dir.path()).unwrap();
        s.land(req(0, vec![add(&s, "a", "x")])).unwrap();
    }
    let s = Store::open(dir.path()).unwrap();
    assert_eq!(s.latest().unwrap(), 1);
    assert_eq!(number(s.land(req(1, vec![add(&s, "b", "y")]))), 2);
}

#[test]
fn a_file_moved_several_lines_after_built_on_is_refused() {
    let (_d, s) = store();
    s.land(req(0, vec![add(&s, "a", "1")])).unwrap();
    s.land(req(1, vec![add(&s, "b", "x")])).unwrap();
    s.land(req(1, vec![add(&s, "a", "2")])).unwrap();
    assert!(matches!(refused(s.land(req(1, vec![add(&s, "a", "3")]))), Refusal::Moved { .. }));
}

#[test]
fn only_the_last_file_having_moved_still_refuses_the_whole_change() {
    let (_d, s) = store();
    s.land(req(0, vec![add(&s, "z", "1")])).unwrap();
    let r = refused(s.land(req(0, vec![add(&s, "a", "x"), add(&s, "m", "y"), add(&s, "z", "2")])));
    let Refusal::Moved { moved, .. } = r else { panic!("{r:?}") };
    assert_eq!(moved.iter().map(|m| m.path.as_str()).collect::<Vec<_>>(), ["z"]);
    assert_eq!(sha_at(&s, "a", 1), None);
}

#[test]
fn a_refusal_names_the_newest_change_to_the_file() {
    let (_d, s) = store();
    for i in 0..3 {
        s.land(req(i, vec![add(&s, "a", &format!("{i}"))])).unwrap();
    }
    let Refusal::Moved { moved, .. } = refused(s.land(req(0, vec![add(&s, "a", "late")]))) else {
        panic!()
    };
    assert_eq!(moved[0].number, 3);
}

#[test]
fn a_failure_partway_through_a_landing_leaves_nothing() {
    let (dir, s) = store();
    s.land(req(0, vec![add(&s, "existing", "1")])).unwrap();
    let conn = Connection::open(dir.path().join("log.sqlite3")).unwrap();
    conn.execute_batch(
        "CREATE TRIGGER poison BEFORE INSERT ON change_files WHEN NEW.path='z-last'
         BEGIN SELECT RAISE(ABORT, 'fail partway'); END;",
    )
    .unwrap();
    let files = vec![add(&s, "a-first", "x"), add(&s, "existing", "2"), add(&s, "z-last", "y")];
    assert!(matches!(s.land(req(1, files.clone())), Err(Failure::Internal(_))));
    assert_eq!(s.latest().unwrap(), 1);
    assert_eq!(sha_at(&s, "a-first", 1), None);
    assert_eq!(s.tree(None).unwrap().len(), 1);
    assert!(s.verify(true).unwrap().problems.is_empty());
    conn.execute_batch("DROP TRIGGER poison").unwrap();
    assert_eq!(number(s.land(req(1, files))), 2);
}

#[test]
fn landings_are_flushed_to_disk_before_they_are_acknowledged() {
    let (_d, s) = store();
    assert_eq!(s.durability().unwrap(), ("wal".to_string(), 2));
}

#[test]
fn a_change_with_a_mistyped_key_cannot_parse() {
    let sha = "a".repeat(64);
    let parse = |file: String| {
        serde_json::from_str::<LandRequest>(&format!(
            r#"{{"built_on":0,"author":"a","why":"w","files":[{file}]}}"#
        ))
    };
    assert!(parse(format!(r#"{{"path":"a","sha256":"{sha}"}}"#)).is_ok());
    assert!(parse(r#"{"path":"a","sha256":null}"#.into()).is_ok());
    assert!(parse(format!(r#"{{"path":"a","sha":"{sha}"}}"#)).is_err());
    assert!(parse(r#"{"path":"a"}"#.into()).is_err());
    assert!(serde_json::from_str::<LandRequest>(
        r#"{"built_on":0,"author":"a","why":"w","files":[],"requestId":"x"}"#
    )
    .is_err());
}

#[test]
fn paths_no_windows_checkout_can_hold_are_refused() {
    let (_d, s) = store();
    let sha = add(&s, "ok", "x").sha256;
    for path in [
        "C:/Windows/x", "C:evil", "a:b", "CON", "con.txt", "dir/NUL", "lpt1.log", "a.", "a ",
        ".. /x", ".git/hooks/pre-commit", "x/.GIT/config", "a?b", "a*b", "a|b", "a<b", "a>b", "a\"b",
    ] {
        let f = FileChange { path: path.into(), sha256: sha.clone(), executable: false, union_merged_from: None };
        assert!(matches!(refused(s.land(req(0, vec![f]))), Refusal::Invalid { .. }), "{path:?}");
    }
    for path in [".gitignore", ".github/x.yml", "console.txt", "a.b.c", "Assets/My File.cs", "com10"] {
        let f = FileChange { path: path.into(), sha256: sha.clone(), executable: false, union_merged_from: None };
        s.land(req(0, vec![f])).unwrap_or_else(|e| panic!("{path}: {e}"));
    }
}

#[test]
fn two_files_cannot_differ_only_by_case() {
    let (_d, s) = store();
    s.land(req(0, vec![add(&s, "Readme.md", "x"), add(&s, "dir/x", "y")])).unwrap();
    let clash = |files| matches!(refused(s.land(req(1, files))), Refusal::PathClash { .. });
    assert!(clash(vec![add(&s, "README.md", "z")]));
    assert!(clash(vec![add(&s, "DIR", "z")]));
    assert!(clash(vec![add(&s, "readme.md/inner", "z")]));
    assert!(clash(vec![add(&s, "Same", "1"), add(&s, "same", "2")]));
    // Renaming by case works when one change removes the old spelling.
    s.land(req(1, vec![remove("Readme.md"), add(&s, "README.md", "x")])).unwrap();
    assert_eq!(s.tree(None).unwrap().iter().filter(|e| e.path.starts_with("R")).count(), 1);
    assert!(s.verify(true).unwrap().problems.is_empty());
}

#[test]
fn a_revert_retry_returns_the_original_line() {
    let (_d, s) = store();
    s.land(req(0, vec![add(&s, "a", "1")])).unwrap();
    s.land(req(1, vec![add(&s, "a", "2")])).unwrap();
    let mut r = undo(2);
    r.request_id = Some("undo-once".into());
    assert_eq!(s.revert(r.clone()).unwrap(), Landed { number: 3, already_landed: false, union_merged: vec![] });
    s.land(req(3, vec![add(&s, "a", "4")])).unwrap();
    assert_eq!(s.revert(r.clone()).unwrap(), Landed { number: 3, already_landed: true, union_merged: vec![] });
    r.number = 1;
    assert!(matches!(refused(s.revert(r)), Refusal::RequestIdReused { .. }));
}

#[test]
fn a_request_id_only_matches_the_identical_request() {
    let (_d, s) = store();
    let f = add(&s, "a", "x");
    let mut r = req(0, vec![f]);
    r.request_id = Some("id".into());
    s.land(r.clone()).unwrap();
    s.land(req(1, vec![add(&s, "b", "y")])).unwrap();
    let changes: [fn(&mut LandRequest); 3] = [
        |r| r.author = "someone-else".into(),
        |r| r.why = "other".into(),
        |r| r.built_on = 1,
    ];
    for change in changes {
        let mut other = r.clone();
        change(&mut other);
        assert!(matches!(refused(s.land(other)), Refusal::RequestIdReused { .. }));
    }
    assert!(s.land(r).unwrap().already_landed);
}

#[test]
fn uploading_again_repairs_a_damaged_copy() {
    let (_d, s) = store();
    let f = add(&s, "a", "good");
    s.land(req(0, vec![f.clone()])).unwrap();
    let blob = s.blob_file(f.sha256.as_ref().unwrap()).unwrap();
    std::fs::write(&blob, "damaged").unwrap();
    assert!(!s.verify(true).unwrap().problems.is_empty());
    s.put_blob(b"good").unwrap();
    assert_eq!(s.read_blob(f.sha256.as_ref().unwrap()).unwrap(), b"good");
    assert!(s.verify(true).unwrap().problems.is_empty());
}

#[test]
fn verify_catches_gaps_and_empty_lines() {
    let (dir, s) = store();
    for i in 0..3 {
        s.land(req(i, vec![add(&s, &format!("f{i}"), "x")])).unwrap();
    }
    let conn = Connection::open(dir.path().join("log.sqlite3")).unwrap();
    conn.execute_batch("DROP TRIGGER change_files_no_delete; DROP TRIGGER changes_no_delete;").unwrap();
    conn.execute("DELETE FROM change_files WHERE number=3", []).unwrap();
    let empty = s.verify(false).unwrap().problems;
    assert!(empty.iter().any(|p| p.contains("lines with no files")), "{empty:?}");
    conn.execute("DELETE FROM change_files WHERE number=2", []).unwrap();
    conn.execute("DELETE FROM changes WHERE number=2", []).unwrap();
    let gap = s.verify(false).unwrap().problems;
    assert!(gap.iter().any(|p| p.contains("gaps")), "{gap:?}");
}

#[test]
fn opening_an_existing_log_does_not_create_one() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("mistyped");
    assert!(Store::open_existing(&missing).is_err());
    assert!(!missing.exists());
}

#[test]
fn the_short_name_of_dot_git_is_refused() {
    let (_d, s) = store();
    let sha = add(&s, "ok", "x").sha256;
    for path in ["git~1/config", "GIT~1/hooks/pre-commit", "x/Git~1/y"] {
        let f = FileChange { path: path.into(), sha256: sha.clone(), executable: false, union_merged_from: None };
        assert!(matches!(refused(s.land(req(0, vec![f]))), Refusal::Invalid { .. }), "{path:?}");
    }
    let f = FileChange { path: "git~2".into(), sha256: sha, executable: false, union_merged_from: None };
    s.land(req(0, vec![f])).unwrap();
}

#[test]
fn a_word_final_capital_sigma_cannot_hide_a_case_clash() {
    let (_d, s) = store();
    s.land(req(0, vec![add(&s, "ΑΣ", "x"), add(&s, "ΒΣ/x", "y")])).unwrap();
    let clash = |files| matches!(refused(s.land(req(1, files))), Refusal::PathClash { .. });
    assert!(clash(vec![add(&s, "ασ", "z")]));
    assert!(clash(vec![add(&s, "βσ", "z")]));
    assert!(clash(vec![add(&s, "ΓΣ", "1"), add(&s, "γσ", "2")]));
    // NTFS keeps these apart: small final sigma is its own character.
    s.land(req(1, vec![add(&s, "ας", "z")])).unwrap();
}

#[test]
fn a_path_segment_over_255_characters_is_refused() {
    let (_d, s) = store();
    let sha = add(&s, "ok", "x").sha256;
    let fits = FileChange { path: "a".repeat(255), sha256: sha.clone(), executable: false, union_merged_from: None };
    s.land(req(0, vec![fits])).unwrap();
    let long = FileChange { path: "a".repeat(256), sha256: sha.clone(), executable: false, union_merged_from: None };
    assert!(matches!(refused(s.land(req(0, vec![long]))), Refusal::Invalid { .. }));
    // Length is counted as Windows counts it: this emoji is two units.
    let emoji = FileChange { path: "😀".repeat(128), sha256: sha.clone(), executable: false, union_merged_from: None };
    assert!(matches!(refused(s.land(req(0, vec![emoji]))), Refusal::Invalid { .. }));
}

#[test]
fn only_a_plain_space_counts_when_matching_reserved_names() {
    let (_d, s) = store();
    let sha = add(&s, "ok", "x").sha256;
    let f = FileChange { path: "CON\u{a0}".into(), sha256: sha.clone(), executable: false, union_merged_from: None };
    s.land(req(0, vec![f])).unwrap();
    let f = FileChange { path: "CON .txt".into(), sha256: sha, executable: false, union_merged_from: None };
    assert!(matches!(refused(s.land(req(0, vec![f]))), Refusal::Invalid { .. }));
}

// ---- contents at rest ----

const ZSTD_MAGIC: [u8; 4] = [0x28, 0xb5, 0x2f, 0xfd];

#[test]
fn contents_are_stored_compressed_under_the_fingerprint_of_the_original() {
    let (dir, s) = store();
    let original = "a ledger line that repeats\n".repeat(4000);
    let sha = s.put_blob(original.as_bytes()).unwrap();
    assert_eq!(sha, sha256_hex(original.as_bytes()));
    let on_disk = std::fs::read(s.blob_file(&sha).unwrap()).unwrap();
    assert_eq!(on_disk[..4], ZSTD_MAGIC);
    assert!(on_disk.len() * 20 < original.len(), "{} bytes on disk for {}", on_disk.len(), original.len());
    assert_eq!(s.read_blob(&sha).unwrap(), original.as_bytes());
    assert_eq!(std::fs::read_dir(dir.path().join("tmp")).unwrap().count(), 0);

    s.land(req(0, vec![FileChange::put("ledger.md", sha.clone(), false)])).unwrap();
    let report = s.verify(true).unwrap();
    assert_eq!((report.blobs_rehashed, report.problems.len()), (1, 0), "{:?}", report.problems);
}

#[test]
fn empty_and_incompressible_contents_round_trip() {
    let (_d, s) = store();
    let empty = s.put_blob(b"").unwrap();
    assert_eq!(empty, sha256_hex(b""));
    assert_eq!(s.read_blob(&empty).unwrap(), b"");
    let mut x = 0x2545_f491_4f6c_dd1du64;
    let noise: Vec<u8> = (0..300_000)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x as u8
        })
        .collect();
    let sha = s.put_blob(&noise).unwrap();
    assert_eq!(s.read_blob(&sha).unwrap(), noise);
}

#[test]
fn an_upload_written_in_pieces_reads_back_whole() {
    let (dir, s) = store();
    let content = b"split across several writes\n".repeat(1000);
    let sha = sha256_hex(&content);
    let mut w = s.blob_writer(&sha).unwrap();
    for piece in content.chunks(777) {
        w.write(piece).unwrap();
    }
    assert_eq!(std::fs::read_dir(dir.path().join("tmp")).unwrap().count(), 1, "in progress, under tmp");
    assert!(!s.blob_file(&sha).unwrap().exists(), "not visible before finish");
    assert_eq!(w.finish().unwrap(), sha);
    assert_eq!(std::fs::read_dir(dir.path().join("tmp")).unwrap().count(), 0);
    assert_eq!(s.read_blob(&sha).unwrap(), content);
}

#[test]
fn uploading_again_while_a_reader_holds_the_file_keeps_it_readable() {
    let (_d, s) = store();
    let sha = s.put_blob(b"held open").unwrap();
    let held = std::fs::File::open(s.blob_file(&sha).unwrap()).unwrap();
    assert_eq!(s.put_blob(b"held open").unwrap(), sha);
    drop(held);
    assert_eq!(s.read_blob(&sha).unwrap(), b"held open");
}

#[test]
fn damage_inside_the_compressed_bytes_fails_the_read_and_verify() {
    let (_d, s) = store();
    let f = add(&s, "a", &"text that compresses well ".repeat(200));
    s.land(req(0, vec![f.clone()])).unwrap();
    let sha = f.sha256.unwrap();
    let blob = s.blob_file(&sha).unwrap();
    let mut bytes = std::fs::read(&blob).unwrap();
    let middle = bytes.len() / 2;
    bytes[middle] ^= 0x01;
    std::fs::write(&blob, &bytes).unwrap();
    assert!(s.read_blob(&sha).is_err());
    let problems = s.verify(true).unwrap().problems;
    assert_eq!(problems.len(), 1, "{problems:?}");
}

#[test]
fn a_log_from_an_older_schema_does_not_open() {
    let dir = tempfile::tempdir().unwrap();
    let conn = Connection::open(dir.path().join("log.sqlite3")).unwrap();
    conn.execute_batch("CREATE TABLE changes(number INTEGER PRIMARY KEY);").unwrap();
    drop(conn);
    let err = Store::open(dir.path()).err().expect("an older log must not open");
    assert!(format!("{err:#}").contains("no migration"), "{err:#}");

    let fresh = tempfile::tempdir().unwrap();
    drop(Store::open(fresh.path()).unwrap());
    Store::open(fresh.path()).unwrap();
    let conn = Connection::open(fresh.path().join("log.sqlite3")).unwrap();
    conn.pragma_update(None, "user_version", 3).unwrap();
    drop(conn);
    assert!(Store::open(fresh.path()).is_err(), "a newer log must not open");
}

#[test]
fn names_ntfs_keeps_apart_can_both_live() {
    let (_d, s) = store();
    let old = ["docs/k.md", "docs/\u{DF}.md", "docs/\u{3C9}.md", "docs/\u{AB70}.md", "docs/\u{10428}.md"];
    let new = ["docs/\u{212A}.md", "docs/\u{1E9E}.md", "docs/\u{2126}.md", "docs/\u{13A0}.md", "docs/\u{10400}.md"];
    s.land(req(0, old.iter().map(|p| add(&s, p, "x")).collect())).unwrap();
    s.land(req(1, new.iter().map(|p| add(&s, p, "y")).collect())).unwrap();
    assert_eq!(s.tree(None).unwrap().len(), 10);
    let clash = |files| matches!(refused(s.land(req(2, files))), Refusal::PathClash { .. });
    assert!(clash(vec![add(&s, "DOCS/K.md", "z")]));
    assert!(clash(vec![add(&s, "\u{C4}", "1"), add(&s, "\u{E4}", "2")]));
    assert!(s.verify(true).unwrap().problems.is_empty());
}

/// A log as a schema 1 server left it: `tree` keyed by `folded`, lowercase.
fn schema_1_log() -> TempDir {
    let dir = tempfile::tempdir().unwrap();
    {
        let s = Store::open(dir.path()).unwrap();
        s.land(req(0, vec![add(&s, "docs/k.md", "x"), add(&s, "\u{C4}.md", "x")])).unwrap();
    }
    let conn = Connection::open(dir.path().join("log.sqlite3")).unwrap();
    conn.execute_batch(
        "DROP INDEX tree_ntfs_folded; ALTER TABLE tree RENAME COLUMN ntfs_folded TO folded;
         CREATE INDEX tree_folded ON tree(folded);",
    )
    .unwrap();
    let paths: Vec<String> =
        conn.prepare("SELECT path FROM tree").unwrap().query_map([], |r| r.get(0)).unwrap().map(Result::unwrap).collect();
    for path in &paths {
        conn.execute("UPDATE tree SET folded=?2 WHERE path=?1", rusqlite::params![path, lowercase_fold(path)]).unwrap();
    }
    conn.pragma_update(None, "user_version", 1).unwrap();
    dir
}

fn schema_of(dir: &Path) -> i64 {
    let conn = Connection::open(dir.join("log.sqlite3")).unwrap();
    conn.query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap()
}

#[test]
fn a_schema_1_log_is_refolded_on_open() {
    let dir = schema_1_log();
    let s = Store::open(dir.path()).unwrap();
    assert_eq!(schema_of(dir.path()), 2);
    let clash = |files| matches!(refused(s.land(req(1, files))), Refusal::PathClash { .. });
    // Found only through the refolded keys: the schema 1 ones are lowercase.
    assert!(clash(vec![add(&s, "DOCS/K.MD", "z")]));
    assert!(clash(vec![add(&s, "\u{E4}.MD", "z")]));
    s.land(req(1, vec![add(&s, "docs/\u{212A}.md", "y")])).unwrap();
    assert!(s.verify(true).unwrap().problems.is_empty());
}

#[test]
fn a_schema_1_log_another_server_holds_is_not_migrated() {
    let dir = schema_1_log();
    let held = ServeLock::take(dir.path()).unwrap();
    assert!(Store::open_serving(dir.path()).is_err());
    assert!(Store::open(dir.path()).is_err());
    assert_eq!(schema_of(dir.path()), 1);

    let s = Store::open_existing(dir.path()).unwrap();
    assert!(s.verify(true).unwrap().problems.is_empty(), "schema 1 keys are checked by the schema 1 fold");
    assert!(matches!(s.land(req(1, vec![add(&s, "new.md", "y")])), Err(Failure::Internal(_))));
    assert_eq!(s.tree(None).unwrap().len(), 2);
    drop(s);
    assert_eq!(schema_of(dir.path()), 1);

    drop(held);
    let (_s, _lock) = Store::open_serving(dir.path()).unwrap();
    assert_eq!(schema_of(dir.path()), 2);
}

#[test]
fn verify_reports_a_live_path_keyed_by_another_fold() {
    let (dir, s) = store();
    s.land(req(0, vec![add(&s, "Notes.md", "x"), add(&s, "Docs.md", "x")])).unwrap();
    let conn = Connection::open(dir.path().join("log.sqlite3")).unwrap();
    conn.execute("UPDATE tree SET ntfs_folded=?1 WHERE path='Notes.md'", [lowercase_fold("Notes.md")]).unwrap();
    assert_eq!(s.verify(false).unwrap().problems, ["live paths keyed by another fold: 1"]);
}

/// What a schema 1 build runs: its opening `CREATE INDEX`, the clash query every landing and
/// revert prepares, and its verify's case check.
const SCHEMA_1_STATEMENTS: [&str; 3] = [
    "CREATE INDEX IF NOT EXISTS tree_folded ON tree(folded)",
    "SELECT path FROM tree WHERE folded=?1",
    "SELECT COUNT(*) FROM (SELECT folded FROM tree GROUP BY folded HAVING COUNT(*)>1)",
];

#[test]
fn a_migrated_log_fails_every_schema_1_statement() {
    let dir = schema_1_log();
    let conn = Connection::open(dir.path().join("log.sqlite3")).unwrap();
    for sql in SCHEMA_1_STATEMENTS {
        conn.prepare(sql).unwrap();
    }
    drop(Store::open(dir.path()).unwrap());
    let conn = Connection::open(dir.path().join("log.sqlite3")).unwrap();
    for sql in SCHEMA_1_STATEMENTS {
        let err = conn.prepare(sql).err().unwrap_or_else(|| panic!("{sql} prepared on a migrated log"));
        assert!(err.to_string().contains("no such column: folded"), "{sql}: {err}");
    }
}

#[test]
fn a_log_in_a_shape_no_release_wrote_is_refused_as_such() {
    let dir = schema_1_log();
    Connection::open(dir.path().join("log.sqlite3")).unwrap().pragma_update(None, "user_version", 2).unwrap();
    let err = format!("{:#}", Store::open(dir.path()).err().expect("folded under schema 2 must not open"));
    assert!(err.contains("unmerged pre-release build") && err.contains("cannot open"), "{err}");
    assert!(Store::open_existing(dir.path()).is_err());

    let dir = schema_1_log();
    Connection::open(dir.path().join("log.sqlite3")).unwrap().execute_batch("ALTER TABLE tree ADD COLUMN ntfs_folded TEXT").unwrap();
    let err = format!("{:#}", Store::open(dir.path()).err().expect("both key columns must not open"));
    assert!(err.contains("no build writes"), "{err}");
}

#[test]
fn a_schema_1_stamp_over_the_migrated_shape_is_read_as_schema_2() {
    let (dir, s) = store();
    s.land(req(0, vec![add(&s, "Notes.md", "x"), add(&s, "docs/\u{212A}.md", "x")])).unwrap();
    drop(s);
    Connection::open(dir.path().join("log.sqlite3")).unwrap().pragma_update(None, "user_version", 1).unwrap();

    let read = Store::open_existing(dir.path()).unwrap();
    assert!(read.verify(true).unwrap().problems.is_empty());
    drop(read);
    assert_eq!(schema_of(dir.path()), 1, "reading writes nothing");

    let s = Store::open(dir.path()).unwrap();
    assert_eq!(schema_of(dir.path()), 2);
    assert!(matches!(refused(s.land(req(1, vec![add(&s, "NOTES.md", "y")]))), Refusal::PathClash { .. }));
    s.land(req(1, vec![add(&s, "docs/k.md", "y")])).unwrap();
}

#[test]
fn opening_an_existing_log_writes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("log.sqlite3");
    std::fs::write(&log, b"").unwrap();
    assert!(Store::open_existing(dir.path()).is_err(), "an empty file is no log");
    assert_eq!(std::fs::metadata(&log).unwrap().len(), 0);

    let (dir, s) = store();
    s.land(req(0, vec![add(&s, "a", "x")])).unwrap();
    drop(s);
    let log = dir.path().join("log.sqlite3");
    let before = std::fs::read(&log).unwrap();
    let read = Store::open_existing(dir.path()).unwrap();
    assert!(read.verify(true).unwrap().problems.is_empty());
    assert_eq!(read.tree(None).unwrap().len(), 1);
    assert!(matches!(read.land(req(1, vec![add(&read, "b", "y")])), Err(Failure::Internal(_))));
    drop(read);
    assert!(std::fs::read(&log).unwrap() == before, "the log changed");
}

// ---- the executable bit ----

#[test]
fn the_executable_bit_lands_reads_back_and_changes_on_its_own() {
    let (_d, s) = store();
    let sha = s.put_blob(b"#!/bin/sh\n").unwrap();
    s.land(req(0, vec![FileChange::put("tool.sh", sha.clone(), true), FileChange::put("plain.txt", sha.clone(), false)]))
        .unwrap();
    let bits: Vec<(String, bool)> = s.tree(None).unwrap().into_iter().map(|e| (e.path, e.executable)).collect();
    assert_eq!(bits, [("plain.txt".to_string(), false), ("tool.sh".to_string(), true)]);
    assert!(s.file_at("tool.sh", None).unwrap().unwrap().executable);
    let line = s.line(1).unwrap();
    let logged: Vec<(&str, bool)> = line.files.iter().map(|f| (f.path.as_str(), f.executable)).collect();
    assert_eq!(logged, [("plain.txt", false), ("tool.sh", true)]);

    // Same bytes, bit cleared: a mode-only change is its own line.
    s.land(req(1, vec![FileChange::put("tool.sh", sha.clone(), false)])).unwrap();
    let now = s.file_at("tool.sh", None).unwrap().unwrap();
    assert_eq!((now.sha256.as_str(), now.executable, now.number), (sha.as_str(), false, 2));
    assert!(s.file_at("tool.sh", Some(1)).unwrap().unwrap().executable);
    assert!(s.tree(Some(1)).unwrap().iter().any(|e| e.path == "tool.sh" && e.executable));

    // A revert puts the bit back.
    assert_eq!(number(s.revert(undo(2))), 3);
    assert!(s.file_at("tool.sh", None).unwrap().unwrap().executable);
    assert!(s.verify(true).unwrap().problems.is_empty());
}

#[test]
fn the_executable_bit_defaults_to_off_and_a_removal_cannot_set_it() {
    let sha = "a".repeat(64);
    let parse = |extra: &str| -> LandRequest {
        serde_json::from_str(&format!(
            r#"{{"built_on":0,"author":"a","why":"w","files":[{{"path":"a","sha256":"{sha}"{extra}}}]}}"#
        ))
        .unwrap()
    };
    assert!(!parse("").files[0].executable);
    assert!(parse(r#","executable":true"#).files[0].executable);

    let (_d, s) = store();
    s.land(req(0, vec![add(&s, "a", "x")])).unwrap();
    let r = refused(s.land(req(1, vec![FileChange { path: "a".into(), sha256: None, executable: true, union_merged_from: None }])));
    assert!(matches!(r, Refusal::Invalid { .. }), "{r:?}");
    assert_eq!(s.latest().unwrap(), 1);
}

#[test]
fn a_retry_that_differs_only_in_the_bit_is_a_different_request() {
    let (_d, s) = store();
    let sha = s.put_blob(b"x").unwrap();
    let mut r = req(0, vec![FileChange::put("a", sha, true)]);
    r.request_id = Some("bit".into());
    s.land(r.clone()).unwrap();
    assert!(s.land(r.clone()).unwrap().already_landed);
    r.files[0].executable = false;
    assert!(matches!(refused(s.land(r)), Refusal::RequestIdReused { .. }));
}

#[test]
fn verify_catches_a_tree_bit_the_log_disagrees_with() {
    let (dir, s) = store();
    let sha = s.put_blob(b"x").unwrap();
    s.land(req(0, vec![FileChange::put("a", sha, true)])).unwrap();
    assert!(s.verify(false).unwrap().problems.is_empty());
    let conn = Connection::open(dir.path().join("log.sqlite3")).unwrap();
    conn.execute("UPDATE tree SET executable=0", []).unwrap();
    assert_eq!(s.verify(false).unwrap().problems.len(), 1);
}

#[test]
fn a_blob_stored_without_a_size_row_gets_its_size_computed() {
    let (dir, store) = store();
    let big = "x".repeat(70_000);
    assert_eq!(number(store.land(req(0, vec![add(&store, "a.txt", "four"), add(&store, "b.bin", &big), add(&store, "same.txt", "four")]))), 1);
    // put_blob records nothing, as an older server binary did not.
    let sizes = || -> Vec<(String, i64)> {
        let conn = Connection::open(dir.path().join("log.sqlite3")).unwrap();
        let mut stmt = conn.prepare("SELECT sha256, size FROM blob_sizes ORDER BY size").unwrap();
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?))).unwrap().map(Result::unwrap).collect()
    };
    assert!(sizes().is_empty());
    let tree = store.tree(None).unwrap();
    let got: Vec<(&str, u64)> = tree.iter().map(|e| (e.path.as_str(), e.size)).collect();
    assert_eq!(got, [("a.txt", 4), ("b.bin", 70_000), ("same.txt", 4)]);
    assert_eq!(sizes(), [(sha256_hex(b"four"), 4), (sha256_hex(big.as_bytes()), 70_000)]);
    assert_eq!(store.tree(Some(1)).unwrap(), tree);
}

#[test]
fn a_recorded_size_is_what_the_tree_reports() {
    let (_dir, store) = store();
    let sha = store.put_blob(b"twelve bytes").unwrap();
    store.record_size(&sha, 12).unwrap();
    assert_eq!(number(store.land(req(0, vec![FileChange::put("t", sha, false)]))), 1);
    assert_eq!(store.tree(None).unwrap()[0].size, 12);
}

#[test]
fn a_landing_that_requires_the_latest_line_is_refused_on_an_older_one_naming_the_latest() {
    let (_d, s) = store();
    s.land(req(0, vec![add(&s, "a", "x")])).unwrap();
    let on = |built_on| LandRequest { require_latest: true, ..req(built_on, vec![add(&s, "b", "y")]) };
    assert_eq!(refused(s.land(on(0))), Refusal::NotLatest { latest: 1 });
    assert_eq!(s.latest().unwrap(), 1);
    assert_eq!(number(s.land(on(1))), 2);

    let omitted: LandRequest = serde_json::from_str(r#"{"built_on":0,"author":"a","why":"w","files":[]}"#).unwrap();
    assert!(!omitted.require_latest);
    assert_eq!(number(s.land(req(0, vec![add(&s, "c", "z")]))), 3, "without it, an older line whose files did not move lands");
}

#[test]
fn a_resend_of_a_landing_that_required_the_latest_line_gets_its_line_after_others_landed() {
    let (_d, s) = store();
    let r = LandRequest { require_latest: true, request_id: Some("once".into()), ..req(0, vec![add(&s, "a", "x")]) };
    assert_eq!(number(s.land(r.clone())), 1);
    s.land(req(1, vec![add(&s, "b", "y")])).unwrap();
    assert_eq!(s.land(r).unwrap(), Landed { number: 1, already_landed: true, union_merged: vec![] });
    assert_eq!(s.latest().unwrap(), 2);
}

#[test]
fn a_request_that_does_not_require_the_latest_line_is_sent_without_the_field() {
    let (_d, s) = store();
    let off = serde_json::to_value(req(0, vec![add(&s, "a", "x")])).unwrap();
    assert!(off.get("require_latest").is_none(), "{off}");
    let on = serde_json::to_value(LandRequest { require_latest: true, ..req(0, vec![]) }).unwrap();
    assert_eq!(on["require_latest"], true, "{on}");
}
