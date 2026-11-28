//! Git facts a running host has read, for listings that would otherwise read
//! every checkout's status themselves (`wt ls`, `wt fleet`).
//!
//! The host writes one file per checkout when a status read lands, with the
//! read's start time and the identity of the files that carry the checkout's
//! Git facts (HEAD, index, its branch and upstream refs, packed-refs) as they
//! were just before the read. Its filesystem scanner rewrites a small
//! liveness record as it walks, with the rows a change was noticed for. A
//! listing takes a cached row only while the writer still holds its lock,
//! the scanner is walking, no change to the row has been noticed since its
//! read began, the read is recent, and those files look now as they did
//! then. Everything else it reads directly.
//!
//! Display only. Nothing that decides (removal, cleanup, landing proofs)
//! reads these files: they are what the board shows, not a confirmation.

use std::collections::BTreeMap;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use wt_vcs::{GitStatus, WorktreeRecord};

/// Bumped when a field of either record changes meaning.
pub const SCHEMA: u32 = 1;

/// A cached row older than this is read again: past the host's rolling
/// backstop period (60 s), a row nothing asked for would have been reread,
/// so an older read means the host is not keeping it current (an archived
/// row, say).
pub const MAX_ROW_AGE: Duration = Duration::from_secs(90);

/// The scanner's last walk must be at most this many of its own intervals
/// old, plus `WALK_SLACK`, and never more than `MAX_WALK_AGE`.
const WALK_PERIODS: u64 = 2;
const WALK_SLACK: Duration = Duration::from_secs(1);
const MAX_WALK_AGE: Duration = Duration::from_secs(10);

/// What the scanner compares, and what a listing compares again: a file's
/// size, modification time, kind and identity (device, inode, change time).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileSignature {
    len: u64,
    modified: Option<SystemTime>,
    is_file: bool,
    #[cfg(unix)]
    identity: (u64, u64, i64, i64),
}

impl FileSignature {
    pub fn from_metadata(metadata: &std::fs::Metadata) -> Self {
        Self {
            len: metadata.len(),
            modified: metadata.modified().ok(),
            is_file: metadata.is_file(),
            #[cfg(unix)]
            identity: {
                use std::os::unix::fs::MetadataExt;
                (
                    metadata.dev(),
                    metadata.ino(),
                    metadata.ctime(),
                    metadata.ctime_nsec(),
                )
            },
        }
    }

    pub fn is_file(&self) -> bool {
        self.is_file
    }

    /// Whether the file was last written or changed before `ms`: a later
    /// look then shows it as it was at `ms`.
    pub fn settled_before(&self, ms: i64) -> bool {
        let before = |time: SystemTime| {
            time.duration_since(UNIX_EPOCH)
                .is_ok_and(|since| (since.as_millis() as i64) < ms)
        };
        #[cfg(unix)]
        let changed = {
            let (_, _, secs, nanos) = self.identity;
            secs.saturating_mul(1000).saturating_add(nanos / 1_000_000) < ms
        };
        #[cfg(not(unix))]
        let changed = true;
        self.modified.is_some_and(before) && changed
    }

    /// The path as it is now; `None` when it does not exist.
    pub fn of(path: &Path) -> Option<Self> {
        std::fs::symlink_metadata(path)
            .ok()
            .map(|metadata| Self::from_metadata(&metadata))
    }
}

/// The files whose change moves what a checkout's status shows: its HEAD,
/// index and operation state, the refs of its branch and upstream, and the
/// packed refs they may live in.
pub fn hot_files(
    git_dir: Option<&Path>,
    common_dir: Option<&Path>,
    branch: &str,
    upstream: Option<&str>,
) -> Vec<PathBuf> {
    let mut files = Vec::new();
    if let Some(git_dir) = git_dir {
        for name in [
            "HEAD",
            "index",
            "MERGE_HEAD",
            "rebase-merge",
            "rebase-apply",
        ] {
            files.push(git_dir.join(name));
        }
    }
    if let Some(common) = common_dir {
        files.push(common.join("packed-refs"));
        if !branch.is_empty() {
            files.push(common.join("refs/heads").join(branch));
        }
        if let Some(upstream) = upstream {
            files.push(common.join("refs/remotes").join(upstream));
            files.push(common.join("refs/heads").join(upstream));
        }
    }
    files
}

