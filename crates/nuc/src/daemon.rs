//! One daemon per machine hosts every view and is the only process that evicts from the
//! cache. The CLI reaches it over loopback HTTP with the token in `<home>/daemon.json`.

use crate::cache::Cache;
use crate::view::backend::Backend;
use crate::view::db::{root_text, Db, ViewRow};
use crate::view::{clean_tmp, find_marker, instance_of, marker_path, Change, DiscardReport, Status, SubmitAnswer, SyncReport, View, ViewInfo, STASH_DIR, TMP_DIR};
#[cfg(not(windows))]
use crate::view::WINDOWS_ONLY;
use anyhow::{anyhow, bail, Context, Result};
use axum::extract::{Path as UrlPath, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use nucleus_server::client::Client;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const TOKEN_HEADER: &str = "x-nuc-token";
const EVICT_EVERY: Duration = Duration::from_secs(60);
const START_WAIT: Duration = Duration::from_secs(30);

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DaemonInfo {
    pub port: u16,
    pub pid: u32,
    pub token: String,
}

#[derive(Serialize, Deserialize)]
pub struct Ping {
    pub pid: u32,
}

#[derive(Serialize, Deserialize)]
pub struct CreateView {
    pub root: PathBuf,
    pub at: Option<i64>,
    pub server: String,
}

#[derive(Serialize, Deserialize)]
pub struct SubmitRequest {
    pub why: String,
    pub author: String,
    /// What a pre-submit hook graded; the submit lands exactly this or nothing.
    #[serde(default)]
    pub expect: Option<Vec<Change>>,
}

#[derive(Serialize, Deserialize)]
pub struct SyncRequest {
    pub to: Option<i64>,
}

#[derive(Serialize, Deserialize)]
pub struct ResolveRequest {
    pub paths: Vec<String>,
}

#[derive(Serialize, Deserialize)]
pub struct UnviewRequest {
    pub force: bool,
}

#[derive(Serialize, Deserialize)]
struct ErrorBody {
    error: String,
}

pub fn platform_backend() -> Result<Arc<dyn Backend>> {
    #[cfg(windows)]
    {
        Ok(Arc::new(crate::view::projfs::ProjFs))
    }
    #[cfg(not(windows))]
    {
        bail!("{WINDOWS_ONLY}")
    }
}

enum Slot {
    Running(Arc<View>),
    Failed(String),
}

pub struct Daemon {
    cache: Arc<Cache>,
    db: Arc<Db>,
    backend: Arc<dyn Backend>,
    views: Mutex<HashMap<String, Slot>>,
    token: String,
    creating: Mutex<()>,
    _lock: File,
}

pub struct Handle {
    pub info: DaemonInfo,
    daemon: Arc<Daemon>,
    stop: Arc<AtomicBool>,
    shutdown: Option<tokio::sync::oneshot::Sender<()>>,
    thread: Option<std::thread::JoinHandle<Result<()>>>,
    evictor: Option<std::thread::JoinHandle<()>>,
}

impl Handle {
    pub fn wait(mut self) -> Result<()> {
        self.thread.take().map_or(Ok(()), |t| t.join().map_err(|_| anyhow!("the daemon thread panicked"))?)
    }

    /// Stops serving and every view, and releases the daemon lock.
    pub fn stop(mut self) -> Result<()> {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
        let result = self.thread.take().map_or(Ok(()), |t| t.join().map_err(|_| anyhow!("the daemon thread panicked"))?);
        if let Some(evictor) = self.evictor.take() {
            let _ = evictor.join();
        }
        self.daemon.stop_all();
        result
    }
}

/// Starts the daemon for `home` on a thread: views come back up, then it answers.
pub fn serve(home: &Path, backend: Arc<dyn Backend>) -> Result<Handle> {
    std::fs::create_dir_all(home)?;
    let lock = File::create(home.join("daemon.lock"))?;
    if lock.try_lock().is_err() {
        bail!("a daemon is already running for {}", home.display());
    }
    let cache = Cache::open(home)?;
    cache.clear_stale_tmp()?;
    let limit = crate::config::cache_limit()?;
    let db = Arc::new(Db::open(home)?);
    let daemon = Arc::new(Daemon {
        cache,
        db,
        backend,
        views: Mutex::new(HashMap::new()),
        token: crate::config::random_hex(32)?,
        creating: Mutex::new(()),
        _lock: lock,
    });
    daemon.restart_views()?;

    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build()?;
    let listener = runtime.block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))?;
    let port = listener.local_addr()?.port();
    let info = DaemonInfo { port, pid: std::process::id(), token: daemon.token.clone() };
    write_info(home, &info)?;
    let exe = std::env::current_exe().map(|e| e.display().to_string()).unwrap_or_default();
    eprintln!("{} daemon pid {} exe {exe}", crate::view::db::now_ms(), info.pid);

    let stop = Arc::new(AtomicBool::new(false));
    let evictor = {
        let (daemon, stop) = (daemon.clone(), stop.clone());
        std::thread::spawn(move || {
            let mut last: Option<Instant> = None;
            while !stop.load(Ordering::SeqCst) {
                if last.is_none_or(|t| t.elapsed() >= EVICT_EVERY) {
                    if let Err(e) = daemon.cache.evict(limit) {
                        eprintln!("eviction failed: {e:#}");
                    }
                    last = Some(Instant::now());
                }
                std::thread::sleep(Duration::from_millis(200));
            }
        })
    };

    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    let app = router(daemon.clone());
    let thread = std::thread::spawn(move || {
        runtime.block_on(async move {
            axum::serve(listener, app).with_graceful_shutdown(async move { let _ = rx.await; }).await?;
            Ok(())
        })
    });
    Ok(Handle { info, daemon, stop, shutdown: Some(tx), thread: Some(thread), evictor: Some(evictor) })
}

