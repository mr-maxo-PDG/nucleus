//! Git's ignore rules over a tree's `.gitignore` files, matched as with
//! `core.ignorecase=true`: views live on NTFS, and the trees they hold are git trees.

use nucleus_server::union::{prefix_then_wildmatch, split_literal, WM_CASEFOLD, WM_PATHNAME};
use std::collections::HashMap;

/// One pattern line of a `.gitignore`.
struct Pattern {
    /// The line began with `!`.
    negative: bool,
    /// The line ended with `/`.
    dir_only: bool,
    /// A slash before the end: matched against the path below the `.gitignore`'s folder,
    /// not against the last component.
    anchored: bool,
    /// Compared as a plain string before `glob` is matched against the rest.
    literal: Vec<u8>,
    glob: Vec<u8>,
}

impl Pattern {
    /// `dir` is the folder of the `.gitignore` this came from, and `path` lies under it.
    fn matches(&self, path: &str, is_dir: bool, dir: &str) -> bool {
        if self.dir_only && !is_dir {
            return false;
        }
        let rel = if dir.is_empty() { path } else { &path[dir.len() + 1..] };
        let text = if self.anchored { rel } else { rel.rsplit('/').next().unwrap_or(rel) };
        prefix_then_wildmatch(&self.literal, &self.glob, text.as_bytes(), WM_CASEFOLD | WM_PATHNAME)
    }

    fn parse(mut line: &[u8]) -> Option<Self> {
        if line.is_empty() || line[0] == b'#' {
            return None;
        }
        // Trailing spaces go, except one escaped by a backslash.
        while let [rest @ .., b' '] = line {
            let backslashes = rest.iter().rev().take_while(|&&b| b == b'\\').count();
            if backslashes % 2 == 1 {
                break;
            }
            line = rest;
        }
        let negative = line.first() == Some(&b'!');
        if negative {
            line = &line[1..];
        }
        let dir_only = line.last() == Some(&b'/');
        if dir_only {
            line = &line[..line.len() - 1];
        }
        let anchored = line.contains(&b'/');
        if line.first() == Some(&b'/') {
            line = &line[1..];
        }
        let (literal, glob) = split_literal(line);
        Some(Self { negative, dir_only, anchored, literal: literal.to_vec(), glob: glob.to_vec() })
    }
}

/// The pattern lines of one `.gitignore`, in file order.
fn parse_file(bytes: &[u8]) -> Vec<Pattern> {
    let bytes = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes);
    bytes
        .split(|&b| b == b'\n')
        .filter_map(|line| Pattern::parse(line.strip_suffix(b"\r").unwrap_or(line)))
        .collect()
}

fn parent(path: &str) -> &str {
    path.rfind('/').map_or("", |slash| &path[..slash])
}

/// Answers whether a path is ignored, reading each folder's `.gitignore` through `load`
/// once. It keeps what it read, so a changed `.gitignore` needs a new `Ignore`.
#[derive(Default)]
pub struct Ignore {
    lists: HashMap<String, Vec<Pattern>>,
    excluded_dirs: HashMap<String, bool>,
}

impl Ignore {
    pub fn new() -> Self {
        Self::default()
    }

    /// `path` is relative to the tree's root, `/`-separated, with no trailing slash. `load`
    /// gets a path such as `a/b/.gitignore` and returns its bytes or `None`. Paths match as
    /// spelled, so `load` decides how a differently cased folder finds its `.gitignore`.
    pub fn is_ignored<E>(
        &mut self,
        path: &str,
        is_dir: bool,
        load: &mut dyn FnMut(&str) -> Result<Option<Vec<u8>>, E>,
    ) -> Result<bool, E> {
        let dir = parent(path);
        if self.dir_excluded(dir, load)? {
            return Ok(true);
        }
        Ok(self.verdict(path, is_dir, dir))
    }

    /// Whether a folder above `path` is excluded, so `path` is ignored whether a file or not.
    pub fn in_excluded_dir<E>(
        &mut self,
        path: &str,
        load: &mut dyn FnMut(&str) -> Result<Option<Vec<u8>>, E>,
    ) -> Result<bool, E> {
        self.dir_excluded(parent(path), load)
    }

    /// Git checks each folder from the top and stops at the first one excluded, so
    /// nothing below it can be re-included and its own `.gitignore` is never read.
    fn dir_excluded<E>(
        &mut self,
        dir: &str,
        load: &mut dyn FnMut(&str) -> Result<Option<Vec<u8>>, E>,
    ) -> Result<bool, E> {
        if let Some(&excluded) = self.excluded_dirs.get(dir) {
            return Ok(excluded);
        }
        let excluded = !dir.is_empty() && {
            let up = parent(dir);
            self.dir_excluded(up, load)? || self.verdict(dir, true, up)
        };
        if !excluded {
            let file = if dir.is_empty() { ".gitignore".to_string() } else { format!("{dir}/.gitignore") };
            let patterns = load(&file)?.map(|bytes| parse_file(&bytes)).unwrap_or_default();
            self.lists.insert(dir.to_string(), patterns);
        }
        self.excluded_dirs.insert(dir.to_string(), excluded);
        Ok(excluded)
    }

