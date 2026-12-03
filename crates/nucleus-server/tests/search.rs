use nucleus_server::client::Client;
use nucleus_server::proof::Server;
use nucleus_server::search::{brute_force, Binary, Compiled, FileResult, MatchLine, Mode, Params, SearchIndex};
use nucleus_server::store::{FileChange, LandRequest, Refusal, Store};
use std::collections::BTreeMap;
use std::path::Path;

const BIN: &str = env!("CARGO_BIN_EXE_nucleus-server");

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
    fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.below(items.len())]
    }
    fn chance(&mut self, percent: usize) -> bool {
        self.below(100) < percent
    }
}

const PATHS: &[&str] = &[
    "a.txt",
    "b.txt",
    "notes.md",
    ".gitignore",
    "src/main.rs",
    "src/lib.rs",
    "src/deep/x.rs",
    "src/deep/y.py",
    "srcx/z.rs",
    "docs/readme.md",
    "docs/a.txt",
    "bin/data.bin",
    "tools/run.py",
    "Upper/Case.TXT",
];

const WORDS: &[&str] = &["abc", "bca", "needle", "Needle", "NEEDLE", "hay", "x1", "é", "É", "ab", "c", " ", " ", "\n", "\n", "\r\n", "foo_bar", "22"];

#[derive(Clone, Copy)]
enum Encoding {
    Utf8,
    Utf8Bom,
    Utf16Le,
    Utf16Be,
}

/// Words up to at least `len` bytes, with a NUL somewhere in `nul` (a byte range) if given.
fn body(rng: &mut Rng, len: usize, nul: Option<std::ops::Range<usize>>, encoding: Encoding) -> Vec<u8> {
    let mut out = String::new();
    for _ in 0..rng.below(40) {
        out.push_str(rng.pick(WORDS));
    }
    while out.len() < len {
        out.push_str(rng.pick(WORDS));
    }
    if let Some(range) = nul {
        let mut at = range.start + rng.below(range.end.min(out.len() + 1) - range.start);
        while !out.is_char_boundary(at) {
            at -= 1;
        }
        out.insert(at, '\0');
    }
    let utf16 = |bom: [u8; 2], unit: fn(u16) -> [u8; 2]| bom.into_iter().chain(out.encode_utf16().flat_map(unit)).collect();
    match encoding {
        Encoding::Utf8 => out.clone().into_bytes(),
        Encoding::Utf8Bom => [&[0xEF, 0xBB, 0xBF][..], out.as_bytes()].concat(),
        Encoding::Utf16Le => utf16([0xFF, 0xFE], u16::to_le_bytes),
        Encoding::Utf16Be => utf16([0xFE, 0xFF], u16::to_be_bytes),
    }
}

/// A file body: sometimes CRLF, behind a BOM, UTF-16, or longer than grep-searcher's 64 KiB
/// buffer, with a NUL anywhere in it.
fn text(rng: &mut Rng) -> Vec<u8> {
    let len = if rng.chance(4) { 60_000 + rng.below(80_000) } else { 0 };
    let nul = rng.chance(if len > 0 { 70 } else { 8 }).then_some(0..usize::MAX);
    let encoding = match rng.below(100) {
        0..=5 => Encoding::Utf8Bom,
        6..=11 => Encoding::Utf16Le,
        12..=15 => Encoding::Utf16Be,
        _ => Encoding::Utf8,
    };
    body(rng, len, nul, encoding)
}

/// One of every file kind whose handling differs, for a tree too small to draw them all.
fn every_kind(rng: &mut Rng) -> Vec<(String, Option<Vec<u8>>)> {
    const BUFFER: usize = 64 * 1024;
    let kinds = [
        ("docs/a.txt", 0, None, Encoding::Utf8Bom),
        ("src/deep/y.py", 0, None, Encoding::Utf16Le),
        ("tools/run.py", 0, None, Encoding::Utf16Be),
        ("notes.md", 40, Some(0..usize::MAX), Encoding::Utf16Le),
        ("src/lib.rs", 80_000, Some(BUFFER - 4_000..BUFFER), Encoding::Utf8),
        ("src/main.rs", 140_000, Some(BUFFER + 4_000..usize::MAX), Encoding::Utf8),
    ];
    kinds.into_iter().map(|(path, len, nul, encoding)| (path.to_string(), Some(body(rng, len, nul, encoding)))).collect()
}

fn land(store: &Store, files: Vec<(String, Option<Vec<u8>>)>) -> i64 {
    let files = files
        .into_iter()
        .map(|(path, bytes)| match bytes {
            Some(bytes) => FileChange::put(path, store.put_blob(&bytes).unwrap(), false),
            None => FileChange::remove(path),
        })
        .collect();
    let built_on = store.latest().unwrap();
    store.land(LandRequest { built_on, author: "t".into(), why: "w".into(), files, request_id: None, require_latest: false }).unwrap().number
}