fn write_info(home: &Path, info: &DaemonInfo) -> Result<()> {
    let tmp = home.join(format!("daemon.json.{}", std::process::id()));
    std::fs::write(&tmp, serde_json::to_vec(info)?)?;
    std::fs::rename(&tmp, home.join("daemon.json"))?;
    Ok(())
}

impl Daemon {
    fn restart_views(&self) -> Result<()> {
        for row in self.db.views()? {
            let slot = match View::load(&row, self.cache.clone(), self.db.clone()).and_then(|view| {
                view.start(self.backend.as_ref())?;
                Ok(view)
            }) {
                Ok(view) => Slot::Running(view),
                Err(e) => {
                    eprintln!("view {} at {}: {e:#}", row.id, row.root.display());
                    Slot::Failed(format!("{e:#}"))
                }
            };
            self.views.lock().unwrap_or_else(|e| e.into_inner()).insert(row.id.clone(), slot);
        }
        Ok(())
    }

    fn stop_all(&self) {
        let views: Vec<Arc<View>> = self
            .views
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .filter_map(|s| match s {
                Slot::Running(v) => Some(v.clone()),
                Slot::Failed(_) => None,
            })
            .collect();
        for view in views {
            view.stop();
        }
    }

    fn view(&self, id: &str) -> Result<Arc<View>> {
        match self.views.lock().unwrap_or_else(|e| e.into_inner()).get(id) {
            Some(Slot::Running(view)) => Ok(view.clone()),
            Some(Slot::Failed(e)) => bail!("view {id} is not running: {e}"),
            None => bail!("no view {id} is registered"),
        }
    }

