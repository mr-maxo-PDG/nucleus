//! Search over a line's tracked text files with ripgrep's own matcher, globs and file types.
//! Semantics are git grep's: every tracked file at the line, whatever `.gitignore` says.
//! Each file is searched as rg searches a file it found: BOMs transcoded, stopping at a NUL.

use crate::store::{Failure, Refusal, Store};
use crate::trigram::{bitset, trigrams, Postings, Query};
use grep_matcher::Matcher;
use grep_regex::{RegexMatcher, RegexMatcherBuilder};
use grep_searcher::{BinaryDetection, Searcher, SearcherBuilder, Sink, SinkContext, SinkMatch};
use ignore::overrides::{Override, OverrideBuilder};
use ignore::types::{Types, TypesBuilder};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    Files,
    #[default]
    Content,
    Count,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Params {
    pub pattern: String,
    pub case_insensitive: bool,
    pub fixed_strings: bool,
    pub word: bool,
    pub multiline: bool,
    /// ripgrep `-g` globs, matched against the path from the root of the tree.
    pub globs: Vec<String>,
    /// ripgrep `-t` file type names.
    pub types: Vec<String>,
    /// Only this file, or the files under this folder.
    pub path: Option<String>,
    pub mode: Mode,
    pub before: usize,
    pub after: usize,
    /// Matching lines in content mode, files otherwise.
    pub limit: Option<usize>,
}

impl Params {
    pub fn new(pattern: &str) -> Params {
        Params { pattern: pattern.to_string(), ..Params::default() }
    }

    /// The query string of `GET /v0/search`, with the line to search.
    pub fn to_query(&self, at: Option<i64>) -> Vec<(String, String)> {
        let mut q = vec![("pattern".to_string(), self.pattern.clone())];
        let mut add = |k: &str, v: String| q.push((k.to_string(), v));
        if let Some(at) = at {
            add("at", at.to_string());
        }
        for (k, on) in [("i", self.case_insensitive), ("F", self.fixed_strings), ("w", self.word), ("multiline", self.multiline)] {
            if on {
                add(k, "1".into());
            }
        }
        self.globs.iter().for_each(|g| add("glob", g.clone()));
        self.types.iter().for_each(|t| add("type", t.clone()));
        if let Some(path) = &self.path {
            add("path", path.clone());
        }
        let mode = match self.mode {
            Mode::Files => "files",
            Mode::Content => "content",
            Mode::Count => "count",
        };
        add("mode", mode.into());
        add("B", self.before.to_string());
        add("A", self.after.to_string());
        if let Some(limit) = self.limit {
            add("limit", limit.to_string());
        }
        q
    }