fn random_line(store: &Store, rng: &mut Rng) -> i64 {
    let mut files = BTreeMap::new();
    for _ in 0..1 + rng.below(4) {
        let path = rng.pick(PATHS).to_string();
        let bytes = if rng.chance(20) { None } else { Some(text(rng)) };
        files.insert(path, bytes);
    }
    let live: Vec<String> = store.tree(None).unwrap().into_iter().map(|e| e.path).collect();
    // A removal of a path that does not exist is refused, so only remove live ones.
    let files: Vec<_> = files.into_iter().filter(|(p, b)| b.is_some() || live.contains(p)).collect();
    if files.is_empty() {
        return store.latest().unwrap();
    }
    land(store, files)
}

const ATOMS: &[&str] = &[
    "a", "b", "c", "ab", "abc", "bca", "needle", "NEEDLE", "é", "É", "x1", ".", "\\w", "\\d", "[ab]", "[^a]", "[a-c]", "\\bab", "ab\\b",
    "^a", "c$", "\\s", "_", "(?i)need", "\\pL", "\\x00", "[\\x00-\\x01]",
];

fn pattern(rng: &mut Rng, multiline: bool) -> String {
    let mut p = String::new();
    for _ in 0..1 + rng.below(3) {
        let mut atom = rng.pick(ATOMS).to_string();
        if multiline && rng.chance(25) {
            atom = "\\n".into();
        }
        if rng.chance(20) {
            atom = format!("({atom}|{})", rng.pick(ATOMS));
        }
        if rng.chance(25) {
            atom = format!("(?:{atom}){}", rng.pick(&["*", "+", "?", "{2}", "{1,3}"]));
        }
        p.push_str(&atom);
    }
    p
}

const GLOBS: &[&str] = &["*.rs", "!*.rs", "src/**", "!src/", "*.txt", "!docs", "**/x.rs", "*.{rs,py}", "!src/deep/**", "*.TXT", "!.gitignore"];
const TYPES: &[&str] = &["rust", "py", "md", "txt"];

fn params(rng: &mut Rng, with_path: bool) -> Params {
    let multiline = rng.chance(20);
    let fixed = rng.chance(15);
    let mut p = Params::new(&if fixed { rng.pick(WORDS).trim().to_string() } else { pattern(rng, multiline) });
    p.fixed_strings = fixed;
    p.multiline = multiline;
    p.case_insensitive = rng.chance(30);
    p.word = rng.chance(15);
    for _ in 0..if rng.chance(30) { 1 + rng.below(2) } else { 0 } {
        p.globs.push(rng.pick(GLOBS).to_string());
    }
    if rng.chance(15) {
        p.types.push(rng.pick(TYPES).to_string());
    }
    if with_path && rng.chance(30) {
        // Folders, a missing path, and files of `every_kind`, given as rg is given them.
        let given = ["src", "src/deep", "docs/readme.md", "s", "src/", "src/lib.rs", "src/main.rs", "notes.md", "docs/a.txt"];
        p.path = Some(rng.pick(&given).to_string());
    }
    p.mode = *rng.pick(&[Mode::Content, Mode::Content, Mode::Files, Mode::Count]);
    if rng.chance(30) {
        p.before = rng.below(3);
        p.after = rng.below(3);
    }
    if rng.chance(15) {
        p.limit = Some(rng.below(6));
    }
    p
}

#[test]
fn the_index_answers_as_a_full_read_of_the_tree_at_every_line() {
    let mut compared = 0;
    let mut nonempty = 0;
    for seed in 1..=6u64 {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
        for _ in 0..4 {
            random_line(&store, &mut rng);
        }
        land(&store, every_kind(&mut rng));
        // Built here, then kept current one line at a time by the searches below.
        let index = SearchIndex::default();
        index.update(&store, store.latest().unwrap()).unwrap();
        for round in 0..12 {
            if round == 6 {
                land(&store, every_kind(&mut rng));
            } else if round % 2 == 0 {
                random_line(&store, &mut rng);
            }
            let latest = store.latest().unwrap();
            for _ in 0..40 {
                let p = params(&mut rng, true);
                let at = if rng.chance(50) { None } else { Some(rng.below(latest as usize + 1) as i64) };
                let want = brute_force(&store, &p, at);
                let got = index.search(&store, &p, at);
                match (want, got) {
                    (Ok(want), Ok(got)) => {
                        assert_eq!(got, want, "seed {seed} round {round} at {at:?} {p:?}");
                        compared += 1;
                        nonempty += usize::from(!want.files.is_empty());
                    }
                    (Err(_), Err(_)) => {}
                    (want, got) => panic!("seed {seed} {p:?} at {at:?}: brute {want:?}, index {got:?}"),
                }
            }
        }
        // A fresh build at the end agrees with the one kept current.
        let fresh = SearchIndex::default();
        for _ in 0..40 {
            let p = params(&mut rng, true);
            if let (Ok(a), Ok(b)) = (fresh.search(&store, &p, None), index.search(&store, &p, None)) {
                assert_eq!(a, b, "{p:?}");
            }
        }
    }
    assert!(compared > 1500, "only {compared} searches compiled");
    assert!(nonempty * 3 > compared, "only {nonempty} of {compared} found anything");
}

