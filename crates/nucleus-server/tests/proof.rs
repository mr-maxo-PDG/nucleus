use nucleus_server::proof;
use std::path::Path;

const BIN: &str = env!("CARGO_BIN_EXE_nucleus-server");

#[test]
fn fifty_agents_two_hundred_fifty_changes_none_lost() {
    let dir = tempfile::tempdir().unwrap();
    let report = proof::many_agents(Path::new(BIN), dir.path(), 50, 5).unwrap();
    assert_eq!((report.changes, report.lost, report.gaps), (250, 0, 0));
}

#[test]
fn same_file_same_moment_exactly_one_lands() {
    let dir = tempfile::tempdir().unwrap();
    let report = proof::same_file(Path::new(BIN), dir.path(), 5, 50).unwrap();
    assert_eq!((report.landed, report.refused), (5, 5 * 49));
}

#[test]
fn killing_the_server_mid_write_leaves_nothing_half_landed() {
    let dir = tempfile::tempdir().unwrap();
    let report = proof::kill_mid_write(Path::new(BIN), dir.path(), 10, 8).unwrap();
    assert_eq!(report.half_landed, 0);
    assert!(report.acknowledged > 0);
}
