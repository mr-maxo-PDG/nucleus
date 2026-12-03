//! Claude Code's built-in Grep, answered by `nuc grep`'s search: the same inputs, and the same
//! tool_result text for the same files, as captured from Claude Code 2.1.319 and 2.1.321
//! (tests/fixtures). Grep runs ripgrep, in content mode with `--json`, and builds that text.

use crate::grep::{self, Grep, GrepFile, GrepLine};
use crate::view::find_marker;
use anyhow::Result;
use grep_matcher::Matcher;
use grep_regex::{RegexMatcher, RegexMatcherBuilder};
use nucleus_server::search::{Compiled, Mode, Params};
use serde_json::Value;
use std::cmp::Ordering;
use std::path::{Path, PathBuf, MAIN_SEPARATOR};

pub const NAME: &str = "grep";

pub const DESCRIPTION: &str = r#"Content search built on ripgrep. Prefer this over `grep`/`rg` via Bash — results integrate with the permission UI and file links.

- Full regex syntax (e.g. "log.*Error", "function\s+\w+"). Ripgrep, not grep — escape literal braces (`interface\{\}`).
- Filter with `glob` (e.g. "**/*.tsx") or `type` (e.g. "js", "py", "rust").
- `output_mode`: "content" (matching lines), "files_with_matches" (paths only, default), or "count".
- `multiline: true` for patterns that span lines."#;

const SCHEMA: &str = r#"{"$schema": "https://json-schema.org/draft/2020-12/schema", "additionalProperties": false, "properties": {"-A": {"description": "Number of lines to show after each match (rg -A). Requires output_mode: \"content\", ignored otherwise.", "type": "number"}, "-B": {"description": "Number of lines to show before each match (rg -B). Requires output_mode: \"content\", ignored otherwise.", "type": "number"}, "-C": {"description": "Alias for context.", "type": "number"}, "-i": {"description": "Case insensitive search (rg -i)", "type": "boolean"}, "-n": {"description": "Show line numbers in output (rg -n). Requires output_mode: \"content\", ignored otherwise. Defaults to true.", "type": "boolean"}, "-o": {"description": "Print only the matched (non-empty) parts of each matching line, one match per output line (rg -o / --only-matching). Requires output_mode: \"content\", ignored otherwise. Defaults to false.", "type": "boolean"}, "context": {"description": "Number of lines to show before and after each match (rg -C). Requires output_mode: \"content\", ignored otherwise.", "type": "number"}, "glob": {"description": "Glob pattern to filter files (e.g. \"*.js\", \"*.{ts,tsx}\") - maps to rg --glob", "type": "string"}, "head_limit": {"description": "Limit output to first N lines/entries, equivalent to \"| head -N\". Works across all output modes: content (limits output lines), files_with_matches (limits file paths), count (limits count entries). Defaults to 250 when unspecified. Pass 0 for unlimited (use sparingly — large result sets waste context).", "type": "number"}, "multiline": {"default": false, "description": "Enable multiline mode where . matches newlines and patterns can span lines (rg -U --multiline-dotall). Default: false.", "type": "boolean"}, "offset": {"description": "Skip first N lines/entries before applying head_limit, equivalent to \"| tail -n +N | head -N\". Works across all output modes. Defaults to 0.", "type": "number"}, "output_mode": {"description": "Output mode: \"content\" shows matching lines (supports -A/-B/-C context, -n line numbers, head_limit), \"files_with_matches\" shows file paths (supports head_limit), \"count\" shows match counts (supports head_limit). Defaults to \"files_with_matches\".", "enum": ["content", "files_with_matches", "count"], "type": "string"}, "path": {"description": "File or directory to search in (rg PATH). Defaults to current working directory.", "type": "string"}, "pattern": {"description": "The regular expression pattern to search for in file contents", "type": "string"}, "type": {"description": "File type to search (rg --type). Common types: js, py, rust, go, java, etc. More efficient than include for standard file types.", "type": "string"}}, "required": ["pattern"], "type": "object"}"#;

pub const DEFAULT_HEAD_LIMIT: usize = 250;
const MAX_COLUMNS: usize = 500;

