//! The Pokec loader of `benches/pokec_bench.rs` (`benches/pokec/loader.rs`)
//! on a tiny file in the SNAP format, so its parsing keeps working while the
//! bench itself, which needs the real 560 MB download, never runs in CI.

#[allow(dead_code)]
#[path = "../benches/pokec/loader.rs"]
mod loader;

use std::io::Cursor;

use loader::{parse_friendship, parse_profile, read_friendships, read_users, Input, User};

/// A profile line with the 60 columns of the SNAP file: the first eight as
/// given, the rest `null`.
fn profile(head: [&str; 8]) -> String {
    let mut cols: Vec<&str> = head.to_vec();
    cols.resize(60, "null");
    cols.join("\t")
}

fn fixture_profiles() -> String {
    [
        // Out of id order, as in the SNAP file.
        profile([
            "3",
            "1",
            "35",
            "0",
            "bratislavsky kraj, bratislava - petrzalka",
            "2012-05-25 23:32:00.0",
            "2010-05-23 00:00:00.0",
            "0",
        ]),
        profile([
            "1",
            "1",
            "14",
            "1",
            "zilinsky kraj, zilina",
            "2012-05-25 11:20:00.0",
            "2005-04-03 00:00:00.0",
            "26",
        ]),
        profile(["2", "0", "null", "null", "null", "null", "null", "null"]),
        profile([
            "7",
            "1",
            "62",
            "1",
            "trnavsky kraj, trnava",
            "2012-05-24 08:00:00.0",
            "2003-01-01 00:00:00.0",
            "41",
        ]),
        String::new(),
    ]
    .join("\n")
}

const FIXTURE_FRIENDSHIPS: &str = "1\t3\n1\t2\n3\t1\n2\t7\n7\t1\nnot a line\n\n";

#[test]
fn a_profile_line_gives_the_fields_the_bench_keeps() {
    let user = parse_profile(&profile([
        "1",
        "1",
        "14",
        "1",
        "zilinsky kraj, zilina",
        "2012-05-25 11:20:00.0",
        "2005-04-03 00:00:00.0",
        "26",
    ]))
    .expect("a profile");
    assert_eq!(
        user,
        User {
            id: 1,
            age: Some(26),
            gender: Some(1),
            region: Some("zilinsky kraj, zilina".to_string()),
            completion_percentage: Some(14),
        }
    );
}

#[test]
fn null_columns_are_left_out() {
    let user = parse_profile(&profile([
        "2", "0", "null", "null", "null", "null", "null", "null",
    ]))
    .expect("a profile");
    assert_eq!(user.id, 2);
    assert_eq!(user.age, None);
    assert_eq!(user.gender, None);
    assert_eq!(user.region, None);
    assert_eq!(user.completion_percentage, None);
}

#[test]
fn a_line_without_a_user_id_is_no_profile() {
    assert_eq!(parse_profile(""), None);
    assert_eq!(parse_profile("null\t1\t2"), None);
    assert_eq!(parse_profile("x\t1"), None);
}

#[test]
fn a_friendship_line_is_two_user_ids() {
    assert_eq!(parse_friendship("1\t13"), Some((1, 13)));
    assert_eq!(parse_friendship("1\t13\r"), Some((1, 13)));
    assert_eq!(parse_friendship(""), None);
    assert_eq!(parse_friendship("1"), None);
    assert_eq!(parse_friendship("1\t2\t3"), None);
    assert_eq!(parse_friendship("a\tb"), None);
}

#[test]
fn users_are_read_sorted_by_id_and_cut_at_the_limit() {
    let all = read_users(Cursor::new(fixture_profiles()), None).unwrap();
    assert_eq!(all.iter().map(|u| u.id).collect::<Vec<_>>(), [1, 2, 3, 7]);
    let first3 = read_users(Cursor::new(fixture_profiles()), Some(3)).unwrap();
    assert_eq!(first3.iter().map(|u| u.id).collect::<Vec<_>>(), [1, 2, 3]);
    assert_eq!(
        first3[2].age,
        Some(0),
        "AGE 0 is a value, not a missing one"
    );
}

#[test]
fn friendships_to_users_outside_the_limit_are_dropped() {
    let all = read_friendships(Cursor::new(FIXTURE_FRIENDSHIPS), None).unwrap();
    assert_eq!(all, [(1, 3), (1, 2), (3, 1), (2, 7), (7, 1)]);
    let first3 = read_friendships(Cursor::new(FIXTURE_FRIENDSHIPS), Some(3)).unwrap();
    assert_eq!(first3, [(1, 3), (1, 2), (3, 1)]);
}

#[test]
fn a_profile_that_is_not_utf8_is_still_read() {
    let mut bytes = profile(["5", "1", "10", "0", "kr_aj", "x", "y", "30"]).into_bytes();
    // A byte of Windows-1250 in the region.
    let at = bytes.iter().position(|b| *b == b'_').unwrap();
    bytes[at] = 0x9a;
    let users = read_users(Cursor::new(bytes), None).unwrap();
    assert_eq!(users.len(), 1);
    assert_eq!(users[0].id, 5);
    assert_eq!(users[0].age, Some(30));
}

#[test]
fn gzip_files_are_read_through_gzip() {
    let dir = tempfile::tempdir().unwrap();
    let plain = dir.path().join("soc-pokec-relationships.txt");
    std::fs::write(&plain, FIXTURE_FRIENDSHIPS).unwrap();
    let status = std::process::Command::new("gzip")
        .arg("-k")
        .arg(&plain)
        .status()
        .expect("gzip is installed");
    assert!(status.success());
    let gz = dir.path().join("soc-pokec-relationships.txt.gz");
    std::fs::remove_file(&plain).unwrap();
    assert_eq!(
        loader::snap_file(dir.path(), "soc-pokec-relationships.txt").unwrap(),
        gz
    );
    let friendships = Input::open(&gz)
        .unwrap()
        .read(|r| read_friendships(r, None))
        .unwrap();
    assert_eq!(friendships.len(), 5);
    assert!(loader::snap_file(dir.path(), "soc-pokec-profiles.txt").is_err());
}
