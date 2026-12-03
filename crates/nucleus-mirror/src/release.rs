//! A release: the files of one folder of the log at one line, made one commit on a public
//! branch. Unlike the backup mirror it never replays the log, so no line's message, author or
//! number reaches the branch. What goes out is decided by `public-mirror.toml` in the folder:
//! only allow-listed files, each with its INTERNAL/END blocks dropped, and the release refuses
//! while any of them holds a credential or a configured personal detail.

use crate::stop;
use anyhow::{anyhow, bail, ensure, Context, Result};
use nucleus_server::client::Client;
use nucleus_server::replay::Git;
use nucleus_server::store::ident;
use serde::Deserialize;
use std::io::{BufWriter, Read, Write};
use std::path::PathBuf;
use std::process::Stdio;

/// Read from the folder at the released line; never exported, whatever the allow-list says.
pub const CONFIG: &str = "public-mirror.toml";
/// The newest release commit built, pushed or not.
pub const BUILT: &str = "refs/nucleus-release/head";
const FETCHED: &str = "refs/nucleus-release/remote";

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// Each release is titled `<stem> v<version>`.
    pub stem: String,
    /// `Name <email>`, the author and committer of every release.
    pub author: String,
    /// Paths relative to the folder; one ending in `/` allows everything under it.
    pub allow: Vec<String>,
    #[serde(default)]
    pub personal: Vec<Personal>,
}

/// A string that must not go out. Always matched ignoring ASCII case.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Personal {
    pub text: String,
    /// Match only where no letter, digit or `_` touches either end.
    #[serde(default)]
    pub word: bool,
    /// Addresses that may contain `text` and still go out, such as one public email.
    #[serde(default)]
    pub except: Vec<String>,
}

impl Config {
    pub fn parse(text: &str) -> Result<Self> {
        let config: Config = toml::from_str(text)?;
        ensure!(!config.stem.trim().is_empty(), "stem is empty");
        let who = ident(&config.author);
        ensure!(
            who.as_deref() == Some(config.author.trim()) && !config.author.contains("<>"),
            "author {:?} is not `Name <email>`",
            config.author
        );
        ensure!(!config.allow.is_empty(), "allow is empty");
        for entry in &config.allow {
            ensure!(!entry.is_empty() && !entry.starts_with('/') && entry != "/", "allow entry {entry:?} is not a path in the folder");
        }
        for rule in &config.personal {
            ensure!(!rule.text.is_empty(), "a personal rule has an empty text");
        }
        Ok(config)
    }

    pub fn allows(&self, path: &str) -> bool {
        path != CONFIG && self.allow.iter().any(|a| if a.ends_with('/') { path.starts_with(a.as_str()) } else { path == a })
    }
}

/// A file as it would go out.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Out {
    pub path: String,
    pub bytes: Vec<u8>,
    pub executable: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Problem {
    /// None for a problem with the release itself rather than a file.
    pub path: Option<String>,
    pub line: usize,
    pub what: String,
}

impl std::fmt::Display for Problem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.path {
            Some(path) => write!(f, "{path}:{}: {}", self.line, self.what),
            None => write!(f, "{}", self.what),
        }
    }
}

/// The release would let something out, or cannot be made as asked.
#[derive(Debug)]
pub struct Refused(pub Vec<Problem>);

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "release refused, {} problem(s):", self.0.len())?;
        for problem in &self.0 {
            write!(f, "\n  {problem}")?;
        }
        Ok(())
    }
}

impl std::error::Error for Refused {}

/// Where releases go.
#[derive(Clone, Debug)]
pub struct Target {
    /// A bare repository of the release's own; it holds the built commit.
    pub git_dir: PathBuf,
    /// A remote configured in `git_dir`, or a URL or path.
    pub remote: String,
    pub branch: String,
}

#[derive(Clone, Debug)]
pub struct Request {
    /// The folder of the log to release, such as `Dev/Tools/Example/`.
    pub prefix: String,
    /// The line to release; the newest when None.
    pub at: Option<i64>,
    pub version: Option<String>,
    /// Without one, nothing about the branch is checked.
    pub target: Option<Target>,
}

