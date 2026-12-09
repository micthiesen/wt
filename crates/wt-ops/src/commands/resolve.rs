use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsString,
    path::{Path, PathBuf},
};

use anyhow::{Result, anyhow};
use wt_core::{WorktreeLocation, WorktreeTarget};
use wt_platform::process::{CommandSpec, ProcessOutput};
use wt_vcs::WorktreeRecord;

use wt_app_core::context::AppContext;

/// List wt-owned worktrees and resolve either the current checkout or an
/// explicit slug/branch. Exact names win, then a worktree number (`204`,
/// `wt-204`, `WT-204`); unique slug prefixes are accepted.
/// Multiple rows or a remote target are rejected before an operation routes.
pub async fn resolve_worktree(ctx: &AppContext, input: Option<&str>) -> Result<WorktreeRecord> {
    Inventory::read(ctx).await?.resolve(input)
}

/// One listing of the worktrees, read once and asked as often as a command
/// needs: which worktree it runs in, which one a slug names, which exist.
/// Listing costs a Git subprocess and a scan of the worktree root, and two
/// listings in one command can disagree when a worktree is removed between
/// them. A command that creates or removes a worktree reads a new one.
#[derive(Clone, Debug)]
pub struct Inventory {
    records: Vec<WorktreeRecord>,
    numbers: WorktreeNumbers,
    cwd: PathBuf,
}

/// Each live worktree's number, by slug.
pub type WorktreeNumbers = BTreeMap<String, u16>;

impl Inventory {
    pub async fn read(ctx: &AppContext) -> Result<Self> {
        let records = ctx.repository.inventory(&ctx.cancellation).await?;
        let numbers = worktree_numbers(ctx, &records).await?;
        Ok(Self::of(records, &ctx.cwd).numbered(numbers))
    }

    pub fn of(records: Vec<WorktreeRecord>, cwd: &Path) -> Self {
        Self {
            records,
            numbers: WorktreeNumbers::new(),
            cwd: cwd.to_path_buf(),
        }
    }

    /// This listing with the worktrees' numbers, which the resolver accepts
    /// for their slugs.
    pub fn numbered(self, numbers: WorktreeNumbers) -> Self {
        Self { numbers, ..self }
    }

    /// The number of the worktree with this slug.
    pub fn number(&self, slug: &str) -> Option<u16> {
        self.numbers.get(slug).copied()
    }

    /// How a command names the worktree with this slug to a person:
    /// [`numbered_label`] with its number.
    pub fn label(&self, slug: &str) -> String {
        numbered_label(self.number(slug), slug)
    }

    /// Every row, the main clone first.
    pub fn records(&self) -> &[WorktreeRecord] {
        &self.records
    }

    /// The worktrees: every row but the main clone.
    pub fn worktrees(&self) -> impl Iterator<Item = &WorktreeRecord> {
        self.records.iter().filter(|record| !record.is_main)
    }

    /// [`resolve_worktree`] against this listing.
    pub fn resolve(&self, input: Option<&str>) -> Result<WorktreeRecord> {
        let Some(input) = input else {
            let record = self
                .current()
                .ok_or_else(|| anyhow!("not inside a worktree; pass a worktree slug or branch"))?;
            ensure_local(&record.target)?;
            return Ok(record.clone());
        };
        resolve_from_inventory(&self.records, &self.numbers, input, true)
    }

    /// The row the command runs in, the main clone included.
    pub fn current(&self) -> Option<&WorktreeRecord> {
        worktree_at_cwd(&self.records, &self.cwd)
    }

    /// The worktree with exactly this slug.
    pub fn worktree(&self, slug: &str) -> Option<&WorktreeRecord> {
        self.worktrees().find(|record| record.target.slug() == slug)
    }
}

/// Whether `cwd` can be inside a worktree at all: every worktree lives under
/// the configured root, so a directory outside it is in the main clone or in
/// no checkout of this repository. Answered from the paths alone, for a
/// command that needs no listing when the answer is no.
pub fn may_be_inside_a_worktree(ctx: &AppContext) -> bool {
    canonical_or_original(&ctx.cwd)
        .starts_with(canonical_or_original(&ctx.config.paths.worktree_root))
}