    /// Parses what `to_query` writes. `C` sets both context counts; `A` and `B` override it.
    pub fn from_query(pairs: &[(String, String)]) -> Result<(Params, Option<i64>), String> {
        let mut p = Params::default();
        let (mut at, mut pattern, mut context, mut before, mut after) = (None, None, None, None, None);
        let flag = |k: &str, v: &str| match v {
            "1" | "true" => Ok(true),
            "0" | "false" => Ok(false),
            _ => Err(format!("{k} takes 1 or 0, not {v:?}")),
        };
        let number = |k: &str, v: &str| v.parse::<usize>().map_err(|_| format!("{k} takes a count, not {v:?}"));
        for (k, v) in pairs {
            match k.as_str() {
                "pattern" => pattern = Some(v.clone()),
                "at" => at = Some(v.parse::<i64>().map_err(|_| format!("at takes a line number, not {v:?}"))?),
                "i" => p.case_insensitive = flag(k, v)?,
                "F" => p.fixed_strings = flag(k, v)?,
                "w" => p.word = flag(k, v)?,
                "multiline" => p.multiline = flag(k, v)?,
                "glob" => p.globs.push(v.clone()),
                "type" => p.types.push(v.clone()),
                "path" => p.path = Some(v.clone()),
                "mode" => {
                    p.mode = match v.as_str() {
                        "files" => Mode::Files,
                        "content" => Mode::Content,
                        "count" => Mode::Count,
                        _ => return Err(format!("mode is files, content or count, not {v:?}")),
                    }
                }
                "A" => after = Some(number(k, v)?),
                "B" => before = Some(number(k, v)?),
                "C" => context = Some(number(k, v)?),
                "limit" => p.limit = Some(number(k, v)?),
                _ => return Err(format!("unknown parameter {k:?}")),
            }
        }
        p.pattern = pattern.ok_or("pattern is required")?;
        p.before = before.or(context).unwrap_or(0);
        p.after = after.or(context).unwrap_or(0);
        Ok((p, at))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MatchLine {
    pub line: u64,
    /// Lossy UTF-8, without the line's `\n`.
    pub text: String,
    /// A line around a match rather than a matching one.
    pub context: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileResult {
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub matches: Option<Vec<MatchLine>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub count: Option<u64>,
    /// Content mode: the NUL rg's text output notes after this file's lines.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binary: Option<Binary>,
}

/// Where a file's search met a NUL, and how rg went on.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Binary {
    pub offset: u64,
    /// A file rg found stops at the NUL; a file it was given is searched to the end.
    pub stopped: bool,
    /// A file given: rg's text output prints only this many of the lines its --json lists.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub printed: Option<usize>,
    /// rg's text output stopped before it counted a match: it prints no note, and rg exits 1.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub silent: bool,
    /// rg's text output prints `--` after the `printed` lines: a gap came before the line it stopped at.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub parted: bool,
}

impl Binary {
    /// rg's own note for it (grep-printer 0.3.1, `write_binary_message`).
    pub fn note(&self) -> String {
        let what = if self.stopped { "WARNING: stopped searching binary file after match" } else { "binary file matches" };
        format!("{what} (found \"\\0\" byte around offset {})", self.offset)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchResult {
    pub at: i64,
    pub files: Vec<FileResult>,
    pub truncated: bool,
}

/// rg's hint after a NUL it cannot match. From ripgrep `crates/core/flags/hiargs.rs`
/// `suggest_text` (MIT, `licenses/ripgrep-MIT.txt`).
fn suggest_text(msg: String) -> String {
    if msg.contains("pattern contains \"\\0\"") {
        format!("{msg}\n\nConsider enabling text mode with the --text flag (or -a for short). Otherwise,\nbinary detection is enabled and matching a NUL byte is impossible.")
    } else {
        msg
    }
}

/// A search ready to run on any number of files.
pub struct Compiled {
    matcher: RegexMatcher,
    query: Query,
    overrides: Override,
    types: Types,
    prefix: Option<String>,
    mode: Mode,
    multiline: bool,
    before: usize,
    after: usize,
}

impl Compiled {
    pub fn new(p: &Params) -> Result<Compiled, String> {
        // As ripgrep configures its matcher (crates/core/flags/hiargs.rs).
        let mut b = RegexMatcherBuilder::new();
        b.multi_line(true).unicode(true).octal(false).fixed_strings(p.fixed_strings).case_insensitive(p.case_insensitive).word(p.word);
        if p.multiline {
            b.dot_matches_new_line(false);
        } else {
            b.line_terminator(Some(b'\n')).dot_matches_new_line(false);
        }
        b.ban_byte(Some(b'\x00'));
        let matcher = b.build(&p.pattern).map_err(|e| suggest_text(e.to_string()))?;
        let source = if p.fixed_strings { regex_syntax::escape(&p.pattern) } else { p.pattern.clone() };
        let hir = regex_syntax::ParserBuilder::new()
            .case_insensitive(p.case_insensitive)
            .multi_line(true)
            .unicode(true)
            .utf8(false)
            .octal(false)
            .build()
            .parse(&source);
        let query = hir.map(|h| Query::from_hir(&h)).unwrap_or(Query::All);
        let mut ob = OverrideBuilder::new(".");
        for g in &p.globs {
            ob.add(g).map_err(|e| e.to_string())?;
        }
        let overrides = ob.build().map_err(|e| e.to_string())?;
        let mut tb = TypesBuilder::new();
        tb.add_defaults();
        for t in &p.types {
            tb.select(t);
        }
        let types = tb.build().map_err(|e| e.to_string())?;
        let prefix = p.path.as_deref().map(|s| s.trim_start_matches("./").trim_end_matches('/')).filter(|s| !s.is_empty() && *s != ".").map(str::to_string);
        let (before, after) = if p.mode == Mode::Content { (p.before, p.after) } else { (0, 0) };
        Ok(Compiled { matcher, query, overrides, types, prefix, mode: p.mode, multiline: p.multiline, before, after })
    }

    pub fn query(&self) -> &Query {
        &self.query
    }

    pub fn mode(&self) -> Mode {
        self.mode
    }

    /// Whether ripgrep, given `path` (or the root), would search this file: the path given is
    /// never filtered, a folder under it that an override glob ignores is never entered, and
    /// an override decides before the file types.
    pub fn wants(&self, path: &str) -> bool {
        let mut given = 0;
        if let Some(p) = &self.prefix {
            if path == p {
                return true;
            }
            if !(path.len() > p.len() && path.starts_with(p.as_str()) && path.as_bytes()[p.len()] == b'/') {
                return false;
            }
            given = p.len();
        }
        if !self.overrides.is_empty() {
            for (i, _) in path.match_indices('/').filter(|(i, _)| *i > given) {
                if self.overrides.matched(&path[..i], true).is_ignore() {
                    return false;
                }
            }
            let m = self.overrides.matched(path, false);
            if !m.is_none() {
                return m.is_whitelist();
            }
        }
        !self.types.matched(path, false).is_ignore()
    }

    pub fn searcher(&self) -> Searcher {
        self.searcher_with(BinaryDetection::quit(0))
    }

    fn searcher_with(&self, binary: BinaryDetection) -> Searcher {
        SearcherBuilder::new()
            .line_number(true)
            .multi_line(self.multiline)
            .before_context(self.before)
            .after_context(self.after)
            .binary_detection(binary)
            .build()
    }

    /// Whether `path` is the file given as the search's path, which rg searches whole.
    fn given(&self, path: &str) -> bool {
        self.prefix.as_deref() == Some(path)
    }

    /// `path`'s result, or `None` if nothing matches. A file found is searched as rg does,
    /// through a reader that transcodes BOMs and stops at the buffer that met a NUL; the file
    /// given, as rg searches it: memory-mapped, converting NULs (crates/core/flags/hiargs.rs).
    pub fn search(&self, searcher: &mut Searcher, path: &str, bytes: &[u8]) -> Option<FileResult> {
        self.run_search(searcher, path, bytes, false)
    }

    fn search_held(&self, searcher: &mut Searcher, path: &str, held: &Held) -> Option<FileResult> {
        self.run_search(searcher, path, &held.bytes, held.plain)
    }

    /// `plain`: no BOM and no NUL, where a slice search finds what the reader search does.
    fn run_search(&self, searcher: &mut Searcher, path: &str, bytes: &[u8], plain: bool) -> Option<FileResult> {
        let convert = self.given(path);
        let mut sink = Collect { matcher: &self.matcher, mode: self.mode, lines: Vec::new(), count: 0, binary: None, convert, printed: None, text_matched: false, gap: false, parted: false };
        if convert {
            self.searcher_with(BinaryDetection::convert(0)).search_slice(&self.matcher, bytes, &mut sink).ok()?;
        } else if plain {
            searcher.search_slice(&self.matcher, bytes, &mut sink).ok()?;
        } else {
            searcher.search_reader(&self.matcher, bytes, &mut sink).ok()?;
        }
        // rg's -c and -l printer drops a file found once its search met binary data, though
        // content mode still prints the lines before the NUL (grep-printer 0.3.1,
        // `SummarySink::finish`). -l stops at its first match, usually before meeting it.
        if sink.count == 0 || sink.binary.is_some() && !convert && self.mode != Mode::Content {
            return None;
        }
        let path = path.to_string();
        Some(match self.mode {
            Mode::Files => FileResult { path, matches: None, count: None, binary: None },
            Mode::Count => FileResult { path, matches: None, count: Some(sink.count), binary: None },
            Mode::Content => {
                let silent = sink.printed.is_some() && !sink.text_matched;
                // Kept only where the text output differs: a multi-line match can end on the line it stopped after.
                let printed = sink.printed.filter(|&n| n < sink.lines.len());
                let binary = sink.binary.map(|offset| Binary { offset, stopped: !convert, printed, silent, parted: sink.parted });
                FileResult { path, matches: Some(sink.lines), count: None, binary }
            }
        })
    }
}

struct Collect<'m> {
    matcher: &'m RegexMatcher,
    mode: Mode,
    lines: Vec<MatchLine>,
    count: u64,
    /// The offset of the NUL the search met.
    binary: Option<u64>,
    /// NULs are converted, not a reason to stop: the file given.
    convert: bool,
    /// The lines rg's text output prints before it stops at the first match or context line
    /// after a converted NUL (grep-printer 0.3.1, `StandardSink`); --json goes on.
    printed: Option<usize>,
    /// The text output counted a match: one before the stop, or the match it stopped at.
    text_matched: bool,
    /// The searcher reported a gap (`context_break`) since the last line.
    gap: bool,
    /// A gap, and so `--`, came right before the line the text output stopped at.
    parted: bool,
}

/// Look-ahead ripgrep's printer allows past a multi-line match when it recounts matches.
const MAX_LOOK_AHEAD: usize = 128;

impl Collect<'_> {
    fn note_stop(&mut self) {
        if self.convert && self.binary.is_some() && self.printed.is_none() {
            self.printed = Some(self.lines.len());
            self.parted = self.gap;
        }
        self.gap = false;
    }

    fn push(&mut self, first: u64, bytes: &[u8], context: bool) {
        for (k, line) in bytes.split_inclusive(|&b| b == b'\n').enumerate() {
            let number = first + k as u64;
            let line = line.strip_suffix(b"\n").unwrap_or(line);
            let text = String::from_utf8_lossy(line).into_owned();
            // Two multi-line matches can share a line; it is listed once, as a match.
            match self.lines.last_mut() {
                Some(last) if last.line >= number => last.context &= context,
                _ => self.lines.push(MatchLine { line: number, text, context }),
            }
        }
    }
}

impl Sink for Collect<'_> {
    type Error = std::io::Error;

    /// Counts as `rg -c` does: matching lines, but in multi-line mode the matches themselves
    /// (grep-printer 0.3.1, `Summary::matched` and `find_iter_at_in_context`).
    fn matched(&mut self, searcher: &Searcher, m: &SinkMatch<'_>) -> Result<bool, std::io::Error> {
        self.text_matched |= self.printed.is_none();
        self.note_stop();
        if self.mode == Mode::Count && searcher.multi_line_with_matcher(self.matcher) {
            let (mut buf, range) = (m.buffer(), m.bytes_range_in_buffer());
            if buf[range.end..].len() >= MAX_LOOK_AHEAD {
                buf = &buf[..range.end + MAX_LOOK_AHEAD];
            }
            let mut found = 0;
            self.matcher
                .find_iter_at(buf, range.start, |found_at| {
                    if found_at.start() >= range.end {
                        return false;
                    }
                    found += 1;
                    true
                })
                .map_err(|e| std::io::Error::other(e.to_string()))?;
            self.count += found.max(1);
            return Ok(true);
        }
        self.count += 1;
        if self.mode != Mode::Content {
            return Ok(self.mode != Mode::Files);
        }
        self.push(m.line_number().unwrap_or(0), m.bytes(), false);
        Ok(self.mode != Mode::Files)
    }

    fn context(&mut self, _: &Searcher, c: &SinkContext<'_>) -> Result<bool, std::io::Error> {
        if self.mode != Mode::Content {
            return Ok(true);
        }
        self.note_stop();
        self.push(c.line_number().unwrap_or(0), c.bytes(), true);
        Ok(true)
    }

    fn context_break(&mut self, _: &Searcher) -> Result<bool, std::io::Error> {
        self.gap = true;
        Ok(true)
    }

    fn binary_data(&mut self, _: &Searcher, offset: u64) -> Result<bool, std::io::Error> {
        self.binary = Some(offset);
        Ok(true)
    }
}

/// Sorts by path and cuts at `limit`.
pub fn finish(mut files: Vec<FileResult>, mode: Mode, limit: Option<usize>) -> (Vec<FileResult>, bool) {
    files.sort_by(|a, b| a.path.cmp(&b.path));
    let Some(limit) = limit else { return (files, false) };
    if mode != Mode::Content {
        let truncated = files.len() > limit;
        files.truncate(limit);
        return (files, truncated);
    }
    let mut left = limit;
    let mut out = Vec::new();
    for mut f in files {
        if left == 0 {
            return (out, true);
        }
        let lines = f.matches.as_mut().expect("content results carry lines");
        let found = lines.iter().filter(|l| !l.context).count();
        if found > left {
            let mut seen = 0;
            let cut = lines.iter().position(|l| {
                seen += usize::from(!l.context);
                seen > left
            });
            lines.truncate(cut.unwrap_or(lines.len()));
            while lines.last().is_some_and(|l| l.context) {
                lines.pop();
            }
            out.push(f);
            return (out, true);
        }
        left -= found;
        out.push(f);
    }
    (out, false)
}

enum Text {
    Held(Held),
    Stored(String),
}

/// grep-searcher's DEFAULT_BUFFER_CAPACITY: binary detection of a whole buffer (multi-line
/// search) looks this far, and a NUL inside it also ends a line-by-line search.
const BUFFER: usize = 64 * 1024;

fn has_bom(bytes: &[u8]) -> bool {
    [&[0xEF, 0xBB, 0xBF][..], &[0xFF, 0xFE], &[0xFE, 0xFF]].iter().any(|bom| bytes.starts_with(bom))
}

/// What the index keeps of a file: the bytes rg's search of a file it finds can reach.
/// Everything after the first NUL is dropped when that NUL falls inside the first buffer,
/// since every such search stops there; the NUL stays so the search meets it at its offset.
#[derive(Clone)]
struct Held {
    bytes: Arc<[u8]>,
    plain: bool,
    /// The stored contents, when `bytes` stops at a NUL: the file given is searched whole.
    cut: Option<Arc<str>>,
}

impl Held {
    fn new(mut raw: Vec<u8>, sha: &str) -> Held {
        if has_bom(&raw) {
            return Held { bytes: raw.into(), plain: false, cut: None };
        }
        match raw.iter().position(|&b| b == 0) {
            None => Held { bytes: raw.into(), plain: true, cut: None },
            Some(nul) if nul < BUFFER => {
                raw.truncate(nul + 1);
                Held { bytes: raw.into(), plain: false, cut: Some(sha.into()) }
            }
            Some(_) => Held { bytes: raw.into(), plain: false, cut: None },
        }
    }