/// Everything the checks found, and what would go out.
#[derive(Clone, Debug)]
pub struct Check {
    pub at: i64,
    pub prefix: String,
    pub author: String,
    pub title: Option<String>,
    pub files: Vec<Out>,
    /// The branch's head when a target was given: Some(None) when the branch does not exist.
    pub remote_head: Option<Option<String>>,
    pub problems: Vec<Problem>,
    landed_at_ms: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct Released {
    pub commit: String,
    pub title: String,
    pub files: usize,
}

/// Runs every check, writing nothing anywhere but `refs/nucleus-release/remote` in the target's
/// own repository.
pub fn check(request: &Request, client: &Client) -> Result<Check> {
    let trimmed = request.prefix.trim_matches('/');
    ensure!(!trimmed.is_empty(), "the prefix cannot be empty");
    let prefix = format!("{trimmed}/");
    let at = match request.at {
        Some(at) => at,
        None => client.latest()?,
    };
    ensure!(at >= 1, "the log has no line {at}");
    let line = client.line(at)?.map_err(|r| anyhow!("reading line {at}: {r:?}"))?;
    let tree = client.tree(at)?.map_err(|r| anyhow!("reading the tree at {at}: {r:?}"))?;
    let config_path = format!("{prefix}{CONFIG}");
    let config_sha = &tree
        .iter()
        .find(|e| e.path == config_path)
        .ok_or_else(|| anyhow!("{config_path} does not exist at line {at}; nothing is released without it"))?
        .sha256;
    let config_bytes = client.get_file(config_sha)?.map_err(|r| anyhow!("reading {config_path}: {r:?}"))?;
    let config = Config::parse(std::str::from_utf8(&config_bytes).context("reading the config")?).with_context(|| format!("{config_path} at line {at}"))?;

    let mut problems = Vec::new();
    let mut files = Vec::new();
    for entry in &tree {
        let Some(path) = entry.path.strip_prefix(&prefix) else { continue };
        if !config.allows(path) {
            continue;
        }
        let bytes = client.get_file(&entry.sha256)?.map_err(|r| anyhow!("reading {}: {r:?}", entry.path))?;
        let mut at_line = |line: usize, what: String| problems.push(Problem { path: Some(path.to_string()), line, what });
        let bytes = match text_of(&bytes) {
            Some(text) => match strip(text) {
                Ok(kept) => kept.into_bytes(),
                Err((line, what)) => {
                    at_line(line, what);
                    continue;
                }
            },
            None => bytes,
        };
        let scanned = String::from_utf8_lossy(&bytes);
        for (line, what) in secrets(&scanned).into_iter().chain(personal(&scanned, &config.personal)) {
            at_line(line, what);
        }
        files.push(Out { path: path.to_string(), bytes, executable: entry.executable });
    }
    files.sort_by(|a, b| a.path.cmp(&b.path));
    if files.is_empty() {
        problems.push(Problem { path: None, line: 0, what: format!("nothing under {prefix} is allow-listed") });
    }

    let title = request.version.as_ref().map(|v| format!("{} v{v}", config.stem.trim()));
    if let Some(version) = &request.version {
        if let Err(what) = valid_version(version) {
            problems.push(Problem { path: None, line: 0, what });
        }
    }
    let remote_head = match &request.target {
        Some(target) => {
            let git = open(target)?;
            let head = fetch(&git, target)?;
            if let (Some(head), Some(title)) = (&head, &title) {
                let subjects = git.lines(&["log", "--format=%s", head])?;
                if subjects.iter().any(|s| s == title) {
                    problems.push(Problem { path: None, line: 0, what: format!("{title} is already released on {}", target.branch) });
                }
            }
            Some(head)
        }
        None => None,
    };
    Ok(Check { at, prefix, author: config.author.trim().to_string(), title, files, remote_head, problems, landed_at_ms: line.landed_at_ms })
}

/// Checks, builds the commit, then pushes it over the branch's head. A branch that does not
/// exist yet is created only with `approve_first_push`; without it the built commit waits in
/// `refs/nucleus-release/head` and this stops.
pub fn release(request: &Request, approve_first_push: bool, client: &Client) -> Result<Released> {
    let target = request.target.as_ref().ok_or_else(|| anyhow!("a release needs a target"))?;
    ensure!(request.version.is_some(), "a release needs a version");
    let check = check(request, client)?;
    if !check.problems.is_empty() {
        return Err(Refused(check.problems).into());
    }
    let title = check.title.clone().expect("a version gives a title");
    let parent = check.remote_head.clone().expect("a target gives a head");
    let git = open(target)?;
    let commit = build(&git, &check, &title, parent.as_deref())?;
    if parent.is_none() && !approve_first_push {
        return Err(stop(
            &commit,
            format!("{} does not exist on {} yet; its first push waits for the owner's OK (--approve-first-push)", target.branch, target.remote),
        ));
    }
    crate::push(&git, &target.remote, &target.branch, &commit)?;
    Ok(Released { commit, title, files: check.files.len() })
}

/// Drops each block from a line `INTERNAL` through the next line `END`, both included.
pub fn strip(text: &str) -> Result<String, (usize, String)> {
    let mut kept = String::with_capacity(text.len());
    let mut open = None;
    for (index, line) in text.split_inclusive('\n').enumerate() {
        let number = index + 1;
        let marker = line.trim();
        match open {
            None if marker == "INTERNAL" => open = Some(number),
            None if marker == "END" => return Err((number, "END with no INTERNAL open".into())),
            None => kept.push_str(line),
            Some(_) if marker == "END" => open = None,
            Some(_) => {}
        }
    }
    match open {
        Some(number) => Err((number, "INTERNAL with no END after it".into())),
        None => Ok(kept),
    }
}

/// Text is UTF-8 with no NUL; anything else goes out as it is.
fn text_of(bytes: &[u8]) -> Option<&str> {
    std::str::from_utf8(bytes).ok().filter(|t| !t.contains('\0'))
}

fn valid_version(version: &str) -> Result<(), String> {
    let ok = version.starts_with(|c: char| c.is_ascii_digit())
        && version.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '+'));
    if ok {
        Ok(())
    } else {
        Err(format!("version {version:?} is not a version such as 0.0.1"))
    }
}

