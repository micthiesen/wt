use std::{
    io::Write,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail};
use clap::Args;
use tokio_util::sync::CancellationToken;
use wt_config::LoadOptions;
use wt_platform::process::{CommandSpec, ProcessRunner};

#[derive(Debug, Args)]
pub struct InitArgs {
    /// A directory inside the repository to configure (default: the
    /// current one).
    pub directory: Option<PathBuf>,
    /// The coding agent to record as `[harness] primary` (default: the
    /// user config's).
    #[arg(long, value_parser = ["claude", "opencode"])]
    pub primary: Option<String>,
    /// Branch namespace, required when the user config does not provide one.
    #[arg(long)]
    pub prefix: Option<String>,
}

pub async fn run(
    options: &LoadOptions,
    args: &InitArgs,
    cancel: &CancellationToken,
) -> Result<i32> {
    let (path, namespace) = initialize(options, args, cancel).await?;
    if path == options.user_config_path() {
        println!(
            "added [repos.{namespace}] to {}\nnext: run wt to open the board; a running board shows the repository once it is started again",
            path.display()
        );
    } else {
        println!(
            "created {}\nnamespace {namespace}\nnext: run wt in this repository to open the board",
            path.display()
        );
    }
    Ok(0)
}

async fn initialize(
    options: &LoadOptions,
    args: &InitArgs,
    cancel: &CancellationToken,
) -> Result<(PathBuf, String)> {
    let directory = match &args.directory {
        Some(directory) => options.cwd.join(directory),
        None => options.cwd.clone(),
    };
    let runner = ProcessRunner::default();
    let root = git(
        &runner,
        &directory,
        ["rev-parse", "--show-toplevel"],
        cancel,
    )
    .await?
    .with_context(|| {
        format!(
            "{} is not inside a Git repository: run wt init from the repository wt should manage, or name it (wt init <directory>)",
            directory.display()
        )
    })?;
    let root = PathBuf::from(root);
    if let Some(user) = listed_user_config(options).await? {
        return add_listed(options, args, &runner, &root, user, cancel).await;
    }
    let config_path = root.join(".wt.toml");
    if tokio::fs::try_exists(&config_path).await? {
        bail!("{} already exists", config_path.display());
    }
    let prefix = match &args.prefix {
        Some(prefix) => prefix.trim().to_owned(),
        None => inherited_prefix(options).await?.context(
            "branch.prefix is not configured; run wt init --prefix <your-branch-namespace>",
        )?,
    };
    if prefix.is_empty()
        || git(
            &runner,
            &root,
            ["check-ref-format", "--branch", &format!("{prefix}/wt-init")],
            cancel,
        )
        .await?
        .is_none()
    {
        bail!("--prefix must be a valid, nonempty Git branch namespace");
    }
    let base = detect_base(&runner, &root, cancel).await?;
    let namespace = wt_config::repository_namespace(&config_path, &options.home, &options.cwd);
    // Git prints physical paths on macOS (for example /private/var), while
    // HOME may use its symlink alias. Compare like paths when rendering `~`.
    let display_home = tokio::fs::canonicalize(&options.home)
        .await
        .unwrap_or_else(|_| options.home.clone());
    let content = render_config(
        &root,
        &display_home,
        &namespace,
        &base,
        &prefix,
        args.primary.as_deref(),
    )?;
    if cancel.is_cancelled() {
        bail!("initialization cancelled");
    }
    let destination = config_path.clone();
    // Publish only the complete file. persist_noclobber also protects against a
    // concurrent initializer that won the race after the existence check.
    tokio::task::spawn_blocking(move || -> Result<()> {
        let mut temporary = tempfile::NamedTempFile::new_in(&root)?;
        temporary.write_all(content.as_bytes())?;
        temporary.as_file().sync_all()?;
        temporary.persist_noclobber(&destination).with_context(|| {
            format!(
                "create {} without replacing existing configuration",
                destination.display()
            )
        })?;
        std::fs::File::open(&root)?.sync_all()?;
        Ok(())
    })
    .await??;
    Ok((config_path, namespace))
}

