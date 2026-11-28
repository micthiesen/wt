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

/// Commits `HEAD` has beyond `known` (the branch's origin ref, or its base
/// when it was never pushed), less those any of `bases` that exist reach.
///
/// A branch rebased since its push has every commit the base gained beyond
/// `known`; they are the base's work, so the number leaves them out.
/// Whether anything is unpushed is still `known`'s count alone: a cached
/// base ref is no proof origin still holds a commit (a force-pushed base),
/// so where the bases would explain every commit the plain count stands.
/// `None` when Git could not count, which a caller must not read as zero.
pub async fn unpushed_beyond<F, Fut>(known: &str, bases: &[String], run: F) -> Option<u64>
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
    for base in bases {
        let commit = format!("{base}^{{commit}}");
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
            present.push(base.as_str());
        }
    }
    if present.is_empty() {
        return plain;
    }
    let own = count(std::iter::once(known).chain(present).collect()).await;
    Some(own.filter(|count| *count > 0).unwrap_or(plain_count))
}

#[cfg(test)]
mod tests {
    use super::*;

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
                "^known ^refs/remotes/origin/main" => reply(0, "1\n"),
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
                "rev-list" if args.len() > 5 => reply(0, "0\n"),
                "rev-list" => reply(0, "3\n"),
                _ => reply(0, ""),
            }
        };
        assert_eq!(
            unpushed_beyond("known", &["refs/remotes/origin/main".into()], all).await,
            Some(3)
        );
        // Nothing beyond the branch's own ref is nothing; a failed count is
        // unknown, never zero.
        let none = |_| async { reply(0, "0\n") };
        assert_eq!(unpushed_beyond("known", &[], none).await, Some(0));
        let failed = |_| async { reply(128, "") };
        assert_eq!(unpushed_beyond("known", &[], failed).await, None);
    }
}
