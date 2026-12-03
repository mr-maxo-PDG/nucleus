//! `merge=union`: a three-way line merge that keeps both sides' lines, and the
//! `.gitattributes` rules that decide which paths get it. It behaves as the `git` program
//! and its manual show; none of it is taken from git's source.

use std::collections::HashMap;

/// A NUL in the first 8000 bytes, the test git uses. Git will not line-merge such a file, so neither does the server.
pub fn is_binary(bytes: &[u8]) -> bool {
    bytes[..bytes.len().min(8000)].contains(&0)
}

/// The union merge of `ours` (the spine) and `theirs` (the arriving change) against `base`.
/// Where both sides changed the same lines, ours come first, then theirs.
/// `None` when any side is binary.
pub fn union_merge(base: &[u8], ours: &[u8], theirs: &[u8]) -> Option<Vec<u8>> {
    if [base, ours, theirs].iter().any(|b| is_binary(b)) {
        return None;
    }
    let (base, ours, theirs) = (split_lines(base), split_lines(ours), split_lines(theirs));
    let mut ids = HashMap::new();
    let mut intern = |lines: &[&[u8]]| -> Vec<usize> {
        lines
            .iter()
            .map(|l| {
                let n = ids.len();
                *ids.entry(l.to_vec()).or_insert(n)
            })
            .collect()
    };
    let (b, o, t) = (intern(&base), intern(&ours), intern(&theirs));

    let mut hunks: Vec<(Hunk, bool)> = diff(&b, &o).into_iter().map(|h| (h, true)).collect();
    hunks.extend(diff(&b, &t).into_iter().map(|h| (h, false)));
    hunks.sort_by_key(|(h, ours)| (h.a0, h.a1, !*ours));

    let mut segs = Vec::new();
    // Base lines before `at` are placed; `shift_*` maps a base index to each side's past it.
    let (mut at, mut shift_o, mut shift_t) = (0usize, 0isize, 0isize);
    let mut i = 0;
    while i < hunks.len() {
        // Hunks that overlap or touch form one region; one side alone takes that side.
        let (start, mut end, mut sides) = (hunks[i].0.a0, hunks[i].0.a1, [false; 2]);
        let mut j = i;
        while j < hunks.len() && (j == i || hunks[j].0.a0 <= end) {
            end = end.max(hunks[j].0.a1);
            sides[usize::from(hunks[j].1)] = true;
            j += 1;
        }
        segs.push(Seg::Same(base[at..start].to_vec()));
        let (mut next_o, mut next_t) = (shift_o, shift_t);
        for (h, is_ours) in &hunks[i..j] {
            let delta = (h.b1 as isize - h.b0 as isize) - (h.a1 as isize - h.a0 as isize);
            if *is_ours {
                next_o += delta
            } else {
                next_t += delta
            }
        }
        let o_range = (start as isize + shift_o) as usize..(end as isize + next_o) as usize;
        let t_range = (start as isize + shift_t) as usize..(end as isize + next_t) as usize;
        let (ours_changed, theirs_changed) = (sides[1], sides[0]);
        if !theirs_changed || (ours_changed && o[o_range.clone()] == t[t_range.clone()]) {
            segs.push(Seg::Clean(ours[o_range].to_vec()));
        } else if !ours_changed {
            segs.push(Seg::Clean(theirs[t_range].to_vec()));
        } else {
            // Within a conflict, lines both versions share stay single.
            let (o_part, t_part) = (&ours[o_range.clone()], &theirs[t_range.clone()]);
            let mut done = (0, 0);
            for h in diff(&o[o_range.clone()], &t[t_range]) {
                segs.push(Seg::Same(o_part[done.0..h.a0].to_vec()));
                let (o_side, t_side) = (o_part[h.a0..h.a1].to_vec(), t_part[h.b0..h.b1].to_vec());
                segs.push(Seg::Both(o_side, t_side, o_range.start + h.a0));
                done = (h.a1, h.b1);
            }
            segs.push(Seg::Same(o_part[done.0..].to_vec()));
        }
        (at, shift_o, shift_t) = (end, next_o, next_t);
        i = j;
    }
    segs.push(Seg::Same(base[at..].to_vec()));

    let mut out = Vec::new();
    for seg in join_conflicts(segs) {
        match seg {
            Seg::Same(lines) | Seg::Clean(lines) => out.extend(lines.concat()),
            Seg::Both(o_side, t_side, o_start) => {
                // Git ends an unterminated ours side even with nothing of theirs after it, with
                // CRLF only if base's first line has one and so does ours's line before the
                // conflict, or, at the top of the file, neither side's first line ends in LF.
                let crlf = ends(base.first()) == Some(true)
                    && match o_start.checked_sub(1) {
                        Some(before) => ends(Some(&ours[before])) == Some(true),
                        None => ends(o_side.first()) != Some(false) && ends(t_side.first()) != Some(false),
                    };
                let o_side = o_side.concat();
                let unterminated = !o_side.is_empty() && !o_side.ends_with(b"\n");
                out.extend(o_side);
                if unterminated {
                    out.extend_from_slice(if crlf { b"\r\n" } else { b"\n" });
                }
                out.extend(t_side.concat());
            }
        }
    }
    Some(out)
}