/// The user configuration's text, when it lists its repositories under
/// `[repos]`: a repository is then added there, not in a file of its own.
async fn listed_user_config(options: &LoadOptions) -> Result<Option<String>> {
    let path = options.user_config_path();
    let text = match tokio::fs::read_to_string(&path).await {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).with_context(|| format!("read {}", path.display())),
    };
    let value: toml::Value =
        toml::from_str(&text).with_context(|| format!("parse {}", path.display()))?;
    Ok(value.get("repos").is_some().then_some(text))
}

/// Append `[repos.<name>]` for `root` to the user configuration, leaving
/// every line already there as it is. Returns the file and the name.
async fn add_listed(
    options: &LoadOptions,
    args: &InitArgs,
    runner: &ProcessRunner,
    root: &Path,
    user: String,
    cancel: &CancellationToken,
) -> Result<(PathBuf, String)> {
    let path = options.user_config_path();
    let directory = root
        .file_name()
        .context("repository root must have a directory name")?
        .to_string_lossy()
        .to_lowercase();
    let name: String = directory
        .chars()
        .map(|ch| {
            if ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '_' {
                ch
            } else {
                '-'
            }
        })
        .collect::<String>()
        .trim_matches('-')
        .to_owned();
    if name.is_empty() {
        bail!(
            "{} has no name a repository can be listed under",
            root.display()
        );
    }
    let listed: toml::Value = toml::from_str(&user)?;
    if listed["repos"].get(&name).is_some() {
        bail!("[repos.{name}] already exists in {}", path.display());
    }
    let display_home = tokio::fs::canonicalize(&options.home)
        .await
        .unwrap_or_else(|_| options.home.clone());
    let base = detect_base(runner, root, cancel).await?;
    let worktrees = root.with_file_name(format!(
        "{}-worktrees",
        root.file_name().unwrap_or_default().to_string_lossy()
    ));
    let mut entry = toml::Table::new();
    let mut paths = toml::Table::new();
    paths.insert(
        "main_clone".into(),
        display_path(root, &display_home).into(),
    );
    paths.insert(
        "worktree_root".into(),
        display_path(&worktrees, &display_home).into(),
    );
    entry.insert("paths".into(), paths.into());
    let mut branch = toml::Table::new();
    branch.insert("base".into(), base.into());
    if let Some(prefix) = args
        .prefix
        .as_deref()
        .map(str::trim)
        .filter(|p| !p.is_empty())
    {
        branch.insert("prefix".into(), prefix.into());
    }
    entry.insert("branch".into(), branch.into());
    if let Some(primary) = &args.primary {
        let harness: toml::Table = [("primary".to_owned(), primary.clone().into())]
            .into_iter()
            .collect();
        entry.insert("harness".into(), harness.into());
    }
    let mut repos = toml::Table::new();
    repos.insert(name.clone(), entry.into());
    let mut added = toml::Table::new();
    added.insert("repos".into(), repos.into());
    let content = format!(
        "{}\n# Added by `wt init`.\n{}",
        user.trim_end(),
        toml::to_string(&added)?
    );
    // Refuse a file the addition would make unloadable (a shared path, a
    // second primary) before writing it.
    let mut check = options.clone();
    check.env.insert(wt_config::REPO_ENV.into(), name.clone());
    wt_config::Config::from_raw(toml::from_str(&content)?, &check)
        .with_context(|| format!("{} cannot list {}", path.display(), root.display()))?;
    if cancel.is_cancelled() {
        bail!("initialization cancelled");
    }
    // The file a link names is the one replaced, with its permissions.
    let destination = tokio::fs::canonicalize(&path).await?;
    tokio::task::spawn_blocking(move || -> Result<()> {
        let parent = destination
            .parent()
            .context("user config has no directory")?;
        let mut temporary = tempfile::NamedTempFile::new_in(parent)?;
        temporary.write_all(content.as_bytes())?;
        temporary
            .as_file()
            .set_permissions(std::fs::metadata(&destination)?.permissions())?;
        temporary.as_file().sync_all()?;
        temporary
            .persist(&destination)
            .with_context(|| format!("replace {}", destination.display()))?;
        Ok(())
    })
    .await??;
    Ok((path, name))
}

