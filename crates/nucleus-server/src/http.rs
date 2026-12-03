//! The HTTP surface over the log. No accounts in v0: `main` refuses to bind beyond loopback.

use crate::search::{Params, SearchIndex, SearchResult};
use crate::store::{
    Changelog, Failure, FileAt, LandRequest, Landed, Line, Refusal, Release, RevertRequest, Store,
    TreeEntry,
};
use axum::body::Body;
use axum::extract::{DefaultBodyLimit, FromRef, Path, Query, RawQuery, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use std::io::Read;
use std::sync::Arc;

const READ_CHUNK: usize = 64 * 1024;

const MAX_JSON_BYTES: usize = 64 * 1024 * 1024;
pub const EXECUTABLE_HEADER: &str = "x-nucleus-executable";
pub const STORED_HEADER: &str = "x-nucleus-stored";
const DEFAULT_LOG_PAGE: i64 = 1000;

type App = State<Arc<Store>>;

#[derive(Clone)]
pub struct AppState {
    pub store: Arc<Store>,
    pub search: Arc<SearchIndex>,
    /// The request id prefix every write must carry; any writer when `None`.
    pub writer: Option<Arc<str>>,
}

impl FromRef<AppState> for Arc<Store> {
    fn from_ref(state: &AppState) -> Self {
        state.store.clone()
    }
}

impl AppState {
    /// Starts building the search index in the background; searches wait for it.
    pub fn new(store: Arc<Store>) -> Self {
        let state = AppState { store, search: Arc::new(SearchIndex::default()), writer: None };
        state.catch_up();
        state
    }

    fn catch_up(&self) {
        let (store, search) = (self.store.clone(), self.search.clone());
        std::thread::spawn(move || {
            let started = std::time::Instant::now();
            let fresh = search.stats().number < 0;
            match store.latest().and_then(|latest| search.update(&store, latest)) {
                Ok(()) if fresh => {
                    let s = search.stats();
                    eprintln!(
                        "search index: line {}, {} text files, {} text bytes, {} posting bytes, {:.2} s",
                        s.number, s.files, s.text_bytes, s.posting_bytes, started.elapsed().as_secs_f64()
                    );
                }
                Ok(()) => {}
                Err(e) => eprintln!("search index: {e}"),
            }
        });
    }
}

impl IntoResponse for Failure {
    fn into_response(self) -> Response {
        match self {
            Failure::Refused(refusal) => {
                let status = match refusal {
                    Refusal::Moved { .. }
                    | Refusal::PathClash { .. }
                    | Refusal::RequestIdReused { .. }
                    | Refusal::NotLatest { .. }
                    | Refusal::ReleaseExists { .. } => StatusCode::CONFLICT,
                    Refusal::NotFound { .. } => StatusCode::NOT_FOUND,
                    Refusal::MissingFiles { .. } | Refusal::Invalid { .. } => {
                        StatusCode::UNPROCESSABLE_ENTITY
                    }
                };
                (status, Json(refusal)).into_response()
            }
            Failure::Internal(e) => {
                eprintln!("internal error: {e:#}");
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(serde_json::json!({ "error": "internal", "detail": format!("{e:#}") })),
                )
                    .into_response()
            }
        }
    }
}

async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> Result<T, Failure> + Send + 'static,
) -> Result<T, Failure> {
    tokio::task::spawn_blocking(f).await.map_err(|e| Failure::Internal(e.into()))?
}

pub fn router(store: Arc<Store>) -> Router {
    router_for(store, None)
}

pub fn router_for(store: Arc<Store>, writer: Option<String>) -> Router {
    let mut state = AppState::new(store);
    state.writer = writer.map(Arc::from);
    Router::new()
        .route("/v0/latest", get(latest))
        .route("/v0/files/{sha256}", put(put_file).get(get_file))
        .route("/v0/land", post(land))
        .route("/v0/revert", post(revert))
        .route("/v0/log", get(log))
        .route("/v0/log/{number}", get(line))
        .route("/v0/tree", get(tree))
        .route("/v0/read", get(read))
        .route("/v0/search", get(search))
        .route("/v0/releases", get(releases).post(mark_release))
        .route("/v0/releases/{name}/changelog", get(changelog))
        .layer(DefaultBodyLimit::max(MAX_JSON_BYTES))
        .with_state(state)
}