pub fn schema() -> Value {
    serde_json::from_str(SCHEMA).expect("the schema is valid JSON")
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Input {
    pub pattern: String,
    pub path: Option<String>,
    pub glob: Option<String>,
    pub mode: Mode,
    pub before: Option<usize>,
    pub after: Option<usize>,
    pub c: Option<usize>,
    pub context: Option<usize>,
    pub line_numbers: bool,
    pub ignore_case: bool,
    pub kind: Option<String>,
    pub head_limit: Option<usize>,
    pub offset: usize,
    pub multiline: bool,
    pub only_matching: bool,
}

impl Input {
    pub fn new(pattern: &str) -> Input {
        Input {
            pattern: pattern.to_string(),
            path: None,
            glob: None,
            mode: Mode::Files,
            before: None,
            after: None,
            c: None,
            context: None,
            line_numbers: true,
            ignore_case: false,
            kind: None,
            head_limit: None,
            offset: 0,
            multiline: false,
            only_matching: false,
        }
    }

    /// The tool call's `arguments`, checked against the schema.
    pub fn parse(args: &Value) -> Result<Input, String> {
        let Some(map) = args.as_object() else { return Err("arguments must be an object".into()) };
        let Some(pattern) = map.get("pattern") else { return Err("pattern is required".into()) };
        let mut input = Input::new(text(pattern, "pattern")?);
        for (key, v) in map {
            match key.as_str() {
                "pattern" => {}
                "path" => input.path = Some(text(v, key)?.to_string()),
                "glob" => input.glob = Some(text(v, key)?.to_string()),
                "type" => input.kind = Some(text(v, key)?.to_string()),
                "output_mode" => {
                    input.mode = match v.as_str() {
                        Some("content") => Mode::Content,
                        Some("files_with_matches") => Mode::Files,
                        Some("count") => Mode::Count,
                        _ => return Err(format!("output_mode must be \"content\", \"files_with_matches\" or \"count\", not {v}")),
                    }
                }
                "-A" => input.after = Some(count(v, key)?),
                "-B" => input.before = Some(count(v, key)?),
                "-C" => input.c = Some(count(v, key)?),
                "context" => input.context = Some(count(v, key)?),
                "head_limit" => input.head_limit = Some(count(v, key)?),
                "offset" => input.offset = count(v, key)?,
                "-n" => input.line_numbers = flag(v, key)?,
                "-i" => input.ignore_case = flag(v, key)?,
                "multiline" => input.multiline = flag(v, key)?,
                "-o" => input.only_matching = flag(v, key)?,
                _ => return Err(format!("unknown argument {key:?}")),
            }
        }
        Ok(input)
    }

    /// Lines before and after a match: `context`, else `-C`, else `-B` and `-A`.
    fn around(&self) -> (usize, usize) {
        if self.mode != Mode::Content {
            return (0, 0);
        }
        match self.context.or(self.c) {
            Some(n) => (n, n),
            None => (self.before.unwrap_or(0), self.after.unwrap_or(0)),
        }
    }
}

fn text<'v>(v: &'v Value, key: &str) -> Result<&'v str, String> {
    v.as_str().ok_or_else(|| format!("{key} must be a string, not {v}"))
}

fn flag(v: &Value, key: &str) -> Result<bool, String> {
    v.as_bool().ok_or_else(|| format!("{key} must be a boolean, not {v}"))
}

fn count(v: &Value, key: &str) -> Result<usize, String> {
    match v.as_f64() {
        Some(n) if n >= 0.0 && n.fract() == 0.0 && n <= usize::MAX as f64 => Ok(n as usize),
        _ => Err(format!("{key} must be a whole number of at least 0, not {v}")),
    }
}

/// Grep's `glob`: split at whitespace, and at commas unless the piece holds a `{...}` set.
pub fn split_globs(glob: &str) -> Vec<String> {
    let mut out = Vec::new();
    for piece in glob.split_whitespace() {
        if piece.contains('{') && piece.contains('}') {
            out.push(piece.to_string());
        } else {
            out.extend(piece.split(',').filter(|g| !g.is_empty()).map(str::to_string));
        }
    }
    out
}