fn holds_all(text: &[u8], needle: &str) -> bool {
    let folded: Vec<u8> = text.iter().map(u8::to_ascii_lowercase).collect();
    let needle = needle.to_ascii_lowercase();
    needle.as_bytes().windows(3).all(|t| folded.windows(3).any(|w| w == t))
}

#[test]
fn candidates_are_exactly_the_text_files_holding_the_trigrams() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path()).unwrap();
    let mut files: Vec<(String, Option<Vec<u8>>)> = Vec::new();
    let bodies: &[&[u8]] = &[
        b"a needle here",
        b"NEEDLE shouted",
        b"need le split",
        b"eedle neddle",
        b"haystack only",
        b"elden needs",
        b"bin needle\0",
        b"eedle need",
        b"zebra and yak",
        b"yak",
    ];
    for (i, body) in bodies.iter().enumerate() {
        files.push((format!("f{i}.txt"), Some(body.to_vec())));
    }
    land(&store, files);
    let index = SearchIndex::default();
    // A file with a NUL is held up to it: rg still matches the lines before one.
    let text: Vec<(String, &[u8])> = bodies.iter().enumerate().map(|(i, b)| (format!("f{i}.txt"), *b)).collect();
    let expect = |f: &dyn Fn(&[u8]) -> bool| -> Vec<String> { text.iter().filter(|(_, b)| f(b)).map(|(p, _)| p.clone()).collect() };

    let needle = index.candidate_paths(&store, &Params::new("needle")).unwrap();
    assert_eq!(needle, expect(&|b| holds_all(b, "needle")));
    assert_eq!(needle, ["f0.txt", "f1.txt", "f6.txt", "f7.txt"]);

    let either = index.candidate_paths(&store, &Params::new("needle|zebra")).unwrap();
    assert_eq!(either, expect(&|b| holds_all(b, "needle") || holds_all(b, "zebra")));

    let mut folded = Params::new("NeEdLe");
    folded.case_insensitive = true;
    assert_eq!(index.candidate_paths(&store, &folded).unwrap(), needle);

    let class = index.candidate_paths(&store, &Params::new("[yz][ae][kb]")).unwrap();
    assert_eq!(class, expect(&|b| ["yak", "zeb"].iter().any(|n| holds_all(b, n))));

    let joined = index.candidate_paths(&store, &Params::new("hays\\w*ck")).unwrap();
    assert_eq!(joined, ["f4.txt"]);

    // Nothing to extract: every text file is a candidate.
    assert_eq!(index.candidate_paths(&store, &Params::new("\\w+")).unwrap().len(), text.len());
}

#[test]
fn an_update_reads_only_the_paths_a_line_changed() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path()).unwrap();
    let kept = b"kept needle\n".to_vec();
    land(&store, vec![("kept.txt".into(), Some(kept.clone())), ("other.txt".into(), Some(b"one\n".to_vec()))]);
    let index = SearchIndex::default();
    index.update(&store, 1).unwrap();
    // The unchanged file's stored contents are gone: rereading them would fail the update.
    let sha = store.tree(None).unwrap().into_iter().find(|e| e.path == "kept.txt").unwrap().sha256;
    std::fs::remove_file(store.blob_file(&sha).unwrap()).unwrap();
    land(&store, vec![("other.txt".into(), Some(b"two needle\n".to_vec()))]);
    let got = index.search(&store, &Params::new("needle"), None).unwrap();
    let paths: Vec<&str> = got.files.iter().map(|f| f.path.as_str()).collect();
    assert_eq!(got.at, 2);
    assert_eq!(paths, ["kept.txt", "other.txt"]);
}

fn line(line: u64, text: &str, context: bool) -> MatchLine {
    MatchLine { line, text: text.into(), context }
}