    pub fn create(&self, req: CreateView) -> Result<ViewInfo> {
        let _creating = self.creating.lock().unwrap_or_else(|e| e.into_inner());
        self.backend.check()?;
        let root = std::path::absolute(&req.root)?;
        if root.exists() {
            if !root.is_dir() || std::fs::read_dir(&root)?.next().is_some() {
                bail!("{} must be an empty folder or not exist", root.display());
            }
        } else {
            std::fs::create_dir_all(&root).with_context(|| format!("creating {}", root.display()))?;
        }
        let folded = |p: &Path| crate::view::index::fold(&root_text(p));
        for row in self.db.views()? {
            let (a, b) = (folded(&root), folded(&row.root));
            if a == b || a.starts_with(&format!("{b}{}", std::path::MAIN_SEPARATOR)) || b.starts_with(&format!("{a}{}", std::path::MAIN_SEPARATOR)) {
                bail!("{} overlaps view {} at {}", root.display(), row.id, row.root.display());
            }
        }
        let client = Client::new(&req.server);
        let base = crate::api::resolve(&client, req.at)?;
        if let Err(refusal) = self.cache.tree(base, &client)? {
            bail!("{}", crate::api::describe(&refusal));
        }
        let id = crate::config::random_hex(16)?;
        let row = ViewRow { id: id.clone(), root: root.clone(), server: req.server, base, moving_from: None };
        self.backend.prepare(&root, instance_of(&id)?)?;
        self.db.add(&row)?;
        let started = View::load(&row, self.cache.clone(), self.db.clone()).and_then(|view| {
            view.start(self.backend.as_ref())?;
            let marker = marker_path(&root);
            let written = std::fs::create_dir_all(marker.parent().unwrap())
                .and_then(|_| std::fs::write(&marker, &id))
                .with_context(|| format!("writing {}", marker.display()));
            if let Err(e) = written {
                view.stop();
                return Err(e);
            }
            Ok(view)
        });
        match started {
            Ok(view) => {
                let info = view.info(None);
                self.views.lock().unwrap_or_else(|e| e.into_inner()).insert(id, Slot::Running(view));
                Ok(info)
            }
            Err(e) => {
                let _ = self.db.remove(&id);
                Err(e)
            }
        }
    }

    pub fn list(&self) -> Result<Vec<ViewInfo>> {
        let views = self.views.lock().unwrap_or_else(|e| e.into_inner());
        Ok(self
            .db
            .views()?
            .into_iter()
            .map(|row| match views.get(&row.id) {
                Some(Slot::Running(view)) => view.info(None),
                other => ViewInfo {
                    id: row.id,
                    root: row.root,
                    server: row.server,
                    base: row.base,
                    running: false,
                    error: match other {
                        Some(Slot::Failed(e)) => Some(e.clone()),
                        _ => Some("not started".into()),
                    },
                    hydration: None,
                },
            })
            .collect())
    }

    pub fn unview(&self, id: &str, force: bool) -> Result<ViewInfo> {
        let row = self.db.view(id)?.ok_or_else(|| anyhow!("no view {id} is registered"))?;
        let view = self.view(id);
        match &view {
            Ok(view) => {
                let changes = view.changes()?;
                if !changes.is_empty() && !force {
                    let paths: Vec<&str> = changes.iter().map(|c| c.path.as_str()).collect();
                    bail!("{} unsubmitted changes ({}); submit them or pass --force", changes.len(), paths.join(", "));
                }
                view.stop();
            }
            Err(e) if !force => bail!("{e:#}; its changes cannot be checked, pass --force to unregister it anyway"),
            Err(_) => {}
        }
        remove_marker(&row.root, &row.id);
        self.db.remove(id)?;
        let info = ViewInfo { id: row.id, root: row.root, server: row.server, base: row.base, running: false, error: None, hydration: None };
        self.views.lock().unwrap_or_else(|e| e.into_inner()).remove(id);
        Ok(info)
    }
}

/// Removes the marker folder of a stopped view, all but a stash still holding files: those are
/// the user's old bytes from a swap that never finished. A forced unview of a view that is not
/// running ran no status, so tmp can still hold staged files.
fn remove_marker(root: &Path, id: &str) {
    let marker = marker_path(root);
    let _ = std::fs::remove_file(&marker);
    let Some(dir) = marker.parent() else { return };
    clean_tmp(root, id);
    let _ = std::fs::remove_dir(dir.join(TMP_DIR));
    let _ = std::fs::remove_dir(dir.join(STASH_DIR));
    let _ = std::fs::remove_file(dir.join(crate::hydration::FILE));
    let _ = std::fs::remove_dir(dir);
}

type Shared = State<Arc<Daemon>>;

fn router(daemon: Arc<Daemon>) -> Router {
    Router::new()
        .route("/ping", get(ping))
        .route("/views", get(list).post(create))
        .route("/views/{id}/status", post(status))
        .route("/views/{id}/submit", post(submit))
        .route("/views/{id}/submit-graded", post(submit))
        .route("/views/{id}/sync", post(sync))
        .route("/views/{id}/discard", post(discard))
        .route("/views/{id}/unview", post(unview))
        .route("/views/{id}/resolve", post(resolve))
        .with_state(daemon)
}