/// ripgrep matches a glob with a `/` before its end against the path from the folder it runs
/// in; the server matches from the root of the tree, so such a glob gains that folder in front.
pub fn anchor(glob: &str, here: &str) -> String {
    let (bang, body) = match glob.strip_prefix('!') {
        Some(body) => ("!", body),
        None => ("", glob),
    };
    if here.is_empty() || !body.trim_end_matches('/').contains('/') {
        return glob.to_string();
    }
    format!("{bang}{here}/{}", body.trim_start_matches('/'))
}

/// Where the search runs and how its paths are shown.
enum Place {
    /// `root` the view's folder; `here` the current folder from the root of the tree.
    View { root: PathBuf, here: String },
    /// No view: tree paths, as `nuc grep` prints them.
    Server,
}

impl Place {
    /// As Grep shows a path: from the current folder, else absolute, with the OS's separator.
    fn shown(&self, tree: &str) -> String {
        match self {
            Place::Server => tree.to_string(),
            Place::View { root, here } => {
                let inside = here.is_empty() || tree.strip_prefix(here.as_str()).is_some_and(|rest| rest.starts_with('/'));
                if inside {
                    let rel = if here.is_empty() { tree } else { &tree[here.len() + 1..] };
                    rel.replace('/', &MAIN_SEPARATOR.to_string())
                } else {
                    self.absolute(root, tree)
                }
            }
        }
    }

    fn absolute(&self, root: &Path, tree: &str) -> String {
        let mut s = root.display().to_string();
        if !s.ends_with(MAIN_SEPARATOR) {
            s.push(MAIN_SEPARATOR);
        }
        s.push_str(&tree.replace('/', &MAIN_SEPARATOR.to_string()));
        s
    }
}

/// What `nuc mcp` was started with.
pub struct Setup {
    pub home: PathBuf,
    /// The server a search outside a view goes to, if one is configured.
    pub server: Option<String>,
    pub cwd: PathBuf,
    pub at: Option<i64>,
}

/// The tool_result text, or the text of a tool error.
pub fn call(setup: &Setup, input: &Input) -> Result<String, String> {
    let place = match find_marker(&setup.cwd) {
        Ok((root, _)) => {
            let here = crate::view::view_prefix(&root, &setup.cwd, ".").map_err(|e| format!("{e:#}"))?;
            Place::View { root, here }
        }
        Err(_) if setup.server.is_none() => {
            return Err(format!(
                "{} is not inside a nuc view and no Nucleus server is configured, so nuc has nothing to search here. Use the built-in Grep tool instead.",
                setup.cwd.display()
            ))
        }
        Err(_) => Place::Server,
    };
    let mut single_file = false;
    if let (Place::View { .. }, Some(path)) = (&place, &input.path) {
        // Metadata comes from the view's projection; it does not fetch the file.
        match std::fs::metadata(setup.cwd.join(path)) {
            Ok(meta) => single_file = meta.is_file(),
            Err(_) => {
                return Err(format!("Path does not exist: {path}. Note: your current working directory is {}.", setup.cwd.display()))
            }
        }
    }
    let (before, after) = input.around();
    let here = match &place {
        Place::View { here, .. } => here.as_str(),
        Place::Server => "",
    };
    let mut params = Params {
        pattern: input.pattern.clone(),
        case_insensitive: input.ignore_case,
        multiline: input.multiline,
        globs: input.glob.as_deref().map(split_globs).unwrap_or_default().iter().map(|g| anchor(g, here)).collect(),
        types: input.kind.iter().cloned().collect(),
        path: input.path.clone(),
        mode: input.mode,
        before,
        after,
        ..Params::default()
    };
    if let Err(e) = Compiled::new(&params) {
        // Grep reports only these of rg's refusals; for any other it lists what rg's empty
        // output holds (Claude Code 2.1.321, `RipgrepUsageError`).
        let usage = ["regex parse error", "error parsing glob", "unrecognized file type", "error parsing flag", "compiled regex exceeds size limit"];
        if !usage.iter().any(|u| e.starts_with(u)) {
            let none = Grep { at: 0, files: Vec::new(), failed: Vec::new(), cwd: String::new() };
            return Ok(match input.mode {
                Mode::Files => files_text(&place, &none, input),
                Mode::Count => count_text(&place, &none, input),
                Mode::Content => content_text(&place, &none, input, single_file, false, None),
            });
        }
        let regex = Params { pattern: params.pattern.clone(), case_insensitive: params.case_insensitive, multiline: params.multiline, ..Params::default() };
        return Err(rejected(if Compiled::new(&regex).is_err() { suggest(e) } else { e }));
    }
    if input.multiline {
        // Grep passes --multiline-dotall; checked above without it so the error shows the pattern as given.
        params.pattern = format!("(?s){}", params.pattern);
    }
    let matcher = if input.only_matching && input.mode == Mode::Content { Some(only_matcher(&params).map_err(rejected)?) } else { None };
    let server = setup.server.clone();
    let found = grep::grep(&setup.home, move || server.ok_or_else(|| anyhow::anyhow!("no server")), &setup.cwd, params, setup.at)
        .map_err(|e| format!("{e:#}"))?;
    Ok(match input.mode {
        Mode::Files => files_text(&place, &found, input),
        Mode::Count => count_text(&place, &found, input),
        Mode::Content => {
            // Grep's own rule, even where `context: 0` overrides the -A that set it.
            let breaks = [input.context, input.c, input.before, input.after].iter().any(|n| n.is_some_and(|n| n > 0));
            content_text(&place, &found, input, single_file, breaks, matcher.as_ref())
        }
    })
}