    /// The bytes the matcher sees, which a BOM makes the transcoded text.
    fn text(&self) -> std::borrow::Cow<'_, [u8]> {
        if !has_bom(&self.bytes) {
            return std::borrow::Cow::Borrowed(&self.bytes);
        }
        // Every line, through the searcher's own decoder.
        let matcher = RegexMatcher::new("").expect("the empty pattern compiles");
        let mut out = Vec::new();
        let mut searcher = SearcherBuilder::new().binary_detection(BinaryDetection::none()).build();
        let mut sink = Lines(&mut out);
        searcher.search_reader(&matcher, &self.bytes[..], &mut sink).expect("an in-memory read cannot fail");
        std::borrow::Cow::Owned(out)
    }
}

struct Lines<'a>(&'a mut Vec<u8>);

impl Sink for Lines<'_> {
    type Error = std::io::Error;

    fn matched(&mut self, _: &Searcher, m: &SinkMatch<'_>) -> Result<bool, std::io::Error> {
        self.0.extend_from_slice(m.bytes());
        Ok(true)
    }
}

/// A thread per 32 files, up to one per core: a small search is not worth the spawns.
fn threads_for(items: usize) -> usize {
    let cores = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1);
    cores.min(items.div_ceil(32)).max(1)
}

/// Runs `c` over `work` on every core, reading stored contents as it goes.
fn run(store: &Store, c: &Compiled, work: Vec<(String, Text)>) -> Result<Vec<FileResult>, Failure> {
    let threads = threads_for(work.len());
    let next = AtomicUsize::new(0);
    let found = Mutex::new(Vec::new());
    let failed: Mutex<Option<Failure>> = Mutex::new(None);
    std::thread::scope(|s| {
        for _ in 0..threads {
            s.spawn(|| {
                let mut searcher = c.searcher();
                let mut mine = Vec::new();
                loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let Some((path, text)) = work.get(i) else { break };
                    let sha = match text {
                        Text::Held(held) => match held.cut.as_deref().filter(|_| c.given(path)) {
                            None => {
                                mine.extend(c.search_held(&mut searcher, path, held));
                                continue;
                            }
                            Some(sha) => sha,
                        },
                        Text::Stored(sha) => sha.as_str(),
                    };
                    match store.read_blob(sha) {
                        Ok(bytes) => mine.extend(c.search(&mut searcher, path, &bytes)),
                        Err(e) => {
                            *failed.lock().unwrap() = Some(e);
                            break;
                        }
                    }
                }
                found.lock().unwrap().extend(mine);
            });
        }
    });
    if let Some(e) = failed.into_inner().unwrap() {
        return Err(e);
    }
    Ok(found.into_inner().unwrap())
}