/// Resolve an explicit slug or branch, including the main clone. Callers that
/// cannot act on the main clone must check `is_main` themselves. Destructive
/// commands use `resolve_exact_worktree` instead.
pub async fn resolve_named_worktree(ctx: &AppContext, input: &str) -> Result<WorktreeRecord> {
    let records = ctx.repository.inventory(&ctx.cancellation).await?;
    let numbers = worktree_numbers(ctx, &records).await?;
    resolve_from_inventory(&records, &numbers, input, false)
}

/// Resolve an explicit slug or branch for a destructive command. A prefix
/// is never enough: `eng-19` must not select `eng-1953-...`. A worktree
/// number is: it is exact, and a removed worktree's number is held for a
/// month before it names another one.
pub async fn resolve_exact_worktree(ctx: &AppContext, input: &str) -> Result<WorktreeRecord> {
    let records = ctx.repository.inventory(&ctx.cancellation).await?;
    let numbers = worktree_numbers(ctx, &records).await?;
    resolve_exact_from_inventory(&records, &numbers, input)
}

/// The numbers of the local worktrees in `records`, a listing that
/// succeeded. Numbers missing from the store are issued (and numbers of
/// worktrees no longer listed retired) here, in one write, so the first
/// command of a build with numbers numbers the existing fleet.
pub async fn worktree_numbers(
    ctx: &AppContext,
    records: &[WorktreeRecord],
) -> Result<WorktreeNumbers> {
    let live = records
        .iter()
        .filter(|record| {
            !record.is_main && matches!(record.target.location(), WorktreeLocation::Local)
        })
        .map(|record| record.target.slug().to_owned())
        .collect::<BTreeSet<_>>();
    let now = crate::host_facts::now_ms();
    ctx.database
        .call(move |store| Ok(store.worktree_numbers(&live, now)?))
        .await
}

/// How a command names a worktree to a person: `WT-204 <slug>`, or the
/// slug alone when the number cannot be read or it has none.
pub async fn worktree_label(ctx: &AppContext, slug: &str) -> String {
    let owned = slug.to_owned();
    let number = ctx
        .database
        .call(move |store| {
            Ok(wt_store::stored_worktree_number(
                &store.read_wt_state()?,
                &owned,
            ))
        })
        .await
        .ok()
        .flatten();
    numbered_label(number, slug)
}

/// The numbers the live worktrees hold, as stored; nothing is issued, and
/// a state that cannot be read numbers none.
pub async fn stored_worktree_numbers(ctx: &AppContext) -> WorktreeNumbers {
    ctx.database
        .call(|store| Ok(wt_store::stored_worktree_numbers(&store.read_wt_state()?)))
        .await
        .unwrap_or_default()
}

/// [`worktree_label`] of a worktree that may have been removed: a removed
/// worktree is named by the number it held last.
pub async fn last_worktree_label(ctx: &AppContext, slug: &str) -> String {
    numbered_label(last_worktree_number(ctx, slug).await, slug)
}

/// The number the worktree with this slug holds, or held last when it has
/// been removed; `None` when it never held one or the state cannot be read.
pub async fn last_worktree_number(ctx: &AppContext, slug: &str) -> Option<u16> {
    let owned = slug.to_owned();
    ctx.database
        .call(move |store| {
            Ok(wt_store::last_worktree_number(
                &store.read_wt_state()?,
                &owned,
            ))
        })
        .await
        .ok()
        .flatten()
}

/// The slug of the worktree, live or removed, that holds or last held the
/// number `input` names (`204`, `WT-204`), for a command that also reads
/// what a removed worktree left behind. `None` when `input` is no number
/// or none holds it.
pub async fn slug_of_last_number(ctx: &AppContext, input: &str) -> Option<String> {
    let number = wt_core::parse_worktree_number(input)?;
    ctx.database
        .call(move |store| {
            Ok(wt_store::last_worktree_numbers(&store.read_wt_state()?)
                .into_iter()
                .find_map(|(slug, held)| (held == number).then_some(slug)))
        })
        .await
        .ok()
        .flatten()
}

/// `WT-204 <slug>`, or the slug alone when it has no number.
pub fn numbered_label(number: Option<u16>, slug: &str) -> String {
    match number {
        Some(number) => format!("{} {slug}", wt_core::worktree_number_label(number)),
        None => slug.to_owned(),
    }
}

