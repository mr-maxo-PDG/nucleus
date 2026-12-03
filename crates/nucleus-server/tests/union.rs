use nucleus_server::store::{sha256_hex, Failure, FileChange, LandRequest, Landed, MovedFile, Refusal, Store};
use nucleus_server::union::{union_merge, wildmatch, GitAttributes, WM_CASEFOLD, WM_PATHNAME};
use std::collections::HashMap;
use std::process::Command;
use tempfile::TempDir;

/// Union and ours lines shaped like a working repository's .gitattributes.
const ATTRIBUTES: &str = "\
* text=auto
.notes/checks/VERDICTS.md       merge=union
.notes/checks/ESCAPES.md        merge=union
.journal/events.md              merge=union
.journal/trace.jsonl            merge=union
.journal/runs/*.ledger.md       merge=union
.journal/runs/metrics.tsv       merge=union
.notes/config.json              merge=ours
";

const LEDGER: &str = ".journal/runs/night.ledger.md";

fn put(s: &Store, path: &str, text: &str) -> FileChange {
    FileChange::put(path, s.put_blob(text.as_bytes()).unwrap(), false)
}

fn land(s: &Store, built_on: i64, files: Vec<FileChange>) -> Result<Landed, Failure> {
    s.land(LandRequest { built_on, author: "a".into(), why: "w".into(), files, request_id: None, require_latest: false })
}

fn refused(result: Result<Landed, Failure>) -> Refusal {
    match result {
        Err(Failure::Refused(r)) => r,
        other => panic!("expected a refusal, got {other:?}"),
    }
}

fn text(s: &Store, path: &str) -> String {
    let at = s.file_at(path, None).unwrap().unwrap();
    String::from_utf8(s.read_blob(&at.sha256).unwrap()).unwrap()
}

/// Line 1 the attributes, line 2 the ledger and a plain file, both at "a\n".
fn spine() -> (TempDir, Store) {
    let dir = tempfile::tempdir().unwrap();
    let s = Store::open(dir.path()).unwrap();
    land(&s, 0, vec![put(&s, ".gitattributes", ATTRIBUTES)]).unwrap();
    land(&s, 1, vec![put(&s, LEDGER, "a\n"), put(&s, "notes.md", "a\n")]).unwrap();
    (dir, s)
}

#[test]
fn both_sides_appended_lands_both_with_the_spine_first() {
    let (_d, s) = spine();
    land(&s, 2, vec![put(&s, LEDGER, "a\nb\n")]).unwrap();
    let sent = put(&s, LEDGER, "a\nc\n");
    let landed = land(&s, 2, vec![sent.clone()]).unwrap();
    assert_eq!(landed, Landed { number: 4, already_landed: false, union_merged: vec![LEDGER.into()] });
    assert_eq!(text(&s, LEDGER), "a\nb\nc\n");

    let file = &s.line(4).unwrap().files[0];
    assert_eq!(file.union_merged_from, sent.sha256);
    assert_eq!(file.sha256.as_deref(), Some(sha256_hex(b"a\nb\nc\n").as_str()));
    assert!(s.verify(true).unwrap().problems.is_empty());
}

#[test]
fn an_arriving_side_that_left_the_file_as_it_was_keeps_the_spines_version() {
    let (_d, s) = spine();
    land(&s, 2, vec![put(&s, LEDGER, "a\nb\n")]).unwrap();
    land(&s, 2, vec![put(&s, LEDGER, "a\n"), put(&s, "new.md", "x")]).unwrap();
    assert_eq!(text(&s, LEDGER), "a\nb\n");
    assert_eq!(text(&s, "new.md"), "x");
}

#[test]
fn a_spine_that_moved_back_to_the_base_takes_the_arriving_version() {
    let (_d, s) = spine();
    land(&s, 2, vec![put(&s, LEDGER, "a\nb\n")]).unwrap();
    land(&s, 3, vec![put(&s, LEDGER, "a\n")]).unwrap();
    land(&s, 2, vec![put(&s, LEDGER, "a\nc\n")]).unwrap();
    assert_eq!(text(&s, LEDGER), "a\nc\n");
}

#[test]
fn a_moved_path_without_union_is_still_refused() {
    let (_d, s) = spine();
    land(&s, 2, vec![put(&s, "notes.md", "a\nb\n")]).unwrap();
    let r = refused(land(&s, 2, vec![put(&s, "notes.md", "a\nc\n")]));
    assert_eq!(r, Refusal::Moved { moved: vec![MovedFile { path: "notes.md".into(), number: 3 }], latest: 3 });

    // merge=ours is not acted on, and a pattern with a slash does not reach into subfolders.
    for path in [".notes/config.json", ".journal/runs/old/night.ledger.md"] {
        let n = s.latest().unwrap();
        land(&s, n, vec![put(&s, path, "a\n")]).unwrap();
        land(&s, n + 1, vec![put(&s, path, "a\nb\n")]).unwrap();
        assert!(matches!(refused(land(&s, n + 1, vec![put(&s, path, "a\nc\n")])), Refusal::Moved { .. }), "{path}");
    }
}

#[test]
fn one_refused_path_refuses_the_whole_change_and_names_only_that_path() {
    let (_d, s) = spine();
    land(&s, 2, vec![put(&s, LEDGER, "a\nb\n"), put(&s, "notes.md", "a\nb\n")]).unwrap();
    let r = refused(land(&s, 2, vec![put(&s, LEDGER, "a\nc\n"), put(&s, "notes.md", "a\nc\n")]));
    assert_eq!(r, Refusal::Moved { moved: vec![MovedFile { path: "notes.md".into(), number: 3 }], latest: 3 });
    assert_eq!(s.latest().unwrap(), 3);
    assert_eq!(text(&s, LEDGER), "a\nb\n");
}

#[test]
fn removals_binary_contents_and_bit_conflicts_are_refused_as_git_would_stop() {
    let (_d, s) = spine();
    land(&s, 2, vec![put(&s, LEDGER, "a\nb\n")]).unwrap();
    // The arriving change removes a file the spine changed.
    assert!(matches!(refused(land(&s, 2, vec![FileChange::remove(LEDGER)])), Refusal::Moved { .. }));
    // Binary on one side.
    assert!(matches!(refused(land(&s, 2, vec![put(&s, LEDGER, "a\n\0c\n")])), Refusal::Moved { .. }));
    // The spine removed it.
    land(&s, 3, vec![FileChange::remove(LEDGER)]).unwrap();
    assert!(matches!(refused(land(&s, 2, vec![put(&s, LEDGER, "a\nc\n")])), Refusal::Moved { .. }));

    // Added on both sides with different bits.
    let path = ".journal/events.md";
    let n = s.latest().unwrap();
    land(&s, n, vec![FileChange::put(path, s.put_blob(b"x\n").unwrap(), true)]).unwrap();
    let r = refused(land(&s, n, vec![FileChange::put(path, s.put_blob(b"y\n").unwrap(), false)]));
    assert!(matches!(r, Refusal::Moved { .. }), "{r:?}");
}

#[test]
fn the_bit_merges_like_git_one_side_changing_it_wins() {
    let (_d, s) = spine();
    land(&s, 2, vec![FileChange::put(LEDGER, s.put_blob(b"a\nb\n").unwrap(), true)]).unwrap();
    land(&s, 2, vec![put(&s, LEDGER, "a\nc\n")]).unwrap();
    let now = s.file_at(LEDGER, None).unwrap().unwrap();
    assert!(now.executable);
    assert_eq!(text(&s, LEDGER), "a\nb\nc\n");
}

#[test]
fn a_retry_of_a_union_merged_landing_returns_the_original() {
    let (_d, s) = spine();
    land(&s, 2, vec![put(&s, LEDGER, "a\nb\n")]).unwrap();
    let request = LandRequest {
        built_on: 2,
        author: "a".into(),
        why: "w".into(),
        files: vec![put(&s, LEDGER, "a\nc\n")],
        request_id: Some("ledger-once".into()),
        require_latest: false,
    };
    let first = s.land(request.clone()).unwrap();
    land(&s, 4, vec![put(&s, LEDGER, "a\nb\nc\nd\n")]).unwrap();
    let again = s.land(request).unwrap();
    assert_eq!(again, Landed { already_landed: true, ..first });
    assert_eq!(text(&s, LEDGER), "a\nb\nc\nd\n");
}

#[test]
fn a_union_the_sender_made_is_kept_on_the_line_like_one_the_server_made() {
    let (_d, s) = spine();
    let own = s.put_blob(b"a\nc\n").unwrap();
    let mut merged = put(&s, LEDGER, "a\nb\nc\n");
    merged.union_merged_from = Some(own.clone());
    let request = LandRequest { built_on: 2, author: "a".into(), why: "w".into(), files: vec![merged], request_id: Some("sender-merged".into()), require_latest: false };
    let landed = s.land(request.clone()).unwrap();
    assert_eq!(landed, Landed { number: 3, already_landed: false, union_merged: vec![LEDGER.into()] });
    let file = &s.line(3).unwrap().files[0];
    assert_eq!((file.union_merged_from.as_deref(), file.sha256.as_deref()), (Some(own.as_str()), Some(sha256_hex(b"a\nb\nc\n").as_str())));
    assert_eq!(s.land(request).unwrap(), Landed { already_landed: true, ..landed });
    // The server merging it again keeps what the change brought, not the sender's merge.
    land(&s, 3, vec![put(&s, LEDGER, "a\nb\nc\nd\n")]).unwrap();
    let mut again = put(&s, LEDGER, "a\nb\nc\ne\n");
    again.union_merged_from = Some(own.clone());
    land(&s, 3, vec![again]).unwrap();
    assert_eq!(s.line(5).unwrap().files[0].union_merged_from.as_deref(), Some(own.as_str()));

    let mut gone = FileChange::remove(LEDGER);
    gone.union_merged_from = Some(own);
    assert!(matches!(refused(land(&s, 5, vec![gone])), Refusal::Invalid { .. }));
    let mut unknown = put(&s, "notes.md", "b\n");
    unknown.union_merged_from = Some(sha256_hex(b"never stored"));
    assert!(matches!(refused(land(&s, 5, vec![unknown])), Refusal::MissingFiles { .. }));
    assert!(s.verify(true).unwrap().problems.is_empty());
}

#[test]
fn a_retry_of_a_union_merged_landing_must_send_the_same_contents_and_bit() {
    let (_d, s) = spine();
    let own = s.put_blob(b"a\nc\n").unwrap();
    let request = |id: &str, text: &str, executable: bool, from: Option<&str>| {
        let mut f = FileChange::put(LEDGER, s.put_blob(text.as_bytes()).unwrap(), executable);
        f.union_merged_from = from.map(str::to_string);
        LandRequest { built_on: 2, author: "a".into(), why: "w".into(), files: vec![f], request_id: Some(id.into()), require_latest: false }
    };
    // Line 3 merged by the sender only, line 4 by the server only, line 5 by both.
    let cases = [("sender", "a\nb\nc\n", Some(own.as_str())), ("server", "a\nd\n", None), ("both", "a\nb\ne\n", Some(own.as_str()))];
    let landed: Vec<Landed> = cases.iter().map(|(id, text, from)| s.land(request(id, text, false, *from)).unwrap()).collect();
    assert_eq!(landed.iter().map(|l| (l.number, l.union_merged.len())).collect::<Vec<_>>(), [(3, 1), (4, 1), (5, 1)]);

    for ((id, text, from), first) in cases.iter().zip(&landed) {
        assert_eq!(s.land(request(id, text, false, *from)).unwrap(), Landed { already_landed: true, ..first.clone() }, "{id}");
        let other = refused(s.land(request(id, &format!("{text}f\n"), false, *from)));
        assert_eq!(other, Refusal::RequestIdReused { request_id: id.to_string(), number: first.number }, "{id}: other contents");
        let bit = refused(s.land(request(id, text, true, *from)));
        assert_eq!(bit, Refusal::RequestIdReused { request_id: id.to_string(), number: first.number }, "{id}: other bit");
    }
    assert_eq!(s.latest().unwrap(), 5);
}

#[test]
fn a_revert_is_not_union_merged() {
    let (_d, s) = spine();
    land(&s, 2, vec![put(&s, LEDGER, "a\nb\n")]).unwrap();
    land(&s, 3, vec![put(&s, LEDGER, "a\nb\nc\n")]).unwrap();
    let undo = nucleus_server::store::RevertRequest { number: 3, author: "a".into(), why: "w".into(), request_id: None };
    assert!(matches!(s.revert(undo), Err(Failure::Refused(Refusal::Moved { .. }))));
}

// ---- .gitattributes ----

fn union_under(files: &[(&str, &str)], path: &str) -> bool {
    let files: HashMap<String, Vec<u8>> =
        files.iter().map(|(p, t)| (p.to_string(), t.as_bytes().to_vec())).collect();
    let mut load = |f: &str| -> Result<Option<Vec<u8>>, ()> { Ok(files.get(f).cloned()) };
    GitAttributes::new().merge_is_union(path, &mut load).unwrap()
}

#[test]
fn the_attribute_patterns_match_what_git_matches() {
    let root = [(".gitattributes", ATTRIBUTES)];
    for path in [
        ".notes/checks/VERDICTS.md",
        ".journal/events.md",
        ".journal/trace.jsonl",
        ".journal/runs/night.ledger.md",
        ".journal/runs/.ledger.md",
        ".journal/runs/metrics.tsv",
    ] {
        assert!(union_under(&root, path), "{path}");
    }
    for path in [
        ".journal/runs/sub/night.ledger.md",
        "x/.journal/events.md",
        ".journal/events.md.bak",
        ".journal/runs/night.ledger.txt",
        ".notes/config.json",
        ".notes/checks/INDEX.md",
    ] {
        assert!(!union_under(&root, path), "{path}");
    }
}

#[test]
fn deeper_files_later_lines_and_macros_override_as_in_git() {
    let files = [
        (".gitattributes", "[attr]ledger merge=union\n*.log merge=union\n*.md ledger\nkeep.md -merge\nbin.log binary\n"),
        ("sub/.gitattributes", "*.log -merge\n[attr]ignored merge=union\nx.txt ignored\n"),
    ];
    assert!(union_under(&files, "a.log"));
    assert!(union_under(&files, "deep/er/a.md"));
    assert!(!union_under(&files, "keep.md"));
    assert!(!union_under(&files, "bin.log"), "the built-in binary macro unsets merge");
    assert!(!union_under(&files, "sub/a.log"), "a deeper file wins");
    assert!(union_under(&files, "sub/a.md"));
    assert!(!union_under(&files, "sub/x.txt"), "macros count only from the top-level file");
    // A later -ledger stops the earlier line's expansion, as in git.
    let files = [(".gitattributes", "[attr]ledger merge=union\n*.md ledger\n*.md -ledger\n")];
    assert!(!union_under(&files, "a.md"));
}

#[test]
fn wildmatch_follows_git_on_slashes_and_double_stars() {
    let cases: &[(&str, &str, bool)] = &[
        ("*.md", "a.md", true),
        ("*.md", "a/b.md", false),
        ("**/b.md", "b.md", true),
        ("**/b.md", "a/c/b.md", true),
        ("a/**", "a/b/c", true),
        ("a/**/c", "a/c", true),
        ("a/**/c", "a/x/y/c", true),
        ("a/*/c", "a/x/y/c", false),
        ("a?c", "a/c", false),
        ("[ab]x", "bx", true),
        ("[!ab]x", "bx", false),
        ("[a-c]x", "cx", true),
        ("[[:digit:]]x", "7x", true),
        ("\\*x", "*x", true),
        ("\\*x", "ax", false),
    ];
    for &(pattern, text, expected) in cases {
        assert_eq!(wildmatch(pattern.as_bytes(), text.as_bytes(), WM_PATHNAME), expected, "{pattern} {text}");
    }
}

