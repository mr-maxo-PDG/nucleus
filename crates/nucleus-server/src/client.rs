//! The test client. `nuc submit` comes after this and does not depend on it.

use crate::search::{Params, SearchResult};
use crate::http::{Latest, MarkRelease, Stored, EXECUTABLE_HEADER, STORED_HEADER};
use crate::store::{sha256_hex, Changelog, LandRequest, Landed, Line, Refusal, Release, RevertRequest, TreeEntry};
use anyhow::{anyhow, bail, Result};
use serde::de::DeserializeOwned;
use serde::Serialize;
use std::time::Duration;

const MAX_READ_BYTES: u64 = 4 * 1024 * 1024 * 1024;

#[derive(Clone)]
pub struct Client {
    base: String,
    agent: ureq::Agent,
}

impl Client {
    pub fn new(addr: &str) -> Self {
        let agent = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .proxy(None)
            .timeout_global(Some(Duration::from_secs(120)))
            .build()
            .into();
        Self { base: format!("http://{addr}"), agent }
    }

    /// The host:port this client was made for.
    pub fn addr(&self) -> &str {
        &self.base["http://".len()..]
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base)
    }

    pub fn put_file(&self, bytes: &[u8]) -> Result<String> {
        let sha = sha256_hex(bytes);
        let res = self.agent.put(self.url(&format!("/v0/files/{sha}"))).send(bytes)?;
        let stored: Stored = expect_ok(res)?;
        Ok(stored.sha256)
    }

    pub fn put_file_as(&self, sha: &str, bytes: &[u8]) -> Result<Result<String, Refusal>> {
        let res = self.agent.put(self.url(&format!("/v0/files/{sha}"))).send(bytes)?;
        Ok(answer::<Stored>(res)?.map(|s| s.sha256))
    }

    pub fn land(&self, req: &LandRequest) -> Result<Result<Landed, Refusal>> {
        self.post("/v0/land", req)
    }

    pub fn revert(&self, req: &RevertRequest) -> Result<Result<Landed, Refusal>> {
        self.post("/v0/revert", req)
    }

    pub fn mark_release(&self, name: &str, number: i64, author: &str) -> Result<Result<Release, Refusal>> {
        let body = MarkRelease { name: name.into(), number, author: author.into() };
        self.post("/v0/releases", &body)
    }

    fn post<B: Serialize, T: DeserializeOwned>(&self, path: &str, body: &B) -> Result<Result<T, Refusal>> {
        answer(self.agent.post(self.url(path)).send_json(body)?)
    }

    fn get_json<T: DeserializeOwned>(&self, path: &str) -> Result<Result<T, Refusal>> {
        answer(self.agent.get(self.url(path)).call()?)
    }

    pub fn latest(&self) -> Result<i64> {
        let latest: Latest = expect_ok(self.agent.get(self.url("/v0/latest")).call()?)?;
        Ok(latest.number)
    }

    pub fn line(&self, number: i64) -> Result<Result<Line, Refusal>> {
        self.get_json(&format!("/v0/log/{number}"))
    }

    pub fn log(&self, after: i64, limit: i64) -> Result<Vec<Line>> {
        self.get_json(&format!("/v0/log?after={after}&limit={limit}"))?
            .map_err(|r| anyhow!("{r:?}"))
    }

    pub fn tree(&self, at: i64) -> Result<Result<Vec<TreeEntry>, Refusal>> {
        self.get_json(&format!("/v0/tree?at={at}"))
    }

    pub fn search(&self, params: &Params, at: Option<i64>) -> Result<Result<SearchResult, Refusal>> {
        let query = params.to_query(at);
        let request = self.agent.get(self.url("/v0/search")).query_pairs(query.iter().map(|(k, v)| (k.as_str(), v.as_str())));
        answer(request.call()?)
    }

    pub fn changelog(&self, name: &str) -> Result<Result<Changelog, Refusal>> {
        self.get_json(&format!("/v0/releases/{name}/changelog"))
    }

    pub fn read(&self, path: &str, at: Option<i64>) -> Result<Result<Vec<u8>, Refusal>> {
        Ok(self.read_file(path, at)?.map(|f| f.bytes))
    }

    pub fn read_file(&self, path: &str, at: Option<i64>) -> Result<Result<ReadFile, Refusal>> {
        let mut request = self.agent.get(self.url("/v0/read")).query("path", path);
        if let Some(at) = at {
            request = request.query("at", at.to_string());
        }
        let mut res = request.call()?;
        if res.status().is_success() {
            let header = |name: &str| res.headers().get(name).and_then(|v| v.to_str().ok()).map(str::to_string);
            let executable = match header(EXECUTABLE_HEADER).as_deref() {
                Some("true") => true,
                Some("false") => false,
                other => bail!("{EXECUTABLE_HEADER} is {other:?}"),
            };
            let number = header("x-nucleus-number").ok_or_else(|| anyhow!("no x-nucleus-number"))?.parse()?;
            let bytes = res.body_mut().with_config().limit(MAX_READ_BYTES).read_to_vec()?;
            return Ok(Ok(ReadFile { bytes, executable, number }));
        }
        match answer::<()>(res)? {
            Err(refusal) => Ok(Err(refusal)),
            Ok(()) => bail!("a failed read parsed as a success"),
        }
    }
}

