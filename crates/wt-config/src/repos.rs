//! `[repos.<name>]`: the repositories one user configuration manages. Each
//! table is that repository's settings, merged over the shared ones the way
//! a repository file is. With the table present no repository file is read.
//!
//! ```toml
//! [branch]
//! prefix = "yourname" # shared
//!
//! [repos.app]
//! primary = true
//! [repos.app.paths]
//! main_clone = "~/Code/app"
//! worktree_root = "~/Code/app-wt"
//!
//! [repos.relay]
//! inherit = ["branch", "harness"]
//! [repos.relay.paths]
//! main_clone = "~/Code/relay"
//! worktree_root = "~/Code/relay-wt"
//! ```
//!
//! Beside the ordinary sections a table takes two keys. `primary` marks the
//! one repository a board opens on, which commands outside every repository
//! are for; a lone repository needs no mark. `inherit` lists the only shared
//! sections it takes; without it, it takes them all. A name is lowercase
//! letters, digits, `-` and `_`.
//!
//! `[paths]` and `[tmux] socket` are never shared, so each repository sets its
//! own paths. `wt --repo <name>` or `$WT_REPO` picks a repository; otherwise
//! the current directory does. A setup that had `[paths]` only in the user
//! configuration kept its files in the common places; to keep them after
//! listing it here, set `state_db`, `cache_db` and `[tmux] socket` to the old
//! values in its table.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use crate::discovery::{absolute, canonical, env, expand_home, merge};
use crate::{ConfigError, LoadOptions, REPO_ENV, RepoEntry};

const TABLE: &str = "repos";
const PRIMARY: &str = "primary";
const INHERIT: &str = "inherit";

/// The repository a process loads, and every repository listed.
pub(crate) struct Listed {
    pub name: String,
    pub repos: Vec<RepoEntry>,
}

impl Listed {
    /// The shared settings with this repository's table merged over them.
    pub fn merged(&self, raw: &toml::Value) -> toml::Value {
        let mut merged = raw.clone();
        // Where a repository keeps its files is never shared: a common
        // [paths] or tmux socket would put two engines in one cache root
        // or on one tmux server. Builds that predate [repos] still read
        // them, which is why they may be there.
        if let Some(table) = merged.as_table_mut() {
            table.remove("paths");
            if let Some(tmux) = table.get_mut("tmux").and_then(toml::Value::as_table_mut) {
                tmux.remove("socket");
            }
        }
        let own = merged
            .as_table_mut()
            .and_then(|table| table.remove(TABLE))
            .and_then(|mut repos| repos.as_table_mut()?.remove(&self.name));
        if let Some(mut own) = own {
            let inherit = own.as_table_mut().and_then(|table| {
                table.remove(PRIMARY);
                table.remove(INHERIT)
            });
            // A repository that names what it takes gets nothing else of
            // the shared settings: another repository's review bot, dev
            // server or webhook port is not a default worth inheriting.
            if let Some(names) = inherit.as_ref().and_then(toml::Value::as_array)
                && let Some(table) = merged.as_table_mut()
            {
                table.retain(|key, _| names.iter().any(|name| name.as_str() == Some(key)));
            }
            merge(&mut merged, &own);
        }
        merged
    }
}

/// `None` when the configuration lists no repositories. Otherwise the one
/// `WT_REPO` names, else the one the working directory is in, else the
/// primary. A `WT_REPO` that names none is the name a repository had when
/// a session still running was started: the working directory decides, and
/// only outside every repository is it refused.
pub(crate) fn select(
    raw: &toml::Value,
    options: &LoadOptions,
    source: &Path,
) -> Result<Option<Listed>, ConfigError> {
    let Some(value) = raw.get(TABLE) else {
        return Ok(None);
    };
    let mut errors = Vec::new();
    let repos = entries(value, options, &mut errors);
    inherit_errors(raw, value, &mut errors);
    let named = env(&options.env, REPO_ENV)
        .map(str::trim)
        .filter(|name| !name.is_empty());
    let name = match named {
        Some(name) if repos.iter().any(|repo| repo.name == name) => Some(name.to_owned()),
        Some(name) => match containing(&repos, &options.cwd) {
            Some(repo) => Some(repo.name.clone()),
            None => {
                errors.push(format!(
                    "{REPO_ENV} names \"{name}\", which [repos] does not list ({})",
                    names(&repos)
                ));
                None
            }
        },
        None => containing(&repos, &options.cwd)
            .or_else(|| repos.iter().find(|repo| repo.primary))
            .map(|repo| repo.name.clone()),
    };
    if !errors.is_empty() {
        return Err(ConfigError::invalid(source.to_path_buf(), errors));
    }
    Ok(name.map(|name| Listed { name, repos }))
}

