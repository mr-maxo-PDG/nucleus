use anyhow::{bail, Result};
use nucleus_server::backup::{backup, restore, stamp, Bucket, DirBucket, GcsBucket, Outcome, Put, FILES, LOGS};
use nucleus_server::store::{FileChange, LandRequest, Store};
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tempfile::TempDir;

const TO: &str = "test-bucket";

struct Live {
    dir: TempDir,
    store: Store,
}

impl Live {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        Self { dir, store }
    }

    fn land(&self, files: &[(&str, Option<&str>)]) -> i64 {
        let files = files
            .iter()
            .map(|(path, content)| FileChange {
                path: (*path).into(),
                sha256: content.map(|c| self.store.put_blob(c.as_bytes()).unwrap()),
                executable: false,
                union_merged_from: None,
            })
            .collect();
        let built_on = self.store.latest().unwrap();
        let req = LandRequest { built_on, author: "a".into(), why: "w".into(), files, request_id: None, require_latest: false };
        self.store.land(req).unwrap().number
    }

    fn data(&self) -> &Path {
        self.dir.path()
    }
}

fn backed_up(outcome: Outcome) -> (String, i64, usize) {
    match outcome {
        Outcome::BackedUp { object, latest, sent, .. } => (object, latest, sent),
        other => panic!("expected a backup, got {other:?}"),
    }
}

/// Counts calls and can be told to fail one upload.
struct Spy<'a> {
    inner: &'a dyn Bucket,
    calls: AtomicUsize,
    puts: Mutex<Vec<String>>,
    fail_on: Option<String>,
}

impl<'a> Spy<'a> {
    fn new(inner: &'a dyn Bucket, fail_on: Option<String>) -> Self {
        Self { inner, calls: AtomicUsize::new(0), puts: Mutex::new(Vec::new()), fail_on }
    }
}

impl Bucket for Spy<'_> {
    fn list(&self, prefix: &str) -> Result<Vec<String>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.inner.list(prefix)
    }
    fn put_new(&self, name: &str, src: &Path) -> Result<Put> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if self.fail_on.as_deref() == Some(name) {
            bail!("planted failure uploading {name}");
        }
        self.puts.lock().unwrap().push(name.into());
        self.inner.put_new(name, src)
    }
    fn get(&self, name: &str, dest: &Path) -> Result<()> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.inner.get(name, dest)
    }
}

fn assert_same(live: &Store, restored_dir: &Path) {
    let restored = Store::open_existing(restored_dir).unwrap();
    let at = restored.latest().unwrap();
    assert_eq!(restored.tree(None).unwrap(), live.tree(Some(at)).unwrap());
    assert_eq!(restored.log(0, None, i64::MAX).unwrap(), live.log(0, Some(at), i64::MAX).unwrap());
    assert_eq!(restored.releases().unwrap(), live.releases().unwrap());
    for entry in restored.tree(None).unwrap() {
        assert_eq!(restored.read_blob(&entry.sha256).unwrap(), live.read_blob(&entry.sha256).unwrap());
    }
}

#[test]
fn a_restore_holds_every_line_release_and_file() {
    let live = Live::new();
    live.land(&[("a.txt", Some("one")), ("dir/b.txt", Some("two"))]);
    live.land(&[("a.txt", Some("three"))]);
    live.land(&[("dir/b.txt", None), ("c.bin", Some("\0\x01binary"))]);
    live.store.mark_release("0.1a", 3, "owner").unwrap();
    let bucket_dir = tempfile::tempdir().unwrap();
    let bucket = DirBucket::new(bucket_dir.path());
    let state = tempfile::tempdir().unwrap();

    let (_, latest, sent) = backed_up(backup(live.data(), &bucket, TO, state.path()).unwrap());
    assert_eq!((latest, sent), (3, 4));

    let into = tempfile::tempdir().unwrap();
    let restored = restore(&bucket, &into.path().join("r"), None).unwrap();
    assert!(restored.verify.problems.is_empty(), "{:?}", restored.verify.problems);
    assert_eq!((restored.latest, restored.releases, restored.files), (3, 1, 4));
    assert_eq!(restored.verify.blobs_rehashed, 4);
    assert_same(&live.store, &into.path().join("r"));
}