#[test]
fn wildmatch_casefold_folds_ascii_the_way_git_does() {
    let cases: &[(&str, &str, bool)] = &[
        ("library", "LIBRARY", true),
        ("*.LOG", "x.log", true),
        ("[Ll]ibrary", "LIBRARY", true),
        ("[a-c]x", "BX", true),
        ("[A-C]x", "bx", true),
        ("[[:upper:]]x", "bx", true),
        ("[[:lower:]]x", "Bx", true),
        // Git's quirks, checked with git 2.50: class members and escaped characters are not folded.
        ("[L]x", "Lx", false),
        ("\\Ay", "Ay", false),
        ("\\ay", "AY", true),
        ("\u{c9}.txt", "\u{e9}.txt", false),
    ];
    for &(pattern, text, expected) in cases {
        assert_eq!(wildmatch(pattern.as_bytes(), text.as_bytes(), WM_PATHNAME | WM_CASEFOLD), expected, "{pattern} {text}");
    }
    assert!(!wildmatch(b"library", b"LIBRARY", WM_PATHNAME), "no fold without the flag");
}

// ---- the merge itself, against git ----

fn git_union(base: &str, ours: &str, theirs: &str) -> Vec<u8> {
    let dir = tempfile::tempdir().unwrap();
    for (name, text) in [("ours", ours), ("base", base), ("theirs", theirs)] {
        std::fs::write(dir.path().join(name), text).unwrap();
    }
    let out = Command::new("git")
        // No --diff-algorithm: git before 2.44 rejects it, and merge-file's default is already Myers.
        .args(["merge-file", "-p", "--union", "ours", "base", "theirs"])
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert!(out.status.code().is_some_and(|c| (0..128).contains(&c)), "{}", String::from_utf8_lossy(&out.stderr));
    out.stdout
}

