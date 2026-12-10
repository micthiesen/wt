//! `wt _git-guard`: what the `git` shim asks before `stash`, `checkout`,
//! `switch`, `restore` or `reset` in a session wt started. A checkout wt
//! manages (the main clone or a worktree) is shared: the session's own
//! subagents, other sessions, the person and a hot-reloading dev server all
//! read it, and wt can see none of them come and go. So the forms that
//! discard or replace its files are refused there, each with what to do
//! instead; a scratch copy (`git worktree add <scratch dir>`) is no checkout
//! of wt's and is left alone. Only an explicit refusal exits
//! [`wt_harness::GIT_GUARD_REFUSED`]; whatever cannot be established lets git
//! run.

use std::path::{Path, PathBuf};

use anyhow::Result;
use wt_app_core::context::AppContext;
use wt_ops::commands::resolve::{Inventory, run_git};

/// A git command line: the directory its `-C` options name, relative to
/// where it runs, and the subcommand with its own arguments.
#[derive(Debug, PartialEq)]
struct GitCall {
    dirs: Vec<String>,
    subcommand: String,
    args: Vec<String>,
}

impl GitCall {
    fn parse(argv: &[String]) -> Option<Self> {
        let mut dirs = Vec::new();
        let mut words = argv.iter();
        while let Some(word) = words.next() {
            match word.as_str() {
                "-C" => dirs.push(words.next()?.clone()),
                "-c" | "--namespace" => {
                    words.next()?;
                }
                // Another repository or work tree than the directory's: not
                // a reading the guard can make.
                "--git-dir" | "--work-tree" => return None,
                flag if flag.starts_with("--git-dir=") || flag.starts_with("--work-tree=") => {
                    return None;
                }
                flag if flag.starts_with('-') => {}
                subcommand => {
                    return Some(Self {
                        dirs,
                        subcommand: subcommand.to_owned(),
                        args: words.cloned().collect(),
                    });
                }
            }
        }
        None
    }

    /// Where the command runs: each `-C` taken from the one before it.
    fn dir(&self, cwd: &Path) -> PathBuf {
        self.dirs
            .iter()
            .fold(cwd.to_path_buf(), |dir, next| dir.join(next))
    }
}

/// Why this command would discard or replace what is in the checkout, and
/// what to do instead; `None` for the forms that leave the files alone.
fn refusal(call: &GitCall) -> Option<&'static str> {
    let args = call.args.iter().map(String::as_str).collect::<Vec<_>>();
    let has = |flags: &[&str]| args.iter().any(|arg| flags.contains(arg));
    if has(&["-h", "--help"]) {
        return None;
    }
    let copy = "to look at another version, read it with git show <ref>:<path> or check it out in a copy: git worktree add <scratch dir> <ref>";
    match call.subcommand.as_str() {
        "stash" => {
            let action = args.iter().find(|arg| !arg.starts_with('-')).copied();
            match action {
                Some("list" | "show" | "create" | "store") => None,
                _ => Some(
                    "commit work in progress instead (git commit -m wip, squash it later), and test an older version in a copy: git worktree add <scratch dir> HEAD. The stash list is shared by every worktree, so a pop can take someone else's entry",
                ),
            }
        }
        // Conflict resolution during a rebase or merge picks a side.
        "checkout" if has(&["--ours", "--theirs"]) => None,
        "checkout" | "switch" if args.is_empty() => None,
        "checkout" | "switch" => Some(
            "undo an edit of your own by editing it back; another branch's work belongs to its own worktree (wt new <slug>, or wt next after this PR merges); to look at another version, read it with git show <ref>:<path> or check it out in a copy: git worktree add <scratch dir> <ref>",
        ),
        "restore" if has(&["--staged", "-S"]) && !has(&["--worktree", "-W"]) => None,
        "restore" => Some(copy),
        "reset" if has(&["--hard", "--merge", "--keep"]) => Some(
            "to move the branch and keep the files, git reset --soft <ref>; to test another version, use a copy: git worktree add <scratch dir> <ref>",
        ),
        _ => None,
    }
}

pub async fn run(ctx: &AppContext, argv: &[String]) -> Result<i32> {
    let Some(call) = GitCall::parse(argv) else {
        return Ok(0);
    };
    let Some(instead) = refusal(&call) else {
        return Ok(0);
    };
    let dir = call.dir(&ctx.cwd);
    let Ok(top) = run_git(ctx, &dir, ["rev-parse", "--show-toplevel"]).await else {
        return Ok(0);
    };
    if !top.status.success() {
        return Ok(0);
    }
    let top = canonical(Path::new(top.stdout_text().trim()));
    let Ok(inventory) = Inventory::read(ctx).await else {
        return Ok(0);
    };
    // Exactly a checkout wt lists: a copy nested inside one is not it.
    let Some(row) = inventory
        .records()
        .iter()
        .find(|row| canonical(Path::new(&row.target.path)) == top)
    else {
        return Ok(0);
    };
    let checkout = if row.is_main {
        "the main checkout".to_owned()
    } else {
        inventory.label(row.target.slug())
    };
    let command = format!("git {} {}", call.subcommand, call.args.join(" "));
    let command = command.trim_end();
    tracing::warn!(slug = row.target.slug(), command, "git command refused");
    eprintln!(
        "wt: refusing `{command}` in {checkout}: subagents, other sessions, the person and a dev server share this checkout, and this changes its files or its branch under them.\nwt: {instead}. If the person asked for exactly this, run it as {} {command}",
        format_args!("{}=off", wt_platform::process::GIT_GUARD_ENV),
    );
    Ok(wt_harness::GIT_GUARD_REFUSED)
}