#[test]
fn search_over_http() {
    let dir = tempfile::tempdir().unwrap();
    let server = Server::start(Path::new(BIN), dir.path()).unwrap();
    let c = Client::new(&server.addr);
    let put = |path: &str, bytes: &[u8]| FileChange::put(path, c.put_file(bytes).unwrap(), false);
    let land = |built_on: i64, files: Vec<FileChange>| {
        let req = LandRequest { built_on, author: "a".into(), why: "w".into(), files, request_id: None, require_latest: false };
        c.land(&req).unwrap().unwrap().number
    };
    land(0, vec![
        put("src/a.rs", b"fn one() {}\nlet needle = 1;\nfn two() {}\n"),
        put("src/b.py", b"needle = 2\n"),
        put("docs/n.md", b"Needle\nneedles\n"),
        put(".gitignore", b"src/\nneedle\n"),
        put("bin.dat", b"needle\0"),
    ]);
    land(1, vec![put("src/a.rs", b"gone\n"), FileChange::remove("src/b.py")]);

    let mut p = Params::new("needle");
    let at1 = c.search(&p, Some(1)).unwrap().unwrap();
    let paths: Vec<&str> = at1.files.iter().map(|f| f.path.as_str()).collect();
    assert_eq!(paths, [".gitignore", "docs/n.md", "src/a.rs", "src/b.py"], "a tracked file is searched whatever .gitignore says");
    assert_eq!(at1.at, 1);
    let latest = c.search(&p, None).unwrap().unwrap();
    assert_eq!(latest.at, 2);
    assert_eq!(latest.files.iter().map(|f| f.path.as_str()).collect::<Vec<_>>(), [".gitignore", "docs/n.md"]);

    p.globs = vec!["src/**".into(), "!*.py".into()];
    let globbed = c.search(&p, Some(1)).unwrap().unwrap();
    assert_eq!(globbed.files, [FileResult { path: "src/a.rs".into(), matches: Some(vec![line(2, "let needle = 1;", false)]), count: None, binary: None }]);

    let mut ctx = Params::new("needle");
    ctx.path = Some("src".into());
    ctx.types = vec!["rust".into()];
    ctx.before = 1;
    ctx.after = 1;
    let around = c.search(&ctx, Some(1)).unwrap().unwrap();
    assert_eq!(around.files[0].matches.as_ref().unwrap(), &[line(1, "fn one() {}", true), line(2, "let needle = 1;", false), line(3, "fn two() {}", true)]);

    let mut count = Params::new("needle");
    count.case_insensitive = true;
    count.word = true;
    count.mode = Mode::Count;
    let counted = c.search(&count, Some(1)).unwrap().unwrap();
    let counts: Vec<(&str, Option<u64>)> = counted.files.iter().map(|f| (f.path.as_str(), f.count)).collect();
    assert_eq!(counts, [(".gitignore", Some(1)), ("docs/n.md", Some(1)), ("src/a.rs", Some(1)), ("src/b.py", Some(1))]);

    let mut few = Params::new("needle");
    few.mode = Mode::Files;
    few.limit = Some(2);
    let cut = c.search(&few, Some(1)).unwrap().unwrap();
    assert!(cut.truncated);
    assert_eq!(cut.files.len(), 2);

    let mut multi = Params::new("one.*\\n.*needle");
    assert!(matches!(c.search(&multi, Some(1)).unwrap(), Err(Refusal::Invalid { .. })), "\\n needs multiline, as in rg");
    multi.multiline = true;
    let joined = c.search(&multi, Some(1)).unwrap().unwrap();
    assert_eq!(joined.files[0].matches.as_ref().unwrap(), &[line(1, "fn one() {}", false), line(2, "let needle = 1;", false)]);

    assert!(matches!(c.search(&Params::new("("), None).unwrap(), Err(Refusal::Invalid { .. })));
    let mut typo = Params::new("x");
    typo.types = vec!["nosuchtype".into()];
    assert!(matches!(c.search(&typo, None).unwrap(), Err(Refusal::Invalid { .. })));
    assert!(matches!(c.search(&Params::new("x"), Some(9)).unwrap(), Err(Refusal::NotFound { .. })));
}

fn base64(text: &str) -> Vec<u8> {
    let value = |c: u8| "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/".bytes().position(|a| a == c).unwrap() as u32;
    let digits: Vec<u32> = text.bytes().filter(|&c| c != b'=').map(value).collect();
    let mut out = Vec::new();
    for chunk in digits.chunks(4) {
        let n = chunk.iter().enumerate().fold(0, |n, (i, d)| n | d << (18 - 6 * i));
        out.extend_from_slice(&n.to_be_bytes()[1..chunk.len()]);
    }
    out
}

static RG_CHECKED: std::sync::OnceLock<Result<(), String>> = std::sync::OnceLock::new();

/// `rg` from PATH, once it has said it is 15.2.0: this file's oracle and its quoted texts are that
/// version's, and another would grade the search against itself.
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