/// `hot_files` for a listed checkout.
pub fn record_hot_files(record: &WorktreeRecord, upstream: Option<&str>) -> Vec<PathBuf> {
    hot_files(
        record.git_dir.as_deref(),
        record.common_dir.as_deref(),
        &record.target.branch,
        upstream,
    )
}

pub fn signatures(paths: &[PathBuf]) -> Vec<(PathBuf, Option<FileSignature>)> {
    paths
        .iter()
        .map(|path| (path.clone(), FileSignature::of(path)))
        .collect()
}

/// The key each checkout has in the Git leaf: its row key on the board. A
/// second checkout that claims the same key keeps its row under a key of its
/// own.
pub fn row_keys<'a>(records: impl IntoIterator<Item = &'a WorktreeRecord>) -> Vec<String> {
    let mut seen = std::collections::BTreeSet::new();
    records
        .into_iter()
        .map(|record| {
            let key = wt_core::worktree_target_key(&record.target);
            if seen.insert(key.clone()) {
                key
            } else {
                format!("{key}\0{}", record.target.path)
            }
        })
        .collect()
}

/// The scanner's record: who writes, and what it has noticed.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Liveness {
    pub schema: u32,
    /// For diagnostics; liveness is the writer's lock, which a reused pid
    /// cannot hold.
    pub pid: u32,
    pub build: String,
    /// When this writer started; rows read before it are another writer's.
    pub since_ms: i64,
    pub walked_ms: i64,
    pub walk_every_ms: u64,
    /// The last change the scanner could not route to rows: every row read
    /// before it is in doubt.
    pub unrouted_ms: Option<i64>,
    /// The last change noticed for each row.
    pub noticed: BTreeMap<String, i64>,
}

/// One checkout's status as the host last read it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RowFact {
    pub schema: u32,
    pub key: String,
    pub path: String,
    pub read_started_ms: i64,
    /// The hot files just before the read started.
    pub hot: Vec<(PathBuf, Option<FileSignature>)>,
    pub status: GitStatus,
}

/// This repository's host-facts directory. A cache root can be shared by
/// several repositories (a user-level config), so each has its own writer
/// lock and files.
pub fn directory(cache_root: &Path, repo_id: &str) -> PathBuf {
    let segment: String = repo_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '-'
            }
        })
        .collect();
    let segment = match segment.trim_matches('.') {
        "" => "default".to_owned(),
        trimmed => trimmed.to_owned(),
    };
    cache_root.join("host-facts").join(segment)
}

fn liveness_path(dir: &Path) -> PathBuf {
    dir.join("live.json")
}

fn lock_path(dir: &Path) -> PathBuf {
    dir.join("writer.lock")
}

fn rows_dir(dir: &Path) -> PathBuf {
    dir.join("rows")
}

fn row_file(checkout: &str) -> String {
    // FNV-1a: stable across builds, unlike the standard hasher.
    let hash = checkout
        .bytes()
        .fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
            (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
        });
    format!("{hash:016x}.json")
}

fn row_path(dir: &Path, checkout: &str) -> PathBuf {
    rows_dir(dir).join(row_file(checkout))
}

pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis().min(i64::MAX as u128) as i64)
        .unwrap_or_default()
}

/// A write in progress, staged beside its target (`<name>.json.<pid>`).
fn is_staged(name: &str) -> bool {
    name.rsplit_once(".json.")
        .is_some_and(|(_, pid)| !pid.is_empty() && pid.bytes().all(|byte| byte.is_ascii_digit()))
}

fn write_atomic(path: &Path, value: &impl Serialize) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let bytes = serde_json::to_vec(value).map_err(std::io::Error::other)?;
    let staged = path.with_extension(format!("json.{}", std::process::id()));
    std::fs::write(&staged, bytes)?;
    std::fs::rename(&staged, path)
}

fn read_json<T: for<'de> Deserialize<'de>>(path: &Path) -> Option<T> {
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

/// Whether some process holds the writer lock now.
fn writer_alive(dir: &Path) -> bool {
    use std::os::fd::AsRawFd;
    let Ok(file) = File::open(lock_path(dir)) else {
        return false;
    };
    // SAFETY: flock acts on the open descriptor and keeps no pointer.
    let taken = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) } == 0;
    if taken {
        // SAFETY: as above.
        unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_UN) };
    }
    !taken
}