fn resolve(store: &Store, at: Option<i64>) -> Result<(i64, i64), Failure> {
    let latest = store.latest()?;
    match at {
        None => Ok((latest, latest)),
        Some(n) if (0..=latest).contains(&n) => Ok((n, latest)),
        Some(n) => Err(Failure::Refused(Refusal::NotFound { detail: format!("no line {n}; latest is {latest}") })),
    }
}

fn compile(p: &Params) -> Result<Compiled, Failure> {
    Compiled::new(p).map_err(|detail| Failure::Refused(Refusal::Invalid { detail }))
}

/// Every file of the tree at `at`, read from storage: what the index must agree with.
pub fn brute_force(store: &Store, p: &Params, at: Option<i64>) -> Result<SearchResult, Failure> {
    let c = compile(p)?;
    let (at, _) = resolve(store, at)?;
    let work = store.tree(Some(at))?.into_iter().filter(|e| c.wants(&e.path)).map(|e| (e.path, Text::Stored(e.sha256))).collect();
    let (files, truncated) = finish(run(store, &c, work)?, p.mode, p.limit);
    Ok(SearchResult { at, files, truncated })
}

struct Doc {
    path: String,
    held: Held,
}

/// The text files of one line, held in memory, with their trigram postings.
#[derive(Default)]
struct Inner {
    /// -1 until built.
    number: i64,
    docs: Vec<Option<Doc>>,
    by_path: HashMap<String, u32>,
    postings: Postings,
    dead: usize,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct IndexStats {
    pub number: i64,
    pub files: usize,
    pub text_bytes: usize,
    pub posting_bytes: usize,
}

pub struct SearchIndex {
    inner: RwLock<Inner>,
    /// Held by whoever builds or catches up, so only one does.
    updating: Mutex<()>,
}

impl Default for SearchIndex {
    fn default() -> Self {
        SearchIndex { inner: RwLock::new(Inner { number: -1, ..Inner::default() }), updating: Mutex::new(()) }
    }
}

fn texts(store: &Store, shas: Vec<String>) -> Result<HashMap<String, Held>, Failure> {
    let threads = threads_for(shas.len());
    let next = AtomicUsize::new(0);
    let out = Mutex::new(HashMap::new());
    let failed: Mutex<Option<Failure>> = Mutex::new(None);
    std::thread::scope(|s| {
        for _ in 0..threads {
            s.spawn(|| loop {
                let Some(sha) = shas.get(next.fetch_add(1, Ordering::Relaxed)) else { break };
                match store.read_blob(sha) {
                    Ok(bytes) => {
                        out.lock().unwrap().insert(sha.clone(), Held::new(bytes, sha));
                    }
                    Err(e) => {
                        *failed.lock().unwrap() = Some(e);
                        break;
                    }
                }
            });
        }
    });
    if let Some(e) = failed.into_inner().unwrap() {
        return Err(e);
    }
    Ok(out.into_inner().unwrap())
}

fn keys_of(docs: &[Option<Doc>]) -> Vec<Vec<u32>> {
    let threads = threads_for(docs.len());
    let next = AtomicUsize::new(0);
    let out: Vec<Mutex<Vec<u32>>> = docs.iter().map(|_| Mutex::new(Vec::new())).collect();
    std::thread::scope(|s| {
        for _ in 0..threads {
            s.spawn(|| {
                let mut seen = bitset();
                loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let Some(doc) = docs.get(i) else { break };
                    if let Some(doc) = doc {
                        *out[i].lock().unwrap() = trigrams(&doc.held.text(), &mut seen);
                    }
                }
            });
        }
    });
    out.into_iter().map(|m| m.into_inner().unwrap()).collect()
}

