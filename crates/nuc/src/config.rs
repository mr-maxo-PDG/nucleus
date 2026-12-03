//! Where this machine's Nucleus state lives and which server and author a command uses.

use anyhow::{anyhow, bail, Context, Result};
use serde::Deserialize;
use std::path::{Path, PathBuf};

pub const DEFAULT_CACHE_GIB: f64 = 10.0;

/// `NUC_HOME`, else the platform's per-user cache folder.
pub fn home() -> Result<PathBuf> {
    if let Some(home) = std::env::var_os("NUC_HOME").filter(|v| !v.is_empty()) {
        return Ok(PathBuf::from(home));
    }
    if cfg!(windows) {
        let local = std::env::var_os("LOCALAPPDATA").ok_or_else(|| anyhow!("LOCALAPPDATA is not set"))?;
        return Ok(PathBuf::from(local).join("nucleus"));
    }
    if let Some(xdg) = std::env::var_os("XDG_CACHE_HOME").filter(|v| !v.is_empty()) {
        return Ok(PathBuf::from(xdg).join("nucleus"));
    }
    let user = std::env::var_os("HOME").ok_or_else(|| anyhow!("neither NUC_HOME nor HOME is set"))?;
    Ok(PathBuf::from(user).join(".cache").join("nucleus"))
}

#[derive(Deserialize, Default)]
struct ConfigFile {
    server: Option<String>,
}

/// Inside a view, a land goes to the view's server whatever `NUC_SERVER` or config.json say,
/// and a disagreeing `--server` is refused: a land from a Genome view fell through to the S:E
/// shadow log three times and stopped its bridge.
pub fn land_server(flag: Option<&str>, view: Option<&str>, home: &Path) -> Result<String> {
    match (flag, view) {
        (Some(flag), Some(view)) if flag != view => {
            bail!("this folder is a view of {view}, but --server names {flag}; land from outside the view to write another log")
        }
        (_, Some(view)) => Ok(view.to_string()),
        (flag, None) => server(flag, home),
    }
}

/// `--server`, else `NUC_SERVER`, else `server` in `<home>/config.json`.
pub fn server(flag: Option<&str>, home: &Path) -> Result<String> {
    if let Some(server) = flag {
        return Ok(server.to_string());
    }
    if let Ok(server) = std::env::var("NUC_SERVER") {
        if !server.is_empty() {
            return Ok(server);
        }
    }
    let path = home.join("config.json");
    let config: ConfigFile = match std::fs::read_to_string(&path) {
        Ok(text) => serde_json::from_str(&text).with_context(|| format!("reading {}", path.display()))?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => ConfigFile::default(),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    config.server.ok_or_else(|| {
        anyhow!("no server: pass --server, set NUC_SERVER, or put {{\"server\": \"host:port\"}} in {}", path.display())
    })
}

/// `--author`, else `NUC_AUTHOR`.
pub fn author(flag: Option<&str>) -> Result<String> {
    if let Some(author) = flag {
        return Ok(author.to_string());
    }
    match std::env::var("NUC_AUTHOR") {
        Ok(author) if !author.is_empty() => Ok(author),
        _ => bail!("no author: pass --author or set NUC_AUTHOR"),
    }
}

/// `NUC_CACHE_GIB` (default 10), in bytes.
pub fn cache_limit() -> Result<u64> {
    let gib = match std::env::var("NUC_CACHE_GIB") {
        Ok(v) if !v.is_empty() => v.parse::<f64>().with_context(|| format!("NUC_CACHE_GIB={v:?} is not a number"))?,
        _ => DEFAULT_CACHE_GIB,
    };
    if !(gib.is_finite() && gib > 0.0) {
        bail!("NUC_CACHE_GIB must be above zero");
    }
    Ok((gib * 1024.0 * 1024.0 * 1024.0) as u64)
}

pub fn random_hex(bytes: usize) -> Result<String> {
    let mut buf = vec![0u8; bytes];
    getrandom::fill(&mut buf).map_err(|e| anyhow!("no randomness from the OS: {e}"))?;
    Ok(hex(&buf))
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_land_in_a_view_goes_to_the_views_server() {
        let home = std::env::temp_dir().join("nuc-land-server-test-no-config");
        assert_eq!(land_server(None, Some("127.0.0.1:8751"), &home).unwrap(), "127.0.0.1:8751");
        assert_eq!(land_server(Some("127.0.0.1:8751"), Some("127.0.0.1:8751"), &home).unwrap(), "127.0.0.1:8751");
        let err = land_server(Some("127.0.0.1:8750"), Some("127.0.0.1:8751"), &home).unwrap_err().to_string();
        assert!(err.contains("8750") && err.contains("8751"), "{err}");
        assert_eq!(land_server(Some("127.0.0.1:8750"), None, &home).unwrap(), "127.0.0.1:8750");
    }
}