/// The one process that writes a repository's host facts, for as long as it
/// holds the lock. The kernel drops the lock when the process ends.
pub struct Writer {
    dir: PathBuf,
    _lock: File,
    pub since_ms: i64,
}

impl Writer {
    /// `None` when another process writes (or the lock cannot be made).
    /// Taking the lock clears what a writer that died mid-write left staged.
    pub fn acquire(dir: &Path) -> Option<Self> {
        use std::os::fd::AsRawFd;
        std::fs::create_dir_all(dir).ok()?;
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(lock_path(dir))
            .ok()?;
        // SAFETY: flock acts on the open descriptor and keeps no pointer.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            return None;
        }
        let writer = Self {
            dir: dir.to_owned(),
            _lock: file,
            since_ms: now_ms(),
        };
        for directory in [dir.to_owned(), rows_dir(dir)] {
            for entry in std::fs::read_dir(directory).into_iter().flatten().flatten() {
                if entry.file_name().to_str().is_some_and(is_staged) {
                    let _ = std::fs::remove_file(entry.path());
                }
            }
        }
        Some(writer)
    }

    pub fn write_row(&self, fact: &RowFact) -> std::io::Result<()> {
        write_atomic(&row_path(&self.dir, &fact.path), fact)
    }

    pub fn write_liveness(&self, liveness: &Liveness) -> std::io::Result<()> {
        write_atomic(&liveness_path(&self.dir), liveness)
    }

    /// A rewrite of `file` (packed-refs) that the scanner compared entry by
    /// entry changed no ref of any row outside `touched`: their status cannot
    /// have changed for it, so their recorded look at `file` becomes
    /// `signature`, taken before the entries were compared. Rows in
    /// `touched` keep theirs and are read again. Returns how many rows were
    /// rewritten.
    pub fn rehot(
        &self,
        file: &Path,
        signature: &Option<FileSignature>,
        touched: &std::collections::BTreeSet<String>,
    ) -> usize {
        let mut rewritten = 0;
        for entry in std::fs::read_dir(rows_dir(&self.dir))
            .into_iter()
            .flatten()
            .flatten()
        {
            if !entry
                .file_name()
                .to_str()
                .is_some_and(|name| name.ends_with(".json"))
            {
                continue;
            }
            let Some(mut fact) = read_json::<RowFact>(&entry.path()) else {
                continue;
            };
            if fact.schema != SCHEMA || touched.contains(&fact.key) {
                continue;
            }
            let Some(seen) = fact.hot.iter_mut().find(|(path, _)| path == file) else {
                continue;
            };
            if seen.1 == *signature {
                continue;
            }
            seen.1 = signature.clone();
            if self.write_row(&fact).is_ok() {
                rewritten += 1;
            }
        }
        rewritten
    }

    /// Delete the rows of checkouts the listing no longer shows. Returns how
    /// many were deleted.
    pub fn prune(&self, checkouts: &std::collections::BTreeSet<String>) -> usize {
        let keep: std::collections::BTreeSet<String> =
            checkouts.iter().map(|path| row_file(path)).collect();
        let mut pruned = 0;
        for entry in std::fs::read_dir(rows_dir(&self.dir))
            .into_iter()
            .flatten()
            .flatten()
        {
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            if name.ends_with(".json")
                && !keep.contains(name)
                && std::fs::remove_file(entry.path()).is_ok()
            {
                pruned += 1;
            }
        }
        pruned
    }
}

/// Why a listing read a row itself, for tests and diagnostics.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refused {
    NoWriter,
    NoRecord,
    Schema,
    /// The host runs another build, whose status may mean something else.
    Build,
    NotWalking,
    NoRow,
    Moved,
    /// The checkout is missing or Git reports it prunable.
    Missing,
    TooOld,
    /// A time later than the listing's own clock: a clock that stepped back.
    Ahead,
    Noticed,
    HotFiles,
}

/// A row's status from the host, and when its read began.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cached {
    pub status: GitStatus,
    pub read_started_ms: i64,
}