/// What `rg` reports for `p` over `root`, in this crate's terms: content lines as its --json
/// lists them, and the NUL note and where the text output stops from its text output.
fn ripgrep(root: &Path, p: &Params) -> Option<Vec<FileResult>> {
    let rg = |output: &[&str]| {
        let mut cmd = rg();
        cmd.current_dir(root).args(["--no-config", "--hidden", "--no-ignore", "--color", "never", "--with-filename"]);
        for (on, flag) in [(p.case_insensitive, "-i"), (p.fixed_strings, "-F"), (p.word, "-w"), (p.multiline, "-U")] {
            if on {
                cmd.arg(flag);
            }
        }
        p.globs.iter().for_each(|g| {
            cmd.args(["-g", g]);
        });
        p.types.iter().for_each(|t| {
            cmd.args(["-t", t]);
        });
        cmd.args(output).args(["-e", &p.pattern]).args(&p.path);
        cmd.output().expect("this oracle needs ripgrep on PATH: cargo install ripgrep")
    };
    let context = ["-B".to_string(), p.before.to_string(), "-A".to_string(), p.after.to_string()];
    let context: Vec<&str> = context.iter().map(String::as_str).collect();
    let out = match p.mode {
        Mode::Files => rg(&["-l"]),
        Mode::Count => rg(&["-c"]),
        Mode::Content => rg(&[&["-n", "--no-heading", "--null"][..], &context].concat()),
    };
    match out.status.code() {
        Some(0) | Some(1) => {}
        // Its exit when the filters leave nothing to search.
        Some(2) if String::from_utf8_lossy(&out.stderr).contains("No files were searched") => return Some(Vec::new()),
        _ => return None,
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let norm = |s: &str| s.replace('\\', "/");
    let file = |path: &str, matches, count| FileResult { path: norm(path), matches, count, binary: None };
    let mut files: BTreeMap<String, FileResult> = BTreeMap::new();
    let push = |lines: &mut Vec<MatchLine>, number: u64, text: &str, context: bool| match lines.last_mut() {
        Some(last) if last.line >= number => last.context &= context,
        _ => lines.push(line(number, text, context)),
    };
    match p.mode {
        Mode::Files => stdout.lines().for_each(|l| {
            files.insert(norm(l), file(l, None, None));
        }),
        Mode::Count => stdout.lines().for_each(|l| {
            let (path, n) = l.rsplit_once(':').unwrap();
            files.insert(norm(path), file(path, None, Some(n.parse().unwrap())));
        }),
        Mode::Content => {
            // The text output: `path\0N:text` for a match, `path\0N-text` for context, `--` before
            // a gap, and `path: <note>` for a NUL; a line's `\r` stays in its text. A `--` right
            // before a file's note, or last of all, is that file's (`Binary::parted`).
            let mut printed: BTreeMap<String, (Vec<MatchLine>, Option<Binary>, bool)> = BTreeMap::new();
            let (mut last, mut dash) = (None::<String>, false);
            for l in stdout.split_terminator('\n') {
                if l == "--" {
                    dash = true;
                    continue;
                }
                if let Some((path, rest)) = l.split_once('\0') {
                    let digits = rest.find(|ch: char| !ch.is_ascii_digit()).unwrap();
                    let (number, context, text) = (rest[..digits].parse().unwrap(), rest[digits..].starts_with('-'), &rest[digits + 1..]);
                    push(&mut printed.entry(norm(path)).or_default().0, number, text, context);
                    (last, dash) = (Some(norm(path)), false);
                    continue;
                }
                let (path, note) = l.split_once(": ").unwrap_or_else(|| panic!("unparsed rg output {l:?}"));
                let offset = note.rsplit_once(' ').unwrap().1.trim_end_matches(')').parse().unwrap();
                let binary = Binary { offset, stopped: note.starts_with("WARNING"), ..Binary::default() };
                assert_eq!(binary.note(), note, "rg's note as this crate writes it");
                let entry = printed.entry(norm(path)).or_default();
                (entry.1, entry.2) = (Some(binary), dash);
                (last, dash) = (Some(norm(path)), false);
            }
            if let (true, Some(path)) = (dash, last) {
                printed.get_mut(&path).unwrap().2 = true;
            }
            let matched = out.status.code() == Some(0);
            let out = rg(&[&["--json"][..], &context].concat());
            assert!(matches!(out.status.code(), Some(0) | Some(1)), "rg --json failed where its text output did not");
            let text = |v: &serde_json::Value| match v["text"].as_str() {
                Some(t) => t.to_string(),
                None => String::from_utf8_lossy(&base64(v["bytes"].as_str().unwrap())).into_owned(),
            };
            let mut json: BTreeMap<String, (Vec<MatchLine>, Option<u64>)> = BTreeMap::new();
            for l in String::from_utf8_lossy(&out.stdout).lines() {
                let m: serde_json::Value = serde_json::from_str(l).unwrap();
                let (kind, data) = (m["type"].as_str().unwrap(), &m["data"]);
                if kind == "summary" {
                    continue;
                }
                let entry = json.entry(norm(&text(&data["path"]))).or_default();
                match kind {
                    "match" | "context" => {
                        let first = data["line_number"].as_u64().unwrap();
                        for (k, t) in text(&data["lines"]).split_inclusive('\n').enumerate() {
                            push(&mut entry.0, first + k as u64, t.strip_suffix('\n').unwrap_or(t), kind == "context");
                        }
                    }
                    "end" => entry.1 = data["binary_offset"].as_u64(),
                    _ => {}
                }
            }
            assert!(printed.keys().all(|k| json.contains_key(k)), "a file in rg's text output and not its --json");
            for (path, (lines, offset)) in json {
                let (shown, note, parted) = printed.remove(&path).unwrap_or_default();
                assert_eq!(&shown[..], &lines[..shown.len()], "{path}: rg's text output prints the start of its --json lines");
                let binary = offset.map(|offset| {
                    let silent = note.is_none();
                    let cut = shown.len() < lines.len() || silent || parted;
                    Binary { offset, printed: cut.then_some(shown.len()), silent, parted, ..note.unwrap_or_default() }
                });
                assert_eq!(note.map(|b| b.offset), binary.filter(|b| !b.silent).map(|b| b.offset), "{path}: the NUL in rg --json and its text output");
                assert!(binary.is_some() || shown.len() == lines.len() && !parted, "{path}: rg's text output stopped with no NUL");
                files.insert(path.clone(), FileResult { path, matches: Some(lines), count: None, binary });
            }
            // rg exits 1 when its text output counted no match.
            assert_eq!(matched, files.values().any(|f| !f.binary.is_some_and(|b| b.silent)), "rg's exit code");
        }
    }
    Some(files.into_values().collect())
}

#[test]
fn matches_ripgrep_on_the_same_files() {
    let mut compared = 0;
    for seed in 1..=4u64 {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("log").as_path()).unwrap();
        let mut rng = Rng(seed.wrapping_mul(0xD1B5_4A32_D192_ED03));
        for _ in 0..6 {
            random_line(&store, &mut rng);
        }
        land(&store, every_kind(&mut rng));
        let disk = dir.path().join("tree");
        for e in store.tree(None).unwrap() {
            let path = disk.join(&e.path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, store.read_blob(&e.sha256).unwrap()).unwrap();
        }
        for _ in 0..60 {
            let mut p = params(&mut rng, true);
            p.limit = None;
            // rg refuses a path that does not exist.
            if p.path.as_deref().is_some_and(|g| !disk.join(g).exists()) {
                continue;
            }
            let Ok(ours) = brute_force(&store, &p, None) else {
                assert!(ripgrep(&disk, &p).is_none(), "we refused what rg accepted: {p:?}");
                continue;
            };
            let Some(theirs) = ripgrep(&disk, &p) else { panic!("rg refused what we accepted: {p:?}") };
            assert_eq!(ours.files, theirs, "seed {seed} {p:?}");
            compared += 1;
        }
    }
    assert!(compared > 150, "only {compared} compared");
}