fn only_writer(state: &AppState, request_id: Option<&str>, what: &str) -> Result<(), Failure> {
    match &state.writer {
        Some(prefix) if !request_id.is_some_and(|id| id.starts_with(&**prefix)) => {
            Err(Failure::Refused(Refusal::Invalid {
                detail: format!("this log takes {what} only from its one writer, request ids starting {prefix:?}; check which server you meant"),
            }))
        }
        _ => Ok(()),
    }
}

#[derive(Serialize, Deserialize)]
pub struct Latest {
    pub number: i64,
}

async fn latest(State(store): App) -> Result<Json<Latest>, Failure> {
    let number = blocking(move || store.latest()).await?;
    Ok(Json(Latest { number }))
}

#[derive(Serialize, Deserialize)]
pub struct Stored {
    pub sha256: String,
}

async fn put_file(
    State(store): App,
    Path(sha256): Path<String>,
    body: Body,
) -> Result<Json<Stored>, Failure> {
    let mut writer = store.blob_writer(&sha256)?;
    let mut chunks = body.into_data_stream();
    let mut size = 0u64;
    while let Some(chunk) = chunks.next().await {
        let chunk = chunk.map_err(|e| Failure::Internal(e.into()))?;
        size += chunk.len() as u64;
        tokio::task::block_in_place(|| writer.write(&chunk))?;
    }
    let sha256 = blocking(move || {
        let sha256 = writer.finish()?;
        store.record_size(&sha256, size)?;
        Ok(sha256)
    })
    .await?;
    Ok(Json(Stored { sha256 }))
}

#[derive(Deserialize)]
struct FileQuery {
    stored: Option<u8>,
}

async fn get_file(
    State(store): App,
    Path(sha256): Path<String>,
    Query(q): Query<FileQuery>,
) -> Result<Response, Failure> {
    if q.stored == Some(1) {
        return stream_stored(store, sha256).await;
    }
    stream_file(store, sha256, HeaderMap::new()).await
}

/// The zstd frame exactly as stored, so a client cache keeps it without recompressing.
/// The client hashes what it decompresses; nothing here vouches for the bytes.
async fn stream_stored(store: Arc<Store>, sha256: String) -> Result<Response, Failure> {
    let path = store.blob_file(&sha256)?;
    let file = match tokio::fs::File::open(&path).await {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(Failure::Refused(Refusal::NotFound { detail: format!("no file {sha256}") }));
        }
        Err(e) => return Err(e.into()),
    };
    let len = file.metadata().await?.len();
    let mut headers = HeaderMap::new();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/zstd"));
    headers.insert(header::CONTENT_LENGTH, HeaderValue::from(len));
    headers.insert(STORED_HEADER, HeaderValue::from_static("zstd"));
    if let Ok(value) = HeaderValue::from_str(&sha256) {
        headers.insert("x-nucleus-sha256", value);
    }
    let body = Body::from_stream(tokio_util::io::ReaderStream::new(file));
    Ok((headers, body).into_response())
}

/// Decompresses on a blocking thread. The first chunk is read before answering, so contents
/// damaged at the start fail with a status; damage later can only cut the body short.
async fn stream_file(store: Arc<Store>, sha256: String, mut headers: HeaderMap) -> Result<Response, Failure> {
    let detail = format!("no file {sha256}");
    let sha = sha256.clone();
    let opened = blocking(move || {
        let Some(mut reader) = store.open_blob(&sha)? else { return Ok(None) };
        let mut first = vec![0u8; READ_CHUNK];
        let n = reader.read(&mut first)?;
        first.truncate(n);
        Ok(Some((reader, first)))
    })
    .await?;
    let Some((mut reader, first)) = opened else {
        return Err(Failure::Refused(Refusal::NotFound { detail }));
    };

    let (tx, rx) = tokio::sync::mpsc::channel::<std::io::Result<Vec<u8>>>(4);
    tokio::task::spawn_blocking(move || {
        if first.is_empty() || tx.blocking_send(Ok(first)).is_err() {
            return;
        }
        let mut buf = vec![0u8; READ_CHUNK];
        loop {
            let item = match reader.read(&mut buf) {
                Ok(0) => return,
                Ok(n) => Ok(buf[..n].to_vec()),
                Err(e) => Err(e),
            };
            let failed = item.is_err();
            if tx.blocking_send(item).is_err() || failed {
                return;
            }
        }
    });
    let body = futures_util::stream::unfold(rx, |mut rx| async move { rx.recv().await.map(|item| (item, rx)) });

    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/octet-stream"));
    if let Ok(value) = HeaderValue::from_str(&sha256) {
        headers.insert("x-nucleus-sha256", value);
    }
    Ok((headers, Body::from_stream(body)).into_response())
}