#[test]
fn the_union_merge_gives_what_git_merge_file_union_gives() {
    let entry = |n: u32| format!("## run {n}\nresult {n}\n\n");
    let ledger = |runs: &[u32]| runs.iter().map(|&n| entry(n)).collect::<String>();
    let cases: Vec<(&str, String, String, String)> = vec![
        ("both append", "a\n".into(), "a\nb\n".into(), "a\nc\n".into()),
        ("both append several", "a\n".into(), "a\nb1\nb2\n".into(), "a\nc1\nc2\nc3\n".into()),
        ("same line appended by both", "a\n".into(), "a\nx\n".into(), "a\nx\n".into()),
        ("shared first line then different", "a\n".into(), "a\nx\nb\n".into(), "a\nx\nc\n".into()),
        ("append and an edit far away", "1\n2\n3\n4\n5\n6\n7\n".into(), "1\n2\n3\n4\n5\n6\n7\nb\n".into(), "1\nTWO\n3\n4\n5\n6\n7\n".into()),
        ("both edit one line", "1\n2\n3\n".into(), "1\nours\n3\n".into(), "1\ntheirs\n3\n".into()),
        ("edits two lines apart", "1\n2\n3\n4\n5\n".into(), "o1\n2\n3\no4\n5\n".into(), "t1\n2\n3\nt4\n5\n".into()),
        ("edits far apart", "1\n2\n3\n4\n5\n6\n7\n8\n".into(), "o1\n2\n3\n4\n5\n6\n7\no8\n".into(), "t1\n2\n3\n4\n5\n6\n7\nt8\n".into()),
        ("no final newline", "a".into(), "a\nb".into(), "a\nc".into()),
        ("ours lacks the final newline", "a\n".into(), "a\nb".into(), "a\nc\n".into()),
        ("crlf", "a\r\n".into(), "a\r\nb".into(), "a\r\nc\r\n".into()),
        ("added on both sides", String::new(), "x\ny\n".into(), "x\nz\n".into()),
        ("ledger entries with blank lines", ledger(&[1, 2]), ledger(&[1, 2, 3]), ledger(&[1, 2, 4, 5])),
        ("one side unchanged", "a\n".into(), "a\n".into(), "a\nc\n".into()),
    ];
    for (name, base, ours, theirs) in cases {
        let ours_merge = union_merge(base.as_bytes(), ours.as_bytes(), theirs.as_bytes()).unwrap();
        let git = git_union(&base, &ours, &theirs);
        assert_eq!(
            String::from_utf8_lossy(&ours_merge),
            String::from_utf8_lossy(&git),
            "{name}"
        );
    }
}