fn store_with(files: &[(&str, &[u8])]) -> (tempfile::TempDir, Store) {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path()).unwrap();
    land(&store, files.iter().map(|(p, b)| (p.to_string(), Some(b.to_vec()))).collect());
    (dir, store)
}

fn found(r: &nucleus_server::search::SearchResult) -> Vec<(String, Vec<(u64, String)>)> {
    r.files.iter().map(|f| (f.path.clone(), f.matches.iter().flatten().map(|m| (m.line, m.text.clone())).collect())).collect()
}

/// grep-searcher transcodes a file with a UTF-16 BOM before matching; the index must hold
/// the same text, or its trigrams rule out a file the matcher would find.
#[test]
fn a_utf16_file_with_a_bom_is_found_through_the_index() {
    let (_d, store) = store_with(&[("cjk.txt", &[0xFF, 0xFE, 0x2D, 0x4E, 0x87, 0x65])]);
    let p = Params::new("中文");
    let index = SearchIndex::default();
    let got = index.search(&store, &p, None).unwrap();
    assert_eq!(found(&got), [("cjk.txt".to_string(), vec![(1, "中文".to_string())])]);
    assert_eq!(got, brute_force(&store, &p, None).unwrap());
}

/// As rg stops at binary data in a file it finds: NULs inside UTF-16 are not binary, and a
/// NUL far into a file ends the search there, keeping what earlier buffers found.
#[test]
fn nul_bytes_are_handled_as_rg_does() {
    let mut utf16 = vec![0xFF, 0xFE];
    "a needle\nhay\n".encode_utf16().for_each(|u| utf16.extend_from_slice(&u.to_le_bytes()));
    let mut big = b"needle\n".to_vec();
    while big.len() < 300_000 {
        big.extend_from_slice(b"hay hay hay hay hay hay hay hay hay hay hay hay\n");
    }
    // rg reads the NUL's buffer and drops all of it, the match before the NUL with it.
    big.extend_from_slice(b"needle late\n\0needle after\n");
    let (_d, store) = store_with(&[("u16.txt", &utf16), ("big.txt", &big), ("early.bin", b"needle\n\0needle\n")]);
    let p = Params::new("needle");
    let index = SearchIndex::default();
    let got = index.search(&store, &p, None).unwrap();
    assert_eq!(found(&got), [("big.txt".to_string(), vec![(1, "needle".to_string())]), ("u16.txt".to_string(), vec![(1, "a needle".to_string())])]);
    assert_eq!(got, brute_force(&store, &p, None).unwrap());
    // rg -l stops at big.txt's first match before meeting its NUL; rg -c drops it for the NUL.
    for (mode, files) in [(Mode::Files, &["big.txt", "u16.txt"][..]), (Mode::Count, &["u16.txt"][..])] {
        let p = Params { mode, ..Params::new("needle") };
        let got = index.search(&store, &p, None).unwrap();
        assert_eq!(got.files.iter().map(|f| f.path.as_str()).collect::<Vec<_>>(), files, "{mode:?}");
        assert_eq!(got, brute_force(&store, &p, None).unwrap());
    }
    // A NUL inside the first buffer ends every search there, so nothing after it is kept.
    assert_eq!(index.stats().text_bytes, utf16.len() + big.len() + b"needle\n\0".len());
}