/// The rows of `records` a listing may show from the host, by checkout
/// path; every other row is read directly. `keys` gives each checkout's
/// key in the host's Git leaf, computed over the whole inventory
/// (`row_keys`); `build` is the listing's own build and `now_ms` its clock.
pub fn read(
    dir: &Path,
    records: &[WorktreeRecord],
    keys: &BTreeMap<String, String>,
    build: &str,
    now_ms: i64,
) -> (BTreeMap<String, Cached>, BTreeMap<String, Refused>) {
    let mut taken = BTreeMap::new();
    let mut refused = BTreeMap::new();
    let all = |why: Refused| {
        records
            .iter()
            .map(|record| (record.target.path.clone(), why))
            .collect::<BTreeMap<_, _>>()
    };
    if !writer_alive(dir) {
        return (taken, all(Refused::NoWriter));
    }
    let Some(liveness) = read_json::<Liveness>(&liveness_path(dir)) else {
        return (taken, all(Refused::NoRecord));
    };
    if liveness.schema != SCHEMA {
        return (taken, all(Refused::Schema));
    }
    if liveness.build != build {
        return (taken, all(Refused::Build));
    }
    if liveness.walked_ms > now_ms + CLOCK_SLACK_MS || liveness.since_ms > now_ms + CLOCK_SLACK_MS {
        return (taken, all(Refused::Ahead));
    }
    let walk_bound = (Duration::from_millis(liveness.walk_every_ms) * WALK_PERIODS as u32
        + WALK_SLACK)
        .min(MAX_WALK_AGE);
    if now_ms.saturating_sub(liveness.walked_ms) > walk_bound.as_millis() as i64 {
        return (taken, all(Refused::NotWalking));
    }
    for record in records {
        let path = record.target.path.clone();
        let outcome = match keys.get(&path) {
            Some(key) => row(dir, &liveness, record, key, now_ms),
            None => Err(Refused::Moved),
        };
        match outcome {
            Ok(cached) => {
                taken.insert(path, cached);
            }
            Err(why) => {
                refused.insert(path, why);
            }
        }
    }
    (taken, refused)
}

/// Wall clocks of two processes on one machine agree; this much is allowed
/// for the time between the writer's look at its clock and its write.
const CLOCK_SLACK_MS: i64 = 1_000;