impl Client {
    /// The original bytes of a stored file.
    pub fn get_file(&self, sha: &str) -> Result<Result<Vec<u8>, Refusal>> {
        self.get_bytes(&format!("/v0/files/{sha}"), None)
    }

    /// The zstd frame as the server stores it; decompressing it gives the bytes `sha` names.
    pub fn get_stored(&self, sha: &str) -> Result<Result<Vec<u8>, Refusal>> {
        self.get_bytes(&format!("/v0/files/{sha}?stored=1"), Some("zstd"))
    }

    /// As `get_stored`, copying the frame into `out` as it arrives; returns its length.
    pub fn get_stored_to(&self, sha: &str, out: &mut impl std::io::Write) -> Result<Result<u64, Refusal>> {
        let mut res = self.agent.get(self.url(&format!("/v0/files/{sha}?stored=1"))).call()?;
        if res.status().is_success() {
            check_stored(&res, Some("zstd"))?;
            let mut body = res.body_mut().with_config().limit(MAX_READ_BYTES).reader();
            return Ok(Ok(std::io::copy(&mut body, out)?));
        }
        match answer::<()>(res)? {
            Err(refusal) => Ok(Err(refusal)),
            Ok(()) => bail!("a failed read parsed as a success"),
        }
    }

    fn get_bytes(&self, path: &str, stored: Option<&str>) -> Result<Result<Vec<u8>, Refusal>> {
        let mut res = self.agent.get(self.url(path)).call()?;
        if res.status().is_success() {
            check_stored(&res, stored)?;
            return Ok(Ok(res.body_mut().with_config().limit(MAX_READ_BYTES).read_to_vec()?));
        }
        match answer::<()>(res)? {
            Err(refusal) => Ok(Err(refusal)),
            Ok(()) => bail!("a failed read parsed as a success"),
        }
    }
}

fn check_stored(res: &ureq::http::Response<ureq::Body>, stored: Option<&str>) -> Result<()> {
    let header = res.headers().get(STORED_HEADER).and_then(|v| v.to_str().ok());
    if header != stored {
        bail!("{STORED_HEADER} is {header:?}, expected {stored:?}");
    }
    Ok(())
}

pub struct ReadFile {
    pub bytes: Vec<u8>,
    pub executable: bool,
    pub number: i64,
}

fn answer<T: DeserializeOwned>(mut res: ureq::http::Response<ureq::Body>) -> Result<Result<T, Refusal>> {
    let status = res.status();
    let text = res.body_mut().read_to_string()?;
    if status.is_success() {
        return Ok(Ok(serde_json::from_str(&text)?));
    }
    match serde_json::from_str::<Refusal>(&text) {
        Ok(refusal) => Ok(Err(refusal)),
        Err(_) => bail!("{status}: {text}"),
    }
}

fn expect_ok<T: DeserializeOwned>(res: ureq::http::Response<ureq::Body>) -> Result<T> {
    answer(res)?.map_err(|r: Refusal| anyhow!("{r:?}"))
}
