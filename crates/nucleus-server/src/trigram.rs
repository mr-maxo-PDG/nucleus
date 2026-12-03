//! Trigram index over ASCII-folded text: a regex's HIR gives a boolean query of trigrams that
//! every file holding a match must contain. It only narrows the files the real matcher runs on.
//! Ported from Google codesearch `index/regexp.go` (BSD-3-Clause, `licenses/codesearch-BSD-3-Clause.txt`).

use regex_syntax::hir::{Class, Hir, HirKind};
use std::collections::{BTreeSet, HashMap};

const MAX_EXACT: usize = 7;
const MAX_SET: usize = 20;
const MAX_CLASS: usize = 100;

type Set = BTreeSet<Vec<u8>>;

/// Folding is per byte, so a literal's folded form is a substring of the folded text, which
/// makes one index serve case-sensitive and case-insensitive searches.
pub fn fold(b: u8) -> u8 {
    b.to_ascii_lowercase()
}

fn key(t: &[u8]) -> u32 {
    (u32::from(fold(t[0])) << 16) | (u32::from(fold(t[1])) << 8) | u32::from(fold(t[2]))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Query {
    All,
    Nothing,
    Tri(u32),
    And(Vec<Query>),
    Or(Vec<Query>),
}

impl Query {
    pub fn and(self, other: Query) -> Query {
        match (self, other) {
            (Query::Nothing, _) | (_, Query::Nothing) => Query::Nothing,
            (Query::All, q) | (q, Query::All) => q,
            (Query::And(mut a), Query::And(b)) => {
                a.extend(b);
                Query::And(a)
            }
            (Query::And(mut a), q) | (q, Query::And(mut a)) => {
                a.push(q);
                Query::And(a)
            }
            (a, b) => Query::And(vec![a, b]),
        }
    }

    pub fn or(self, other: Query) -> Query {
        match (self, other) {
            (Query::All, _) | (_, Query::All) => Query::All,
            (Query::Nothing, q) | (q, Query::Nothing) => q,
            (Query::Or(mut a), Query::Or(b)) => {
                a.extend(b);
                Query::Or(a)
            }
            (Query::Or(mut a), q) | (q, Query::Or(mut a)) => {
                a.push(q);
                Query::Or(a)
            }
            (a, b) => Query::Or(vec![a, b]),
        }
    }

    /// What every file holding a match of `hir` contains.
    pub fn from_hir(hir: &Hir) -> Query {
        let mut info = analyze(hir);
        info.simplify(true);
        info.add_exact();
        info.q
    }
}

/// The AND of `s`'s trigrams; a string shorter than three bytes constrains nothing.
fn string_query(s: &[u8]) -> Query {
    let mut keys: Vec<u32> = s.windows(3).map(key).collect();
    keys.sort_unstable();
    keys.dedup();
    keys.into_iter().fold(Query::All, |q, k| q.and(Query::Tri(k)))
}

/// One of `set` occurs in the text. An empty set means no match is possible.
fn set_query(set: &Set) -> Query {
    set.iter().fold(Query::Nothing, |q, s| q.or(string_query(s)))
}

/// Codesearch's regexpInfo. `exact`, when known, is every string the node matches; otherwise
/// every match starts with one of `prefix` and ends with one of `suffix`. All strings are folded.
#[derive(Clone, Debug)]
struct Info {
    can_empty: bool,
    exact: Option<Set>,
    prefix: Set,
    suffix: Set,
    q: Query,
}

fn single(s: &[u8]) -> Set {
    let mut set = Set::new();
    set.insert(s.iter().map(|&b| fold(b)).collect());
    set
}

impl Info {
    fn exact(set: Set) -> Info {
        let can_empty = set.contains(&Vec::new());
        Info { can_empty, exact: Some(set), prefix: Set::new(), suffix: Set::new(), q: Query::All }
    }

    fn any_char() -> Info {
        Info { can_empty: false, exact: None, prefix: single(b""), suffix: single(b""), q: Query::All }
    }

    fn any_match() -> Info {
        Info { can_empty: true, ..Info::any_char() }
    }

    fn starts(&self) -> &Set {
        self.exact.as_ref().unwrap_or(&self.prefix)
    }

    fn ends(&self) -> &Set {
        self.exact.as_ref().unwrap_or(&self.suffix)
    }

    fn add_exact(&mut self) {
        if let Some(exact) = &self.exact {
            self.q = std::mem::replace(&mut self.q, Query::All).and(set_query(exact));
        }
    }

    fn simplify(&mut self, force: bool) {
        if let Some(exact) = &self.exact {
            let min = exact.iter().map(Vec::len).min().unwrap_or(0);
            if exact.len() > MAX_EXACT || (force && min >= 3) {
                self.add_exact();
                let exact = self.exact.take().unwrap();
                for s in exact {
                    if s.len() < 3 {
                        self.prefix.insert(s.clone());
                        self.suffix.insert(s);
                    } else {
                        self.prefix.insert(s[..2].to_vec());
                        self.suffix.insert(s[s.len() - 2..].to_vec());
                    }
                }
            }
        }
        if self.exact.is_none() {
            let prefix = std::mem::take(&mut self.prefix);
            self.prefix = self.simplify_set(prefix, false);
            let suffix = std::mem::take(&mut self.suffix);
            self.suffix = self.simplify_set(suffix, true);
        }
    }

    /// Moves what a big set says into the query, then keeps only short ends of its strings.
    fn simplify_set(&mut self, set: Set, suffix: bool) -> Set {
        self.q = std::mem::replace(&mut self.q, Query::All).and(set_query(&set));
        let mut n = 2;
        let mut set = set;
        loop {
            set = set
                .into_iter()
                .map(|s| if s.len() <= n { s } else if suffix { s[s.len() - n..].to_vec() } else { s[..n].to_vec() })
                .collect();
            if set.len() <= MAX_SET || n == 0 {
                return set;
            }
            n -= 1;
        }
    }
}

fn cross(a: &Set, b: &Set) -> Set {
    let mut out = Set::new();
    for x in a {
        for y in b {
            let mut s = x.clone();
            s.extend_from_slice(y);
            out.insert(s);
        }
    }
    out
}

fn concat(x: Info, y: Info) -> Info {
    let mut xy = Info {
        can_empty: x.can_empty && y.can_empty,
        exact: None,
        prefix: Set::new(),
        suffix: Set::new(),
        q: x.q.clone().and(y.q.clone()),
    };
    match (&x.exact, &y.exact) {
        (Some(ex), Some(ey)) => xy.exact = Some(cross(ex, ey)),
        _ => {
            xy.prefix = match &x.exact {
                Some(ex) if y.can_empty => cross(ex, &y.prefix).union(ex).cloned().collect(),
                Some(ex) => cross(ex, &y.prefix),
                None if x.can_empty => x.prefix.union(y.starts()).cloned().collect(),
                None => x.prefix.clone(),
            };
            xy.suffix = match &y.exact {
                Some(ey) if x.can_empty => cross(&x.suffix, ey).union(ey).cloned().collect(),
                Some(ey) => cross(&x.suffix, ey),
                None if y.can_empty => y.suffix.union(x.ends()).cloned().collect(),
                None => y.suffix.clone(),
            };
        }
    }
    // A match of x is immediately followed by one of y, so one joined pair occurs.
    if x.exact.is_none() && y.exact.is_none() && x.suffix.len() <= MAX_SET && y.prefix.len() <= MAX_SET {
        let min = |s: &Set| s.iter().map(Vec::len).min().unwrap_or(0);
        if min(&x.suffix) + min(&y.prefix) >= 3 {
            xy.q = xy.q.and(set_query(&cross(&x.suffix, &y.prefix)));
        }
    }
    xy.simplify(false);
    xy
}

fn alternate(mut x: Info, mut y: Info) -> Info {
    let mut xy = Info { can_empty: x.can_empty || y.can_empty, exact: None, prefix: Set::new(), suffix: Set::new(), q: Query::All };
    match (&x.exact, &y.exact) {
        (Some(ex), Some(ey)) => xy.exact = Some(ex.union(ey).cloned().collect()),
        _ => {
            xy.prefix = x.starts().union(y.starts()).cloned().collect();
            xy.suffix = x.ends().union(y.ends()).cloned().collect();
            x.add_exact();
            y.add_exact();
        }
    }
    xy.q = x.q.or(y.q);
    xy.simplify(false);
    xy
}

fn class(class: &Class) -> Info {
    let mut set = Set::new();
    match class {
        Class::Unicode(c) => {
            let count: usize = c.ranges().iter().map(|r| (r.end() as usize) - (r.start() as usize) + 1).sum();
            if count > MAX_CLASS {
                return Info::any_char();
            }
            for r in c.ranges() {
                for ch in r.start()..=r.end() {
                    let mut buf = [0u8; 4];
                    set.extend(single(ch.encode_utf8(&mut buf).as_bytes()));
                }
            }
        }
        Class::Bytes(c) => {
            let count: usize = c.ranges().iter().map(|r| (r.end() as usize) - (r.start() as usize) + 1).sum();
            if count > MAX_CLASS {
                return Info::any_char();
            }
            for r in c.ranges() {
                for b in r.start()..=r.end() {
                    set.extend(single(&[b]));
                }
            }
        }
    }
    Info::exact(set)
}

fn analyze(hir: &Hir) -> Info {
    let mut info = match hir.kind() {
        HirKind::Empty | HirKind::Look(_) => Info::exact(single(b"")),
        HirKind::Literal(lit) => Info::exact(single(&lit.0)),
        HirKind::Class(c) => class(c),
        HirKind::Capture(c) => analyze(&c.sub),
        HirKind::Repetition(rep) => {
            let sub = analyze(&rep.sub);
            match (rep.min, rep.max) {
                (0, Some(0)) => Info::exact(single(b"")),
                (0, Some(1)) => alternate(sub, Info::exact(single(b""))),
                (0, _) => Info::any_match(),
                (n, Some(m)) if n == m && n <= 4 => (1..n).fold(sub.clone(), |acc, _| concat(acc, sub.clone())),
                _ => {
                    // At least one copy: a match starts like the sub and ends like it.
                    let mut plus = sub;
                    if plus.exact.is_some() {
                        plus.add_exact();
                        let exact = plus.exact.take().unwrap();
                        plus.prefix = exact.clone();
                        plus.suffix = exact;
                    }
                    plus.simplify(false);
                    plus
                }
            }
        }
        HirKind::Concat(subs) => subs.iter().map(analyze).reduce(concat).unwrap_or_else(|| Info::exact(single(b""))),
        HirKind::Alternation(subs) => subs.iter().map(analyze).reduce(alternate).unwrap_or_else(|| Info::exact(Set::new())),
    };
    info.simplify(false);
    info
}

/// The distinct trigram keys of `text`, ascending. `seen` is 2^24 bits and is left all clear.
pub fn trigrams(text: &[u8], seen: &mut [u64]) -> Vec<u32> {
    let mut out = Vec::new();
    for w in text.windows(3) {
        let k = key(w) as usize;
        let (word, bit) = (k >> 6, 1u64 << (k & 63));
        if seen[word] & bit == 0 {
            seen[word] |= bit;
            out.push(k as u32);
        }
    }
    for &k in &out {
        seen[(k >> 6) as usize] = 0;
    }
    out.sort_unstable();
    out
}

pub fn bitset() -> Vec<u64> {
    vec![0u64; (1 << 24) / 64]
}

/// Posting lists: a packed part built at once and a part added to since. Ids only grow, so
/// every id in `delta` is above every id in the packed part and appending keeps lists sorted.
#[derive(Default)]
pub struct Postings {
    keys: Vec<u32>,
    starts: Vec<u32>,
    ids: Vec<u32>,
    delta: HashMap<u32, Vec<u32>>,
    delta_len: usize,
}

impl Postings {
    /// `docs[i]` is the ascending trigram list of id `i`.
    pub fn build(docs: &[Vec<u32>]) -> Postings {
        let mut counts: HashMap<u32, u32> = HashMap::new();
        for d in docs {
            for &k in d {
                *counts.entry(k).or_default() += 1;
            }
        }
        let mut keys: Vec<u32> = counts.keys().copied().collect();
        keys.sort_unstable();
        let mut starts = Vec::with_capacity(keys.len() + 1);
        let mut slot: HashMap<u32, u32> = HashMap::with_capacity(keys.len());
        let mut total = 0u32;
        for &k in &keys {
            starts.push(total);
            slot.insert(k, total);
            total += counts[&k];
        }
        starts.push(total);
        let mut ids = vec![0u32; total as usize];
        for (id, d) in docs.iter().enumerate() {
            for k in d {
                let s = slot.get_mut(k).unwrap();
                ids[*s as usize] = id as u32;
                *s += 1;
            }
        }
        Postings { keys, starts, ids, delta: HashMap::new(), delta_len: 0 }
    }

    pub fn add(&mut self, id: u32, keys: &[u32]) {
        for &k in keys {
            self.delta.entry(k).or_default().push(id);
        }
        self.delta_len += keys.len();
    }

    pub fn len(&self) -> usize {
        self.ids.len() + self.delta_len
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn delta_len(&self) -> usize {
        self.delta_len
    }

    /// Bytes held by the lists, for the startup report.
    pub fn bytes(&self) -> usize {
        4 * (self.keys.len() + self.starts.len() + self.ids.len() + self.delta_len) + 32 * self.delta.len()
    }

    fn list(&self, k: u32) -> Vec<u32> {
        let mut out = match self.keys.binary_search(&k) {
            Ok(i) => self.ids[self.starts[i] as usize..self.starts[i + 1] as usize].to_vec(),
            Err(_) => Vec::new(),
        };
        if let Some(more) = self.delta.get(&k) {
            out.extend_from_slice(more);
        }
        out
    }

    /// The ids `q` admits, ascending, or `None` for every id.
    pub fn eval(&self, q: &Query) -> Option<Vec<u32>> {
        match q {
            Query::All => None,
            Query::Nothing => Some(Vec::new()),
            Query::Tri(k) => Some(self.list(*k)),
            Query::And(qs) => {
                let mut acc: Option<Vec<u32>> = None;
                for q in qs {
                    if let Some(v) = self.eval(q) {
                        let next = match acc {
                            None => v,
                            Some(a) => intersect(&a, &v),
                        };
                        let empty = next.is_empty();
                        acc = Some(next);
                        if empty {
                            break;
                        }
                    }
                }
                acc
            }
            Query::Or(qs) => {
                let mut acc = Vec::new();
                for q in qs {
                    acc = union(&acc, &self.eval(q)?);
                }
                Some(acc)
            }
        }
    }
}

fn intersect(a: &[u32], b: &[u32]) -> Vec<u32> {
    let (mut i, mut j, mut out) = (0, 0, Vec::new());
    while i < a.len() && j < b.len() {
        match a[i].cmp(&b[j]) {
            std::cmp::Ordering::Less => i += 1,
            std::cmp::Ordering::Greater => j += 1,
            std::cmp::Ordering::Equal => {
                out.push(a[i]);
                i += 1;
                j += 1;
            }
        }
    }
    out
}

fn union(a: &[u32], b: &[u32]) -> Vec<u32> {
    let (mut i, mut j, mut out) = (0, 0, Vec::with_capacity(a.len() + b.len()));
    while i < a.len() || j < b.len() {
        if j == b.len() || (i < a.len() && a[i] < b[j]) {
            out.push(a[i]);
            i += 1;
        } else if i == a.len() || b[j] < a[i] {
            out.push(b[j]);
            j += 1;
        } else {
            out.push(a[i]);
            i += 1;
            j += 1;
        }
    }
    out
}