fn rejected(e: String) -> String {
    format!("Search failed — ripgrep rejected the pattern, glob, or file type without searching:\nrg: {e}")
}

/// The hints rg 15 adds to a regex error. From ripgrep `crates/core/flags/hiargs.rs`
/// `suggest_multiline` then `suggest_pcre2` (MIT, `licenses/ripgrep-MIT.txt`).
fn suggest(msg: String) -> String {
    let msg = if msg.contains("the literal") && msg.contains("not allowed") {
        format!("{msg}\n\nConsider enabling multiline mode with the --multiline flag (or -U for short).\nWhen multiline mode is enabled, new line characters can be matched.")
    } else {
        msg
    };
    if msg.contains("backreferences") || msg.contains("look-around") {
        format!("{msg}\n\nConsider enabling PCRE2 with the --pcre2 flag, which can handle backreferences\nand look-around.")
    } else {
        msg
    }
}

/// The matcher the server builds for `params`, to find each match's text within its lines.
fn only_matcher(params: &Params) -> Result<RegexMatcher, String> {
    let mut b = RegexMatcherBuilder::new();
    b.multi_line(true).unicode(true).octal(false).case_insensitive(params.case_insensitive).dot_matches_new_line(false);
    if !params.multiline {
        b.line_terminator(Some(b'\n'));
    }
    b.build(&params.pattern).map_err(|e| e.to_string())
}

/// Grep's head_limit and offset: the page, and the limit if it cut anything off.
fn page<T: Clone>(items: &[T], head_limit: Option<usize>, offset: usize) -> (Vec<T>, Option<usize>) {
    let rest = items.get(offset..).unwrap_or(&[]);
    match head_limit {
        Some(0) => (rest.to_vec(), None),
        limit => {
            let limit = limit.unwrap_or(DEFAULT_HEAD_LIMIT);
            let cut = rest.len() > limit;
            (rest[..rest.len().min(limit)].to_vec(), cut.then_some(limit))
        }
    }
}

fn limit_info(limit: Option<usize>, offset: usize) -> String {
    let mut parts = Vec::new();
    if let Some(limit) = limit {
        parts.push(format!("limit: {limit}"));
    }
    if offset > 0 {
        parts.push(format!("offset: {offset}"));
    }
    parts.join(", ")
}

fn plural(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

fn files_text(place: &Place, found: &Grep, input: &Input) -> String {
    let mut files: Vec<(i128, String, String)> = found
        .files
        .iter()
        .map(|f| match place {
            Place::View { root, .. } => (mtime_ms(&root.join(&f.path)), place.absolute(root, &f.path), place.shown(&f.path)),
            Place::Server => (0, f.path.clone(), f.path.clone()),
        })
        .collect();
    // Newest first, then by name as JavaScript's localeCompare orders the absolute paths.
    files.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| locale_cmp(&a.1, &b.1)));
    if files.is_empty() {
        return "No files found".into();
    }
    let shown: Vec<String> = files.into_iter().map(|f| f.2).collect();
    let (items, limit) = page(&shown, input.head_limit, input.offset);
    let info = limit_info(limit, input.offset);
    if items.is_empty() {
        return format!("No entries at this offset. [Showing results with pagination = {info}]");
    }
    let info = if info.is_empty() { String::new() } else { format!(" {info}") };
    format!("Found {}{info}\n{}", plural(items.len(), "file", "files"), items.join("\n"))
}