async fn run<T: Serialize + Send + 'static>(
    daemon: Arc<Daemon>,
    headers: HeaderMap,
    f: impl FnOnce(&Daemon) -> Result<T> + Send + 'static,
) -> Response {
    let token = headers.get(TOKEN_HEADER).and_then(|v| v.to_str().ok());
    if token != Some(daemon.token.as_str()) {
        return (StatusCode::UNAUTHORIZED, Json(ErrorBody { error: "wrong token".into() })).into_response();
    }
    match tokio::task::spawn_blocking(move || f(&daemon)).await {
        Ok(Ok(value)) => Json(value).into_response(),
        Ok(Err(e)) => (StatusCode::INTERNAL_SERVER_ERROR, Json(ErrorBody { error: format!("{e:#}") })).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(ErrorBody { error: format!("{e}") })).into_response(),
    }
}

async fn ping(State(d): Shared, headers: HeaderMap) -> Response {
    run(d, headers, |_| Ok(Ping { pid: std::process::id() })).await
}

async fn list(State(d): Shared, headers: HeaderMap) -> Response {
    run(d, headers, |d| d.list()).await
}

async fn create(State(d): Shared, headers: HeaderMap, Json(req): Json<CreateView>) -> Response {
    run(d, headers, move |d| d.create(req)).await
}

async fn status(State(d): Shared, UrlPath(id): UrlPath<String>, headers: HeaderMap) -> Response {
    run(d, headers, move |d| d.view(&id)?.status()).await
}

async fn submit(State(d): Shared, UrlPath(id): UrlPath<String>, headers: HeaderMap, Json(req): Json<SubmitRequest>) -> Response {
    run(d, headers, move |d| d.view(&id)?.submit(&req.why, &req.author, req.expect.as_deref())).await
}

async fn sync(State(d): Shared, UrlPath(id): UrlPath<String>, headers: HeaderMap, Json(req): Json<SyncRequest>) -> Response {
    run(d, headers, move |d| d.view(&id)?.sync(req.to)).await
}

async fn discard(State(d): Shared, UrlPath(id): UrlPath<String>, headers: HeaderMap) -> Response {
    run(d, headers, move |d| d.view(&id)?.discard()).await
}

async fn resolve(State(d): Shared, UrlPath(id): UrlPath<String>, headers: HeaderMap, Json(req): Json<ResolveRequest>) -> Response {
    run(d, headers, move |d| d.view(&id)?.resolve(&req.paths)).await
}

async fn unview(State(d): Shared, UrlPath(id): UrlPath<String>, headers: HeaderMap, Json(req): Json<UnviewRequest>) -> Response {
    run(d, headers, move |d| d.unview(&id, req.force)).await
}

pub struct DaemonClient {
    base: String,
    token: String,
    agent: ureq::Agent,
}

impl DaemonClient {
    fn new(info: &DaemonInfo) -> Self {
        let agent = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .proxy(None)
            .timeout_connect(Some(Duration::from_secs(2)))
            .build()
            .into();
        Self { base: format!("http://127.0.0.1:{}", info.port), token: info.token.clone(), agent }
    }

    /// The running daemon for `home`, if `daemon.json` names one that answers with its token.
    pub fn connect(home: &Path) -> Option<Self> {
        let info: DaemonInfo = serde_json::from_slice(&std::fs::read(home.join("daemon.json")).ok()?).ok()?;
        let client = Self::new(&info);
        let ping: Ping = client.get("/ping").ok()?;
        (ping.pid == info.pid).then_some(client)
    }

