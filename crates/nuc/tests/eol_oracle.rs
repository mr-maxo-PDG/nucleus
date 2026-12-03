//! Commit-side line endings against what `git add` stores, which is the definition they follow.

use nuc::view::eol;
use nucleus_server::union::GitAttributes;
use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// The local git checkout these oracles read, named by NUC_ORACLE_REPO.
fn oracle_repo() -> PathBuf {
    PathBuf::from(std::env::var("NUC_ORACLE_REPO").expect("set NUC_ORACLE_REPO to a local git checkout"))
}

/// Git as a view must match it: no machine-wide conversion, Windows' case folding.
fn git(dir: &Path, args: &[&str], input: Option<Vec<u8>>) -> Vec<u8> {
    let mut child = Command::new("git")
        .args(["-c", "core.autocrlf=false", "-c", "core.ignorecase=true", "-c", "core.safecrlf=false", "-c", "core.attributesFile="])
        .args(args)
        .current_dir(dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let feeder = std::thread::spawn(move || {
        if let Some(input) = input {
            stdin.write_all(&input).unwrap();
        }
    });
    let out = child.wait_with_output().unwrap();
    feeder.join().unwrap();
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    out.stdout
}

/// The checkout's own attributes, then lines for every other way git decides.
fn attribute_files() -> Vec<(&'static str, Vec<u8>)> {
    let mut root = std::fs::read(oracle_repo().join(".gitattributes")).unwrap();
    root.extend_from_slice(
        b"\n*.bin -text\n*.dat binary\n*.inp crlf=input\n*.legacy -crlf\n*.win eol=crlf\n\
          *.lfonly eol=lf\n*.unset !text\n*.odd text=odd\n*.both text=auto eol=crlf\n\
          Deep/**/*.cfg text\n*.eolonly !text eol=crlf\n",
    );
    vec![(".gitattributes", root), ("sub/.gitattributes", b"*.txt -text\nx**/y text\n".to_vec())]
}

/// `n` printable bytes, then `tail`: git calls a file binary below 128 printable per control byte.
fn ratio(n: usize, tail: &[u8]) -> Vec<u8> {
    let mut bytes = vec![b'a'; n];
    bytes.extend_from_slice(tail);
    bytes
}

fn contents() -> Vec<(&'static str, Vec<u8>)> {
    let mut control = b"ab\r\n".to_vec();
    control.extend([1u8, 2, 3]);
    vec![
        ("text by ratio", ratio(256, b"\x01\x01\r\n")),
        ("binary by ratio", ratio(254, b"\x01\x01\r\n")),
        ("del text by ratio", ratio(256, b"\x7f\x7f\r\n")),
        ("del binary by ratio", ratio(200, b"\x7f\x7f\r\n")),
        ("lf", b"a\nb\n".to_vec()),
        ("crlf", b"a\r\nb\r\n".to_vec()),
        ("mixed", b"a\r\nb\nc\r\n".to_vec()),
        ("lone cr", b"a\r\nb\rc\n".to_vec()),
        ("trailing cr", b"a\r\nb\r".to_vec()),
        ("nul", b"a\r\n\0b\r\n".to_vec()),
        ("ctrl-z", b"a\r\nb\r\n\x1a".to_vec()),
        ("control", control),
        ("only crlf", b"\r\n".to_vec()),
        ("empty", Vec::new()),
    ]
}

fn bases() -> Vec<(&'static str, Option<Vec<u8>>)> {
    vec![
        ("none", None),
        ("lf", Some(b"a\nx\n".to_vec())),
        ("crlf", Some(b"a\r\nx\r\n".to_vec())),
        ("binary crlf", Some(b"a\r\n\0".to_vec())),
        ("lone cr", Some(b"a\r\nx\r".to_vec())),
        ("binary by ratio crlf", Some(ratio(200, b"\x7f\x7f\r\n"))),
    ]
}

/// `{}` is replaced by a number that makes each path its own.
const PATHS: &[&str] = &[
    "t/c{}.txt",
    // Folder names keep one spelling: on a case-blind disk git takes the index's for each.
    "Assets/StreamingAssets/locales/c{}.csv",
    "Assets/StreamingAssets/locales/c{}.CSV",
    "p/c{}.meta",
    "p/C{}.Meta",
    "p/c{}.bin",
    "p/c{}.dat",
    "p/c{}.inp",
    "p/c{}.legacy",
    "p/c{}.win",
    "p/c{}.lfonly",
    "p/c{}.unset",
    "p/c{}.odd",
    "p/c{}.both",
    "p/c{}.eolonly",
    "deep/a/c{}.cfg",
    "other/c{}.cfg",
    "sub/c{}.txt",
    "sub/x{}/deep/y",
];

#[test]
#[ignore = "reads the checkout named by NUC_ORACLE_REPO"]
fn landed_bytes_equal_what_git_add_stores() {
    let mut samples = Vec::new();
    for pattern in PATHS {
        for (content_name, content) in contents() {
            for (base_name, base) in bases() {
                let path = pattern.replace("{}", &samples.len().to_string());
                samples.push((path, format!("{content_name} on {base_name}"), content.clone(), base));
            }
        }
    }
    let (wrong, converted) = against_git_add(&attribute_files(), &samples);
    assert!(wrong.is_empty(), "{} of {} differ:\n{}", wrong.len(), samples.len(), wrong.join("\n"));
    // Each kind of outcome happened, so agreeing is not agreeing on nothing.
    assert!(converted > 100 && converted < samples.len() / 2, "{converted} of {} converted", samples.len());
}

struct Rng(u64);

impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % n as u64) as usize
    }
}