fn canonical(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;
    use wt_app_core::test_support::CommandFixture;

    #[tokio::test]
    async fn only_a_checkout_wt_lists_is_guarded() {
        let fixture = CommandFixture::new().await.unwrap();
        let root = fixture._root.path();
        let main = root.join("main");
        let one = fixture.ctx.config.paths.worktree_root.join("one");
        let add = |path: &Path| {
            let output = std::process::Command::new("git")
                .args(["worktree", "add", "--detach"])
                .arg(path)
                .current_dir(&main)
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
        };
        // Copies the rules point at: one outside every checkout, and one
        // nested inside the main clone, as a harness puts its own.
        let scratch = root.join("scratch");
        let nested = main.join(".agent/copy");
        add(&scratch);
        add(&nested);
        let guard = |cwd: &Path, line: &str| {
            let mut ctx = fixture.ctx.clone();
            ctx.cwd = cwd.to_path_buf();
            let argv = line
                .split_whitespace()
                .map(str::to_owned)
                .collect::<Vec<_>>();
            async move { run(&ctx, &argv).await.unwrap() }
        };
        let refused = wt_harness::GIT_GUARD_REFUSED;
        assert_eq!(guard(&main, "stash").await, refused);
        assert_eq!(guard(&main, "stash list").await, 0);
        assert_eq!(guard(&one, "checkout main").await, refused);
        std::fs::create_dir_all(one.join("src")).unwrap();
        assert_eq!(
            guard(&one.join("src"), "restore tracked.txt").await,
            refused
        );
        let into_one = format!("-C {} reset --hard", one.display());
        assert_eq!(guard(&scratch, &into_one).await, refused);
        assert_eq!(guard(&scratch, "reset --hard").await, 0);
        assert_eq!(guard(&nested, "checkout main").await, 0);
        fixture.close().await.unwrap();
    }

    fn call(line: &str) -> GitCall {
        let argv = line
            .split_whitespace()
            .map(str::to_owned)
            .collect::<Vec<_>>();
        GitCall::parse(&argv).unwrap()
    }

    fn refused(line: &str) -> bool {
        refusal(&call(line)).is_some()
    }

    #[test]
    fn the_subcommand_and_directory_are_read_past_global_options() {
        assert_eq!(
            call("-C sub -c core.pager=cat -C deeper --no-pager stash pop"),
            GitCall {
                dirs: vec!["sub".into(), "deeper".into()],
                subcommand: "stash".into(),
                args: vec!["pop".into()],
            }
        );
        assert_eq!(
            call("-C sub -C deeper stash").dir(Path::new("/repo")),
            PathBuf::from("/repo/sub/deeper")
        );
        assert_eq!(
            call("-C /abs stash").dir(Path::new("/repo")),
            PathBuf::from("/abs")
        );
        assert_eq!(
            GitCall::parse(&["--git-dir=/x".into(), "stash".into()]),
            None
        );
        assert_eq!(GitCall::parse(&["-C".into()]), None);
    }

    #[test]
    fn only_the_forms_that_discard_or_replace_files_are_refused() {
        for line in [
            "stash",
            "stash -u",
            "stash push -m try",
            "stash pop",
            "stash apply stash@{1}",
            "stash drop",
            "stash clear",
            "checkout main",
            "checkout -b second-pr",
            "checkout -- src/lib.rs",
            "checkout HEAD~1 -- src/lib.rs",
            "checkout .",
            "switch main",
            "switch -c second-pr",
            "restore src/lib.rs",
            "restore --staged --worktree src/lib.rs",
            "restore --source HEAD~1 src/lib.rs",
            "reset --hard",
            "reset --hard origin/main",
            "reset --keep HEAD~1",
            "reset --merge",
        ] {
            assert!(refused(line), "{line}");
        }
        for line in [
            "stash list",
            "stash show -p",
            "stash create",
            "checkout",
            "checkout --theirs src/lib.rs",
            "checkout --ours -- src/lib.rs",
            "checkout --help",
            "switch",
            "restore --staged src/lib.rs",
            "restore -S .",
            "reset",
            "reset src/lib.rs",
            "reset --soft HEAD~3",
            "reset HEAD~1",
            "status",
            "rebase --continue",
        ] {
            assert!(!refused(line), "{line}");
        }
    }
}