async fn inherited_prefix(options: &LoadOptions) -> Result<Option<String>> {
    let path = options.user_config_path();
    let text = match tokio::fs::read_to_string(&path).await {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).with_context(|| format!("read {}", path.display())),
    };
    let value: toml::Value =
        toml::from_str(&text).with_context(|| format!("parse {}", path.display()))?;
    Ok(value
        .get("branch")
        .and_then(|branch| branch.get("prefix"))
        .and_then(toml::Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned))
}

async fn git<const N: usize>(
    runner: &ProcessRunner,
    directory: &Path,
    args: [&str; N],
    cancel: &CancellationToken,
) -> Result<Option<String>> {
    let result = runner
        .run(CommandSpec::new("git").cwd(directory).args(args), cancel)
        .await?;
    if !result.status.success() {
        return Ok(None);
    }
    let output = String::from_utf8(result.stdout)
        .context("Git returned a non-UTF-8 repository path or branch")?;
    Ok((!output.trim().is_empty()).then(|| output.trim().to_owned()))
}

async fn detect_base(
    runner: &ProcessRunner,
    root: &Path,
    cancel: &CancellationToken,
) -> Result<String> {
    if let Some(remote) = git(
        runner,
        root,
        [
            "symbolic-ref",
            "--quiet",
            "--short",
            "refs/remotes/origin/HEAD",
        ],
        cancel,
    )
    .await?
        && let Some(base) = remote
            .strip_prefix("origin/")
            .filter(|base| !base.is_empty())
    {
        return Ok(base.to_owned());
    }
    for candidate in ["main", "master"] {
        if git(
            runner,
            root,
            [
                "rev-parse",
                "--verify",
                "--quiet",
                &format!("refs/heads/{candidate}"),
            ],
            cancel,
        )
        .await?
        .is_some()
        {
            return Ok(candidate.into());
        }
    }
    Ok(git(
        runner,
        root,
        ["symbolic-ref", "--quiet", "--short", "HEAD"],
        cancel,
    )
    .await?
    .unwrap_or_else(|| "main".into()))
}

fn display_path(path: &Path, home: &Path) -> String {
    match path.strip_prefix(home) {
        Ok(relative) if relative.as_os_str().is_empty() => "~".into(),
        Ok(relative) => format!("~/{}", relative.display()),
        Err(_) => path.to_string_lossy().into_owned(),
    }
}

