//! How many commits a checkout has that origin has nowhere: the number
//! `wt ls --json` shows as `unpushed` and removal reports as lost work.

use crate::GitRead;

/// The refs whose commits count as the base's rather than the branch's: the
/// recorded base and the trunk, as origin has them. Only origin's copies
/// vouch for a commit; a local parent branch's own unpushed commits are
/// still commits nothing outside this machine has.
pub fn origin_base_refs(recorded_base: Option<&str>, trunk: &str, branch: &str) -> Vec<String> {
    let mut refs = Vec::new();
    for base in recorded_base.into_iter().chain([trunk]) {
        let name = base.strip_prefix("origin/").unwrap_or(base);
        if name.is_empty() || name == branch {
            continue;
        }
        let reference = format!("refs/remotes/origin/{name}");
        if !refs.contains(&reference) {
            refs.push(reference);
        }
    }
    refs
}

/// Commits `HEAD` has that none of `origin` (origin's refs trusted to
/// hold a commit: the branch's own when it was pushed, then
/// [`origin_base_refs`]) reaches, as far as they exist here.
///
/// `known` is what the plain count is against: the branch's origin ref, or
/// its recorded fork point when it was never pushed. Whether anything is
/// unpushed is that count alone, so a branch with nothing beyond its fork
/// point is never charged for a parent's commits. The number shown is the
/// origin count: a branch rebased since its push is not charged for the
/// commits the base gained, and a never-pushed child of a local-only parent
/// is charged for the parent's commits too, which nothing else outside this
/// machine has. A cached ref is no proof origin still holds a commit (a
/// force-pushed base), so where origin's refs would explain every commit
/// the plain count stands. `None` when Git could not count, which a
/// caller must not read as zero.
pub async fn unpushed_beyond<F, Fut>(known: &str, origin: &[String], run: F) -> Option<u64>
where
    F: Fn(Vec<String>) -> Fut,
    Fut: std::future::Future<Output = Option<GitRead>>,
{
    let count = |excluded: Vec<&str>| {
        let mut args = vec![
            "rev-list".to_owned(),
            "--count".to_owned(),
            "--end-of-options".to_owned(),
            "HEAD".to_owned(),
        ];
        args.extend(excluded.into_iter().map(|revision| format!("^{revision}")));
        let read = run(args);
        async move {
            read.await
                .filter(|read| read.code == Some(0))?
                .stdout
                .trim()
                .parse::<u64>()
                .ok()
        }
    };
    let plain = count(vec![known]).await;
    let Some(plain_count) = plain.filter(|count| *count > 0) else {
        return plain;
    };
    let mut present = Vec::new();
    for reference in origin {
        let commit = format!("{reference}^{{commit}}");
        let exists = run(vec![
            "rev-parse".into(),
            "--verify".into(),
            "--quiet".into(),
            "--end-of-options".into(),
            commit,
        ])
        .await
        .is_some_and(|read| read.code == Some(0));
        if exists {
            present.push(reference.as_str());
        }
    }
    if present.is_empty() {
        return plain;
    }
    let own = count(present).await;
    Some(own.filter(|count| *count > 0).unwrap_or(plain_count))
}

