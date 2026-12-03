mod common;

use common::{objects, TestServer};
use nuc::cache::Cache;
use nucleus_server::store::sha256_hex;
use std::time::{Duration, SystemTime};

#[test]
fn objects_are_kept_as_the_servers_stored_frame() {
    let server = TestServer::start();
    server.land(0, &[("a.txt", Some(&b"compress me ".repeat(1000)))]);
    let home = tempfile::tempdir().unwrap();
    let cache = Cache::open(home.path()).unwrap();
    let sha = sha256_hex(&b"compress me ".repeat(1000));
    assert_eq!(cache.read(&sha, &server.client()).unwrap(), b"compress me ".repeat(1000));
    let kept = std::fs::read(cache.object_path(&sha).unwrap()).unwrap();
    assert_eq!(kept, std::fs::read(server.blob(&sha)).unwrap());
    assert!(kept.len() < 1000);
}

#[test]
fn a_tampered_stored_object_is_refused_and_never_placed() {
    let server = TestServer::start();
    server.land(0, &[("a.txt", Some(b"genuine"))]);
    let sha = sha256_hex(b"genuine");
    std::fs::write(server.blob(&sha), zstd::encode_all(&b"forged"[..], 3).unwrap()).unwrap();
    let home = tempfile::tempdir().unwrap();
    let cache = Cache::open(home.path()).unwrap();
    let err = cache.read(&sha, &server.client()).unwrap_err();
    assert!(format!("{err:#}").contains("refused"), "{err:#}");
    assert!(!cache.object_path(&sha).unwrap().exists());

    let mut damaged = zstd::encode_all(&b"genuine"[..], 3).unwrap();
    let last = damaged.len() - 1;
    damaged[last] ^= 0xff;
    std::fs::write(server.blob(&sha), damaged).unwrap();
    assert!(cache.read(&sha, &server.client()).is_err());
    assert!(objects(home.path()).is_empty());
    assert!(std::fs::read_dir(home.path().join("tmp")).unwrap().next().is_none());
}

#[test]
fn a_damaged_cached_object_is_not_served_and_is_fetched_again() {
    let server = TestServer::start();
    server.land(0, &[("a.txt", Some(b"right"))]);
    let sha = sha256_hex(b"right");
    let home = tempfile::tempdir().unwrap();
    let cache = Cache::open(home.path()).unwrap();
    cache.read(&sha, &server.client()).unwrap();
    std::fs::write(cache.object_path(&sha).unwrap(), zstd::encode_all(&b"wrong"[..], 3).unwrap()).unwrap();
    assert_eq!(cache.read_local(&sha).unwrap(), None);
    assert_eq!(cache.read(&sha, &server.client()).unwrap(), b"right");
    assert_eq!(cache.read_local(&sha).unwrap().as_deref(), Some(&b"right"[..]));
}

#[test]
fn len_verifies_as_read_does() {
    let server = TestServer::start();
    let bytes = b"length ".repeat(5000);
    server.land(0, &[("a.txt", Some(bytes.as_slice())), ("b.txt", Some(b"genuine"))]);
    let (sha, forged) = (sha256_hex(&bytes), sha256_hex(b"genuine"));
    let home = tempfile::tempdir().unwrap();
    let cache = Cache::open(home.path()).unwrap();
    assert_eq!(cache.len(&sha, &server.client()).unwrap(), Ok(bytes.len() as u64));
    assert_eq!(std::fs::read(cache.object_path(&sha).unwrap()).unwrap(), std::fs::read(server.blob(&sha)).unwrap());

    std::fs::write(cache.object_path(&sha).unwrap(), zstd::encode_all(&b"wrong"[..], 3).unwrap()).unwrap();
    assert_eq!(cache.len(&sha, &server.client()).unwrap(), Ok(bytes.len() as u64), "a damaged copy is fetched again");
    assert_eq!(cache.read_local(&sha).unwrap(), Some(bytes));

    std::fs::write(server.blob(&forged), zstd::encode_all(&b"forged"[..], 3).unwrap()).unwrap();
    let err = cache.len(&forged, &server.client()).unwrap_err();
    assert!(format!("{err:#}").contains("refused"), "{err:#}");
    assert!(!cache.object_path(&forged).unwrap().exists());
    assert!(cache.len(&"ab".repeat(32), &server.client()).unwrap().is_err(), "absent is not-found, not an error");
}

#[test]
fn objects_and_trees_are_read_from_the_cache_once_fetched() {
    let home = tempfile::tempdir().unwrap();
    let cache = Cache::open(home.path()).unwrap();
    let sha = sha256_hex(b"kept");
    let client = {
        let server = TestServer::start();
        server.land(0, &[("a.txt", Some(b"kept"))]);
        let client = server.client();
        assert_eq!(cache.tree(1, &client).unwrap().unwrap().len(), 1);
        cache.read(&sha, &client).unwrap();
        client
    };
    assert_eq!(cache.tree(1, &client).unwrap().unwrap()[0].sha256, sha);
    assert_eq!(cache.read(&sha, &client).unwrap(), b"kept");
}