fn render_config(
    root: &Path,
    home: &Path,
    namespace: &str,
    base: &str,
    prefix: &str,
    primary: Option<&str>,
) -> Result<String> {
    let name = root
        .file_name()
        .context("repository root must have a directory name")?
        .to_string_lossy();
    let worktrees = root.with_file_name(format!("{name}-worktrees"));
    let mut value = toml::Table::new();
    let mut paths = toml::Table::new();
    for (key, path) in [
        ("main_clone", root.to_path_buf()),
        ("worktree_root", worktrees),
        (
            "cache_db",
            home.join(".cache/wt").join(namespace).join("cache.sqlite"),
        ),
    ] {
        paths.insert(key.into(), toml::Value::String(display_path(&path, home)));
    }
    value.insert("paths".into(), paths.into());
    value.insert(
        "branch".into(),
        toml::Value::Table(
            [
                ("base".into(), base.into()),
                ("prefix".into(), prefix.into()),
            ]
            .into_iter()
            .collect(),
        ),
    );
    value.insert(
        "tmux".into(),
        toml::Value::Table(
            [("socket".into(), format!("wt-{namespace}").into())]
                .into_iter()
                .collect(),
        ),
    );
    if let Some(primary) = primary {
        value.insert(
            "harness".into(),
            toml::Value::Table([("primary".into(), primary.into())].into_iter().collect()),
        );
    }
    Ok(format!(
        "# Generated by `wt init`.\n{}",
        toml::to_string_pretty(&value)?
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[tokio::test]
    async fn initializes_nested_repository_without_global_config_and_never_overwrites() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("home");
        let root = home.join("Code/project");
        std::fs::create_dir_all(root.join("nested")).unwrap();
        let cancel = CancellationToken::new();
        let runner = ProcessRunner::default();
        git(&runner, &root, ["init", "--initial-branch=trunk"], &cancel)
            .await
            .unwrap();
        let options = LoadOptions::new(root.join("nested"), &home, BTreeMap::new());
        let args = InitArgs {
            directory: None,
            primary: Some("opencode".into()),
            prefix: Some("developer".into()),
        };
        let (path, _) = initialize(&options, &args, &cancel).await.unwrap();
        let original = std::fs::read_to_string(&path).unwrap();
        assert!(original.contains("~/Code/project"));
        let config = wt_config::Config::load(&options).unwrap();
        assert_eq!(config.branch.base, "trunk");
        assert_eq!(config.branch.prefix, "developer");
        assert_eq!(config.harness.primary, wt_core::HarnessId::Opencode);
        assert!(
            initialize(&options, &args, &cancel)
                .await
                .unwrap_err()
                .to_string()
                .contains("already exists")
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
    }

    #[tokio::test]
    async fn a_listing_user_config_gains_the_repository_and_no_file_is_made() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().canonicalize().unwrap().join("home");
        let (first, second) = (home.join("Code/first"), home.join("Code/My.App"));
        let cancel = CancellationToken::new();
        let runner = ProcessRunner::default();
        for root in [&first, &second] {
            std::fs::create_dir_all(root).unwrap();
            git(&runner, root, ["init", "--initial-branch=trunk"], &cancel)
                .await
                .unwrap();
        }
        std::fs::create_dir_all(home.join(".config/wt")).unwrap();
        let user = home.join(".config/wt/config.toml");
        let before = "# mine\n[branch]\nprefix = 'me'\n\n[repos.first.paths]\nmain_clone = '~/Code/first'\nworktree_root = '~/Code/first-wt'\n";
        std::fs::write(&user, before).unwrap();
        let options = LoadOptions::new(&second, &home, BTreeMap::new());
        let args = InitArgs {
            directory: None,
            primary: None,
            prefix: None,
        };
        // One listed repository is the primary by itself. A second needs
        // the person's choice first, and nothing is written without it.
        let error = initialize(&options, &args, &cancel).await.unwrap_err();
        assert!(
            format!("{error:#}").contains("set primary = true"),
            "{error:#}"
        );
        assert_eq!(std::fs::read_to_string(&user).unwrap(), before);
        let before = before.replace(
            "[repos.first.paths]",
            "[repos.first]\nprimary = true\n[repos.first.paths]",
        );
        std::fs::write(&user, &before).unwrap();
        let (path, name) = initialize(&options, &args, &cancel).await.unwrap();
        assert_eq!((path.as_path(), name.as_str()), (user.as_path(), "my-app"));
        assert!(!second.join(".wt.toml").exists());
        let after = std::fs::read_to_string(&user).unwrap();
        assert!(after.starts_with(before.trim_end()), "{after}");
        let error = initialize(&options, &args, &cancel).await.unwrap_err();
        assert!(error.to_string().contains("[repos.my-app] already exists"));
        let config = wt_config::Config::load(&options).unwrap();
        assert_eq!(config.repo_name.as_deref(), Some("my-app"));
        assert_eq!(config.branch.base, "trunk");
        assert_eq!(
            config.paths.worktree_root,
            home.join("Code/My.App-worktrees")
        );
    }

    #[tokio::test]
    async fn missing_prefix_leaves_no_config_and_inherits_explicit_user_prefix() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("repo");
        std::fs::create_dir(&root).unwrap();
        let cancel = CancellationToken::new();
        git(
            &ProcessRunner::default(),
            &root,
            ["init", "--initial-branch=main"],
            &cancel,
        )
        .await
        .unwrap();
        let mut options = LoadOptions::new(&root, temp.path(), BTreeMap::new());
        let args = InitArgs {
            directory: None,
            primary: None,
            prefix: None,
        };
        assert!(
            initialize(&options, &args, &cancel)
                .await
                .unwrap_err()
                .to_string()
                .contains("--prefix")
        );
        assert!(!root.join(".wt.toml").exists());
        let user_config = temp.path().join("user.toml");
        std::fs::write(&user_config, "[branch]\nprefix = 'personal'\n").unwrap();
        options
            .env
            .insert("WT_CONFIG".into(), user_config.to_str().unwrap().into());
        initialize(&options, &args, &cancel).await.unwrap();
        assert_eq!(
            wt_config::Config::load(&options).unwrap().branch.prefix,
            "personal"
        );
    }
}