/// rg searches a file it is given whole, converting NULs instead of stopping at one: -c and
/// -l count past the NUL, and its text output stops at the first match after it.
#[test]
fn a_file_given_is_searched_past_its_nul() {
    let mut late = b"needle\nhay\n".to_vec();
    while late.len() < 300_000 {
        late.extend_from_slice(b"hay hay hay hay hay hay hay hay hay hay hay hay\n");
    }
    late.extend_from_slice(b"needle late\n\0needle after\n");
    let (_d, store) = store_with(&[
        ("a.txt", &late),
        ("c.bin", b"needle\n\0needle\n"),
        ("d.bin", b"\0needle\n"),
        ("one.bin", b"needle\0binary\nneedle again\n"),
    ]);
    let index = SearchIndex::default();
    let given = |path: &str, mode: Mode| {
        let p = Params { mode, path: Some(path.into()), ..Params::new("needle") };
        let got = index.search(&store, &p, None).unwrap();
        assert_eq!(got, brute_force(&store, &p, None).unwrap(), "{path} {mode:?}");
        got.files
    };
    let counts = |files: Vec<FileResult>| files.into_iter().map(|f| (f.path, f.count.unwrap())).collect::<Vec<_>>();
    assert_eq!(counts(given("c.bin", Mode::Count)), [("c.bin".to_string(), 2)]);
    assert_eq!(counts(given("a.txt", Mode::Count)), [("a.txt".to_string(), 3)]);
    // The index holds d.bin up to its NUL alone, so no trigram of it finds the match.
    assert_eq!(counts(given("d.bin", Mode::Count)), [("d.bin".to_string(), 1)]);
    assert_eq!(given("c.bin", Mode::Files).len(), 1);
    let late_line = late.split(|&b| b == b'\n').position(|l| l == b"needle late").unwrap() as u64 + 1;
    let lines = |files: &[FileResult]| {
        files.iter().map(|f| (f.path.clone(), f.matches.iter().flatten().map(|m| m.line).collect(), f.binary)).collect::<Vec<(String, Vec<u64>, _)>>()
    };
    let nul = late.iter().position(|&b| b == 0).unwrap() as u64;
    // Every line rg --json lists; its text output prints the first `printed` of them.
    let note = |offset, printed: Option<usize>| Some(Binary { offset, stopped: printed.is_none(), printed, ..Binary::default() });
    assert_eq!(lines(&given("a.txt", Mode::Content)), [("a.txt".to_string(), vec![1, late_line, late_line + 1], note(nul, Some(2)))]);
    assert_eq!(lines(&given("c.bin", Mode::Content)), [("c.bin".to_string(), vec![1, 2], note(7, Some(0)))]);
    assert_eq!(lines(&given("d.bin", Mode::Content)), [("d.bin".to_string(), vec![1], note(0, Some(0)))]);
    let one = given("one.bin", Mode::Content);
    let texts: Vec<&str> = one[0].matches.iter().flatten().map(|m| m.text.as_str()).collect();
    assert_eq!((texts, one[0].binary), (vec!["needle\0binary", "needle again"], note(6, Some(0))));
    // Found rather than given: a.txt stops at its NUL's buffer, c.bin at its first.
    let found = |files: Vec<FileResult>| lines(&files);
    let p = Params::new("needle");
    assert_eq!(found(index.search(&store, &p, None).unwrap().files), [("a.txt".to_string(), vec![1], note(nul, None))]);
    // rg's own text for these, from rg 15.2.0.
    assert_eq!(note(7, Some(0)).unwrap().note(), r#"binary file matches (found "\0" byte around offset 7)"#);
    assert_eq!(note(300023, None).unwrap().note(), r#"WARNING: stopped searching binary file after match (found "\0" byte around offset 300023)"#);
}

/// Files with a NUL in a context line, before the first match, past the first buffer, and in a
/// multi-line match, each given alone as rg's path (the verifier's probe of 8db6e48).
fn nul_shapes() -> Vec<(String, Vec<u8>)> {
    let mut late = b"needle a\n".to_vec();
    let mut big = b"needle a\n".to_vec();
    for _ in 0..1500 {
        late.extend_from_slice(b"hay hay hay hay hay hay hay hay hay hay hay hay\n");
        big.extend_from_slice(b"hay hay hay hay hay hay hay hay hay hay hay hay\n");
    }
    late.extend_from_slice(b"needle\0late\nneedle after\nhay\nneedle last\n");
    big.extend_from_slice(b"needle b\nhay\0ctx\nneedle c\nneedle d\n");
    [
        ("one.bin", b"needle\0binary\nneedle again\n".to_vec()),
        ("two.bin", b"x needle\nhay\nneedle\0mid\nhay\nneedle tail\nneedle end\n".to_vec()),
        ("late2.bin", late),
        ("after.bin", b"hay\n\0\nneedle only after\n".to_vec()),
        ("ctxnul.bin", b"a\nneedle one\nhay\0x\nb\nneedle two\n".to_vec()),
        ("mlnul.bin", b"needle\0\nhay needle\nz\nneedle hay\n".to_vec()),
        ("bigctx.bin", big),
        ("startnul.bin", b"\0needle\nneedle\n".to_vec()),
    ]
    .into_iter()
    .map(|(p, b)| (p.to_string(), b))
    .collect()
}

#[test]
fn files_given_with_a_nul_match_ripgrep_in_every_shape() {
    let files = nul_shapes();
    let refs: Vec<(&str, &[u8])> = files.iter().map(|(p, b)| (p.as_str(), b.as_slice())).collect();
    let (_d, store) = store_with(&refs);
    let tree = tempfile::tempdir().unwrap();
    let disk = tree.path();
    for (p, b) in &files {
        std::fs::write(disk.join(p), b).unwrap();
    }
    let mut compared = 0;
    for (path, _) in &files {
        for pattern in ["needle", "hay", "needle|hay", "x|b|ctx", "needle\nhay"] {
            for (multiline, before, after) in [(false, 0, 0), (false, 1, 1), (false, 0, 1), (false, 2, 0), (true, 0, 0), (true, 1, 1)] {
                if pattern.contains('\n') && !multiline {
                    continue;
                }
                let p = Params { multiline, before, after, path: Some(path.clone()), ..Params::new(pattern) };
                let ours = brute_force(&store, &p, None).unwrap();
                assert_eq!(Some(ours.files), ripgrep(disk, &p), "{p:?}");
                compared += 1;
            }
        }
    }
    assert_eq!(compared, 208);
}

/// With binary detection on, rg refuses a pattern that must match a NUL; one that may match
/// something else is searched.
#[test]
fn a_pattern_that_must_match_a_nul_is_refused_as_rg_refuses_it() {
    // rg 15.2.0's own text.
    let refusal = "pattern contains \"\\0\" but it is impossible to match\n\nConsider enabling text mode with the --text flag (or -a for short). Otherwise,\nbinary detection is enabled and matching a NUL byte is impossible.";
    for (pattern, multiline) in [(r"\x00", false), (r"a\x00b", false), (r"x|\x00?", false), (r"[\x00]", false), (r"\u0000", true)] {
        let p = Params { multiline, ..Params::new(pattern) };
        assert_eq!(Compiled::new(&p).err().as_deref(), Some(refusal), "{pattern:?}");
    }
    // rg -f with a pattern file holding a raw NUL matches it.
    let (_d, store) = store_with(&[("one.bin", b"needle\0binary\nneedle again\n")]);
    for pattern in [r"[\x00-\x01]", "needle\0"] {
        let p = Params { path: Some("one.bin".into()), ..Params::new(pattern) };
        let got = SearchIndex::default().search(&store, &p, None).unwrap();
        assert_eq!(found(&got), [("one.bin".to_string(), vec![(1, "needle\0binary".to_string())])], "{pattern:?}");
    }
}

/// rg filters what it finds under a path it is given, never the path itself.
#[test]
fn a_path_given_is_not_filtered_by_globs_or_types() {
    let cases: &[(&str, &[&str], &[&str], &str)] = &[
        ("src/deep", &["!src/"], &[], "src/deep/x.rs"),
        ("docs/readme.md", &["!*.md"], &[], "docs/readme.md"),
        ("docs/readme.md", &[], &["rust"], "docs/readme.md"),
        ("src", &["!src"], &[], "src/a.rs"),
    ];
    let (_d, store) = store_with(&[("src/deep/x.rs", b"needle\n"), ("docs/readme.md", b"needle\n"), ("src/a.rs", b"needle\n")]);
    let index = SearchIndex::default();
    for (path, globs, types, file) in cases {
        let mut p = Params::new("needle");
        p.path = Some(path.to_string());
        p.globs = globs.iter().map(|s| s.to_string()).collect();
        p.types = types.iter().map(|s| s.to_string()).collect();
        let got = index.search(&store, &p, None).unwrap();
        assert!(got.files.iter().any(|f| f.path == *file), "{p:?} left out {file}");
    }
    let mut p = Params::new("needle");
    p.path = Some("src".into());
    p.globs = vec!["!deep/".into(), "!src/deep/".into()];
    let got = index.search(&store, &p, None).unwrap();
    assert_eq!(got.files.iter().map(|f| f.path.as_str()).collect::<Vec<_>>(), ["src/a.rs"], "a folder below the path is still pruned");
}