    /// Deepest `.gitignore` first, last line first; the first match decides. `dir` is
    /// `path`'s folder, already loaded with every folder above it.
    fn verdict(&self, path: &str, is_dir: bool, dir: &str) -> bool {
        let mut at = Some(dir);
        while let Some(d) = at {
            for pattern in self.lists[d].iter().rev() {
                if pattern.matches(path, is_dir, d) {
                    return !pattern.negative;
                }
            }
            at = if d.is_empty() { None } else { Some(parent(d)) };
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::convert::Infallible;

    fn ignored(files: &[(&str, &str)], path: &str, is_dir: bool) -> bool {
        let files: HashMap<String, Vec<u8>> =
            files.iter().map(|(p, t)| (p.to_string(), t.as_bytes().to_vec())).collect();
        let mut load = |p: &str| Ok::<_, Infallible>(files.get(p).cloned());
        Ignore::new().is_ignored(path, is_dir, &mut load).unwrap()
    }

    fn check(files: &[(&str, &str)], cases: &[(&str, bool, bool)]) {
        for &(path, is_dir, expected) in cases {
            assert_eq!(ignored(files, path, is_dir), expected, "{path} (dir: {is_dir})");
        }
    }

    #[test]
    fn the_last_matching_line_wins_and_a_negation_re_includes() {
        let files = [(".gitignore", "*.log\n!keep.log\n!*.txt\n*.txt\n")];
        check(&files, &[("a.log", false, true), ("keep.log", false, false), ("a.txt", false, true)]);
    }

    #[test]
    fn a_file_under_an_excluded_folder_cannot_be_re_included() {
        let files = [(".gitignore", "build/\n!build/keep.txt\nout/*\n!out/keep.txt\n")];
        check(
            &files,
            &[("build/keep.txt", false, true), ("out/keep.txt", false, false), ("out/x", false, true)],
        );
        // The excluded folder's own .gitignore is never read.
        let files = [(".gitignore", "build/\n"), ("build/.gitignore", "!*\n")];
        check(&files, &[("build/a", false, true)]);
    }

    #[test]
    fn a_deeper_gitignore_wins() {
        let files = [(".gitignore", "*.txt\n!b.md\n"), ("sub/.gitignore", "!*.txt\n*.md\n")];
        check(
            &files,
            &[("a.txt", false, true), ("sub/a.txt", false, false), ("sub/deep/a.txt", false, false), ("sub/b.md", false, true)],
        );
    }

    #[test]
    fn a_trailing_slash_matches_folders_only_and_does_not_anchor() {
        let files = [(".gitignore", "obj/\n")];
        check(
            &files,
            &[("obj", false, false), ("obj", true, true), ("obj/x", false, true), ("a/b/obj/x", false, true)],
        );
    }

    #[test]
    fn a_slash_anchors_to_the_gitignores_folder() {
        let files = [(".gitignore", "/top.txt\ndoc/frotz\n"), ("sub/.gitignore", "/x\nd/y\n")];
        check(
            &files,
            &[
                ("top.txt", false, true),
                ("a/top.txt", false, false),
                ("doc/frotz", false, true),
                ("a/doc/frotz", false, false),
                ("sub/x", false, true),
                ("sub/z/x", false, false),
                ("sub/d/y", false, true),
                ("d/y", false, false),
            ],
        );
    }

    #[test]
    fn stars_classes_and_double_stars_follow_wildmatch() {
        let files = [(".gitignore", "**/logs\nabc/**\na/**/b\n*.p?b\n[Cc]rash[ ]?x*/\n/**/~$*\nx**/y\n")];
        check(
            &files,
            &[
                ("x/y/logs", false, true),
                ("abc/q/r", false, true),
                ("abc", true, false),
                ("a/b", false, true),
                ("a/x/y/b", false, true),
                ("q.pdb", false, true),
                // `[ ]?` is a space then any one character, not an optional space.
                ("Crash yxz/f", false, true),
                ("crashx/f", false, false),
                ("d/~$tmp", false, true),
                ("xa/b/y", false, true),
            ],
        );
    }

    #[test]
    fn case_folds_ascii_only() {
        let files = [(".gitignore", "[Ll]ibrary/\n*.log\n\u{c9}.txt\n")];
        check(
            &files,
            &[
                ("LIBRARY/x", false, true),
                ("Assets/x.LOG", false, true),
                ("\u{c9}.TXT", false, true),
                ("\u{e9}.txt", false, false),
            ],
        );
    }

    #[test]
    fn lines_are_read_as_git_reads_them() {
        let files = [(".gitignore", "\u{feff}first\r\n# comment\n\\#hash\n\\!bang\ntwo  \nkept\\ \ntab\t\nlast")];
        check(
            &files,
            &[
                ("first", false, true),
                ("# comment", false, false),
                ("#hash", false, true),
                ("!bang", false, true),
                ("two", false, true),
                ("kept ", false, true),
                ("kept", false, false),
                ("tab\t", false, true),
                ("tab", false, false),
                ("last", false, true),
            ],
        );
    }
}