fn git_union_bytes(base: &[u8], ours: &[u8], theirs: &[u8]) -> Vec<u8> {
    let dir = tempfile::tempdir().unwrap();
    for (name, bytes) in [("ours", ours), ("base", base), ("theirs", theirs)] {
        std::fs::write(dir.path().join(name), bytes).unwrap();
    }
    let out = Command::new("git").args(["merge-file", "-p", "--union", "ours", "base", "theirs"]).current_dir(dir.path()).output().unwrap();
    assert!(out.status.code().is_some_and(|c| (0..128).contains(&c)), "{}", String::from_utf8_lossy(&out.stderr));
    out.stdout
}

/// xorshift64: the generated cases are the same on every run.
struct Rng(u64);

impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % n as u64) as usize
    }
}

#[test]
fn the_union_merge_gives_what_git_gives_where_conflicts_join_and_newlines_are_added() {
    let cases: &[(&[u8], &[u8], &[u8])] = &[
        // Conflicts three shared lines apart join; four apart with a letter stay apart.
        (b"a\n", b"a\np\nm1\nm2\nm3\nq\n", b"a\nr\nm1\nm2\nm3\ns\n"),
        (b"a\n", b"a\np\nm1\nm2\nm3\nm4\nq\n", b"a\nr\nm1\nm2\nm3\nm4\ns\n"),
        (b"a\n", b"a\np\n{\n}\n-\n;\nq\n", b"a\nr\n{\n}\n-\n;\ns\n"),
        // Two conflicts one unchanged base line apart join; a clean change between keeps them apart.
        (b"c\nd\n", b"x\nc\ny\nd\n", b"b\nc\n"),
        (b"c\nd\ne\n", b"x\nc\nD\ne\ny\n", b"b\nc\nd\ne\nz\n"),
        // The newline added after an unterminated ours side.
        (b"a\r\n", b"q\nb", b"c\r\n"),
        (b"a\r\n", b"q\r\nk\nb", b"c"),
        (b"c\r\nd\n", b"{\nc\nc\r\n{", b"c\r\nd\r\n"),
        (b"x\ny\r\nz\r\nb\r\n",b"x\r\ny\r\nz\r\no", b"x\r\ny\r\nz\r\nt\r\n"),
        (b"x\r\ny\r\nz\r\nb\r\n", b"x\r\ny\r\nZ\no", b"x\r\ny\r\nz\r\nt\r\n"),
        (b"a\nb\n", b"a\nx", b""),
        // One line against several: the first match.
        (b"c\n", b"x1\nc\nc\nc\n{\n", b"c\nc\nc\n"),
    ];
    for (i, &(base, ours, theirs)) in cases.iter().enumerate() {
        let merged = union_merge(base, ours, theirs).unwrap();
        assert_eq!(String::from_utf8_lossy(&merged), String::from_utf8_lossy(&git_union_bytes(base, ours, theirs)), "case {i}");
    }
}