struct Token {
    prefix: &'static str,
    kind: &'static str,
    body: fn(u8) -> bool,
    min: usize,
    /// The body's exact length when the format fixes one.
    exact: bool,
    needs_digit: bool,
}

fn alnum(b: u8) -> bool {
    b.is_ascii_alphanumeric()
}
fn upper_digit(b: u8) -> bool {
    b.is_ascii_uppercase() || b.is_ascii_digit()
}
fn alnum_under(b: u8) -> bool {
    alnum(b) || b == b'_'
}
fn alnum_dash(b: u8) -> bool {
    alnum(b) || b == b'-'
}
fn key_char(b: u8) -> bool {
    alnum(b) || b == b'_' || b == b'-'
}

const fn token(prefix: &'static str, kind: &'static str, body: fn(u8) -> bool, min: usize, exact: bool, needs_digit: bool) -> Token {
    Token { prefix, kind, body, min, exact, needs_digit }
}

/// Longer prefixes first: a line reports each spot once, under the first token that matches.
const TOKENS: &[Token] = &[
    token("github_pat_", "GitHub token", alnum_under, 22, false, false),
    token("ghp_", "GitHub token", alnum, 36, false, false),
    token("gho_", "GitHub token", alnum, 36, false, false),
    token("ghu_", "GitHub token", alnum, 36, false, false),
    token("ghs_", "GitHub token", alnum, 36, false, false),
    token("ghr_", "GitHub token", alnum, 36, false, false),
    token("sk-ant-", "Anthropic key", key_char, 20, false, true),
    token("sk-", "OpenAI-style key", key_char, 20, false, true),
    token("xoxa-", "Slack token", alnum_dash, 10, false, false),
    token("xoxb-", "Slack token", alnum_dash, 10, false, false),
    token("xoxp-", "Slack token", alnum_dash, 10, false, false),
    token("xoxr-", "Slack token", alnum_dash, 10, false, false),
    token("xoxs-", "Slack token", alnum_dash, 10, false, false),
    token("AKIA", "AWS access key id", upper_digit, 16, true, false),
    token("ASIA", "AWS access key id", upper_digit, 16, true, false),
    token("AIza", "Google API key", key_char, 35, true, false),
];

/// (line, what) for each credential, naming its kind and prefix but never the secret.
pub fn secrets(text: &str) -> Vec<(usize, String)> {
    let mut found = Vec::new();
    for (index, line) in text.lines().enumerate() {
        let bytes = line.as_bytes();
        if let Some(begin) = line.find("-----BEGIN ") {
            if line[begin..].contains("PRIVATE KEY") {
                found.push((index + 1, "private key block".to_string()));
            }
        }
        let mut i = 0;
        while i < bytes.len() {
            if i > 0 && alnum_under(bytes[i - 1]) {
                i += 1;
                continue;
            }
            let hit = TOKENS.iter().find_map(|t| {
                let rest = bytes[i..].strip_prefix(t.prefix.as_bytes())?;
                let run = rest.iter().take_while(|b| (t.body)(**b)).count();
                let long_enough = if t.exact { run == t.min && !rest.get(run).copied().is_some_and(alnum) } else { run >= t.min };
                (long_enough && (!t.needs_digit || rest[..run].iter().any(u8::is_ascii_digit))).then_some((t, run))
            });
            match hit {
                Some((t, run)) => {
                    found.push((index + 1, format!("{} ({}...)", t.kind, t.prefix)));
                    i += t.prefix.len() + run;
                }
                None => i += 1,
            }
        }
    }
    found
}