fn mtime_ms(path: &Path) -> i128 {
    std::fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_millis() as i128)
}

fn count_text(place: &Place, found: &Grep, input: &Input) -> String {
    let lines: Vec<String> = found.files.iter().map(|f| format!("{}:{}", place.shown(&f.path), f.count.unwrap_or(0))).collect();
    let total: u64 = found.files.iter().map(|f| f.count.unwrap_or(0)).sum();
    let (items, limit) = page(&lines, input.head_limit, input.offset);
    let body = match (lines.is_empty(), items.is_empty()) {
        (true, _) => "No matches found".to_string(),
        (false, true) => "No entries at this offset".to_string(),
        (false, false) => items.join("\n"),
    };
    let info = limit_info(limit, input.offset);
    let info = if info.is_empty() { String::new() } else { format!(" with pagination = {info}") };
    let occurrences = if total == 1 { "occurrence" } else { "occurrences" };
    format!("{body}\n\nFound {total} total {occurrences} across {}.{info}", plural(lines.len(), "file", "files"))
}

fn content_text(place: &Place, found: &Grep, input: &Input, single_file: bool, breaks: bool, only: Option<&RegexMatcher>) -> String {
    let mut lines = Vec::new();
    for (i, f) in found.files.iter().enumerate() {
        let prefix = if single_file { None } else { Some(place.shown(&f.path)) };
        let mut last: Option<u64> = None;
        for l in printed(f, only) {
            let gap = match last {
                None => i > 0,
                Some(n) => l.line > n + 1,
            };
            if breaks && gap {
                lines.push("--".to_string());
            }
            last = Some(l.line);
            let sep = if l.context { '-' } else { ':' };
            let text = l.text.strip_suffix('\r').unwrap_or(&l.text);
            // Measured as a JavaScript string's length: UTF-16 code units, not bytes.
            let text = match (text.encode_utf16().count() > MAX_COLUMNS, l.context) {
                (false, _) => text,
                (true, false) => "[Omitted long matching line]",
                (true, true) => "[Omitted long context line]",
            };
            if f.binary.is_some() && text.contains('\0') {
                continue;
            }
            let mut out = String::new();
            if let Some(p) = &prefix {
                out.push_str(p);
                out.push(sep);
            }
            if input.line_numbers {
                out.push_str(&format!("{}{sep}", l.line));
            }
            out.push_str(text);
            lines.push(out);
        }
        // The server returns a file only once it matched, so Claude Code had lines to note.
        if let Some(b) = &f.binary {
            let note = format!("binary file matches (found \"\\0\" byte around offset {})", b.offset);
            lines.push(match &prefix {
                Some(p) => format!("{p}:{note}"),
                None => note,
            });
        }
    }
    let (items, limit) = page(&lines, input.head_limit, input.offset);
    let body = match (lines.is_empty(), items.is_empty()) {
        (true, _) => "No matches found".to_string(),
        (false, true) => "No entries at this offset".to_string(),
        (false, false) => items.join("\n"),
    };
    let info = limit_info(limit, input.offset);
    if info.is_empty() {
        body
    } else {
        format!("{body}\n\n[Showing results with pagination = {info}]")
    }
}