/// Ledger-like files, as `merge=union` paths hold: entries appended, edited and removed on
/// both sides, in LF and CRLF. Each merge must hold exactly the lines git's does.
#[test]
fn the_union_merge_gives_what_git_gives_on_generated_ledgers() {
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    let mut next = 0;
    let mut entry = |rng: &mut Rng| -> Vec<String> {
        next += 1;
        if rng.below(10) < 6 { vec![format!("## run {next}"), format!("result {}", rng.below(4)), String::new()] } else { vec![format!("line {next} text")] }
    };
    let mut wrong = Vec::new();
    for case in 0..120 {
        let base: Vec<String> = (0..rng.below(6)).flat_map(|_| entry(&mut rng)).collect();
        let mut sides = Vec::new();
        for _ in 0..2 {
            let mut lines = base.clone();
            for _ in 0..1 + rng.below(3) {
                match rng.below(10) {
                    0..=5 => (0..1 + rng.below(2)).for_each(|_| lines.extend(entry(&mut rng))),
                    6 | 7 if !lines.is_empty() => {
                        let at = rng.below(lines.len());
                        lines[at] = format!("edited {}", rng.below(10));
                    }
                    _ if !lines.is_empty() => {
                        let at = rng.below(lines.len());
                        let end = (at + 1 + rng.below(3)).min(lines.len());
                        lines.drain(at..end);
                    }
                    _ => {}
                }
            }
            sides.push(lines);
        }
        let eol = if rng.below(2) == 0 { "\n" } else { "\r\n" };
        let text = |lines: &[String]| lines.iter().map(|l| format!("{l}{eol}")).collect::<String>().into_bytes();
        let (base, ours, theirs) = (text(&base), text(&sides[0]), text(&sides[1]));
        let (merged, git) = (union_merge(&base, &ours, &theirs).unwrap(), git_union_bytes(&base, &ours, &theirs));
        // Where two diffs cost the same, git's pick between them is undocumented, so the same
        // lines in another order pass (owner, 2026-11-29).
        let sorted = |b: &[u8]| {
            let mut lines: Vec<Vec<u8>> = b.split_inclusive(|&c| c == b'\n').map(<[u8]>::to_vec).collect();
            lines.sort();
            lines
        };
        if sorted(&merged) != sorted(&git) {
            let s = |b: &[u8]| String::from_utf8_lossy(b).into_owned();
            wrong.push(format!("case {case}\n base {:?}\n ours {:?}\n theirs {:?}\n mine {:?}\n git {:?}", s(&base), s(&ours), s(&theirs), s(&merged), s(&git)));
        }
    }
    assert!(wrong.is_empty(), "{} of 120 differ from git:\n{}", wrong.len(), wrong.join("\n"));
}