/// `inherit` is a list of the shared tables a repository takes. A name the
/// shared settings do not have is refused: dropped silently, a typo would
/// lose that table for the repository.
fn inherit_errors(raw: &toml::Value, repos: &toml::Value, errors: &mut Vec<String>) {
    let Some(repos) = repos.as_table() else {
        return;
    };
    for (name, entry) in repos {
        let Some(inherit) = entry.get(INHERIT) else {
            continue;
        };
        let Some(list) = inherit.as_array() else {
            errors.push(format!(
                "repos.{name}.inherit must be a list of shared tables, such as [\"harness\", \"ui\"]"
            ));
            continue;
        };
        for item in list {
            match item.as_str() {
                Some(table) if table != TABLE && raw.get(table).is_some() => {}
                Some(table) => errors.push(format!(
                    "repos.{name}.inherit names \"{table}\", which the shared settings do not have"
                )),
                None => errors.push(format!("repos.{name}.inherit must list table names")),
            }
        }
    }
}

fn names(repos: &[RepoEntry]) -> String {
    repos
        .iter()
        .map(|repo| repo.name.as_str())
        .collect::<Vec<_>>()
        .join(", ")
}

fn entries(value: &toml::Value, options: &LoadOptions, errors: &mut Vec<String>) -> Vec<RepoEntry> {
    let Some(table) = value.as_table() else {
        errors.push("repos must be a table of repositories: [repos.<name>]".into());
        return Vec::new();
    };
    if table.is_empty() {
        errors.push(
            "repos lists no repository: add [repos.<name>] with its [repos.<name>.paths]".into(),
        );
    }
    let mut repos = Vec::new();
    for (name, entry) in table {
        if !valid_name(name) {
            errors.push(format!(
                "repos.{name}: a repository name is lowercase letters, digits, - and _, starting with a letter or digit"
            ));
            continue;
        }
        let Some(entry) = entry.as_table() else {
            errors.push(format!("repos.{name} must be a table"));
            continue;
        };
        let primary = match entry.get(PRIMARY) {
            None => false,
            Some(toml::Value::Boolean(primary)) => *primary,
            Some(_) => {
                errors.push(format!("repos.{name}.primary must be true or false"));
                false
            }
        };
        let path = |key: &str, errors: &mut Vec<String>| {
            let value = entry
                .get("paths")
                .and_then(|paths| paths.get(key))
                .and_then(toml::Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty());
            match value {
                Some(value) => absolute(&expand_home(value, &options.home), &options.cwd),
                None => {
                    // Never the shared [paths]: two repositories would
                    // then share one clone.
                    errors.push(format!(
                        "repos.{name}: set paths.{key} in [repos.{name}.paths]"
                    ));
                    PathBuf::new()
                }
            }
        };
        repos.push(RepoEntry {
            name: name.clone(),
            main_clone: path("main_clone", errors),
            worktree_root: path("worktree_root", errors),
            primary,
        });
    }
    match repos.iter().filter(|repo| repo.primary).count() {
        1 => {}
        0 if repos.len() == 1 => repos[0].primary = true,
        0 => errors.push(format!(
            "repos: set primary = true on the repository boards open on ({})",
            names(&repos)
        )),
        _ => errors.push("repos: only one repository can be primary".into()),
    }
    let mut seen = BTreeSet::new();
    for repo in &repos {
        for path in [&repo.main_clone, &repo.worktree_root] {
            if !path.as_os_str().is_empty() && !seen.insert(path.clone()) {
                errors.push(format!(
                    "repos.{}: {} is already a path of another repository",
                    repo.name,
                    path.display()
                ));
            }
        }
    }
    repos
}

fn valid_name(name: &str) -> bool {
    name.chars()
        .next()
        .is_some_and(|first| first.is_ascii_lowercase() || first.is_ascii_digit())
        && name
            .chars()
            .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '-' || ch == '_')
}

/// The repository whose main clone or worktree root holds `cwd`, or whose
/// main clone a linked worktree at `cwd` belongs to.
fn containing<'a>(repos: &'a [RepoEntry], cwd: &Path) -> Option<&'a RepoEntry> {
    let here = canonical(cwd, cwd);
    let holds = |root: &Path, path: &Path| {
        !root.as_os_str().is_empty() && path.starts_with(canonical(root, cwd))
    };
    repos
        .iter()
        .filter(|repo| holds(&repo.main_clone, &here) || holds(&repo.worktree_root, &here))
        // The deepest root wins when one repository's root is inside another's.
        .max_by_key(|repo| {
            [&repo.main_clone, &repo.worktree_root]
                .into_iter()
                .filter(|root| holds(root, &here))
                .map(|root| canonical(root, cwd).components().count())
                .max()
        })
        .or_else(|| {
            let main = linked_main_clone(&here)?;
            repos
                .iter()
                .find(|repo| canonical(&repo.main_clone, cwd) == main)
        })
}

/// The main clone of the linked worktree `path` is in, read from its `.git`
/// pointer and Git `commondir` file.
fn linked_main_clone(path: &Path) -> Option<PathBuf> {
    let worktree = path.ancestors().find(|dir| dir.join(".git").is_file())?;
    let pointer = fs::read_to_string(worktree.join(".git")).ok()?;
    let gitdir = pointer.trim().strip_prefix("gitdir:")?.trim();
    let gitdir = absolute(Path::new(gitdir), worktree);
    let common = fs::read_to_string(gitdir.join("commondir")).ok()?;
    let common = absolute(Path::new(common.trim()), &gitdir);
    (common.file_name()?.to_string_lossy() == ".git")
        .then(|| common.parent().map(|main| canonical(main, main)))?
}