impl Inner {
    fn packed(number: i64, docs: Vec<Doc>) -> Inner {
        let docs: Vec<Option<Doc>> = docs.into_iter().map(Some).collect();
        let postings = Postings::build(&keys_of(&docs));
        let by_path = docs.iter().enumerate().map(|(i, d)| (d.as_ref().unwrap().path.clone(), i as u32)).collect();
        Inner { number, docs, by_path, postings, dead: 0 }
    }
}

impl SearchIndex {
    pub fn stats(&self) -> IndexStats {
        let inner = self.inner.read().unwrap();
        let live = inner.docs.iter().flatten();
        IndexStats {
            number: inner.number,
            files: inner.by_path.len(),
            text_bytes: live.map(|d| d.held.bytes.len()).sum(),
            posting_bytes: inner.postings.bytes(),
        }
    }

    /// Brings the index to at least `latest`: a full build the first time, then only the
    /// paths changed by each newer line.
    pub fn update(&self, store: &Store, latest: i64) -> Result<(), Failure> {
        if self.inner.read().unwrap().number >= latest {
            return Ok(());
        }
        let _one = self.updating.lock().unwrap_or_else(|e| e.into_inner());
        let number = self.inner.read().unwrap().number;
        if number >= latest {
            return Ok(());
        }
        if number < 0 {
            let tree = store.tree(Some(latest))?;
            let shas: HashSet<String> = tree.iter().map(|e| e.sha256.clone()).collect();
            let texts = texts(store, shas.into_iter().collect())?;
            let docs = tree
                .into_iter()
                .map(|e| Doc { held: texts[&e.sha256].clone(), path: e.path })
                .collect();
            *self.inner.write().unwrap() = Inner::packed(latest, docs);
            return Ok(());
        }
        let mut changed: BTreeMap<String, Option<String>> = BTreeMap::new();
        let mut after = number;
        while after < latest {
            let lines = store.log(after, Some(latest), 1000)?;
            let Some(last) = lines.last() else { break };
            after = last.number;
            for line in lines {
                for f in line.files {
                    changed.insert(f.path, f.sha256);
                }
            }
        }
        let shas: HashSet<String> = changed.values().flatten().cloned().collect();
        let texts = texts(store, shas.into_iter().collect())?;
        let mut seen = bitset();
        let mut inner = self.inner.write().unwrap();
        for (path, sha) in changed {
            if let Some(id) = inner.by_path.remove(&path) {
                inner.docs[id as usize] = None;
                inner.dead += 1;
            }
            if let Some(held) = sha.map(|s| texts[&s].clone()) {
                let id = inner.docs.len() as u32;
                let keys = trigrams(&held.text(), &mut seen);
                inner.postings.add(id, &keys);
                inner.by_path.insert(path.clone(), id);
                inner.docs.push(Some(Doc { path, held }));
            }
        }
        inner.number = latest;
        let live = inner.by_path.len();
        if inner.dead > live || inner.postings.delta_len() > inner.postings.len() / 2 {
            let docs = std::mem::take(&mut inner.docs).into_iter().flatten().collect();
            *inner = Inner::packed(latest, docs);
        }
        Ok(())
    }