#[test]
fn an_unchanged_log_does_not_touch_the_bucket() {
    let live = Live::new();
    live.land(&[("a.txt", Some("one"))]);
    let bucket_dir = tempfile::tempdir().unwrap();
    let dir_bucket = DirBucket::new(bucket_dir.path());
    let state = tempfile::tempdir().unwrap();
    let (first, _, _) = backed_up(backup(live.data(), &dir_bucket, TO, state.path()).unwrap());
    let first_bytes = fs::read(bucket_dir.path().join(&first)).unwrap();

    let spy = Spy::new(&dir_bucket, None);
    assert_eq!(backup(live.data(), &spy, TO, state.path()).unwrap(), Outcome::Idle { latest: 1 });
    assert_eq!(spy.calls.load(Ordering::SeqCst), 0);

    // A release mark changes what a restore would hold, so it is backed up too.
    live.store.mark_release("r1", 1, "owner").unwrap();
    let (second, _, sent) = backed_up(backup(live.data(), &dir_bucket, TO, state.path()).unwrap());
    assert_eq!(sent, 0);
    live.land(&[("a.txt", Some("two"))]);
    let (third, latest, _) = backed_up(backup(live.data(), &dir_bucket, TO, state.path()).unwrap());
    assert_eq!(latest, 2);

    assert!(first < second && second < third, "{first} {second} {third}");
    assert_eq!(dir_bucket.list(LOGS).unwrap(), vec![first.clone(), second, third]);
    assert_eq!(fs::read(bucket_dir.path().join(&first)).unwrap(), first_bytes);
}

#[test]
fn a_file_already_in_the_bucket_is_not_sent_again() {
    let live = Live::new();
    live.land(&[("a.txt", Some("one")), ("b.txt", Some("two"))]);
    let bucket_dir = tempfile::tempdir().unwrap();
    let dir_bucket = DirBucket::new(bucket_dir.path());
    let state = tempfile::tempdir().unwrap();
    backup(live.data(), &dir_bucket, TO, state.path()).unwrap();

    live.land(&[("c.txt", Some("one")), ("d.txt", Some("new"))]);
    let spy = Spy::new(&dir_bucket, None);
    let (_, _, sent) = backed_up(backup(live.data(), &spy, TO, state.path()).unwrap());
    assert_eq!(sent, 1);
    let puts = spy.puts.lock().unwrap().clone();
    assert_eq!(puts.iter().filter(|p| p.starts_with(FILES)).count(), 1, "{puts:?}");

    // Without its record of what was sent, a backup lists the bucket instead of resending.
    for entry in fs::read_dir(state.path()).unwrap() {
        let path = entry.unwrap().path();
        if path.file_name().unwrap().to_string_lossy().starts_with("uploaded-") {
            fs::remove_file(path).unwrap();
        }
    }
    live.land(&[("e.txt", Some("two"))]);
    let spy = Spy::new(&dir_bucket, None);
    backed_up(backup(live.data(), &spy, TO, state.path()).unwrap());
    let puts = spy.puts.lock().unwrap().clone();
    assert_eq!(puts.iter().filter(|p| p.starts_with(FILES)).count(), 0, "{puts:?}");
}