/// Whether `origin/<branch>`, as this clone last pushed or fetched it, has
/// moved on from `seen`: the ref's reflog names `seen` as an earlier value,
/// which a push of a rebased or amended branch leaves there too. A commit
/// the ref was never at is origin ahead of this clone, not behind it, and
/// reads false, as does a ref with no reflog and every failed read.
pub async fn origin_moved_past<F, Fut>(branch: &str, seen: &str, run: F) -> bool
where
    F: Fn(Vec<String>) -> Fut,
    Fut: std::future::Future<Output = Option<GitRead>>,
{
    let read = run(vec![
        "reflog".into(),
        "show".into(),
        "--format=%H".into(),
        "-n".into(),
        "200".into(),
        format!("refs/remotes/origin/{branch}"),
        "--".into(),
    ])
    .await;
    let Some(read) = read.filter(|read| read.code == Some(0)) else {
        return false;
    };
    let mut values = read.stdout.lines().map(str::trim);
    values.next().is_some_and(|tip| tip != seen) && values.any(|value| value == seen)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn origin_moved_past_only_a_head_its_ref_was_at_before() {
        let reflog = |stdout: &'static str, code: i32| {
            move |args: Vec<String>| async move {
                assert_eq!(args[5], "refs/remotes/origin/feature/one");
                reply(code, stdout)
            }
        };
        let pushed = reflog("new\nold\nfirst\n", 0);
        assert!(origin_moved_past("feature/one", "old", &pushed).await);
        assert!(origin_moved_past("feature/one", "first", &pushed).await);
        // The head origin has here, and one this clone never had.
        assert!(!origin_moved_past("feature/one", "new", &pushed).await);
        assert!(!origin_moved_past("feature/one", "elsewhere", &pushed).await);
        // Pushed back to where it was: the newest value decides.
        assert!(!origin_moved_past("feature/one", "a", reflog("a\nb\na\n", 0)).await);
        // No reflog, or no such ref.
        assert!(!origin_moved_past("feature/one", "old", reflog("", 0)).await);
        assert!(!origin_moved_past("feature/one", "old", reflog("", 128)).await);
    }

    #[test]
    fn origin_copies_of_the_recorded_base_and_trunk_only() {
        assert_eq!(
            origin_base_refs(Some("feature/parent"), "main", "feature/child"),
            [
                "refs/remotes/origin/feature/parent",
                "refs/remotes/origin/main"
            ]
        );
        // A trunk base, spelled either way, is named once.
        assert_eq!(
            origin_base_refs(Some("origin/main"), "main", "feature/child"),
            ["refs/remotes/origin/main"]
        );
        // A record naming the branch itself would excuse everything.
        assert_eq!(
            origin_base_refs(Some("feature/child"), "main", "feature/child"),
            ["refs/remotes/origin/main"]
        );
    }

    fn reply(code: i32, stdout: &str) -> Option<GitRead> {
        Some(GitRead {
            code: Some(code),
            stdout: stdout.into(),
        })
    }

    /// A scripted Git: the count for each exclusion set, and which refs exist.
    async fn run_scripted(args: Vec<String>) -> Option<GitRead> {
        match args[0].as_str() {
            "rev-parse" if args[4].starts_with("refs/remotes/origin/main") => reply(0, "sha\n"),
            "rev-parse" => reply(1, ""),
            "rev-list" => match args[4..].join(" ").as_str() {
                "^known" => reply(0, "6\n"),
                "^refs/remotes/origin/main" => reply(0, "1\n"),
                _ => reply(128, ""),
            },
            _ => None,
        }
    }

    #[tokio::test]
    async fn the_base_narrows_the_number_but_never_to_nothing() {
        let bases = origin_base_refs(Some("gone"), "main", "b");
        assert_eq!(
            unpushed_beyond("known", &bases, run_scripted).await,
            Some(1)
        );
        // Without a base origin has, the plain count.
        assert_eq!(unpushed_beyond("known", &[], run_scripted).await, Some(6));
        // A base that would explain every commit leaves the plain count.
        let all = |args: Vec<String>| async move {
            match args[0].as_str() {
                "rev-list" if args[4] == "^known" => reply(0, "3\n"),
                "rev-list" => reply(0, "0\n"),
                _ => reply(0, ""),
            }
        };
        assert_eq!(
            unpushed_beyond("known", &["refs/remotes/origin/main".into()], all).await,
            Some(3)
        );
        // A never-pushed child of a local-only parent: one commit beyond its
        // fork point, three that origin has nowhere.
        let child = |args: Vec<String>| async move {
            match args[0].as_str() {
                "rev-list" if args[4] == "^fork" => reply(0, "1\n"),
                "rev-list" => reply(0, "3\n"),
                "rev-parse" if args[4].starts_with("refs/remotes/origin/main") => reply(0, ""),
                _ => reply(1, ""),
            }
        };
        let bases = origin_base_refs(Some("feature/parent"), "main", "feature/child");
        assert_eq!(unpushed_beyond("fork", &bases, child).await, Some(3));
        // Nothing beyond the branch's own ref is nothing; a failed count is
        // unknown, never zero.
        let none = |_| async { reply(0, "0\n") };
        assert_eq!(unpushed_beyond("known", &[], none).await, Some(0));
        let failed = |_| async { reply(128, "") };
        assert_eq!(unpushed_beyond("known", &[], failed).await, None);
    }
}