    /// Connects, starting the daemon detached if none answers.
    pub fn ensure(home: &Path) -> Result<Self> {
        if let Some(client) = Self::connect(home) {
            return Ok(client);
        }
        platform_backend()?.check()?;
        eprintln!("nuc: the daemon was not running; starting it");
        spawn_detached(home)?;
        let deadline = Instant::now() + START_WAIT;
        while Instant::now() < deadline {
            if let Some(client) = Self::connect(home) {
                return Ok(client);
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        bail!("the daemon did not answer within {}s; see {}", START_WAIT.as_secs(), home.join("daemon.log").display())
    }

    fn get<T: DeserializeOwned>(&self, path: &str) -> Result<T> {
        let res = self.agent.get(format!("{}{path}", self.base)).header(TOKEN_HEADER, &self.token).call()?;
        Self::answer(res)
    }

    fn post<B: Serialize, T: DeserializeOwned>(&self, path: &str, body: &B) -> Result<T> {
        let res = self.agent.post(format!("{}{path}", self.base)).header(TOKEN_HEADER, &self.token).send_json(body)?;
        Self::answer(res)
    }

    fn answer<T: DeserializeOwned>(mut res: ureq::http::Response<ureq::Body>) -> Result<T> {
        let status = res.status();
        let text = res.body_mut().with_config().limit(1 << 30).read_to_string()?;
        if status.is_success() {
            return Ok(serde_json::from_str(&text)?);
        }
        match serde_json::from_str::<ErrorBody>(&text) {
            Ok(body) => bail!("{}", body.error),
            Err(_) => bail!("daemon answered {status}: {text}"),
        }
    }

    pub fn create(&self, req: &CreateView) -> Result<ViewInfo> {
        self.post("/views", req)
    }

    pub fn list(&self) -> Result<Vec<ViewInfo>> {
        self.get("/views")
    }

    pub fn status(&self, id: &str) -> Result<Status> {
        self.post(&format!("/views/{id}/status"), &())
    }

    pub fn submit(&self, id: &str, req: &SubmitRequest) -> Result<SubmitAnswer> {
        if req.expect.is_none() {
            return self.post(&format!("/views/{id}/submit"), req);
        }
        // Its own route: a daemon from before hooks ignores `expect`, but answers this one 404.
        self.post(&format!("/views/{id}/submit-graded"), req).map_err(|e| {
            if e.to_string().contains("404") {
                anyhow!("the running nuc daemon predates pre-submit hooks; stop it and submit again; nothing landed")
            } else {
                e
            }
        })
    }

    pub fn sync(&self, id: &str, to: Option<i64>) -> Result<SyncReport> {
        self.post(&format!("/views/{id}/sync"), &SyncRequest { to })
    }

    pub fn discard(&self, id: &str) -> Result<DiscardReport> {
        self.post(&format!("/views/{id}/discard"), &())
    }

    /// Ends the conflicts on `paths`, taking what is on disk; returns them as recorded.
    pub fn resolve(&self, id: &str, paths: &[String]) -> Result<Vec<String>> {
        self.post(&format!("/views/{id}/resolve"), &ResolveRequest { paths: paths.to_vec() })
    }

    pub fn unview(&self, id: &str, force: bool) -> Result<ViewInfo> {
        self.post(&format!("/views/{id}/unview"), &UnviewRequest { force })
    }
}

/// The view id for the folder `cwd` is in.
pub fn view_here(cwd: &Path) -> Result<String> {
    Ok(find_marker(cwd)?.1)
}

#[cfg(windows)]
fn spawn_detached(home: &Path) -> Result<()> {
    use std::os::windows::io::AsRawHandle;
    use std::os::windows::process::CommandExt;
    use windows_sys::Win32::Foundation::{SetHandleInformation, HANDLE_FLAG_INHERIT};
    use windows_sys::Win32::System::Threading::{CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW, DETACHED_PROCESS};
    // spawn passes every inheritable handle on, so the daemon would hold our caller's stdout
    // pipe open for its whole life and a caller reading to EOF would never return.
    for handle in [std::io::stdin().as_raw_handle(), std::io::stdout().as_raw_handle(), std::io::stderr().as_raw_handle()] {
        unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0) };
    }
    std::fs::create_dir_all(home).with_context(|| format!("creating {}", home.display()))?;
    let home = &std::path::absolute(home)?;
    let log = std::fs::OpenOptions::new().create(true).append(true).open(home.join("daemon.log"))?;
    // A process's cwd holds its folder open, so a daemon left in the caller's cwd (often a view
    // or the folder of views) keeps it from being renamed or removed until the daemon exits.
    std::process::Command::new(std::env::current_exe()?)
        .arg("daemon")
        .current_dir(home)
        .env("NUC_HOME", home)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(log)
        .creation_flags(CREATE_NO_WINDOW | DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP)
        .spawn()
        .context("starting the daemon")?;
    Ok(())
}

#[cfg(not(windows))]
fn spawn_detached(_home: &Path) -> Result<()> {
    bail!("{WINDOWS_ONLY}")
}