/// Generated patterns and paths against `git check-attr`, with and without `core.ignorecase`.
#[test]
fn attributes_match_what_git_check_attr_reports_on_generated_patterns() {
    let tokens = [
        "a", "b", "A", "*", "**", "?", "/", "[ab]", "[!a]", "[A-b]", "[]a]", "[[:upper:]]", "[[:alpha:]", "\\a", "\\A", "\\*", "\\/",
        "-", "]", "[", "\u{e9}", "\u{c9}", "[^b]", "[[:x:]]",
    ];
    let segments = ["sub", "a", "b", "A", "ab", "aB", "\u{e9}", "\u{c9}", "]", "[", "-"];
    let mut rng = Rng(0x2545_f491_4f6c_dd1d);
    for round in 0..6 {
        let patterns: Vec<String> = (0..40)
            .map(|_| {
                let p: String = (0..1 + rng.below(5)).map(|_| tokens[rng.below(tokens.len())]).collect();
                if rng.below(3) == 0 { format!("/{p}") } else { p }
            })
            .filter(|p| !p.ends_with('/'))
            .collect();
        let quote = |p: &str| format!("\"{}\"", p.replace('\\', "\\\\").replace('"', "\\\""));
        let root: String = patterns.iter().enumerate().map(|(i, p)| format!("{} p{i}\n", quote(p))).collect();
        let sub: String = patterns.iter().enumerate().map(|(i, p)| format!("{} q{i}\n", quote(p))).collect();
        let paths: Vec<String> = (0..60)
            .map(|_| (0..1 + rng.below(3)).map(|_| segments[rng.below(segments.len())]).collect::<Vec<_>>().join("/"))
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect();
        let files: HashMap<String, Vec<u8>> =
            [(".gitattributes".to_string(), root.into_bytes()), ("sub/.gitattributes".to_string(), sub.into_bytes())].into();
        let dir = tempfile::tempdir().unwrap();
        for (path, bytes) in &files {
            std::fs::create_dir_all(dir.path().join(path).parent().unwrap()).unwrap();
            std::fs::write(dir.path().join(path), bytes).unwrap();
        }
        assert!(Command::new("git").args(["init", "-q", "."]).current_dir(dir.path()).status().unwrap().success());
        for fold in [false, true] {
            let mut child = Command::new("git")
                .args(["-c", &format!("core.ignorecase={fold}"), "-c", "core.attributesFile=", "check-attr", "--all", "--stdin", "-z"])
                .current_dir(dir.path())
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            let input: Vec<u8> = paths.iter().flat_map(|p| p.bytes().chain([0])).collect();
            std::io::Write::write_all(&mut child.stdin.take().unwrap(), &input).unwrap();
            let out = child.wait_with_output().unwrap();
            assert!(out.status.success());
            let fields: Vec<&[u8]> = out.stdout.split(|&b| b == 0).collect();
            let mut by_git: HashMap<String, Vec<String>> = HashMap::new();
            for triple in fields.chunks(3).filter(|t| t.len() == 3) {
                by_git.entry(String::from_utf8_lossy(triple[0]).into_owned()).or_default().push(String::from_utf8_lossy(triple[1]).into_owned());
            }
            let mut load = |f: &str| -> Result<Option<Vec<u8>>, ()> { Ok(files.get(f).cloned()) };
            let mut ours = if fold { GitAttributes::ignoring_case() } else { GitAttributes::new() };
            for path in &paths {
                let mut mine: Vec<String> = ours.values(path, &mut load).unwrap().into_keys().collect();
                let mut git = by_git.remove(path).unwrap_or_default();
                mine.sort();
                git.sort();
                git.dedup();
                assert_eq!(mine, git, "round {round}, ignorecase {fold}, {path:?}");
            }
        }
    }
}

#[test]
fn binary_contents_are_not_merged() {
    assert_eq!(union_merge(b"a\n", b"a\n\0", b"a\nc\n"), None);
    assert_eq!(union_merge(b"\0", b"a\n", b"b\n"), None);
}
