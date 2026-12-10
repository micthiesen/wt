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
/// explicit slug/branch. Exact names win, then a worktree ID (`b4`, `B4`);
/// unique slug prefixes are accepted.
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
    ids: WorktreeIds,
    cwd: PathBuf,
}

/// Each live worktree's ID, by slug.
pub type WorktreeIds = BTreeMap<String, WorktreeId>;

impl Inventory {
    pub async fn read(ctx: &AppContext) -> Result<Self> {
        let records = ctx.repository.inventory(&ctx.cancellation).await?;
        let ids = worktree_ids(ctx).await?;
        Ok(Self::of(records, &ctx.cwd).with_ids(ids))
    }

    pub fn of(records: Vec<WorktreeRecord>, cwd: &Path) -> Self {
        Self {
            records,
            ids: WorktreeIds::new(),
            cwd: cwd.to_path_buf(),
        }
    }

    /// This listing with the worktrees' IDs, which the resolver accepts for
    /// their slugs.
    pub fn with_ids(self, ids: WorktreeIds) -> Self {
        Self { ids, ..self }
    }

    /// The ID of the worktree with this slug.
    pub fn id(&self, slug: &str) -> Option<WorktreeId> {
        self.ids.get(slug).copied()
    }

    /// How a command names the worktree with this slug to a person:
    /// [`wt_core::worktree_display_name`] with its ID.
    pub fn label(&self, slug: &str) -> String {
        wt_core::worktree_display_name(self.id(slug), slug)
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
        resolve_from_inventory(&self.records, &self.ids, input, true)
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
    let ids = worktree_ids(ctx).await?;
    resolve_from_inventory(&records, &ids, input, false)
}

/// Resolve an explicit slug or branch for a destructive command. A prefix
/// is never enough: `eng-19` must not select `eng-1953-...`. A worktree
/// ID is: it is exact, and a removed worktree's ID is held for a month
/// before it names another one.
pub async fn resolve_exact_worktree(ctx: &AppContext, input: &str) -> Result<WorktreeRecord> {
    let records = ctx.repository.inventory(&ctx.cancellation).await?;
    let ids = worktree_ids(ctx).await?;
    resolve_exact_from_inventory(&records, &ids, input)
}

/// The IDs the live worktrees hold, as stored. Commands only read them: a
/// worktree is given its ID by its creation, or by the engine's backfill
/// once it lists the worktree ([`backfill_worktree_ids`]), and shows none
/// until then.
pub async fn worktree_ids(ctx: &AppContext) -> Result<WorktreeIds> {
    ctx.database
        .read(|store| Ok(wt_store::stored_worktree_ids(&store.read_wt_state()?)))
        .await
}

/// The slugs of the local worktrees in a listing, the main clone excluded:
/// what [`backfill_worktree_ids`] looks at.
pub fn listed_slugs<'a>(records: impl IntoIterator<Item = &'a WorktreeRecord>) -> BTreeSet<String> {
    records
        .into_iter()
        .filter(|record| {
            !record.is_main && matches!(record.target.location(), WorktreeLocation::Local)
        })
        .map(|record| record.target.slug().to_owned())
        .collect()
}

/// Give an ID to each worktree in `listed` (from a listing that succeeded)
/// that has none, oldest creation first, in one write: an existing fleet on
/// the first run of a build with IDs, or a worktree made outside wt. Only
/// the engine runs this, when its listing names a slug it had not.
pub async fn backfill_worktree_ids(
    ctx: &AppContext,
    listed: BTreeSet<String>,
) -> Result<WorktreeIds> {
    let now = crate::host_facts::now_ms();
    ctx.database
        .call(move |store| Ok(store.backfill_worktree_ids(&listed, now)?))
        .await
}

/// How a command names a worktree to a person: `B4 <slug>`, or the
/// slug alone when the ID cannot be read or it has none.
pub async fn worktree_label(ctx: &AppContext, slug: &str) -> String {
    wt_core::worktree_display_name(stored_worktree_id(ctx, slug).await, slug)
}

/// The worktree a message from wt is about, for the session to read as
/// `[re: B4 <slug>]`.
pub async fn message_subject(ctx: &AppContext, slug: &str) -> wt_harness::Subject {
    wt_harness::Subject {
        id: stored_worktree_id(ctx, slug).await,
        slug: slug.to_owned(),
    }
}