pub fn resolve_exact_from_inventory(
    records: &[WorktreeRecord],
    numbers: &WorktreeNumbers,
    input: &str,
) -> Result<WorktreeRecord> {
    let exact = records
        .iter()
        .filter(|record| matches_exact(&record.target, input))
        .collect::<Vec<_>>();
    if exact.is_empty() {
        if let Some(numbered) = by_number(records, numbers, input) {
            let record = numbered?;
            ensure_local(&record.target)?;
            return Ok(record.clone());
        }
        let near = records
            .iter()
            .filter(|record| !record.is_main && record.target.slug().starts_with(input))
            .map(|record| record.target.slug())
            .collect::<Vec<_>>();
        return Err(match near.as_slice() {
            [] => anyhow!("no such worktree: {input}"),
            [slug] => anyhow!("no worktree named {input}; did you mean {slug}?"),
            many => anyhow!(
                "no worktree named {input}; did you mean one of {}?",
                many.join(", ")
            ),
        });
    }
    let record = choose(input, exact)?;
    ensure_local(&record.target)?;
    Ok(record.clone())
}

pub fn resolve_from_inventory(
    records: &[WorktreeRecord],
    numbers: &WorktreeNumbers,
    input: &str,
    exclude_main: bool,
) -> Result<WorktreeRecord> {
    let exact = records
        .iter()
        .filter(|record| (!exclude_main || !record.is_main) && matches_exact(&record.target, input))
        .collect::<Vec<_>>();
    if exact.is_empty()
        && let Some(numbered) = by_number(records, numbers, input)
    {
        let record = numbered?;
        ensure_local(&record.target)?;
        return Ok(record.clone());
    }
    let matches = if exact.is_empty() {
        records
            .iter()
            .filter(|record| {
                (!exclude_main || !record.is_main) && record.target.slug().starts_with(input)
            })
            .collect::<Vec<_>>()
    } else {
        exact
    };
    let record = choose(input, matches)?;
    ensure_local(&record.target)?;
    Ok(record.clone())
}

/// The worktree `input` names when it is written as a number. A number
/// that no live worktree holds is refused and never falls back to a slug
/// prefix: `204` must not select `204-billing`.
fn by_number<'a>(
    records: &'a [WorktreeRecord],
    numbers: &WorktreeNumbers,
    input: &str,
) -> Option<Result<&'a WorktreeRecord>> {
    let number = wt_core::parse_worktree_number(input)?;
    Some(
        records
            .iter()
            .find(|record| {
                !record.is_main
                    && matches!(record.target.location(), WorktreeLocation::Local)
                    && numbers.get(record.target.slug()) == Some(&number)
            })
            .ok_or_else(|| {
                anyhow!(
                    "no live worktree is {}; `wt ls` lists the numbers",
                    wt_core::worktree_number_label(number)
                )
            }),
    )
}

fn matches_exact(target: &WorktreeTarget, input: &str) -> bool {
    target.slug() == input || target.branch == input
}

fn choose<'a>(input: &str, matches: Vec<&'a WorktreeRecord>) -> Result<&'a WorktreeRecord> {
    match matches.as_slice() {
        [] => Err(anyhow!("no such worktree: {input}")),
        [record] => Ok(record),
        many => Err(anyhow!(
            "ambiguous worktree `{input}`; matches {}",
            many.iter()
                .map(|record| record.target.slug())
                .collect::<Vec<_>>()
                .join(", ")
        )),
    }
}

fn ensure_local(target: &WorktreeTarget) -> Result<()> {
    if matches!(target.location(), WorktreeLocation::Remote { .. }) {
        return Err(anyhow!(
            "{} is remote; this command currently requires a local worktree",
            target.slug()
        ));
    }
    Ok(())
}

pub fn worktree_at_cwd<'a>(
    records: &'a [WorktreeRecord],
    cwd: &Path,
) -> Option<&'a WorktreeRecord> {
    records
        .iter()
        .filter(|record| path_contains(&record.target.path, cwd))
        .max_by_key(|record| record.target.path.len())
}

fn path_contains(root: &str, cwd: &Path) -> bool {
    let root = canonical_or_original(Path::new(root));
    let cwd = canonical_or_original(cwd);
    cwd.starts_with(root)
}

fn canonical_or_original(path: &Path) -> std::path::PathBuf {
    path.canonicalize().unwrap_or_else(|_| {
        if path.is_absolute() {
            path.to_path_buf()
        } else {
            std::env::current_dir()
                .unwrap_or_else(|_| ".".into())
                .join(path)
        }
    })
}