/// The lines Grep prints for `f`: as found, or with `-o` each match's own text, a match that
/// spans lines printed one line of it at a time (rg's JSON submatches, split at `\n`).
fn printed(f: &GrepFile, only: Option<&RegexMatcher>) -> Vec<GrepLine> {
    let lines = f.matches.as_deref().unwrap_or(&[]);
    let Some(matcher) = only else { return lines.to_vec() };
    let mut out = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        if lines[i].context {
            out.push(lines[i].clone());
            i += 1;
            continue;
        }
        // A run of adjacent matching lines: a multi-line match lies within one.
        let mut j = i + 1;
        while j < lines.len() && !lines[j].context && lines[j].line == lines[j - 1].line + 1 {
            j += 1;
        }
        // Each line keeps its `\n`, which a multi-line match may end with.
        let block: Vec<u8> = lines[i..j].iter().flat_map(|l| l.text.bytes().chain([b'\n'])).collect();
        let first = lines[i].line;
        let _ = matcher.find_iter(&block, |m| {
            // rg's JSON keeps empty matches but one at the end of the lines (grep-printer json.rs).
            if m.is_empty() && m.start() == block.len() {
                return true;
            }
            let line = first + block[..m.start()].iter().filter(|&&b| b == b'\n').count() as u64;
            for (k, part) in block[m.start()..m.end()].split(|&b| b == b'\n').enumerate() {
                out.push(GrepLine { line: line + k as u64, text: String::from_utf8_lossy(part).into_owned(), context: false });
            }
            true
        });
        i = j;
    }
    out
}

/// JavaScript's `a.localeCompare(b)` under ICU's root collation, for file paths: spaces, then
/// punctuation and symbols in ICU's order, then digits, then letters without regard to case or
/// accent; accents break ties, then case (lower first), then the code points.
pub fn locale_cmp(a: &str, b: &str) -> Ordering {
    let keys = |s: &str| {
        let mut k = Vec::new();
        s.chars().for_each(|c| weights(c, &mut k));
        k
    };
    let (ka, kb) = (keys(a), keys(b));
    let primary = |k: &[Weight]| k.iter().map(|w| (w.class, w.base)).collect::<Vec<_>>();
    primary(&ka)
        .cmp(&primary(&kb))
        .then_with(|| ka.iter().map(|w| w.accent).cmp(kb.iter().map(|w| w.accent)))
        .then_with(|| ka.iter().map(|w| w.upper).cmp(kb.iter().map(|w| w.upper)))
        .then_with(|| a.cmp(b))
}

#[derive(Clone, Copy)]
struct Weight {
    class: u8,
    base: u32,
    accent: u32,
    upper: bool,
}

/// ICU root's order of the ASCII spaces, punctuation and symbols.
const PUNCTUATION: &str = "\t\n\u{b}\u{c}\r _-,;:!?.'\"()[]{}@*/\\&#%`^+<=>|~$";

fn weights(c: char, out: &mut Vec<Weight>) {
    if let Some(i) = PUNCTUATION.find(c) {
        return out.push(Weight { class: 0, base: i as u32, accent: 0, upper: false });
    }
    if c.is_ascii_digit() {
        return out.push(Weight { class: 1, base: c as u32, accent: 0, upper: false });
    }
    let (letter, second, accent) = unaccent(c);
    if !letter.is_alphabetic() {
        return out.push(Weight { class: 3, base: c as u32, accent: 0, upper: false });
    }
    for (k, letter) in std::iter::once(letter).chain(second).enumerate() {
        let lower = letter.to_lowercase().next().unwrap_or(letter);
        out.push(Weight { class: 2, base: lower as u32, accent: if k == 0 { accent } else { 0 }, upper: letter != lower });
    }
}