async fn stored_worktree_id(ctx: &AppContext, slug: &str) -> Option<WorktreeId> {
    let owned = slug.to_owned();
    ctx.database
        .call(move |store| {
            Ok(wt_store::stored_worktree_id(
                &store.read_wt_state()?,
                &owned,
            ))
        })
        .await
        .ok()
        .flatten()
}

/// [`worktree_ids`], or none when the state cannot be read, for a line
/// that names worktrees and is still worth printing without their IDs.
pub async fn stored_worktree_ids(ctx: &AppContext) -> WorktreeIds {
    worktree_ids(ctx).await.unwrap_or_default()
}

/// [`worktree_label`] of a worktree that may have been removed: a removed
/// worktree is named by the ID it held last.
pub async fn last_worktree_label(ctx: &AppContext, slug: &str) -> String {
    wt_core::worktree_display_name(last_worktree_id(ctx, slug).await, slug)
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
/// ID `input` names (`b4`, `B4`), for a command that also reads what a
/// removed worktree left behind. `None` when `input` is no ID or none
/// holds it.
pub async fn slug_of_last_id(ctx: &AppContext, input: &str) -> Option<String> {
    let id = wt_core::parse_worktree_id(input)?;
    ctx.database
        .call(move |store| {
            Ok(wt_store::last_worktree_ids(&store.read_wt_state()?)
                .into_iter()
                .find_map(|(slug, held)| (held == id).then_some(slug)))
        })
        .await
        .ok()
        .flatten()
}

pub fn resolve_exact_from_inventory(
    records: &[WorktreeRecord],
    ids: &WorktreeIds,
    input: &str,
) -> Result<WorktreeRecord> {
    let exact = records
        .iter()
        .filter(|record| matches_exact(&record.target, input))
        .collect::<Vec<_>>();
    if exact.is_empty() {
        if let Some(by_id) = by_id(records, ids, input) {
            let record = by_id?;
            ensure_local(&record.target)?;
            return Ok(record.clone());
        }
        let near = records
            .iter()
            .filter(|record| !record.is_main && record.target.slug().starts_with(input))
            .collect::<Vec<_>>();
        return Err(match near.as_slice() {
            [] => unknown(input),
            [_] => anyhow!(
                "no worktree named {input}; did you mean {}?",
                labels(ids, &near)
            ),
            many => anyhow!(
                "no worktree named {input}; did you mean one of {}?",
                labels(ids, many)
            ),
        });
    }
    let record = choose(ids, input, exact)?;
    ensure_local(&record.target)?;
    Ok(record.clone())
}

pub fn resolve_from_inventory(
    records: &[WorktreeRecord],
    ids: &WorktreeIds,
    input: &str,
    exclude_main: bool,
) -> Result<WorktreeRecord> {
    let exact = records
        .iter()
        .filter(|record| (!exclude_main || !record.is_main) && matches_exact(&record.target, input))
        .collect::<Vec<_>>();
    if exact.is_empty()
        && let Some(by_id) = by_id(records, ids, input)
    {
        let record = by_id?;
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
    let record = choose(ids, input, matches)?;
    ensure_local(&record.target)?;
    Ok(record.clone())
}

/// Refuses another host's ID (`B4@cachy`), naming the command that acts
/// on it there. A caller that reads an unresolved name some other way (a
/// removed slug, an agent target) asks first, so the hint is not lost.
pub fn refuse_hosted_id(input: &str) -> Result<()> {
    match wt_core::HostedWorktreeId::parse(input) {
        Some(hosted) => {
            let host = hosted.host();
            Err(anyhow!(
                "{hosted} is a worktree on {host}; run the command there: `wt remote --host {host} <command> {}`",
                hosted.on_host()
            ))
        }
        None => Ok(()),
    }
}

/// The worktree `input` names when it is written as an ID. An ID that no
/// live worktree holds is refused and never falls back to a slug prefix:
/// `ab` must not select `ab-billing`.
fn by_id<'a>(
    records: &'a [WorktreeRecord],
    ids: &WorktreeIds,
    input: &str,
) -> Option<Result<&'a WorktreeRecord>> {
    if let Err(error) = refuse_hosted_id(input) {
        return Some(Err(error));
    }
    let id = wt_core::parse_worktree_id(input)?;
    Some(
        records
            .iter()
            .find(|record| {
                !record.is_main
                    && matches!(record.target.location(), WorktreeLocation::Local)
                    && ids.get(record.target.slug()) == Some(&id)
            })
            .ok_or_else(|| {
                // `st` reads as an ID even with `st-*` slugs about, which
                // looks like a lookup that failed for no reason: name them.
                let prefixed = records
                    .iter()
                    .filter(|record| !record.is_main && record.target.slug().starts_with(input))
                    .collect::<Vec<_>>();
                if prefixed.is_empty() {
                    anyhow!("no live worktree is {id}; `wt ls` lists the IDs")
                } else {
                    anyhow!(
                        "no live worktree is {id}, and two characters are read as an ID; \
                         to name a slug, type more of it: {}",
                        labels(ids, &prefixed)
                    )
                }
            }),
    )
}

