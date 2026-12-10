use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsString,
    path::{Path, PathBuf},
};

use anyhow::{Result, anyhow};
use wt_core::WorktreeId;
use wt_core::{WorktreeLocation, WorktreeTarget};
use wt_platform::process::{CommandSpec, ProcessOutput};
use wt_vcs::WorktreeRecord;

use wt_app_core::context::AppContext;

/// List wt-owned worktrees and resolve either the current checkout or an
/// explicit slug/branch. Exact names win, then a worktree ID (`b4`, `B4`,
/// `wt-b4`, `WT-B4`); unique slug prefixes are accepted.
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
    numbers: WorktreeIds,
    cwd: PathBuf,
}

/// Each live worktree's ID, by slug.
pub type WorktreeIds = BTreeMap<String, WorktreeId>;

impl Inventory {
    pub async fn read(ctx: &AppContext) -> Result<Self> {
        let records = ctx.repository.inventory(&ctx.cancellation).await?;
        let numbers = worktree_ids(ctx, &records).await?;
        Ok(Self::of(records, &ctx.cwd).numbered(numbers))
    }

    pub fn of(records: Vec<WorktreeRecord>, cwd: &Path) -> Self {
        Self {
            records,
            numbers: WorktreeIds::new(),
            cwd: cwd.to_path_buf(),
        }
    }

    /// This listing with the worktrees' IDs, which the resolver accepts for
    /// their slugs.
    pub fn numbered(self, numbers: WorktreeIds) -> Self {
        Self { numbers, ..self }
    }

    /// The ID of the worktree with this slug.
    pub fn number(&self, slug: &str) -> Option<WorktreeId> {
        self.numbers.get(slug).copied()
    }

    /// How a command names the worktree with this slug to a person:
    /// [`id_label`] with its ID.
    pub fn label(&self, slug: &str) -> String {
        id_label(self.number(slug), slug)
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
    let numbers = worktree_ids(ctx, &records).await?;
    resolve_from_inventory(&records, &numbers, input, false)
}

/// Resolve an explicit slug or branch for a destructive command. A prefix
/// is never enough: `eng-19` must not select `eng-1953-...`. A worktree
/// number is: it is exact, and a removed worktree's number is held for a
/// month before it names another one.
pub async fn resolve_exact_worktree(ctx: &AppContext, input: &str) -> Result<WorktreeRecord> {
    let records = ctx.repository.inventory(&ctx.cancellation).await?;
    let numbers = worktree_ids(ctx, &records).await?;
    resolve_exact_from_inventory(&records, &numbers, input)
}

/// The numbers of the local worktrees in `records`, a listing that
/// succeeded. Numbers missing from the store are issued (and numbers of
/// worktrees no longer listed retired) here, in one write, so the first
/// command of a build with numbers numbers the existing fleet.
pub async fn worktree_ids(ctx: &AppContext, records: &[WorktreeRecord]) -> Result<WorktreeIds> {
    let live = records
        .iter()
        .filter(|record| {
            !record.is_main && matches!(record.target.location(), WorktreeLocation::Local)
        })
        .map(|record| record.target.slug().to_owned())
        .collect::<BTreeSet<_>>();
    let now = crate::host_facts::now_ms();
    ctx.database
        .call(move |store| Ok(store.worktree_ids(&live, now)?))
        .await
}

/// How a command names a worktree to a person: `WT-B4 <slug>`, or the
/// slug alone when the ID cannot be read or it has none.
pub async fn worktree_label(ctx: &AppContext, slug: &str) -> String {
    let owned = slug.to_owned();
    let number = ctx
        .database
        .call(move |store| {
            Ok(wt_store::stored_worktree_id(
                &store.read_wt_state()?,
                &owned,
            ))
        })
        .await
        .ok()
        .flatten();
    id_label(number, slug)
}

/// The IDs the live worktrees hold, as stored; nothing is issued, and a
/// state that cannot be read gives none.
pub async fn stored_worktree_ids(ctx: &AppContext) -> WorktreeIds {
    ctx.database
        .call(|store| Ok(wt_store::stored_worktree_ids(&store.read_wt_state()?)))
        .await
        .unwrap_or_default()
}

/// [`worktree_label`] of a worktree that may have been removed: a removed
/// worktree is named by the ID it held last.
pub async fn last_worktree_label(ctx: &AppContext, slug: &str) -> String {
    id_label(last_worktree_id(ctx, slug).await, slug)
}

/// The ID the worktree with this slug holds, or held last when it has
/// been removed; `None` when it never held one or the state cannot be read.
pub async fn last_worktree_id(ctx: &AppContext, slug: &str) -> Option<WorktreeId> {
    let owned = slug.to_owned();
    ctx.database
        .call(move |store| Ok(wt_store::last_worktree_id(&store.read_wt_state()?, &owned)))
        .await
        .ok()
        .flatten()
}

/// The slug of the worktree, live or removed, that holds or last held the
/// ID `input` names (`b4`, `WT-B4`), for a command that also reads what a
/// removed worktree left behind. `None` when `input` is no ID or none
/// holds it.
pub async fn slug_of_last_number(ctx: &AppContext, input: &str) -> Option<String> {
    let number = wt_core::parse_worktree_id(input)?;
    ctx.database
        .call(move |store| {
            Ok(wt_store::last_worktree_ids(&store.read_wt_state()?)
                .into_iter()
                .find_map(|(slug, held)| (held == number).then_some(slug)))
        })
        .await
        .ok()
        .flatten()
}

/// `WT-B4 <slug>`, or the slug alone when it has no ID.
pub fn id_label(id: Option<WorktreeId>, slug: &str) -> String {
    wt_core::worktree_display_name(id, slug)
}

pub fn resolve_exact_from_inventory(
    records: &[WorktreeRecord],
    numbers: &WorktreeIds,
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
    numbers: &WorktreeIds,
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

/// The worktree `input` names when it is written as an ID. An ID that no
/// live worktree holds is refused and never falls back to a slug prefix:
/// `ab` must not select `ab-billing`. The numbers of v0.2.8 (`204`,
/// `WT-204`) are refused with what replaced them.
fn by_number<'a>(
    records: &'a [WorktreeRecord],
    numbers: &WorktreeIds,
    input: &str,
) -> Option<Result<&'a WorktreeRecord>> {
    let Some(number) = wt_core::parse_worktree_id(input) else {
        return old_number(input).then(|| {
            Err(anyhow!(
                "{input} is a worktree number, which two-character IDs replaced (WT-B4); `wt ls` lists them"
            ))
        });
    };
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
                    "no live worktree is {}; `wt ls` lists the IDs",
                    wt_core::worktree_id_label(number)
                )
            }),
    )
}