async fn land(State(state): State<AppState>, Json(req): Json<LandRequest>) -> Result<Json<Landed>, Failure> {
    only_writer(&state, req.request_id.as_deref(), "lands")?;
    let store = state.store.clone();
    let landed = blocking(move || store.land(req)).await?;
    state.catch_up();
    Ok(Json(landed))
}

async fn revert(State(state): State<AppState>, Json(req): Json<RevertRequest>) -> Result<Json<Landed>, Failure> {
    only_writer(&state, req.request_id.as_deref(), "reverts")?;
    let store = state.store.clone();
    let landed = blocking(move || store.revert(req)).await?;
    state.catch_up();
    Ok(Json(landed))
}

async fn search(State(state): State<AppState>, RawQuery(raw): RawQuery) -> Result<Json<SearchResult>, Failure> {
    let pairs: Vec<(String, String)> = serde_urlencoded::from_str(raw.as_deref().unwrap_or(""))
        .map_err(|e| Failure::Refused(Refusal::Invalid { detail: e.to_string() }))?;
    let (params, at) = Params::from_query(&pairs).map_err(|detail| Failure::Refused(Refusal::Invalid { detail }))?;
    Ok(Json(blocking(move || state.search.search(&state.store, &params, at)).await?))
}

#[derive(Deserialize)]
struct LogQuery {
    after: Option<i64>,
    upto: Option<i64>,
    limit: Option<i64>,
}

async fn log(State(store): App, Query(q): Query<LogQuery>) -> Result<Json<Vec<Line>>, Failure> {
    let limit = q.limit.unwrap_or(DEFAULT_LOG_PAGE);
    Ok(Json(blocking(move || store.log(q.after.unwrap_or(0), q.upto, limit)).await?))
}

async fn line(State(store): App, Path(number): Path<i64>) -> Result<Json<Line>, Failure> {
    Ok(Json(blocking(move || store.line(number)).await?))
}

#[derive(Deserialize)]
struct AtQuery {
    at: Option<i64>,
}

async fn tree(State(store): App, Query(q): Query<AtQuery>) -> Result<Json<Vec<TreeEntry>>, Failure> {
    Ok(Json(blocking(move || store.tree(q.at)).await?))
}

#[derive(Deserialize)]
struct ReadQuery {
    path: String,
    at: Option<i64>,
}

async fn read(State(store): App, Query(q): Query<ReadQuery>) -> Result<Response, Failure> {
    let found = {
        let store = store.clone();
        let path = q.path.clone();
        blocking(move || store.file_at(&path, q.at)).await?
    };
    let Some(FileAt { sha256, executable, number }) = found else {
        return Err(Failure::Refused(Refusal::NotFound {
            detail: format!("{} does not exist there", q.path),
        }));
    };
    let mut headers = HeaderMap::new();
    headers.insert("x-nucleus-number", HeaderValue::from(number));
    headers.insert(EXECUTABLE_HEADER, HeaderValue::from_static(if executable { "true" } else { "false" }));
    stream_file(store, sha256, headers).await
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MarkRelease {
    pub name: String,
    pub number: i64,
    pub author: String,
}

async fn mark_release(
    State(state): State<AppState>,
    Json(req): Json<MarkRelease>,
) -> Result<Json<Release>, Failure> {
    only_writer(&state, None, "release marks")?;
    let store = state.store.clone();
    Ok(Json(blocking(move || store.mark_release(&req.name, req.number, &req.author)).await?))
}

async fn releases(State(store): App) -> Result<Json<Vec<Release>>, Failure> {
    Ok(Json(blocking(move || store.releases()).await?))
}

async fn changelog(State(store): App, Path(name): Path<String>) -> Result<Json<Changelog>, Failure> {
    Ok(Json(blocking(move || store.changelog(&name)).await?))
}
