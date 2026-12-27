//! Reading the Pokec social network as SNAP publishes it
//! (<https://snap.stanford.edu/data/soc-pokec.html>): `soc-pokec-profiles.txt`
//! has one user per line, 60 tab-separated columns, `null` where a user left
//! a field empty; `soc-pokec-relationships.txt` has one friendship per line,
//! `<user>\t<friend>`. Users are numbered from 1.
//!
//! Shared by `benches/pokec_bench.rs` and `tests/pokec_loader_tests.rs`.

use std::io::{self, BufRead, BufReader, Read};
use std::path::Path;
use std::process::{Child, Command, Stdio};

/// The columns of a profile line the bench keeps.
const USER_ID: usize = 0;
const COMPLETION_PERCENTAGE: usize = 2;
const GENDER: usize = 3;
const REGION: usize = 4;
const AGE: usize = 7;

/// One Pokec user: the profile fields the bench stores and queries. A field
/// the user left empty (`null`) is `None`.
#[derive(Debug, Clone, PartialEq)]
pub struct User {
    pub id: u32,
    pub age: Option<i64>,
    pub gender: Option<i64>,
    pub region: Option<String>,
    pub completion_percentage: Option<i64>,
}

/// The user of one profile line; `None` for a line without a user id.
pub fn parse_profile(line: &str) -> Option<User> {
    let cols: Vec<&str> = line.trim_end_matches(['\r', '\n']).split('\t').collect();
    let field = |i: usize| {
        cols.get(i)
            .copied()
            .filter(|v| !v.is_empty() && *v != "null")
    };
    let number = |i: usize| field(i).and_then(|v| v.trim().parse::<i64>().ok());
    Some(User {
        id: field(USER_ID)?.trim().parse().ok()?,
        age: number(AGE),
        gender: number(GENDER),
        region: field(REGION).map(str::to_string),
        completion_percentage: number(COMPLETION_PERCENTAGE),
    })
}

/// The `(user, friend)` of one relationships line; `None` for a line that is
/// not two user ids.
pub fn parse_friendship(line: &str) -> Option<(u32, u32)> {
    let mut ids = line.split_whitespace().map(str::parse::<u32>);
    match (ids.next(), ids.next(), ids.next()) {
        (Some(Ok(a)), Some(Ok(b)), None) => Some((a, b)),
        _ => None,
    }
}

/// Every line of `reader` as text; bytes that are not UTF-8 are replaced,
/// so one odd profile does not stop the load.
fn lines(reader: impl BufRead) -> impl Iterator<Item = io::Result<String>> {
    reader
        .split(b'\n')
        .map(|line| line.map(|bytes| String::from_utf8_lossy(&bytes).into_owned()))
}

/// The users of a profiles file whose id is at most `limit` (all with
/// `None`), sorted by id. Lines that are not a profile are skipped.
pub fn read_users(reader: impl BufRead, limit: Option<u32>) -> io::Result<Vec<User>> {
    let mut users = Vec::new();
    for line in lines(reader) {
        if let Some(user) = parse_profile(&line?) {
            if limit.is_none_or(|limit| user.id <= limit) {
                users.push(user);
            }
        }
    }
    users.sort_by_key(|u| u.id);
    Ok(users)
}

/// The friendships of a relationships file between two users whose ids are
/// at most `limit` (all with `None`), in file order. Lines that are not a
/// friendship are skipped.
pub fn read_friendships(reader: impl BufRead, limit: Option<u32>) -> io::Result<Vec<(u32, u32)>> {
    let mut friendships = Vec::new();
    for line in lines(reader) {
        if let Some((a, b)) = parse_friendship(&line?) {
            if limit.is_none_or(|limit| a <= limit && b <= limit) {
                friendships.push((a, b));
            }
        }
    }
    Ok(friendships)
}

/// A file as SNAP ships it: read through `gzip -dc` when its name ends in
/// `.gz`, as it is otherwise.
pub struct Input {
    reader: BufReader<Box<dyn Read>>,
    gzip: Option<Child>,
}

impl Input {
    pub fn open(path: &Path) -> io::Result<Self> {
        if path.extension().is_some_and(|ext| ext == "gz") {
            let mut child = Command::new("gzip")
                .arg("-dc")
                .arg(path)
                .stdout(Stdio::piped())
                .spawn()?;
            let out = child
                .stdout
                .take()
                .ok_or_else(|| io::Error::other("no gzip output"))?;
            Ok(Self {
                reader: BufReader::with_capacity(1 << 20, Box::new(out)),
                gzip: Some(child),
            })
        } else {
            let file = std::fs::File::open(path)?;
            Ok(Self {
                reader: BufReader::with_capacity(1 << 20, Box::new(file)),
                gzip: None,
            })
        }
    }

    /// Read the file with `f`, then make sure `gzip` read it whole.
    pub fn read<T>(mut self, f: impl FnOnce(&mut dyn BufRead) -> io::Result<T>) -> io::Result<T> {
        let value = f(&mut self.reader)?;
        if let Some(mut child) = self.gzip.take() {
            let status = child.wait()?;
            if !status.success() {
                return Err(io::Error::other(format!("gzip -dc failed: {status}")));
            }
        }
        Ok(value)
    }
}

/// The SNAP file `name` in `dir`, compressed (`<name>.gz`) or not.
pub fn snap_file(dir: &Path, name: &str) -> io::Result<std::path::PathBuf> {
    let gz = dir.join(format!("{name}.gz"));
    let plain = dir.join(name);
    if gz.exists() {
        Ok(gz)
    } else if plain.exists() {
        Ok(plain)
    } else {
        Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("neither {} nor {} exists", gz.display(), plain.display()),
        ))
    }
}