fn matches_exact(target: &WorktreeTarget, input: &str) -> bool {
    target.slug() == input || target.branch == input
}

fn choose<'a>(
    ids: &WorktreeIds,
    input: &str,
    matches: Vec<&'a WorktreeRecord>,
) -> Result<&'a WorktreeRecord> {
    match matches.as_slice() {
        [] => Err(unknown(input)),
        [record] => Ok(record),
        many => Err(anyhow!(
            "ambiguous worktree `{input}`: {}; type more of the slug, or its ID",
            labels(ids, many)
        )),
    }
}

fn unknown(input: &str) -> anyhow::Error {
    anyhow!("no such worktree: {input}; `wt ls` lists them")
}

/// The worktrees as a person reads them: `B4 <slug>`, comma-separated.
fn labels(ids: &WorktreeIds, records: &[&WorktreeRecord]) -> String {
    records
        .iter()
        .map(|record| {
            let slug = record.target.slug();
            wt_core::worktree_display_name(ids.get(slug).copied(), slug)
        })
        .collect::<Vec<_>>()
        .join(", ")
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

    #[tokio::test]
    async fn a_command_only_reads_ids_and_the_engine_backfill_issues_them() {
        let fixture = wt_app_core::test_support::CommandFixture::new()
            .await
            .unwrap();
        let ctx = &fixture.ctx;
        // Made outside wt, so it holds no ID.
        let three = ctx.config.paths.worktree_root.join("three");
        let added = std::process::Command::new("git")
            .current_dir(&ctx.config.paths.main_clone)
            .args(["worktree", "add", "-b", "feature/three"])
            .arg(&three)
            .arg("main")
            .output()
            .unwrap();
        assert!(added.status.success(), "{added:?}");
        let state = || ctx.database.call(|store| Ok(store.read_wt_state()?));
        let before = state().await.unwrap();
        let inventory = Inventory::read(ctx).await.unwrap();
        assert!(inventory.id("one").is_some());
        assert_eq!(inventory.id("three"), None);
        assert_eq!(inventory.label("three"), "three");
        assert_eq!(
            inventory.resolve(Some("three")).unwrap().target.slug(),
            "three"
        );
        assert_eq!(state().await.unwrap(), before, "a read writes nothing");
        let records = ctx.repository.inventory(&ctx.cancellation).await.unwrap();
        let issued = backfill_worktree_ids(ctx, listed_slugs(&records))
            .await
            .unwrap()["three"];
        assert_eq!(
            Inventory::read(ctx).await.unwrap().id("three"),
            Some(issued)
        );
        fixture.close().await.unwrap();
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
            "no such worktree: zzz; `wt ls` lists them"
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

    /// Another host's ID never names a worktree here: written bare it is
    /// this host's ID, and a remote record holding that slug is not the
    /// worktree it names; written host-qualified it points to that host.
    #[test]
    fn a_remote_worktree_is_never_named_by_an_id_here() {
        let mut remote = record("search", "michael/search");
        remote.target = wt_core::remote_worktree_target(
            "search",
            "michael/search",
            "/remote/search",
            wt_core::RemoteEndpoint {
                host: "cachy".into(),
                label: "cachy".into(),
                wt_path: "wt".into(),
            },
        );
        let records = [remote, record("fix", "michael/fix")];
        let ids: WorktreeIds = [("search".to_owned(), WorktreeId::parse("B4").unwrap())].into();
        for input in ["B4", "b4"] {
            let refused = "no live worktree is B4; `wt ls` lists the IDs";
            assert_eq!(
                resolve_from_inventory(&records, &ids, input, true)
                    .unwrap_err()
                    .to_string(),
                refused
            );
            assert_eq!(
                resolve_exact_from_inventory(&records, &ids, input)
                    .unwrap_err()
                    .to_string(),
                refused
            );
        }
        let routed = "B4@cachy is a worktree on cachy; run the command there: `wt remote --host cachy <command> B4`";
        for input in ["B4@cachy", "b4@cachy"] {
            assert_eq!(
                resolve_from_inventory(&records, &ids, input, true)
                    .unwrap_err()
                    .to_string(),
                routed
            );
            assert_eq!(
                resolve_exact_from_inventory(&records, &ids, input)
                    .unwrap_err()
                    .to_string(),
                routed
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
        let ids: WorktreeIds = [
            ("eng-1953-billing", id("H7")),
            ("b4-launch", id("NC")),
            ("search", id("B4")),
        ]
        .into_iter()
        .map(|(slug, id)| (slug.to_owned(), id))
        .collect();
        for input in ["b4", "B4"] {
            assert_eq!(
                resolve_from_inventory(&records, &ids, input, true)
                    .unwrap()
                    .target
                    .slug(),
                "search",
                "{input}"
            );
            // Exact, so a destructive command takes it too.
            assert_eq!(
                resolve_exact_from_inventory(&records, &ids, input)
                    .unwrap()
                    .target
                    .slug(),
                "search",
                "{input}"
            );
        }
        // An ID no live worktree holds is refused, never read as a prefix
        // of a slug that starts with it.
        for input in ["b5", "B5"] {
            let refused = "no live worktree is B5; `wt ls` lists the IDs";
            assert_eq!(
                resolve_from_inventory(&records, &ids, input, true)
                    .unwrap_err()
                    .to_string(),
                refused
            );
            assert_eq!(
                resolve_exact_from_inventory(&records, &ids, input)
                    .unwrap_err()
                    .to_string(),
                refused
            );
        }
        // The old prefixed form is no ID: refused like any unknown name.
        for input in ["wt-b4", "WT-B4"] {
            assert_eq!(
                resolve_from_inventory(&records, &ids, input, true)
                    .unwrap_err()
                    .to_string(),
                format!("no such worktree: {input}; `wt ls` lists them")
            );
            assert_eq!(
                resolve_exact_from_inventory(&records, &ids, input)
                    .unwrap_err()
                    .to_string(),
                format!("no such worktree: {input}; `wt ls` lists them")
            );
        }
        // A slug or branch spelled exactly still names its own worktree.
        for slug in ["b4-launch", "204-old"] {
            assert_eq!(
                resolve_exact_from_inventory(&records, &ids, slug)
                    .unwrap()
                    .target
                    .slug(),
                slug
            );
        }
        // Destructive commands still refuse a slug prefix.
        assert!(resolve_exact_from_inventory(&records, &ids, "b4-").is_err());
    }

    /// A refusal names the worktrees it could have meant as `B4 <slug>`
    /// and says what to type instead.
    #[test]
    fn a_refused_name_says_which_worktrees_and_what_to_type() {
        let id = |text| WorktreeId::parse(text).unwrap();
        let records = [
            record("st-review", "michael/st-review"),
            record("st-todo", "michael/st-todo"),
        ];
        let ids: WorktreeIds = [("st-review", id("9S")), ("st-todo", id("JB"))]
            .into_iter()
            .map(|(slug, id)| (slug.to_owned(), id))
            .collect();
        assert_eq!(
            resolve_from_inventory(&records, &ids, "st-", true)
                .unwrap_err()
                .to_string(),
            "ambiguous worktree `st-`: 9S st-review, JB st-todo; type more of the slug, or its ID"
        );
        assert_eq!(
            resolve_from_inventory(&records, &ids, "st", true)
                .unwrap_err()
                .to_string(),
            "no live worktree is ST, and two characters are read as an ID; \
             to name a slug, type more of it: 9S st-review, JB st-todo"
        );
        assert_eq!(
            resolve_exact_from_inventory(&records, &ids, "st-t")
                .unwrap_err()
                .to_string(),
            "no worktree named st-t; did you mean JB st-todo?"
        );
    }
}