pub async fn run_git(
    ctx: &AppContext,
    cwd: impl Into<PathBuf>,
    args: impl IntoIterator<Item = impl Into<OsString>>,
) -> Result<ProcessOutput> {
    let spec = CommandSpec::new("git").args(args).cwd(cwd);
    Ok(ctx.processes.run(spec, &ctx.cancellation).await?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use wt_vcs::RepositoryKind;

    fn record(slug: &str, branch: &str) -> WorktreeRecord {
        WorktreeRecord {
            target: wt_core::local_worktree_target(
                slug.to_owned(),
                branch.to_owned(),
                format!("/fixture/{slug}"),
            ),
            is_main: false,
            head_sha: None,
            detached: false,
            kind: RepositoryKind::LinkedWorktree,
            locked: false,
            prunable: false,
            git_dir: None,
            common_dir: None,
        }
    }

    #[test]
    fn destructive_resolution_never_accepts_a_slug_prefix() {
        let records = [
            record("eng-1953-billing", "michael/eng-1953-billing"),
            record("eng-2-search", "michael/eng-2-search"),
            record("eng-20-search-index", "michael/eng-20-search-index"),
        ];
        let none = WorktreeNumbers::new();
        // The non-destructive resolver still takes the unique prefix.
        assert_eq!(
            resolve_from_inventory(&records, &none, "eng-19", true)
                .unwrap()
                .target
                .slug(),
            "eng-1953-billing"
        );
        assert_eq!(
            resolve_exact_from_inventory(&records, &none, "eng-19")
                .unwrap_err()
                .to_string(),
            "no worktree named eng-19; did you mean eng-1953-billing?"
        );
        assert_eq!(
            resolve_exact_from_inventory(&records, &none, "eng-2")
                .unwrap_err()
                .to_string(),
            "no worktree named eng-2; did you mean one of eng-2-search, eng-20-search-index?"
        );
        assert_eq!(
            resolve_exact_from_inventory(&records, &none, "zzz")
                .unwrap_err()
                .to_string(),
            "no such worktree: zzz"
        );
        for exact in ["eng-2-search", "michael/eng-2-search"] {
            assert_eq!(
                resolve_exact_from_inventory(&records, &none, exact)
                    .unwrap()
                    .target
                    .slug(),
                "eng-2-search"
            );
        }
    }

    #[test]
    fn a_number_names_its_live_worktree_and_nothing_else() {
        let records = [
            record("eng-1953-billing", "michael/eng-1953-billing"),
            record("204-launch", "michael/204-launch"),
            record("search", "michael/search"),
        ];
        let numbers: WorktreeNumbers =
            [("eng-1953-billing", 7), ("204-launch", 12), ("search", 204)]
                .into_iter()
                .map(|(slug, number)| (slug.to_owned(), number))
                .collect();
        for input in ["204", "wt-204", "WT-204", "Wt-204"] {
            assert_eq!(
                resolve_from_inventory(&records, &numbers, input, true)
                    .unwrap()
                    .target
                    .slug(),
                "search",
                "{input}"
            );
            // Exact, so a destructive command takes it too.
            assert_eq!(
                resolve_exact_from_inventory(&records, &numbers, input)
                    .unwrap()
                    .target
                    .slug(),
                "search",
                "{input}"
            );
        }
        assert_eq!(
            resolve_exact_from_inventory(&records, &numbers, "007")
                .unwrap()
                .target
                .slug(),
            "eng-1953-billing"
        );
        // A number no live worktree holds is refused, never read as a prefix
        // of a slug that starts with it.
        for input in ["205", "WT-205"] {
            let refused = "no live worktree is WT-205; `wt ls` lists the numbers";
            assert_eq!(
                resolve_from_inventory(&records, &numbers, input, true)
                    .unwrap_err()
                    .to_string(),
                refused
            );
            assert_eq!(
                resolve_exact_from_inventory(&records, &numbers, input)
                    .unwrap_err()
                    .to_string(),
                refused
            );
        }
        // A slug or branch spelled exactly still names its own worktree.
        assert_eq!(
            resolve_exact_from_inventory(&records, &numbers, "204-launch")
                .unwrap()
                .target
                .slug(),
            "204-launch"
        );
        // Destructive commands still refuse a slug prefix.
        assert!(resolve_exact_from_inventory(&records, &numbers, "204-").is_err());
    }
}