#[test]
fn a_failed_file_upload_leaves_no_snapshot_and_the_next_run_completes() {
    let live = Live::new();
    live.land(&[("a.txt", Some("one")), ("b.txt", Some("two"))]);
    let bad = live.store.file_at("b.txt", None).unwrap().unwrap().sha256;
    let bucket_dir = tempfile::tempdir().unwrap();
    let dir_bucket = DirBucket::new(bucket_dir.path());
    let state = tempfile::tempdir().unwrap();

    let spy = Spy::new(&dir_bucket, Some(format!("{FILES}{bad}")));
    let err = backup(live.data(), &spy, TO, state.path()).unwrap_err();
    assert!(format!("{err:#}").contains("planted failure"), "{err:#}");
    assert!(dir_bucket.list(LOGS).unwrap().is_empty());
    assert!(!state.path().join("last.json").exists());

    // The other file may or may not have gone up before the failure stopped the workers.
    let (_, latest, sent) = backed_up(backup(live.data(), &dir_bucket, TO, state.path()).unwrap());
    assert!(latest == 1 && (1..=2).contains(&sent), "{latest} {sent}");
    assert!(dir_bucket.list(FILES).unwrap().contains(&format!("{FILES}{bad}")));
    let into = tempfile::tempdir().unwrap();
    let restored = restore(&dir_bucket, &into.path().join("r"), None).unwrap();
    assert!(restored.verify.problems.is_empty(), "{:?}", restored.verify.problems);
}

#[test]
fn a_damaged_stored_file_is_not_backed_up() {
    let live = Live::new();
    live.land(&[("a.txt", Some("one"))]);
    let sha = live.store.file_at("a.txt", None).unwrap().unwrap().sha256;
    let other = live.store.put_blob(b"something else").unwrap();
    fs::copy(live.store.blob_file(&other).unwrap(), live.store.blob_file(&sha).unwrap()).unwrap();
    let bucket_dir = tempfile::tempdir().unwrap();
    let dir_bucket = DirBucket::new(bucket_dir.path());
    let state = tempfile::tempdir().unwrap();

    let err = backup(live.data(), &dir_bucket, TO, state.path()).unwrap_err();
    assert!(format!("{err:#}").contains("damaged"), "{err:#}");
    assert!(dir_bucket.list("").unwrap().is_empty());
}

#[test]
fn nothing_in_a_bucket_is_replaced() {
    let bucket_dir = tempfile::tempdir().unwrap();
    let bucket = DirBucket::new(bucket_dir.path());
    let src = tempfile::tempdir().unwrap();
    fs::write(src.path().join("a"), "first").unwrap();
    fs::write(src.path().join("b"), "second").unwrap();
    assert_eq!(bucket.put_new("x/y", &src.path().join("a")).unwrap(), Put::Created);
    assert_eq!(bucket.put_new("x/y", &src.path().join("b")).unwrap(), Put::Exists);
    assert_eq!(fs::read_to_string(bucket_dir.path().join("x/y")).unwrap(), "first");
    assert_eq!(bucket.list("").unwrap(), vec!["x/y".to_string()]);
}

#[test]
fn restore_takes_the_newest_or_a_named_snapshot_and_only_into_a_new_folder() {
    let live = Live::new();
    live.land(&[("a.txt", Some("one"))]);
    let bucket_dir = tempfile::tempdir().unwrap();
    let bucket = DirBucket::new(bucket_dir.path());
    let state = tempfile::tempdir().unwrap();
    let (first, _, _) = backed_up(backup(live.data(), &bucket, TO, state.path()).unwrap());
    live.land(&[("a.txt", Some("two"))]);
    backed_up(backup(live.data(), &bucket, TO, state.path()).unwrap());

    let into = tempfile::tempdir().unwrap();
    assert_eq!(restore(&bucket, &into.path().join("new"), None).unwrap().latest, 2);
    let old = restore(&bucket, &into.path().join("old"), Some(&first)).unwrap();
    assert_eq!((old.latest, old.object), (1, first));
    assert_same(&live.store, &into.path().join("old"));
    let err = restore(&bucket, &into.path().join("new"), None).unwrap_err();
    assert!(format!("{err:#}").contains("not empty"), "{err:#}");
}