/// Generated contents and bases near the text/binary line, under every way of asking.
#[test]
fn generated_contents_land_as_git_add_stores_them() {
    let attributes = vec![(
        ".gitattributes",
        b"*.auto text=auto\n*.text text\n*.bin -text\n*.inp crlf=input\n*.win eol=crlf\n*.both text=auto eol=crlf\n*.none !text\n".to_vec(),
    )];
    let kinds = ["auto", "text", "bin", "inp", "win", "both", "none", "plain"];
    let pieces: [&[u8]; 10] = [b"a", b"line", b"\r\n", b"\n", b"\r", b"\x01", b"\x7f", b"\x1a", b"\x00", b"\t\x08\x0c\x1b"];
    let mut rng = Rng(0x2545_f491_4f6c_dd1d);
    let make = |rng: &mut Rng| -> Vec<u8> {
        let mut bytes = Vec::new();
        for _ in 0..rng.below(12) {
            // Mostly text, so the 128-to-1 ratio is crossed both ways.
            let piece = if rng.below(10) < 7 { pieces[rng.below(4)] } else { pieces[rng.below(pieces.len())] };
            bytes.extend_from_slice(piece);
            if rng.below(4) == 0 {
                bytes.extend(std::iter::repeat_n(b'x', 60 * rng.below(5)));
            }
        }
        bytes
    };
    let mut samples = Vec::new();
    for i in 0..400 {
        let kind = kinds[rng.below(kinds.len())];
        let content = make(&mut rng);
        let base = if rng.below(3) == 0 { None } else { Some(make(&mut rng)) };
        samples.push((format!("g/c{i}.{kind}"), format!("{content:?} on {base:?}"), content, base));
    }
    let (wrong, converted) = against_git_add(&attributes, &samples);
    assert!(wrong.is_empty(), "{} of {} differ:\n{}", wrong.len(), samples.len(), wrong.join("\n"));
    assert!(converted > 40 && converted < samples.len() / 2, "{converted} of {} converted", samples.len());
}

/// Paths git and nuc store differently, and how many nuc changed.
fn against_git_add(attributes: &[(&str, Vec<u8>)], samples: &[(String, String, Vec<u8>, Option<Vec<u8>>)]) -> (Vec<String>, usize) {
    let repo = tempfile::tempdir().unwrap();
    let dir = repo.path();
    git(dir, &["init", "-q", "."], None);
    for (path, bytes) in attributes {
        std::fs::create_dir_all(dir.join(path).parent().unwrap()).unwrap();
        std::fs::write(dir.join(path), bytes).unwrap();
    }

    // Bases go straight into the index, unconverted and with no stat data, so `git add` rehashes.
    let blobs = tempfile::tempdir().unwrap();
    let with_base: Vec<_> = samples.iter().filter(|s| s.3.is_some()).collect();
    let mut list = Vec::new();
    for (i, (_, _, _, base)) in with_base.iter().enumerate() {
        let at = blobs.path().join(i.to_string());
        std::fs::write(&at, base.as_ref().unwrap()).unwrap();
        list.extend_from_slice(format!("{}\n", at.display()).as_bytes());
    }
    let shas = String::from_utf8(git(dir, &["hash-object", "-w", "--no-filters", "--stdin-paths"], Some(list))).unwrap();
    let info: String = shas.lines().zip(&with_base).map(|(sha, s)| format!("100644 {sha}\t{}\n", s.0)).collect();
    git(dir, &["update-index", "--add", "--index-info"], Some(info.into_bytes()));

    for (path, _, content, _) in samples {
        std::fs::create_dir_all(dir.join(path).parent().unwrap()).unwrap();
        std::fs::write(dir.join(path), content).unwrap();
    }
    git(dir, &["add", "--", "."], None);
    let stored = stored_blobs(dir, samples.iter().map(|s| s.0.as_str()));

    let mut load = |p: &str| Ok::<_, std::io::Error>(std::fs::read(dir.join(p)).ok());
    let mut rules = GitAttributes::ignoring_case();
    let mut wrong = Vec::new();
    let mut converted = 0;
    for (path, what, content, base) in samples {
        let action = eol::checkin(&rules.values(path, &mut load).unwrap());
        let ours = eol::to_git(action, content.clone(), || Ok::<_, ()>(base.clone())).unwrap();
        converted += usize::from(ours != *content);
        if ours != stored[path] {
            wrong.push(format!("{path} ({what}, {action:?}): git {:?} nuc {:?}", stored[path], ours));
        }
    }
    (wrong, converted)
}

/// `git cat-file -p :path` for each path, in one process.
fn stored_blobs<'a>(dir: &Path, paths: impl Iterator<Item = &'a str>) -> HashMap<String, Vec<u8>> {
    let paths: Vec<&str> = paths.collect();
    let input: String = paths.iter().map(|p| format!(":{p}\n")).collect();
    let out = git(dir, &["cat-file", "--batch"], Some(input.into_bytes()));
    let mut at = 0;
    let mut stored = HashMap::new();
    for path in paths {
        let end = at + out[at..].iter().position(|&b| b == b'\n').unwrap();
        let header = std::str::from_utf8(&out[at..end]).unwrap();
        let size: usize = header.rsplit(' ').next().unwrap().parse().unwrap_or_else(|_| panic!("{path}: {header}"));
        stored.insert(path.to_string(), out[end + 1..end + 1 + size].to_vec());
        at = end + 1 + size + 1;
    }
    stored
}