/// `Some(true)` for a line ending in CRLF, `Some(false)` in a bare LF, `None` for no ending.
fn ends(line: Option<&&[u8]>) -> Option<bool> {
    let line = line?;
    line.ends_with(b"\n").then(|| line.ends_with(b"\r\n"))
}

/// A stretch of the merged file.
enum Seg<'a> {
    /// The same on every side that has it.
    Same(Vec<&'a [u8]>),
    /// One side's change, or the same change on both.
    Clean(Vec<&'a [u8]>),
    /// Ours and theirs differ here: both are kept, ours first. Then where ours's side starts in ours.
    Both(Vec<&'a [u8]>, Vec<&'a [u8]>, usize),
}

/// Two conflicts with nothing between them but shared lines become one, shared lines on
/// both sides, unless those lines are four or more and one has a letter or digit: that is
/// where `git merge-file` keeps two conflicts apart.
fn join_conflicts(segs: Vec<Seg<'_>>) -> Vec<Seg<'_>> {
    let mut out: Vec<Seg> = Vec::new();
    for seg in segs {
        match seg {
            Seg::Same(lines) if lines.is_empty() => {}
            Seg::Same(lines) => match out.last_mut() {
                Some(Seg::Same(prev)) => prev.extend(lines),
                _ => out.push(Seg::Same(lines)),
            },
            Seg::Both(o, t, start) => {
                let gap = match out.as_slice() {
                    [.., Seg::Both(..)] => Some(0),
                    [.., Seg::Both(..), Seg::Same(gap)]
                        if gap.len() <= 3 || !gap.iter().any(|l| l.iter().any(u8::is_ascii_alphanumeric)) =>
                    {
                        Some(1)
                    }
                    _ => None,
                };
                let gap = gap.map(|pops| match pops {
                    1 => match out.pop() {
                        Some(Seg::Same(lines)) => lines,
                        _ => Vec::new(),
                    },
                    _ => Vec::new(),
                });
                match (gap, out.last_mut()) {
                    (Some(gap), Some(Seg::Both(po, pt, _))) => {
                        po.extend(gap.iter().copied().chain(o));
                        pt.extend(gap.into_iter().chain(t));
                    }
                    _ => out.push(Seg::Both(o, t, start)),
                }
            }
            clean => out.push(clean),
        }
    }
    out
}

/// Lines with their `\n`; the last may lack one.
fn split_lines(bytes: &[u8]) -> Vec<&[u8]> {
    bytes.split_inclusive(|&b| b == b'\n').collect()
}

/// `a[a0..a1]` became `b[b0..b1]`.
#[derive(Clone, Copy, Debug)]
struct Hunk {
    a0: usize,
    a1: usize,
    b0: usize,
    b1: usize,
}

/// Past this many edits on one side of a split the search stops looking for a shortest
/// script: its time grows with the product of length and edits, and input is untrusted.
const MAX_COST: usize = 4096;

/// A line diff from `a` to `b` placed as git places its changes.
fn diff(a: &[usize], b: &[usize]) -> Vec<Hunk> {
    let (mut keep_a, mut keep_b) = shortest_script(a, b);
    // Each side's changes slide to the lowest place they can, then to where they line up with
    // a change on the other side; both sides first, as one side's place depends on the other's.
    slide(a, &mut keep_a, &keep_b, false);
    slide(b, &mut keep_b, &keep_a, false);
    for _ in 0..3 {
        slide(b, &mut keep_b, &keep_a, true);
        slide(a, &mut keep_a, &keep_b, true);
    }
    let mut hunks = Vec::new();
    let (mut i, mut j) = (0, 0);
    while i < a.len() || j < b.len() {
        if i < a.len() && j < b.len() && keep_a[i] && keep_b[j] {
            (i, j) = (i + 1, j + 1);
            continue;
        }
        let (a0, b0) = (i, j);
        while i < a.len() && !keep_a[i] {
            i += 1;
        }
        while j < b.len() && !keep_b[j] {
            j += 1;
        }
        hunks.push(Hunk { a0, a1: i, b0, b1: j });
    }
    hunks
}

/// Which lines of `a` and `b` a shortest edit script keeps: Myers' (1986) linear-space
/// search, splitting each stretch where the forward and backward searches meet.
fn shortest_script(a: &[usize], b: &[usize]) -> (Vec<bool>, Vec<bool>) {
    let (mut keep_a, mut keep_b) = (vec![false; a.len()], vec![false; b.len()]);
    let mut todo = vec![(0, a.len(), 0, b.len())];
    while let Some((mut a0, mut a1, mut b0, mut b1)) = todo.pop() {
        while a0 < a1 && b0 < b1 && a[a0] == b[b0] {
            (keep_a[a0], keep_b[b0]) = (true, true);
            (a0, b0) = (a0 + 1, b0 + 1);
        }
        while a0 < a1 && b0 < b1 && a[a1 - 1] == b[b1 - 1] {
            (a1, b1) = (a1 - 1, b1 - 1);
            (keep_a[a1], keep_b[b1]) = (true, true);
        }
        if a0 == a1 || b0 == b1 {
            continue;
        }
        // One line against several: git keeps its first match, where the split could land on a later one.
        if a1 - a0 == 1 || b1 - b0 == 1 {
            let found = if a1 - a0 == 1 {
                (b0..b1).find(|&j| b[j] == a[a0]).map(|j| (a0, j))
            } else {
                (a0..a1).find(|&i| a[i] == b[b0]).map(|i| (i, b0))
            };
            if let Some((i, j)) = found {
                (keep_a[i], keep_b[j]) = (true, true);
            }
            continue;
        }
        let (x, y) = meet(a, b, a0, a1, b0, b1);
        // A corner would split nothing off; leave the stretch as one change instead.
        if (x, y) == (a0, b0) || (x, y) == (a1, b1) {
            continue;
        }
        todo.push((x, a1, y, b1));
        todo.push((a0, x, b0, y));
    }
    (keep_a, keep_b)
}

/// Where a shortest path through `a[a0..a1]` and `b[b0..b1]` crosses the middle: the forward
/// search's furthest point on the diagonal (x - y) where it first meets the backward search.
/// Both ends must already differ. Past `MAX_COST` edits it settles for the forward point
/// that has come furthest, which keeps the result a valid script though not a shortest one.
fn meet(a: &[usize], b: &[usize], a0: usize, a1: usize, b0: usize, b1: usize) -> (usize, usize) {
    let (a0, a1, b0, b1) = (a0 as isize, a1 as isize, b0 as isize, b1 as isize);
    let (kmin, kmax) = (a0 - b1, a1 - b0);
    // Diagonal k lives at index k - kmin + 1, with a spare slot past each end.
    let slot = |k: isize| (k - kmin + 1) as usize;
    let (far, near) = (isize::MAX / 2, -1isize);
    let mut fwd = vec![near; (kmax - kmin + 3) as usize];
    let mut bwd = vec![far; (kmax - kmin + 3) as usize];
    let (fmid, bmid) = (a0 - b0, a1 - b1);
    fwd[slot(fmid)] = a0;
    bwd[slot(bmid)] = a1;
    let (mut fmin, mut fmax, mut bmin, mut bmax) = (fmid, fmid, bmid, bmid);
    let odd = (fmid - bmid) % 2 != 0;
    for cost in 1.. {
        // Each pass reaches one diagonal further out, or falls back one at the box's edge.
        if fmin > kmin { fmin -= 1; fwd[slot(fmin - 1)] = near } else { fmin += 1 }
        if fmax < kmax { fmax += 1; fwd[slot(fmax + 1)] = near } else { fmax -= 1 }
        let mut k = fmax;
        while k >= fmin {
            let (l, r) = (fwd[slot(k - 1)], fwd[slot(k + 1)]);
            let mut x = if l >= r { l + 1 } else { r };
            x = x.min(a1).min(b1 + k);
            let mut y = x - k;
            while x < a1 && y < b1 && a[x as usize] == b[y as usize] {
                (x, y) = (x + 1, y + 1);
            }
            fwd[slot(k)] = x;
            if odd && (bmin..=bmax).contains(&k) && bwd[slot(k)] <= x {
                return (x as usize, y as usize);
            }
            k -= 2;
        }
        if bmin > kmin { bmin -= 1; bwd[slot(bmin - 1)] = far } else { bmin += 1 }
        if bmax < kmax { bmax += 1; bwd[slot(bmax + 1)] = far } else { bmax -= 1 }
        let mut k = bmax;
        while k >= bmin {
            let (l, r) = (bwd[slot(k - 1)], bwd[slot(k + 1)]);
            let mut x = if l < r { l } else { r - 1 };
            x = x.max(a0).max(b0 + k);
            let mut y = x - k;
            while x > a0 && y > b0 && a[x as usize - 1] == b[y as usize - 1] {
                (x, y) = (x - 1, y - 1);
            }
            bwd[slot(k)] = x;
            if !odd && (fmin..=fmax).contains(&k) && fwd[slot(k)] >= x {
                return (fwd[slot(k)] as usize, (fwd[slot(k)] - k) as usize);
            }
            k -= 2;
        }
        if cost >= MAX_COST {
            let best = (fmin..=fmax).step_by(2).max_by_key(|&k| 2 * fwd[slot(k)] - k).unwrap_or(fmid);
            return (fwd[slot(best)] as usize, (fwd[slot(best)] - best) as usize);
        }
    }
    unreachable!("the searches meet within a1 - a0 + b1 - b0 passes")
}

/// Moves each run of changed lines of `x` (not `keep`) as one block, merging with runs it
/// meets: down as far as it goes, or with `line_up`, to the lowest place where the other
/// side (`other`) also has a change, if there is one.
fn slide(x: &[usize], keep: &mut [bool], other: &[bool], line_up: bool) {
    let n = x.len();
    // Where the other side's j-th kept line is, and whether a change sits just before it.
    let other_kept: Vec<usize> = (0..other.len()).filter(|&i| other[i]).collect();
    let change_before = |j: usize| -> bool {
        let at = other_kept.get(j).copied().unwrap_or(other.len());
        at > 0 && !other[at - 1]
    };
    let mut i = 0;
    while i < n {
        if keep[i] {
            i += 1;
            continue;
        }
        let (mut s, mut e) = (i, i);
        while e < n && !keep[e] {
            e += 1;
        }
        while s > 0 && x[s - 1] == x[e - 1] {
            (keep[s - 1], keep[e - 1]) = (false, true);
            (s, e) = (s - 1, e - 1);
            while s > 0 && !keep[s - 1] {
                s -= 1;
            }
        }
        let mut lined_up = None;
        loop {
            let kept_before = keep[..s].iter().filter(|&&k| k).count();
            if change_before(kept_before) {
                lined_up = Some(e);
            }
            if e < n && x[s] == x[e] {
                (keep[s], keep[e]) = (true, false);
                (s, e) = (s + 1, e + 1);
                if e < n && !keep[e] {
                    // Grown by a run below: the places above no longer fit the block.
                    lined_up = None;
                    while e < n && !keep[e] {
                        e += 1;
                    }
                }
            } else {
                break;
            }
        }
        if let (true, Some(target)) = (line_up, lined_up) {
            while e > target {
                (keep[s - 1], keep[e - 1]) = (false, true);
                (s, e) = (s - 1, e - 1);
            }
        }
        i = e;
    }
}

/// The executable bit of a union-merged file: the side that changed it from `base`'s
/// (`None`: no base). `None` where both sides set it differently, as git stops there.
pub fn merged_executable(base: Option<bool>, ours: bool, theirs: bool) -> Option<bool> {
    match base {
        Some(b) if theirs == b => Some(ours),
        Some(b) if ours == b => Some(theirs),
        _ if ours == theirs => Some(ours),
        _ => None,
    }
}

// ---- .gitattributes ----

/// An attribute's state for a path: `text`, `-text`, `!text`, `text=auto`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Value {
    Set,
    Unset,
    Unspecified,
    Is(String),
}

#[derive(Clone, Debug)]
struct Assign {
    name: String,
    value: Value,
}

#[derive(Clone, Debug)]
struct Rule {
    /// As the file spells it.
    pattern: String,
    assigns: Vec<Assign>,
}

const BLANK: &[char] = &[' ', '\t', '\r', '\n'];

fn parse_assigns(rest: &str) -> Vec<Assign> {
    rest.split(BLANK)
        .filter(|s| !s.is_empty())
        .map(|token| {
            if let Some(name) = token.strip_prefix('-') {
                Assign { name: name.into(), value: Value::Unset }
            } else if let Some(name) = token.strip_prefix('!') {
                Assign { name: name.into(), value: Value::Unspecified }
            } else if let Some((name, value)) = token.split_once('=') {
                Assign { name: name.into(), value: Value::Is(value.into()) }
            } else {
                Assign { name: token.into(), value: Value::Set }
            }
        })
        .collect()
}

/// A C-quoted pattern (`"a b"`); returns it and the rest of the line.
fn unquote(line: &str) -> Option<(String, &str)> {
    let mut out = Vec::new();
    let bytes = line.as_bytes();
    let mut i = 1;
    while i < bytes.len() {
        match bytes[i] {
            b'"' => return Some((String::from_utf8(out).ok()?, &line[i + 1..])),
            b'\\' => {
                i += 1;
                let c = *bytes.get(i)?;
                match c {
                    b'a' => out.push(7),
                    b'b' => out.push(8),
                    b'f' => out.push(12),
                    b'n' => out.push(b'\n'),
                    b'r' => out.push(b'\r'),
                    b't' => out.push(b'\t'),
                    b'v' => out.push(11),
                    b'\\' | b'"' => out.push(c),
                    b'0'..=b'3' => {
                        let digits = bytes.get(i..i + 3)?;
                        if !digits.iter().all(|d| (b'0'..=b'7').contains(d)) {
                            return None;
                        }
                        out.push((digits[0] - b'0') * 64 + (digits[1] - b'0') * 8 + (digits[2] - b'0'));
                        i += 2;
                    }
                    _ => return None,
                }
            }
            c => out.push(c),
        }
        i += 1;
    }
    None
}

/// Rules and `[attr]` macros from one file. Macros count only from the top-level file.
fn parse_attributes(text: &str, top_level: bool, macros: &mut HashMap<String, Vec<Assign>>) -> Vec<Rule> {
    let mut rules = Vec::new();
    for raw in text.lines() {
        let line = raw.trim_start_matches(BLANK);
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (pattern, rest) = if line.starts_with('"') {
            match unquote(line) {
                Some(parsed) => parsed,
                None => continue,
            }
        } else {
            let end = line.find(BLANK).unwrap_or(line.len());
            (line[..end].to_string(), &line[end..])
        };
        if let Some(name) = pattern.strip_prefix("[attr]") {
            if top_level {
                macros.insert(name.to_string(), parse_assigns(rest));
            }
            continue;
        }
        // Git ignores negative patterns in attributes, and a trailing slash matches folders only.
        if pattern.starts_with('!') || pattern.ends_with('/') || pattern.is_empty() {
            continue;
        }
        rules.push(Rule { pattern, assigns: parse_assigns(rest) });
    }
    rules
}

impl Rule {
    /// Whether the rule, from the `.gitattributes` in folder `dir` ("" for the root), applies
    /// to `path`, as `git check-attr` decides it. `flags`: `WM_CASEFOLD` or 0.
    fn matches(&self, path: &str, dir: &str, flags: u32) -> bool {
        let rel = if dir.is_empty() { path } else { &path[dir.len() + 1..] };
        let pattern = self.pattern.as_bytes();
        // A pattern with a slash is matched against the whole path below `dir`, else
        // against the last component at any depth.
        let (pattern, text) = if pattern.contains(&b'/') {
            (pattern.strip_prefix(b"/").unwrap_or(pattern), rel)
        } else {
            (pattern, rel.rsplit('/').next().unwrap_or(rel))
        };
        let (literal, glob) = split_literal(pattern);
        prefix_then_wildmatch(literal, glob, text.as_bytes(), flags | WM_PATHNAME)
    }
}

/// Reads `.gitattributes` files through `load` (path -> contents, `None` if absent),
/// each once, and answers what attributes a path has.
pub struct GitAttributes {
    files: HashMap<String, Vec<Rule>>,
    macros: HashMap<String, Vec<Assign>>,
    /// `WM_CASEFOLD` where git runs with `core.ignorecase=true`, else 0.
    flags: u32,
}

impl Default for GitAttributes {
    fn default() -> Self {
        let mut macros = HashMap::new();
        macros.insert("binary".to_string(), parse_assigns("-diff -merge -text"));
        Self { files: HashMap::new(), macros, flags: 0 }
    }
}

impl GitAttributes {
    pub fn new() -> Self {
        Self::default()
    }

    /// Patterns match as git's do under `core.ignorecase=true`, the default on Windows.
    pub fn ignoring_case() -> Self {
        Self { flags: WM_CASEFOLD, ..Self::default() }
    }

    pub fn merge_is_union<E>(
        &mut self,
        path: &str,
        load: &mut dyn FnMut(&str) -> Result<Option<Vec<u8>>, E>,
    ) -> Result<bool, E> {
        Ok(self.values(path, load)?.get("merge") == Some(&Value::Is("union".into())))
    }

    /// Every attribute some rule gives `path`; one no rule mentions is absent.
    pub fn values<E>(
        &mut self,
        path: &str,
        load: &mut dyn FnMut(&str) -> Result<Option<Vec<u8>>, E>,
    ) -> Result<HashMap<String, Value>, E> {
        let mut dirs = vec![String::new()];
        for (slash, _) in path.match_indices('/') {
            dirs.push(path[..slash].to_string());
        }
        for dir in &dirs {
            if !self.files.contains_key(dir) {
                let file = if dir.is_empty() { ".gitattributes".to_string() } else { format!("{dir}/.gitattributes") };
                let text = load(&file)?.map(|b| String::from_utf8_lossy(&b).into_owned()).unwrap_or_default();
                let rules = parse_attributes(&text, dir.is_empty(), &mut self.macros);
                self.files.insert(dir.clone(), rules);
            }
        }
        // As git does: deepest file first, last line first, and the first value found wins.
        let mut values: HashMap<String, Value> = HashMap::new();
        for dir in dirs.iter().rev() {
            for rule in self.files[dir].iter().rev() {
                if rule.matches(path, dir, self.flags) {
                    fill(&rule.assigns, &self.macros, &mut values, 0);
                }
            }
        }
        Ok(values)
    }
}

fn fill(assigns: &[Assign], macros: &HashMap<String, Vec<Assign>>, values: &mut HashMap<String, Value>, depth: usize) {
    for a in assigns.iter().rev() {
        if values.contains_key(&a.name) {
            continue;
        }
        values.insert(a.name.clone(), a.value.clone());
        if a.value == Value::Set && depth < 16 {
            if let Some(expansion) = macros.get(&a.name) {
                fill(expansion, macros, values, depth + 1);
            }
        }
    }
}

/// ASCII letters match in either case; nothing else folds.
pub const WM_CASEFOLD: u32 = 1;
/// `*`, `?` and classes stop at `/`, and `**` crosses folders.
pub const WM_PATHNAME: u32 = 2;

/// Whether `text` matches the glob `pattern` as git's ignore and attribute patterns match.
pub fn wildmatch(pattern: &[u8], text: &[u8], flags: u32) -> bool {
    let Some(glob) = Glob::parse(pattern, flags) else { return false };
    let mut seen = vec![false; (glob.parts.len() + 1) * (text.len() + 1)];
    glob.at(0, text, 0, &mut seen)
}

/// The leading run of `pattern` with no glob character in it, and the rest. Git compares
/// that run as a plain (case-folded) string before globbing the rest, which is observable:
/// `x**/y` matches `xa/b/y` because the rest, `**/y`, starts a path for `**`'s purposes.
pub fn split_literal(pattern: &[u8]) -> (&[u8], &[u8]) {
    let end = pattern.iter().position(|b| matches!(b, b'*' | b'?' | b'[' | b'\\')).unwrap_or(pattern.len());
    pattern.split_at(end)
}

/// Whether `text` starts with `literal`, then the rest matches `glob`.
pub fn prefix_then_wildmatch(literal: &[u8], glob: &[u8], text: &[u8], flags: u32) -> bool {
    if text.len() < literal.len() {
        return false;
    }
    let (head, tail) = text.split_at(literal.len());
    let same = if flags & WM_CASEFOLD != 0 { head.eq_ignore_ascii_case(literal) } else { head == literal };
    same && if glob.is_empty() { tail.is_empty() } else { wildmatch(glob, tail, flags) }
}

#[derive(Debug)]
enum Part {
    /// Unescaped: folds on both sides under `WM_CASEFOLD`.
    Lit(u8),
    /// Escaped: compared with the folded text byte but not folded itself, as git does.
    Esc(u8),
    Any,
    /// Never crosses `/` under `WM_PATHNAME`.
    Star,
    /// `**` after a slash (or at the start) and before a slash or the end: crosses `/`.
    /// `skip`: it may also match nothing together with the unescaped `/` after it.
    Deep { skip: bool },
    Class { negate: bool, items: Vec<Item> },
}

#[derive(Debug)]
enum Item {
    Byte(u8),
    Range(u8, u8),
    /// `bool`: `[:upper:]` or `[:lower:]`, which mean any letter under `WM_CASEFOLD`.
    Named(fn(u8) -> bool, bool),
}

struct Glob {
    parts: Vec<Part>,
    flags: u32,
}

fn named_class(name: &[u8]) -> Option<fn(u8) -> bool> {
    Some(match name {
        b"alnum" => |c: u8| c.is_ascii_alphanumeric(),
        b"alpha" => |c: u8| c.is_ascii_alphabetic(),
        b"blank" => |c: u8| c == b' ' || c == b'\t',
        b"cntrl" => |c: u8| c.is_ascii_control(),
        b"digit" => |c: u8| c.is_ascii_digit(),
        b"graph" => |c: u8| c.is_ascii_graphic(),
        b"lower" => |c: u8| c.is_ascii_lowercase(),
        b"print" => |c: u8| c.is_ascii_graphic() || c == b' ',
        b"punct" => |c: u8| c.is_ascii_punctuation(),
        b"space" => |c: u8| matches!(c, b' ' | b'\t' | b'\n' | 11 | 12 | b'\r'),
        b"upper" => |c: u8| c.is_ascii_uppercase(),
        b"xdigit" => |c: u8| c.is_ascii_hexdigit(),
        _ => return None,
    })
}

impl Glob {
    /// `None` for a pattern that can match nothing: a dangling `\`, an unclosed `[`, or an
    /// unknown `[:name:]`.
    fn parse(p: &[u8], flags: u32) -> Option<Self> {
        let mut parts = Vec::new();
        let mut i = 0;
        while i < p.len() {
            match p[i] {
                b'\\' => {
                    parts.push(Part::Esc(*p.get(i + 1)?));
                    i += 2;
                }
                b'?' => {
                    parts.push(Part::Any);
                    i += 1;
                }
                b'*' => {
                    let run = p[i..].iter().take_while(|&&b| b == b'*').count();
                    let after = &p[i + run..];
                    let slash_before = matches!(parts.last(), None | Some(Part::Lit(b'/') | Part::Esc(b'/')));
                    let slash_after = after.is_empty() || after[0] == b'/' || after.starts_with(b"\\/");
                    let deep = run >= 2 && flags & WM_PATHNAME != 0 && slash_before && slash_after;
                    parts.push(if deep { Part::Deep { skip: after.first() == Some(&b'/') } } else { Part::Star });
                    i += run;
                }
                b'[' => {
                    let (part, next) = Self::class(p, i + 1)?;
                    parts.push(part);
                    i = next;
                }
                c => {
                    parts.push(Part::Lit(c));
                    i += 1;
                }
            }
        }
        Some(Self { parts, flags })
    }

    /// The class whose body starts at `i`, and the index after its `]`.
    fn class(p: &[u8], mut i: usize) -> Option<(Part, usize)> {
        let negate = matches!(p.get(i), Some(b'!' | b'^'));
        if negate {
            i += 1;
        }
        let mut items = Vec::new();
        let mut first = true;
        loop {
            let c = *p.get(i)?;
            if c == b']' && !first {
                return Some((Part::Class { negate, items }, i + 1));
            }
            first = false;
            if c == b'[' && p.get(i + 1) == Some(&b':') {
                // `[:name:]`; without the closing `:]` the `[` is an ordinary member.
                if let Some(len) = p[i + 2..].windows(2).position(|w| w == b":]") {
                    let name = &p[i + 2..i + 2 + len];
                    items.push(Item::Named(named_class(name)?, name == b"upper" || name == b"lower"));
                    i += 2 + len + 2;
                    continue;
                }
            }
            let (lo, next) = if c == b'\\' { (*p.get(i + 1)?, i + 2) } else { (c, i + 1) };
            i = next;
            if p.get(i) == Some(&b'-') && p.get(i + 1).is_some_and(|&b| b != b']') {
                let (hi, next) = if p[i + 1] == b'\\' { (*p.get(i + 2)?, i + 3) } else { (p[i + 1], i + 2) };
                items.push(Item::Range(lo, hi));
                i = next;
            } else {
                items.push(Item::Byte(lo));
            }
        }
    }

    fn fold(&self) -> bool {
        self.flags & WM_CASEFOLD != 0
    }

    fn pathname(&self) -> bool {
        self.flags & WM_PATHNAME != 0
    }

    fn one(&self, part: &Part, t: u8) -> bool {
        let lower = if self.fold() { t.to_ascii_lowercase() } else { t };
        match part {
            Part::Lit(c) => if self.fold() { c.eq_ignore_ascii_case(&t) } else { *c == t },
            Part::Esc(c) => *c == lower,
            Part::Any => !(self.pathname() && t == b'/'),
            Part::Class { negate, items } => {
                if self.pathname() && t == b'/' {
                    return false;
                }
                let upper = lower.to_ascii_uppercase();
                let hit = items.iter().any(|item| match *item {
                    // A reversed range still holds its first byte, as git's do.
                    Item::Range(lo, hi) => {
                        lower == lo || (lo..=hi).contains(&lower) || (self.fold() && (lo..=hi).contains(&upper))
                    }
                    Item::Byte(c) => c == lower,
                    Item::Named(f, case) => f(lower) || (case && self.fold() && lower.is_ascii_alphabetic()),
                });
                hit != *negate
            }
            Part::Star | Part::Deep { .. } => unreachable!("stars are matched in `at`"),
        }
    }

    /// Whether `parts[k..]` matches `text[t..]`. `seen` marks (k, t) pairs already found
    /// not to match, which keeps runs of stars polynomial.
    fn at(&self, mut k: usize, text: &[u8], mut t: usize, seen: &mut [bool]) -> bool {
        loop {
            let Some(part) = self.parts.get(k) else { return t == text.len() };
            let slot = k * (text.len() + 1) + t;
            match part {
                Part::Star | Part::Deep { .. } => {
                    if seen[slot] {
                        return false;
                    }
                    let deep = !matches!(part, Part::Star) || !self.pathname();
                    if let Part::Deep { skip: true } = part {
                        if self.at(k + 2, text, t, seen) {
                            return true;
                        }
                    }
                    let mut end = t;
                    loop {
                        if self.at(k + 1, text, end, seen) {
                            return true;
                        }
                        if end == text.len() || (!deep && text[end] == b'/') {
                            break;
                        }
                        end += 1;
                    }
                    seen[slot] = true;
                    return false;
                }
                _ => {
                    if t == text.len() || !self.one(part, text[t]) {
                        return false;
                    }
                    k += 1;
                    t += 1;
                }
            }
        }
    }
}
