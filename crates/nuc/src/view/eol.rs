//! What `git add` stores for a file's bytes with `core.autocrlf=false`, decided by the
//! path's `text`, `crlf` and `eol` attributes.

use nucleus_server::union::Value;
use std::collections::HashMap;

/// What `git add` does to a file's line endings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Checkin {
    /// Stored as it is.
    Binary,
    /// CRLF becomes LF.
    Text,
    /// CRLF becomes LF if git's heuristic finds text and the base's version holds no CRLF.
    Auto,
}

/// From a path's attributes (`GitAttributes::values`).
pub fn checkin(values: &HashMap<String, Value>) -> Checkin {
    let is = |name: &str, v: &str| values.get(name) == Some(&Value::Is(v.into()));
    // `text` decides when set, unset or "auto"; any other value counts as unspecified.
    match values.get("text") {
        Some(Value::Set) => return Checkin::Text,
        Some(Value::Unset) => return Checkin::Binary,
        _ if is("text", "auto") => return Checkin::Auto,
        _ => {}
    }
    match values.get("crlf") {
        Some(Value::Set) => return Checkin::Text,
        Some(Value::Unset) => return Checkin::Binary,
        _ if is("crlf", "input") => return Checkin::Text,
        _ => {}
    }
    if is("eol", "lf") || is("eol", "crlf") {
        Checkin::Text
    } else {
        Checkin::Binary
    }
}

/// What `text=auto` reads from a file's bytes.
struct Look {
    crlf: bool,
    text: bool,
}

fn look(bytes: &[u8]) -> Look {
    let (mut crlf, mut lone_cr, mut nul) = (false, false, false);
    let (mut printable, mut control) = (0usize, 0usize);
    for (i, &b) in bytes.iter().enumerate() {
        match b {
            b'\r' if bytes.get(i + 1) == Some(&b'\n') => crlf = true,
            b'\r' => lone_cr = true,
            b'\n' => {}
            0 => nul = true,
            // Backspace, tab, form feed and escape pass as text, as does a final Ctrl-Z.
            8 | 9 | 12 | 27 => printable += 1,
            26 if i + 1 == bytes.len() => {}
            0..=31 | 127 => control += 1,
            _ => printable += 1,
        }
    }
    // `git add` calls a file binary below 128 printable bytes per control byte.
    Look { crlf, text: !nul && !lone_cr && printable / 128 >= control }
}

fn crlf_to_lf(bytes: Vec<u8>) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    for (i, &b) in bytes.iter().enumerate() {
        if !(b == b'\r' && bytes.get(i + 1) == Some(&b'\n')) {
            out.push(b);
        }
    }
    out
}

/// The bytes git would store for `bytes`, which only ever lose bytes. `base` gives the version
/// the base holds at the same path, if any; it is read only for an `Auto` file holding a CRLF.
pub fn to_git<E>(
    action: Checkin,
    bytes: Vec<u8>,
    base: impl FnOnce() -> Result<Option<Vec<u8>>, E>,
) -> Result<Vec<u8>, E> {
    Ok(match action {
        Checkin::Binary => bytes,
        Checkin::Text => crlf_to_lf(bytes),
        Checkin::Auto => {
            let new = look(&bytes);
            if !new.text || !new.crlf {
                return Ok(bytes);
            }
            let kept_crlf = base()?.is_some_and(|b| {
                let old = look(&b);
                old.text && old.crlf
            });
            if kept_crlf {
                bytes
            } else {
                crlf_to_lf(bytes)
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn attrs(pairs: &[(&str, Value)]) -> HashMap<String, Value> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.clone())).collect()
    }

    fn git(action: Checkin, bytes: &[u8], base: Option<&[u8]>) -> Vec<u8> {
        to_git(action, bytes.to_vec(), || Ok::<_, ()>(base.map(<[u8]>::to_vec))).unwrap()
    }

    #[test]
    fn attributes_pick_the_action_as_git_add_does() {
        let is = |v: &str| Value::Is(v.into());
        assert_eq!(checkin(&attrs(&[("text", is("auto"))])), Checkin::Auto);
        assert_eq!(checkin(&attrs(&[("text", is("auto")), ("eol", is("lf"))])), Checkin::Auto);
        assert_eq!(checkin(&attrs(&[("text", Value::Set), ("eol", is("lf"))])), Checkin::Text);
        assert_eq!(checkin(&attrs(&[("text", Value::Unset), ("eol", is("lf"))])), Checkin::Binary);
        assert_eq!(checkin(&attrs(&[("text", Value::Unspecified), ("eol", is("crlf"))])), Checkin::Text);
        assert_eq!(checkin(&attrs(&[("eol", is("lf"))])), Checkin::Text);
        assert_eq!(checkin(&attrs(&[("eol", is("nonsense"))])), Checkin::Binary);
        assert_eq!(checkin(&attrs(&[("crlf", is("input"))])), Checkin::Text);
        assert_eq!(checkin(&attrs(&[("crlf", Value::Unset), ("text", is("auto"))])), Checkin::Auto);
        assert_eq!(checkin(&attrs(&[("text", is("other")), ("crlf", Value::Set)])), Checkin::Text);
        assert_eq!(checkin(&attrs(&[])), Checkin::Binary);
    }

    #[test]
    fn auto_skips_binary_and_files_committed_with_crlf() {
        assert_eq!(git(Checkin::Auto, b"a\r\nb\r\n", None), b"a\nb\n");
        assert_eq!(git(Checkin::Auto, b"a\r\nb\r\n", Some(b"a\nb\n")), b"a\nb\n");
        assert_eq!(git(Checkin::Auto, b"a\r\nc\r\n", Some(b"a\r\nb\r\n")), b"a\r\nc\r\n");
        assert_eq!(git(Checkin::Auto, b"a\r\nc\r\n", Some(b"a\r\n\0")), b"a\nc\n", "a binary base");
        assert_eq!(git(Checkin::Auto, b"a\r\n\0", None), b"a\r\n\0");
        assert_eq!(git(Checkin::Auto, b"a\r\nb\rc", None), b"a\r\nb\rc", "a lone CR");
        assert_eq!(git(Checkin::Text, b"a\r\nb\rc\r\n", Some(b"x\r\n")), b"a\nb\rc\n");
        assert_eq!(git(Checkin::Binary, b"a\r\n", None), b"a\r\n");
    }
}