    /// The indexed line and the files `c` may match in it, unordered.
    fn candidates(&self, c: &Compiled) -> (i64, Vec<(String, Held)>) {
        let inner = self.inner.read().unwrap();
        let pick = |d: &Doc| c.wants(&d.path).then(|| (d.path.clone(), d.held.clone()));
        // The file given is searched past a NUL its trigrams stop at, so they cannot rule it out.
        if let Some(&id) = c.prefix.as_ref().and_then(|p| inner.by_path.get(p)) {
            return (inner.number, inner.docs[id as usize].iter().filter_map(pick).collect());
        }
        let out = match inner.postings.eval(c.query()) {
            None => inner.docs.iter().flatten().filter_map(pick).collect(),
            Some(ids) => ids.iter().filter_map(|&i| inner.docs[i as usize].as_ref()).filter_map(pick).collect(),
        };
        (inner.number, out)
    }

    /// The paths the index would hand the matcher for `p` at the latest line, sorted.
    pub fn candidate_paths(&self, store: &Store, p: &Params) -> Result<Vec<String>, Failure> {
        let c = compile(p)?;
        self.update(store, store.latest()?)?;
        let mut paths: Vec<String> = self.candidates(&c).1.into_iter().map(|(p, _)| p).collect();
        paths.sort();
        Ok(paths)
    }

    pub fn search(&self, store: &Store, p: &Params, at: Option<i64>) -> Result<SearchResult, Failure> {
        let c = compile(p)?;
        let (at, latest) = resolve(store, at)?;
        self.update(store, latest)?;
        let (number, held) = self.candidates(&c);
        let mut work: Vec<(String, Text)> = Vec::with_capacity(held.len());
        if at < number {
            // A path no line after `at` touched is the same there as in the index.
            let changed = store.changed_between(at, number)?;
            let moved: HashSet<&str> = changed.iter().map(|(path, _)| path.as_str()).collect();
            work.extend(held.into_iter().filter(|(path, _)| !moved.contains(path.as_str())).map(|(path, t)| (path, Text::Held(t))));
            for (path, sha) in changed {
                if let Some(sha) = sha.filter(|_| c.wants(&path)) {
                    work.push((path, Text::Stored(sha)));
                }
            }
        } else {
            work.extend(held.into_iter().map(|(path, t)| (path, Text::Held(t))));
        }
        let (files, truncated) = finish(run(store, &c, work)?, p.mode, p.limit);
        Ok(SearchResult { at, files, truncated })
    }
}