fn row(
    dir: &Path,
    liveness: &Liveness,
    record: &WorktreeRecord,
    key: &str,
    now_ms: i64,
) -> Result<Cached, Refused> {
    if record.prunable || !Path::new(&record.target.path).is_dir() {
        return Err(Refused::Missing);
    }
    let fact = read_json::<RowFact>(&row_path(dir, &record.target.path)).ok_or(Refused::NoRow)?;
    if fact.schema != SCHEMA {
        return Err(Refused::Schema);
    }
    if fact.key != key
        || fact.path != record.target.path
        || matches!((&record.head_sha, &fact.status.head_sha), (Some(listed), Some(read)) if listed != read)
    {
        return Err(Refused::Moved);
    }
    if fact.read_started_ms > now_ms {
        return Err(Refused::Ahead);
    }
    let age = now_ms - fact.read_started_ms;
    if fact.read_started_ms < liveness.since_ms || age > MAX_ROW_AGE.as_millis() as i64 {
        return Err(Refused::TooOld);
    }
    // A change noticed at or after the read began may not be in it.
    let doubted = |at: Option<i64>| at.is_some_and(|at| at >= fact.read_started_ms);
    if doubted(liveness.noticed.get(key).copied()) || doubted(liveness.unrouted_ms) {
        return Err(Refused::Noticed);
    }
    let files = record_hot_files(record, fact.status.upstream.as_deref());
    if signatures(&files) != fact.hot {
        return Err(Refused::HotFiles);
    }
    Ok(Cached {
        status: fact.status,
        read_started_ms: fact.read_started_ms,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixture {
        _dir: tempfile::TempDir,
        root: PathBuf,
        git_dir: PathBuf,
        record: WorktreeRecord,
    }

    fn fixture() -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let root = directory(&dir.path().join("cache"), "repo");
        let checkout = dir.path().join("one");
        std::fs::create_dir_all(&checkout).unwrap();
        let common = dir.path().join("repo.git");
        let git_dir = common.join("worktrees/one");
        std::fs::create_dir_all(common.join("refs/heads/feature")).unwrap();
        std::fs::create_dir_all(&git_dir).unwrap();
        std::fs::write(git_dir.join("HEAD"), "ref: refs/heads/feature/one\n").unwrap();
        std::fs::write(git_dir.join("index"), "index").unwrap();
        std::fs::write(common.join("refs/heads/feature/one"), "abc\n").unwrap();
        let record = WorktreeRecord {
            target: wt_core::local_worktree_target(
                "one",
                "feature/one",
                checkout.to_str().unwrap(),
                "",
            ),
            is_main: false,
            head_sha: Some("abc".into()),
            detached: false,
            kind: wt_vcs::RepositoryKind::LinkedWorktree,
            locked: false,
            prunable: false,
            git_dir: Some(git_dir.clone()),
            common_dir: Some(common),
        };
        Fixture {
            _dir: dir,
            root,
            git_dir,
            record,
        }
    }

    fn status() -> GitStatus {
        GitStatus {
            branch: Some("feature/one".into()),
            head_sha: Some("abc".into()),
            upstream: None,
            ahead: None,
            behind: None,
            tracked_changes: 2,
            untracked_files: 0,
            dirty: true,
        }
    }

    /// A writer that read the row now and walked now.
    fn written(fixture: &Fixture) -> (Writer, RowFact, Liveness) {
        let writer = Writer::acquire(&fixture.root).unwrap();
        let fact = RowFact {
            schema: SCHEMA,
            key: row_keys([&fixture.record]).remove(0),
            path: fixture.record.target.path.clone(),
            read_started_ms: now_ms(),
            hot: signatures(&record_hot_files(&fixture.record, None)),
            status: status(),
        };
        writer.write_row(&fact).unwrap();
        let liveness = Liveness {
            schema: SCHEMA,
            pid: std::process::id(),
            build: "test".into(),
            since_ms: writer.since_ms,
            walked_ms: now_ms(),
            walk_every_ms: 1000,
            unrouted_ms: None,
            noticed: BTreeMap::new(),
        };
        writer.write_liveness(&liveness).unwrap();
        (writer, fact, liveness)
    }

    fn outcome(fixture: &Fixture, at: i64) -> Result<Cached, Refused> {
        let keys = [(
            fixture.record.target.path.clone(),
            row_keys([&fixture.record]).remove(0),
        )]
        .into();
        let (mut taken, mut refused) = read(
            &fixture.root,
            std::slice::from_ref(&fixture.record),
            &keys,
            "test",
            at,
        );
        let path = &fixture.record.target.path;
        taken
            .remove(path)
            .ok_or_else(|| refused.remove(path).unwrap())
    }

    #[test]
    fn a_row_the_host_read_and_nothing_moved_since_is_taken_with_its_age() {
        let fixture = fixture();
        let (_writer, fact, _) = written(&fixture);
        let cached = outcome(&fixture, fact.read_started_ms + 250).unwrap();
        assert_eq!(cached.status, status());
        assert_eq!(cached.read_started_ms, fact.read_started_ms);
    }

    #[test]
    fn repositories_sharing_a_cache_root_each_have_their_own_writer() {
        let shared = tempfile::tempdir().unwrap();
        let one = Writer::acquire(&directory(shared.path(), "code-one")).unwrap();
        let two = Writer::acquire(&directory(shared.path(), "code-two"));
        assert!(two.is_some(), "a second repository's host could not write");
        assert_ne!(one.dir, two.unwrap().dir);
        assert_eq!(
            directory(shared.path(), "a/b"),
            shared.path().join("host-facts/a-b")
        );
        assert_eq!(
            directory(shared.path(), ".."),
            shared.path().join("host-facts/default")
        );
    }

    #[test]
    fn rows_of_checkouts_that_left_and_staged_leftovers_are_deleted() {
        let fixture = fixture();
        let (writer, fact, _) = written(&fixture);
        let mut gone = fact.clone();
        gone.path = "/worktrees/gone".into();
        writer.write_row(&gone).unwrap();
        let leftover = rows_dir(&fixture.root).join("00.json.4242");
        std::fs::write(&leftover, "{").unwrap();
        drop(writer);
        // Taking the lock clears what a dead writer left staged. A process
        // another test forks shares the old descriptor until it execs.
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        let writer = loop {
            match Writer::acquire(&fixture.root) {
                Some(writer) => break writer,
                None if std::time::Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                None => panic!("the lock was never released"),
            }
        };
        assert!(!leftover.exists());
        assert_eq!(writer.prune(&[fact.path.clone()].into()), 1);
        assert!(!row_path(&fixture.root, "/worktrees/gone").exists());
        assert!(row_path(&fixture.root, &fact.path).exists());
    }

    #[test]
    fn times_ahead_of_the_listings_clock_are_refused() {
        let fixture = fixture();
        let (writer, mut fact, mut liveness) = written(&fixture);
        let now = fact.read_started_ms;
        fact.read_started_ms = now + 5_000;
        writer.write_row(&fact).unwrap();
        assert_eq!(outcome(&fixture, now), Err(Refused::Ahead));
        liveness.walked_ms = now + 5_000;
        writer.write_liveness(&liveness).unwrap();
        assert_eq!(outcome(&fixture, now), Err(Refused::Ahead));
    }

    #[test]
    fn a_host_of_another_build_vouches_for_nothing() {
        let fixture = fixture();
        let (writer, fact, mut liveness) = written(&fixture);
        liveness.build = "older".into();
        writer.write_liveness(&liveness).unwrap();
        assert_eq!(outcome(&fixture, fact.read_started_ms), Err(Refused::Build));
    }

    #[test]
    fn a_missing_or_prunable_checkout_is_read_directly() {
        let mut fixture = fixture();
        let (_writer, fact, _) = written(&fixture);
        fixture.record.prunable = true;
        assert_eq!(
            outcome(&fixture, fact.read_started_ms),
            Err(Refused::Missing)
        );
        fixture.record.prunable = false;
        std::fs::remove_dir(&fixture.record.target.path).unwrap();
        assert_eq!(
            outcome(&fixture, fact.read_started_ms),
            Err(Refused::Missing)
        );
    }

    #[test]
    fn a_dead_writer_or_a_reused_pid_vouches_for_nothing() {
        let fixture = fixture();
        let (writer, fact, liveness) = written(&fixture);
        drop(writer);
        // The record still names this (live) process: a pid is no proof.
        assert_eq!(liveness.pid, std::process::id());
        // A process another test forks shares the locked descriptor until it
        // execs, so the release can take a moment to show.
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while outcome(&fixture, fact.read_started_ms) != Err(Refused::NoWriter)
            && std::time::Instant::now() < deadline
        {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            outcome(&fixture, fact.read_started_ms),
            Err(Refused::NoWriter)
        );
    }

    #[test]
    fn a_scanner_that_stopped_walking_vouches_for_nothing() {
        let fixture = fixture();
        let (writer, fact, mut liveness) = written(&fixture);
        liveness.walked_ms -= 5_000;
        writer.write_liveness(&liveness).unwrap();
        assert_eq!(
            outcome(&fixture, fact.read_started_ms),
            Err(Refused::NotWalking)
        );
        // A slow walk's own interval stretches the bound, to a limit.
        liveness.walk_every_ms = 3_000;
        writer.write_liveness(&liveness).unwrap();
        assert!(outcome(&fixture, fact.read_started_ms).is_ok());
        liveness.walked_ms -= 10_000;
        liveness.walk_every_ms = 60_000;
        writer.write_liveness(&liveness).unwrap();
        assert_eq!(
            outcome(&fixture, fact.read_started_ms),
            Err(Refused::NotWalking)
        );
    }

    #[test]
    fn another_schema_is_not_read() {
        let fixture = fixture();
        let (writer, mut fact, mut liveness) = written(&fixture);
        liveness.schema = SCHEMA + 1;
        writer.write_liveness(&liveness).unwrap();
        assert_eq!(
            outcome(&fixture, fact.read_started_ms),
            Err(Refused::Schema)
        );
        liveness.schema = SCHEMA;
        writer.write_liveness(&liveness).unwrap();
        fact.schema = SCHEMA + 1;
        writer.write_row(&fact).unwrap();
        assert_eq!(
            outcome(&fixture, fact.read_started_ms),
            Err(Refused::Schema)
        );
    }

    #[test]
    fn a_change_noticed_since_the_read_began_is_read_again() {
        let fixture = fixture();
        let (writer, fact, mut liveness) = written(&fixture);
        liveness
            .noticed
            .insert(fact.key.clone(), fact.read_started_ms);
        writer.write_liveness(&liveness).unwrap();
        assert_eq!(
            outcome(&fixture, fact.read_started_ms),
            Err(Refused::Noticed)
        );
        // One noticed before the read began is in it.
        liveness
            .noticed
            .insert(fact.key.clone(), fact.read_started_ms - 1);
        writer.write_liveness(&liveness).unwrap();
        assert!(outcome(&fixture, fact.read_started_ms).is_ok());
        liveness.unrouted_ms = Some(fact.read_started_ms + 5);
        writer.write_liveness(&liveness).unwrap();
        assert_eq!(
            outcome(&fixture, fact.read_started_ms),
            Err(Refused::Noticed)
        );
    }

    #[test]
    fn a_hot_file_that_moved_since_the_read_is_read_again() {
        let fixture = fixture();
        let (_writer, fact, _) = written(&fixture);
        std::fs::write(fixture.git_dir.join("index"), "staged something").unwrap();
        assert_eq!(
            outcome(&fixture, fact.read_started_ms),
            Err(Refused::HotFiles)
        );
        let fixture = self::fixture();
        let (_writer, fact, _) = written(&fixture);
        // A rebase that started since is a file that now exists.
        std::fs::create_dir(fixture.git_dir.join("rebase-merge")).unwrap();
        assert_eq!(
            outcome(&fixture, fact.read_started_ms),
            Err(Refused::HotFiles)
        );
    }

    #[test]
    fn a_row_missing_old_moved_or_from_another_writer_is_read_again() {
        let fixture = fixture();
        let (writer, mut fact, mut liveness) = written(&fixture);
        // The scanner still walks; the row's read is past the backstop.
        let later = fact.read_started_ms + MAX_ROW_AGE.as_millis() as i64 + 1;
        liveness.walked_ms = later;
        writer.write_liveness(&liveness).unwrap();
        assert_eq!(outcome(&fixture, later), Err(Refused::TooOld));
        liveness.walked_ms = fact.read_started_ms;
        writer.write_liveness(&liveness).unwrap();
        fact.status.head_sha = Some("other".into());
        writer.write_row(&fact).unwrap();
        assert_eq!(outcome(&fixture, fact.read_started_ms), Err(Refused::Moved));
        fact.status.head_sha = Some("abc".into());
        fact.read_started_ms = writer.since_ms - 1;
        writer.write_row(&fact).unwrap();
        assert_eq!(outcome(&fixture, writer.since_ms), Err(Refused::TooOld));
        std::fs::remove_file(row_path(&fixture.root, &fixture.record.target.path)).unwrap();
        assert_eq!(outcome(&fixture, writer.since_ms), Err(Refused::NoRow));
    }

    #[test]
    fn a_file_written_after_a_moment_is_not_settled_before_it() {
        let fixture = fixture();
        let index = fixture.git_dir.join("index");
        let before = now_ms();
        std::thread::sleep(Duration::from_millis(20));
        std::fs::write(&index, "rewritten").unwrap();
        let signature = FileSignature::of(&index).unwrap();
        assert!(!signature.settled_before(before));
        assert!(signature.settled_before(now_ms() + 1));
    }

    #[test]
    fn a_packed_refs_rewrite_that_touched_other_refs_keeps_a_row_taken() {
        let fixture = fixture();
        let (writer, fact, _) = written(&fixture);
        let packed = fixture
            .record
            .common_dir
            .clone()
            .unwrap()
            .join("packed-refs");
        std::fs::write(
            &packed,
            "# pack-refs with: peeled fully-peeled sorted\nabc refs/heads/gone\n",
        )
        .unwrap();
        assert_eq!(
            outcome(&fixture, fact.read_started_ms),
            Err(Refused::HotFiles)
        );
        let signature = FileSignature::of(&packed);
        // Another row's ref changed: this one's recorded look is refreshed.
        assert_eq!(
            writer.rehot(&packed, &signature, &["other".to_owned()].into()),
            1
        );
        assert!(outcome(&fixture, fact.read_started_ms).is_ok());
        // This row's ref changed: it keeps its old look and is read again.
        std::fs::write(&packed, "# pack-refs\nabd refs/heads/feature/one\n").unwrap();
        let signature = FileSignature::of(&packed);
        assert_eq!(
            writer.rehot(&packed, &signature, &[fact.key.clone()].into()),
            0
        );
        assert_eq!(
            outcome(&fixture, fact.read_started_ms),
            Err(Refused::HotFiles)
        );
    }

    #[test]
    fn one_writer_per_repository() {
        let fixture = fixture();
        let writer = Writer::acquire(&fixture.root).unwrap();
        assert!(Writer::acquire(&fixture.root).is_none());
        drop(writer);
        // A process another test forks shares the locked descriptor until it
        // execs, so the release can take a moment to show.
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        let mut again = Writer::acquire(&fixture.root);
        while again.is_none() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
            again = Writer::acquire(&fixture.root);
        }
        assert!(again.is_some());
    }
}