/// A Latin letter as ICU's root order sorts it: its base letter (two for æ and ß) and the rank
/// of its secondary weight.
fn unaccent(c: char) -> (char, Option<char>, u32) {
    // (letters, base letters, rank): acute, grave, circumflex, ring, diaeresis, tilde, stroke, cedilla.
    const ACCENTS: [(&str, &str, u32); 8] = [
        ("áéíóúýÁÉÍÓÚÝ", "aeiouyAEIOUY", 1),
        ("àèìòùÀÈÌÒÙ", "aeiouAEIOU", 2),
        ("âêîôûÂÊÎÔÛ", "aeiouAEIOU", 3),
        ("åÅ", "aA", 4),
        ("äëïöüÿÄËÏÖÜ", "aeiouyAEIOU", 5),
        ("ãñõÃÑÕ", "anoANO", 6),
        ("øØłŁ", "oOlL", 7),
        ("çÇ", "cC", 8),
    ];
    for (from, to, rank) in ACCENTS {
        if let Some(i) = from.chars().position(|f| f == c) {
            return (to.chars().nth(i).unwrap_or(c), None, rank);
        }
    }
    // Expansions whose middle secondary weight (DUCET 0110, 0111) outranks every accent's.
    match c {
        'æ' => ('a', Some('e'), 9),
        'Æ' => ('A', Some('E'), 9),
        'ß' => ('s', Some('s'), 10),
        'ẞ' => ('S', Some('S'), 10),
        _ => (c, None, 0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn globs_split_as_grep_splits_them() {
        assert_eq!(split_globs("*.rs *.md"), ["*.rs", "*.md"]);
        assert_eq!(split_globs("*.rs,*.md"), ["*.rs", "*.md"]);
        assert_eq!(split_globs("*.{rs,py}"), ["*.{rs,py}"]);
        assert_eq!(split_globs(" a,,b  c "), ["a", "b", "c"]);
    }

    #[test]
    fn a_glob_with_a_slash_is_anchored_at_the_current_folder() {
        assert_eq!(anchor("deep/*", "src"), "src/deep/*");
        assert_eq!(anchor("/alpha.txt", "src"), "src/alpha.txt");
        assert_eq!(anchor("!src/x/", "a"), "!a/src/x/");
        assert_eq!(anchor("dir/", "a"), "dir/");
        assert_eq!(anchor("*.rs", "a"), "*.rs");
        assert_eq!(anchor("deep/*", ""), "deep/*");
    }

    #[test]
    fn paths_order_as_locale_compare_orders_them() {
        // Captured from Claude Code: equal modification times, ordered by localeCompare.
        let order = ["a b.txt", "a_b.txt", "a-b.txt", "a.b.txt", "a.txt", "a1.txt", "a10.txt", "a2.txt", "aB.txt", "ac.txt", "B.txt", "c.txt", "éa.txt", "eb.txt", "sub\\z.txt", "Z.txt"];
        let mut shuffled = order.to_vec();
        shuffled.reverse();
        shuffled.sort_by(|a, b| locale_cmp(a, b));
        assert_eq!(shuffled, order);
        assert_eq!(locale_cmp("a", "A"), Ordering::Less);
    }

    #[test]
    fn a_wider_corpus_orders_as_node_orders_it() {
        // Sorted by Node 24.13.1's localeCompare (ICU root).
        let order = [
            "a", "A", "a b", "a_b", "a-b", "a,b", "a;b", "a:b", "a!b", "a?b", "a.b", "a'b", "a\"b", "a(b", "a)b", "a[b", "a]b",
            "a{b", "a}b", "a@b", "a*b", "a/b", "a\\b", "a\\B", "a\\b\\c", "a&b", "a#b", "a%b", "a`b", "a^b", "a+b", "a<b", "a=b",
            "a>b", "a|b", "a~b", "a$b", "a0b", "a9b", "aá", "aà", "Àa", "aab", "aAb", "ab", "àb", "aeb", "aEb", "aéb", "aÉb",
            "Assets\\Foo Bar.cs", "Assets\\foo_bar.cs", "Assets\\Foo-Bar.cs", "Assets\\Foo.cs", "Assets\\Foo.cs.meta",
            "Assets\\Foo\\Bar.cs", "Assets\\FooBar.cs", "b", "B", "C:\\v\\x.txt", "C:\\v\\X.txt.meta", "ea", "eA", "Ea", "éa", "n",
            "ñ", "o", "u", "ü", "v", "x1", "X1", "x10", "x2", "zZ", "Zz",
        ];
        let mut shuffled = order.to_vec();
        shuffled.reverse();
        shuffled.sort_by(|a, b| locale_cmp(a, b));
        assert_eq!(shuffled, order);
    }

    #[test]
    fn tied_files_order_as_claude_code_2_1_321_ordered_them() {
        let order = ["æ", "ł", "o", "ø", "p", "s", "ß", "ü", "z", "ω", "а", "Б", "я", "日"].map(|n| format!("C:\\v\\tie2\\{n}.txt"));
        let mut shuffled = order.to_vec();
        shuffled.reverse();
        shuffled.sort_by(|a, b| locale_cmp(a, b));
        assert_eq!(shuffled, order);
    }

    #[test]
    fn strokes_and_ligatures_order_as_node_orders_them() {
        // Sorted by Node 24.13.1's localeCompare (ICU root).
        let order = [
            "ae", "Ae", "AE", "aé", "áe", "æ", "Æ", "aea", "æa", "aeb", "aee", "æe", "l", "ł", "Ł", "la", "ła", "lb", "Łb", "lz", "o",
            "ö", "ø", "oa", "óa", "òa", "ôa", "öa", "õa", "øa", "Øa", "ob", "øb", "oø", "øo", "oz", "p", "ss", "Ss", "SS", "ß", "ssa",
            "ßa", "ssb", "sss", "ßs", "st",
        ];
        let mut shuffled = order.to_vec();
        shuffled.reverse();
        shuffled.sort_by(|a, b| locale_cmp(a, b));
        assert_eq!(shuffled, order);
    }

    #[test]
    fn only_matching_prints_empty_matches_as_rg_does() {
        // rg 15.2.0 -n -o 'x*' on "abc\nxx\n", and Claude Code's text from rg --json alike.
        let mut input = Input::new("x*");
        input.mode = Mode::Content;
        input.only_matching = true;
        let params = Params { pattern: input.pattern.clone(), mode: Mode::Content, ..Params::default() };
        let line = |line, text: &str| GrepLine { line, text: text.to_string(), context: false };
        let file = GrepFile { path: "e.txt".into(), matches: Some(vec![line(1, "abc"), line(2, "xx")]), count: None, binary: None };
        let found = Grep { at: 1, files: vec![file], failed: Vec::new(), cwd: String::new() };
        let place = Place::View { root: PathBuf::from("C:\\v"), here: String::new() };
        let text = content_text(&place, &found, &input, true, false, Some(&only_matcher(&params).unwrap()));
        assert_eq!(text, "1:\n1:\n1:\n1:\n2:xx");
    }

    #[test]
    fn a_file_whose_search_met_a_nul_drops_lines_holding_one_and_ends_with_the_note() {
        // Claude Code 2.1.321 on "needle\0binary\nneedle again\n", whose rg --json lists both lines.
        let input = Input { mode: Mode::Content, ..Input::new("needle") };
        let line = |line, text: &str| GrepLine { line, text: text.to_string(), context: false };
        let binary = Some(nucleus_server::search::Binary { offset: 6, printed: Some(0), ..Default::default() });
        let file = GrepFile { path: "bin/one.bin".into(), matches: Some(vec![line(1, "needle\0binary"), line(2, "needle again")]), count: None, binary };
        let found = Grep { at: 1, files: vec![file], failed: Vec::new(), cwd: String::new() };
        let place = Place::View { root: PathBuf::from("C:\\v"), here: String::new() };
        assert_eq!(content_text(&place, &found, &input, true, false, None), "2:needle again\nbinary file matches (found \"\\0\" byte around offset 6)");
    }

    #[test]
    fn regex_errors_carry_rgs_hints() {
        let error = |pattern: &str| suggest(Compiled::new(&Params { pattern: pattern.into(), ..Params::default() }).err().unwrap());
        // rg 15.2.0's own text for `rg 'a\nb'`.
        assert_eq!(error("a\\nb"), "the literal \"\\n\" is not allowed in a regex\n\nConsider enabling multiline mode with the --multiline flag (or -U for short).\nWhen multiline mode is enabled, new line characters can be matched.");
        assert!(error("(a)\\1").ends_with("error: backreferences are not supported\n\nConsider enabling PCRE2 with the --pcre2 flag, which can handle backreferences\nand look-around."));
    }

    #[test]
    fn a_page_reports_the_limit_only_when_it_cut() {
        let items: Vec<u32> = (0..5).collect();
        assert_eq!(page(&items, Some(3), 0), (vec![0, 1, 2], Some(3)));
        assert_eq!(page(&items, Some(3), 2), (vec![2, 3, 4], None));
        assert_eq!(page(&items, Some(0), 1), (vec![1, 2, 3, 4], None));
        assert_eq!(page(&items, None, 9), (vec![], None));
    }
}