#[test]
fn a_restore_missing_a_file_fails() {
    let live = Live::new();
    live.land(&[("a.txt", Some("one"))]);
    let sha = live.store.file_at("a.txt", None).unwrap().unwrap().sha256;
    let bucket_dir = tempfile::tempdir().unwrap();
    let bucket = DirBucket::new(bucket_dir.path());
    let state = tempfile::tempdir().unwrap();
    backup(live.data(), &bucket, TO, state.path()).unwrap();
    fs::remove_file(bucket_dir.path().join(FILES).join(&sha)).unwrap();
    let into = tempfile::tempdir().unwrap();
    let err = restore(&bucket, &into.path().join("r"), None).unwrap_err();
    assert!(format!("{err:#}").contains(&sha), "{err:#}");
}

#[test]
fn stamps_are_utc_and_sort_as_time() {
    assert_eq!(stamp(0), "19700101T000000.000Z");
    assert_eq!(stamp(1_700_000_000_123), "20231114T221320.123Z");
    assert_eq!(stamp(951_782_400_000), "20000229T000000.000Z");
    assert!(stamp(1_799_999_999_999) < stamp(1_800_000_000_000));
}

/// Just enough of Cloud Storage's JSON API to check the requests curl sends.
mod fake_gcs {
    use super::*;
    use axum::body::Bytes;
    use axum::extract::{Path as UrlPath, Query, State};
    use axum::http::{HeaderMap, StatusCode};
    use axum::response::{IntoResponse, Response};
    use axum::routing::{get, post};
    use axum::{Json, Router};
    use serde_json::json;

    #[derive(Default)]
    pub struct Fake {
        pub objects: Mutex<BTreeMap<String, Vec<u8>>>,
        pub bad: Mutex<Vec<String>>,
        pub uploads: AtomicUsize,
    }

    type S = State<Arc<Fake>>;
    type Q = Query<HashMap<String, String>>;

    fn authorised(fake: &Fake, headers: &HeaderMap, what: &str) -> bool {
        let ok = headers.get("authorization").and_then(|v| v.to_str().ok()) == Some("Bearer tok");
        if !ok {
            fake.bad.lock().unwrap().push(format!("{what}: no token"));
        }
        ok
    }

    async fn token(headers: HeaderMap) -> Response {
        if headers.get("metadata-flavor").and_then(|v| v.to_str().ok()) != Some("Google") {
            return StatusCode::FORBIDDEN.into_response();
        }
        Json(json!({"access_token": "tok", "expires_in": 3599, "token_type": "Bearer"})).into_response()
    }

    async fn upload(State(f): S, UrlPath(bucket): UrlPath<String>, Query(q): Q, headers: HeaderMap, body: Bytes) -> Response {
        let name = q.get("name").cloned().unwrap_or_default();
        if bucket != "bkt" || q.get("uploadType").map(String::as_str) != Some("media")
            || q.get("ifGenerationMatch").map(String::as_str) != Some("0")
        {
            f.bad.lock().unwrap().push(format!("upload {bucket} {q:?}"));
            return StatusCode::BAD_REQUEST.into_response();
        }
        if !authorised(&f, &headers, &name) {
            return StatusCode::UNAUTHORIZED.into_response();
        }
        let mut objects = f.objects.lock().unwrap();
        if objects.contains_key(&name) {
            return (StatusCode::PRECONDITION_FAILED, "exists").into_response();
        }
        objects.insert(name.clone(), body.to_vec());
        f.uploads.fetch_add(1, Ordering::SeqCst);
        Json(json!({"name": name})).into_response()
    }

    // Two names a page, so paging is exercised; no "items" key on an empty page, as GCS does.
    async fn list(State(f): S, UrlPath(bucket): UrlPath<String>, Query(q): Q, headers: HeaderMap) -> Response {
        if bucket != "bkt" || !authorised(&f, &headers, "list") {
            return StatusCode::UNAUTHORIZED.into_response();
        }
        let prefix = q.get("prefix").cloned().unwrap_or_default();
        let start: usize = q.get("pageToken").map_or(0, |t| t.parse().unwrap());
        let names: Vec<String> = f.objects.lock().unwrap().keys().filter(|n| n.starts_with(&prefix)).cloned().collect();
        let page: Vec<_> = names.iter().skip(start).take(2).map(|n| json!({"name": n})).collect();
        let mut body = json!({});
        if !page.is_empty() {
            body["items"] = json!(page);
        }
        if start + 2 < names.len() {
            body["nextPageToken"] = json!((start + 2).to_string());
        }
        Json(body).into_response()
    }