/// (line, what) for each line where a rule matches, once per rule.
pub fn personal(text: &str, rules: &[Personal]) -> Vec<(usize, String)> {
    let mut found = Vec::new();
    for (index, line) in text.lines().enumerate() {
        let hay = line.to_ascii_lowercase();
        for rule in rules {
            if rule_matches(&hay, rule) {
                let word = if rule.word { " (whole word)" } else { "" };
                found.push((index + 1, format!("personal detail, rule {:?}{word}", rule.text)));
            }
        }
    }
    found
}

fn word_byte(b: Option<u8>) -> bool {
    b.is_some_and(alnum_under)
}

fn rule_matches(hay: &str, rule: &Personal) -> bool {
    let needle = rule.text.to_ascii_lowercase();
    let bytes = hay.as_bytes();
    hay.match_indices(&needle).any(|(i, _)| {
        let end = i + needle.len();
        let bounded = !rule.word || (!word_byte(i.checked_sub(1).map(|p| bytes[p])) && !word_byte(bytes.get(end).copied()));
        bounded && !excused(hay, i, end, &rule.except)
    })
}

/// An exception covers a match only as a whole address, so `x` + an excepted address is not
/// excused: no address character may touch it, and only a `.` that ends a sentence may follow.
fn excused(hay: &str, start: usize, end: usize, except: &[String]) -> bool {
    let bytes = hay.as_bytes();
    let address = |b: u8| alnum(b) || matches!(b, b'.' | b'_' | b'%' | b'+' | b'-');
    except.iter().any(|e| {
        let e = e.to_ascii_lowercase();
        hay.match_indices(&e).any(|(j, _)| {
            let after = j + e.len();
            let left = j == 0 || !address(bytes[j - 1]);
            let right = match bytes.get(after) {
                None => true,
                Some(b'.') => !bytes.get(after + 1).copied().is_some_and(alnum),
                Some(&b) => !address(b),
            };
            j <= start && after >= end && left && right
        })
    })
}

fn open(target: &Target) -> Result<Git> {
    let git = Git::new(&target.git_dir);
    let bare = git.lines(&["rev-parse", "--is-bare-repository"])?;
    ensure!(bare.first().map(String::as_str) == Some("true"), "{} is not a bare repository", target.git_dir.display());
    Ok(git)
}

/// The branch's head, fetched into the target's repository, or None when it does not exist.
fn fetch(git: &Git, target: &Target) -> Result<Option<String>> {
    if crate::remote_tip(git, &target.remote, &target.branch)?.is_none() {
        return Ok(None);
    }
    let refspec = format!("+refs/heads/{}:{FETCHED}", target.branch);
    git.output(&["fetch", "--quiet", "--no-tags", &target.remote, &refspec])?;
    Ok(Some(git.pin(FETCHED)?))
}