#[test]
fn two_servers_at_the_same_number_keep_their_own_trees() {
    let home = tempfile::tempdir().unwrap();
    let cache = Cache::open(home.path()).unwrap();
    let (a, b) = (TestServer::start(), TestServer::start());
    a.land(0, &[("a.txt", Some(b"from a"))]);
    b.land(0, &[("b.txt", Some(b"from b"))]);
    assert_eq!(cache.tree(1, &a.client()).unwrap().unwrap()[0].path, "a.txt");
    assert_eq!(cache.tree(1, &b.client()).unwrap().unwrap()[0].path, "b.txt");
    assert_eq!(cache.tree(1, &a.client()).unwrap().unwrap()[0].path, "a.txt");
}

#[test]
fn a_flat_tree_from_before_is_never_served_and_is_evicted() {
    let home = tempfile::tempdir().unwrap();
    let cache = Cache::open(home.path()).unwrap();
    let server = TestServer::start();
    server.land(0, &[("real.txt", Some(b"real"))]);
    let flat = home.path().join("trees").join("1");
    std::fs::write(&flat, zstd::encode_all(&br#"[{"path":"stale.txt","sha256":"00","size":1,"executable":false,"number":1}]"#[..], 3).unwrap()).unwrap();
    assert_eq!(cache.tree(1, &server.client()).unwrap().unwrap()[0].path, "real.txt");
    assert!(cache.usage().unwrap() > 0);
    cache.evict(0).unwrap();
    assert!(!flat.exists());
}

fn set_age(path: &std::path::Path, seconds_ago: u64) {
    let file = std::fs::File::options().write(true).open(path).unwrap();
    file.set_modified(SystemTime::now() - Duration::from_secs(seconds_ago)).unwrap();
}

#[test]
fn eviction_removes_the_least_recently_read_down_to_ninety_percent_and_spares_pins() {
    let server = TestServer::start();
    let home = tempfile::tempdir().unwrap();
    let cache = Cache::open(home.path()).unwrap();
    let client = server.client();
    let mut shas = Vec::new();
    for i in 0..10u32 {
        // Incompressible, so every object is about the same size on disk.
        let bytes: Vec<u8> = (0..4096u32).map(|j| (j.wrapping_mul(2654435761).wrapping_add(i * 7919) >> 11) as u8).collect();
        let sha = client.put_file(&bytes).unwrap();
        cache.read(&sha, &client).unwrap();
        shas.push(sha);
    }
    for (i, sha) in shas.iter().enumerate() {
        set_age(&cache.object_path(sha).unwrap(), 1000 - i as u64 * 10);
    }
    let total = cache.usage().unwrap();
    assert_eq!(cache.evict(total).unwrap().removed, 0, "at the limit nothing goes");

    let pin = cache.pin(&shas[0]);
    let limit = total / 2;
    let report = cache.evict(limit).unwrap();
    assert!(report.after <= limit / 10 * 9, "{report:?}");
    assert_eq!(report.after, cache.usage().unwrap());
    assert_eq!(report.kept_pinned, 1);
    assert!(cache.object_path(&shas[0]).unwrap().exists(), "pinned while being served");
    let kept: Vec<bool> = shas.iter().map(|s| cache.object_path(s).unwrap().exists()).collect();
    let first_kept = kept.iter().skip(1).position(|k| *k).unwrap() + 1;
    assert!(kept[first_kept..].iter().all(|k| *k), "only the oldest go: {kept:?}");
    drop(pin);

    cache.read_local(&shas[9]).unwrap().unwrap();
    let report = cache.evict(cache.usage().unwrap() - 1).unwrap();
    assert!(report.removed >= 1);
    assert!(cache.object_path(&shas[9]).unwrap().exists(), "the latest read is the last to go");
}

#[test]
fn concurrent_adders_in_threads_and_processes_agree() {
    let server = TestServer::start();
    let mut files = Vec::new();
    for i in 0..20u32 {
        files.push((format!("f{i}.txt"), format!("contents {i}").repeat(50).into_bytes()));
    }
    let refs: Vec<(&str, Option<&[u8]>)> = files.iter().map(|(p, b)| (p.as_str(), Some(b.as_slice()))).collect();
    server.land(0, &refs);
    let home = tempfile::tempdir().unwrap();

    std::thread::scope(|scope| {
        for _ in 0..8 {
            scope.spawn(|| {
                let cache = Cache::open(home.path()).unwrap();
                let client = server.client();
                for (_, bytes) in &files {
                    assert_eq!(&cache.read(&sha256_hex(bytes), &client).unwrap(), bytes);
                }
            });
        }
    });
    let children: Vec<_> = (0..6)
        .map(|_| {
            std::process::Command::new(common::NUC)
                .args(["cat", "f7.txt", "--server", &server.addr])
                .env("NUC_HOME", home.path())
                .stdout(std::process::Stdio::piped())
                .spawn()
                .unwrap()
        })
        .collect();
    for child in children {
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success());
        assert_eq!(out.stdout, files[7].1);
    }
    assert_eq!(objects(home.path()).len(), 20);
    assert!(std::fs::read_dir(home.path().join("tmp")).unwrap().next().is_none());
    let cache = Cache::open(home.path()).unwrap();
    for (_, bytes) in &files {
        assert_eq!(&cache.read_local(&sha256_hex(bytes)).unwrap().unwrap(), bytes);
    }
}