    async fn media(State(f): S, UrlPath((bucket, name)): UrlPath<(String, String)>, Query(q): Q, headers: HeaderMap) -> Response {
        if bucket != "bkt" || q.get("alt").map(String::as_str) != Some("media") || !authorised(&f, &headers, &name) {
            return StatusCode::BAD_REQUEST.into_response();
        }
        match f.objects.lock().unwrap().get(&name) {
            Some(bytes) => bytes.clone().into_response(),
            None => (StatusCode::NOT_FOUND, "no such object").into_response(),
        }
    }

    pub fn start() -> (String, Arc<Fake>) {
        let fake = Arc::new(Fake::default());
        let app = Router::new()
            .route("/token", get(token))
            .route("/upload/storage/v1/b/{bucket}/o", post(upload))
            .route("/storage/v1/b/{bucket}/o", get(list))
            .route("/storage/v1/b/{bucket}/o/{name}", get(media))
            .with_state(fake.clone());
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
            rt.block_on(async move {
                let listener = tokio::net::TcpListener::from_std(listener).unwrap();
                axum::serve(listener, app).await.unwrap();
            });
        });
        (format!("http://{addr}"), fake)
    }
}

#[test]
fn cloud_storage_requests_are_conditional_authorised_and_paged() {
    let (base, fake) = fake_gcs::start();
    let bucket = GcsBucket::with_endpoints("bkt", "/nucleus/", &base, &format!("{base}/token")).unwrap();
    let live = Live::new();
    live.land(&[("a.txt", Some("one")), ("b.txt", Some("two")), ("c.txt", Some("three"))]);
    let state = tempfile::tempdir().unwrap();
    let (object, _, sent) = backed_up(backup(live.data(), &bucket, TO, state.path()).unwrap());
    assert_eq!(sent, 3);
    assert!(fake.objects.lock().unwrap().contains_key(&format!("nucleus/{object}")));

    let src = tempfile::tempdir().unwrap();
    fs::write(src.path().join("x"), "other").unwrap();
    assert_eq!(bucket.put_new(&object, &src.path().join("x")).unwrap(), Put::Exists);
    assert_eq!(bucket.list(FILES).unwrap().len(), 3);

    live.land(&[("d.txt", Some("four")), ("e.txt", Some("five"))]);
    backed_up(backup(live.data(), &bucket, TO, state.path()).unwrap());
    // A fresh state lists the bucket over several pages and sends nothing it already holds.
    let uploads = fake.uploads.load(Ordering::SeqCst);
    live.land(&[("f.txt", Some("one"))]);
    let fresh = tempfile::tempdir().unwrap();
    let (_, _, sent) = backed_up(backup(live.data(), &bucket, TO, fresh.path()).unwrap());
    assert_eq!(sent, 0);
    assert_eq!(fake.uploads.load(Ordering::SeqCst), uploads + 1);

    let into = tempfile::tempdir().unwrap();
    let restored = restore(&bucket, &into.path().join("r"), None).unwrap();
    assert!(restored.verify.problems.is_empty(), "{:?}", restored.verify.problems);
    assert_eq!(restored.latest, 3);
    assert_same(&live.store, &into.path().join("r"));
    let err = bucket.get("files/missing", &into.path().join("missing")).unwrap_err();
    assert!(format!("{err:#}").contains("no object"), "{err:#}");
    assert!(fake.bad.lock().unwrap().is_empty(), "{:?}", fake.bad.lock().unwrap());
}