/// One commit holding exactly the checked files, dated by the released line so the same line,
/// version and parent always build the same commit.
fn build(git: &Git, check: &Check, title: &str, parent: Option<&str>) -> Result<String> {
    let when = format!("{} +0000", check.landed_at_ms.div_euclid(1000));
    let who = &check.author;
    let message = format!("{title}\n");
    let mut child = git
        .command()
        .args(["fast-import", "--quiet", "--done", "--force"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .context("starting git fast-import")?;
    let mut stderr = child.stderr.take().ok_or_else(|| anyhow!("no stderr"))?;
    let errors = std::thread::spawn(move || {
        let mut text = String::new();
        let _ = stderr.read_to_string(&mut text);
        text
    });
    let written = (|| -> Result<()> {
        let mut out = BufWriter::new(child.stdin.take().ok_or_else(|| anyhow!("no stdin"))?);
        write!(out, "reset {BUILT}\ncommit {BUILT}\nauthor {who} {when}\ncommitter {who} {when}\ndata {}\n{message}", message.len())?;
        if let Some(parent) = parent {
            writeln!(out, "from {parent}")?;
        }
        out.write_all(b"deleteall\n")?;
        for file in &check.files {
            writeln!(out, "M {} inline {}\ndata {}", if file.executable { "100755" } else { "100644" }, file.path, file.bytes.len())?;
            out.write_all(&file.bytes)?;
            out.write_all(b"\n")?;
        }
        out.write_all(b"done\n")?;
        out.flush()?;
        Ok(())
    })();
    let status = child.wait()?;
    let errors = errors.join().unwrap_or_default();
    written?;
    if !status.success() {
        bail!("git fast-import for {title}: {}", errors.trim());
    }
    git.pin(BUILT)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rule(text: &str, word: bool, except: &[&str]) -> Personal {
        Personal { text: text.into(), word, except: except.iter().map(|e| e.to_string()).collect() }
    }

    #[test]
    fn strip_drops_each_block_with_its_markers() {
        assert_eq!(strip("a\nINTERNAL\nb\n  END  \r\nc\n  INTERNAL\r\nd\nEND"), Ok("a\nc\n".into()));
        assert_eq!(strip("INTERNAL x\nEND of it\n"), Ok("INTERNAL x\nEND of it\n".into()), "only a line that is exactly a marker");
        assert_eq!(strip("a\nINTERNAL\nINTERNAL\nb\nEND\nc"), Ok("a\nc".into()), "a second INTERNAL inside is dropped with the block");
        assert_eq!(strip("a\nINTERNAL\nb\n").unwrap_err().0, 2);
        assert_eq!(strip("a\nEND\n").unwrap_err().0, 2);
        assert_eq!(strip("INTERNAL\nEND\nEND\n").unwrap_err().0, 3);
    }

    #[test]
    fn secrets_need_the_whole_format_and_a_boundary() {
        let long = |p: &str, c: &str, n: usize| format!("{p}{}", c.repeat(n));
        let cases = [
            (long("gh", "p_A1", 1) + &"b".repeat(34), true),
            (long("AK", "IA", 1) + &"Q".repeat(16), true),
            (long("AK", "IA", 1) + &"Q".repeat(17), false),
            (long("sk", "-", 1) + &"a1".repeat(10), true),
            (long("sk", "-", 1) + &"ab".repeat(10), false),
            (format!("ta{}", long("sk", "-", 1)) + &"a1".repeat(10), false),
            (long("xo", "xb-", 1) + &"1".repeat(10), true),
            (long("AI", "za", 1) + &"x".repeat(35), true),
        ];
        for (text, secret) in cases {
            assert_eq!(!secrets(&text).is_empty(), secret, "{text}");
        }
        let pem = format!("{} RSA PRIVATE KEY-----", "-----BEGIN");
        assert_eq!(secrets(&format!("x\n{pem}\n")), vec![(2, "private key block".to_string())]);
        let anthropic = format!("key = \"{}{}\"", "sk-ant-", "a1".repeat(12));
        assert_eq!(secrets(&anthropic), vec![(1, "Anthropic key (sk-ant-...)".to_string())], "reported once, and never in full");
    }

    #[test]
    fn personal_rules_match_case_words_and_exceptions() {
        let word = [rule("HOST-9", true, &[])];
        assert_eq!(personal("on host-9.\nhost-90\nxhost-9\n(HOST-9)", &word).iter().map(|f| f.0).collect::<Vec<_>>(), vec![1, 4]);
        let sub = [rule("Zebulon", false, &[])];
        assert_eq!(personal("by zebulonsson", &sub).len(), 1);
        let domain = [rule("@example.org", false, &["pub@example.org"])];
        assert!(personal("mail pub@example.org.", &domain).is_empty());
        assert_eq!(personal("mail me@example.org", &domain).len(), 1);
        assert_eq!(personal("mail xpub@example.org", &domain).len(), 1);
        assert_eq!(personal("mail pub@example.org.evil", &domain).len(), 1);
        assert_eq!(personal("pub@example.org and me@example.org", &domain).len(), 1);
    }

    #[test]
    fn the_config_refuses_an_author_git_cannot_write_as_given() {
        let config = |author: &str| Config::parse(&format!("stem = \"S\"\nauthor = \"{author}\"\nallow = [\"a/\"]\n"));
        assert!(config("A B <a@b.c>").is_ok());
        assert!(config("A B").is_err());
        assert!(config("A <>").is_err());
        let ok = config("A <a@b.c>").unwrap();
        assert!(ok.allows("a/x") && !ok.allows("ab") && !ok.allows(CONFIG));
    }
}