/// Whether `input` is written as a v0.2.8 worktree number: `204` or
/// `WT-204`.
fn old_number(input: &str) -> bool {
    let digits = match input.get(..3) {
        Some(prefix) if prefix.eq_ignore_ascii_case("wt-") => &input[3..],
        _ => input,
    };
    (1..=3).contains(&digits.len()) && digits.bytes().all(|byte| byte.is_ascii_digit())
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
        let none = WorktreeIds::new();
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
    fn an_id_names_its_live_worktree_and_nothing_else() {
        let id = |text| WorktreeId::parse(text).unwrap();
        let records = [
            record("eng-1953-billing", "michael/eng-1953-billing"),
            record("b4-launch", "michael/b4-launch"),
            record("search", "michael/search"),
            record("204-old", "michael/204-old"),
        ];
        let numbers: WorktreeIds = [
            ("eng-1953-billing", id("H7")),
            ("b4-launch", id("NC")),
            ("search", id("B4")),
        ]
        .into_iter()
        .map(|(slug, id)| (slug.to_owned(), id))
        .collect();
        for input in ["b4", "B4", "wt-b4", "WT-B4", "Wt-b4"] {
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
        // An ID no live worktree holds is refused, never read as a prefix
        // of a slug that starts with it.
        for input in ["b5", "WT-B5"] {
            let refused = "no live worktree is WT-B5; `wt ls` lists the IDs";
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
        // The numbers IDs replaced are refused with what replaced them.
        for input in ["204", "WT-204", "7"] {
            let error = resolve_from_inventory(&records, &numbers, input, true)
                .unwrap_err()
                .to_string();
            assert!(
                error.contains("two-character IDs replaced"),
                "{input}: {error}"
            );
        }
        // A slug or branch spelled exactly still names its own worktree.
        for slug in ["b4-launch", "204-old"] {
            assert_eq!(
                resolve_exact_from_inventory(&records, &numbers, slug)
                    .unwrap()
                    .target
                    .slug(),
                slug
            );
        }
        // Destructive commands still refuse a slug prefix.
        assert!(resolve_exact_from_inventory(&records, &numbers, "b4-").is_err());
    }
}
