//! What a worktree owes: the list every command prints, `wt owed` to read
//! it and `wt done` to close what is due. The list itself is derived by
//! wt_core::owed; nothing here decides what a row owes.

use std::collections::BTreeSet;

use anyhow::{Context, Result};
use clap::Args;
use serde_json::{Value, json};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use wt_app_core::context::AppContext;
use wt_core::{
    Landing, OwedItem, OwedKind, OwedPhase, OwedState, VerifyStage, WorkState, WorkStatusRecord,
    watch::{Condition, LocalClock},
};
use wt_ops::commands::resolve::{Inventory, WorktreeIds};
use wt_store::{CheckTargets, ChecksClosed, MoveRefusal, RemovedChecksClosed, RemovedWorktree};
use wt_vcs::WorktreeRecord;

use super::{
    landing::{self, RowLanding, Want},
    watch::{agent, author, clock},
};

/// One row's owed list, as every surface of the CLI shows it.
pub(crate) struct RowOwed {
    pub items: Vec<OwedItem>,
    /// None while the row's own work has not landed or ended with nothing
    /// to land.
    pub phase: Option<OwedPhase>,
    /// The landing the list was derived under.
    pub landing: RowLanding,
    /// Each worktree's ID, a removed one's while held: the list names
    /// another worktree a condition waits on `B4 <slug>`.
    pub names: WorktreeIds,
    /// Why the verification provider could not be read for this list, when
    /// the command tried: its checks are then the last known.
    pub provider_error: Option<String>,
}

/// What the live worktree `slug` owes under `landing`, from one state
/// snapshot.
///
/// A row whose landing is unknown is listed as not landed and has no phase:
/// its reader is told the landing is unknown instead of a phase that may
/// be wrong.
pub(crate) fn derive(state: &Value, slug: &str, read: RowLanding, now_ms: i64) -> RowOwed {
    let landing = read.shown();
    let stored = &state["slugs"][slug];
    let record = wt_core::parse_work_status(&stored["work"]);
    let created_at = stored["createdAt"].as_str();
    let watches = wt_core::owed::row_watches(&wt_store::stored_watches(state), slug, created_at);
    let due = wt_core::owed::row_due(&wt_store::stored_owed(state), slug, created_at);
    let provided =
        wt_core::provided::row_provided(&wt_store::stored_provided(state), slug, created_at);
    let items = wt_core::owed_items(record.as_ref(), &landing, &watches, &due, &provided, now_ms);
    RowOwed {
        phase: wt_core::owed_phase(&items, landing.base || read.ended())
            .filter(|_| read.ended() || !read.is_unknown()),
        landing: read,
        items,
        names: wt_store::last_worktree_ids(state),
        provider_error: None,
    }
}

/// What a removed row still owes: the checks and due steps kept on its
/// removal record. Its deploys can no longer be read, so a check stands by
/// the landing its record holds: where it was when removed, or production
/// once that was proven since.
pub(crate) fn derive_removed(
    entry: &RemovedWorktree,
    separate_production: bool,
    now_ms: i64,
) -> RowOwed {
    let (items, landing) = wt_store::removed_owed_items(entry, separate_production, now_ms);
    RowOwed {
        phase: wt_core::owed_phase(&items, landing.base),
        landing: RowLanding::known(landing),
        items,
        names: WorktreeIds::new(),
        provider_error: None,
    }
}

fn iso(ms: i64) -> Option<String> {
    OffsetDateTime::from_unix_timestamp_nanos(i128::from(ms) * 1_000_000)
        .ok()?
        .format(&Rfc3339)
        .ok()
}

fn now_iso() -> String {
    OffsetDateTime::now_utc()
        .format(&Rfc3339)
        .unwrap_or_else(|_| "1970-01-01T00:00:00Z".into())
}

/// The "owes" array of the JSON surfaces.
pub(crate) fn owes_json(items: &[OwedItem], clock: LocalClock) -> Value {
    items
        .iter()
        .map(|item| {
            let mut entry = json!({
                "id": item.id,
                "kind": item.kind.as_str(),
                "state": item.state.as_str(),
                "stage": item.stage.map(VerifyStage::as_str),
                "when": item.when_words(clock),
                "what": item.what,
                "before_release": item.before_release,
                "overdue": item.overdue,
                "due_at": item.due_at_ms.and_then(iso),
            });
            if let Some(problem) = &item.problem {
                entry["problem"] = json!(problem);
            }
            // A verification provider's check: who keeps its result, and
            // the commands that record one. Absent on wt's own items.
            if let Some(provided) = &item.provided {
                let commands: serde_json::Map<String, Value> = provided
                    .commands()
                    .into_iter()
                    .map(|(label, command)| (label.to_owned(), json!(command)))
                    .collect();
                entry["source"] = json!(provided.source);
                entry["pr"] = json!(provided.pr);
                entry["check_id"] = json!(provided.check_id);
                entry["by"] = json!(provided.by.as_str());
                entry["broken"] = json!(provided.broken());
                entry["fix_pr"] = json!(provided.fix_pr());
                entry["stale"] = json!(provided.stale_since_ms.is_some());
                entry["commands"] = Value::Object(commands);
            }
            entry
        })
        .collect()
}

/// One worktree as `wt owed --json` prints it, alone or in the `--all`
/// array: the same object either way.
fn row_json(
    slug: &str,
    id: Option<wt_core::WorktreeId>,
    kind: &str,
    owed: &RowOwed,
    clock: LocalClock,
) -> Value {
    let mut row = json!({
        "slug": slug,
        "id": id,
        "kind": kind,
        "landing": owed.landing.word(),
        "owed_phase": phase_json(owed.phase),
        "owes": owes_json(&owed.items, clock),
    });
    // The verification provider could not be read for this answer: its
    // checks are as last known.
    if let Some(error) = &owed.provider_error {
        row["provider_error"] = json!(error);
    }
    row
}

/// Why a check cannot be closed on a worktree known not to have merged: a
/// check is owed after merging, and closing the last one would replace the
/// whole status (state, risk, gate) with `verified`. `None` when the work
/// has landed or its landing is unknown; unknown stays permissive, since
/// the person may know of a merge wt could not read.
pub(crate) fn not_merged_refusal(
    slug: &str,
    landing: RowLanding,
    stages: &[VerifyStage],
) -> Option<String> {
    let first = stages.first()?;
    if landing.is_unknown() || landing.shown().base {
        return None;
    }
    let names = stages
        .iter()
        .map(|stage| stage.as_str())
        .collect::<Vec<_>>()
        .join(" and ");
    Some(format!(
        "{slug} has not merged, so the check in {names} cannot be closed yet: a check is run once the change is deployed there. To stop owing it instead: wt status --no-verify-in-{}",
        first.as_str()
    ))
}

/// The "owed_phase" value of the JSON surfaces: due, waiting, done or null.
pub(crate) fn phase_json(phase: Option<OwedPhase>) -> Value {
    json!(phase.map(OwedPhase::as_str))
}

fn state_word(item: &OwedItem) -> &'static str {
    match (item.kind, item.state) {
        (_, OwedState::Due) if item.overdue => "overdue",
        (_, OwedState::Due) => "due",
        (OwedKind::Gate, _) => "gate",
        (_, OwedState::Waiting) => "waiting",
    }
}

/// How the list names the worktree the command runs in.
const OWN: &str = "This worktree";

/// One line of the list as its own worktree reads it.
#[cfg(test)]
fn item_line(item: &OwedItem, slug: &str, clock: LocalClock) -> String {
    item_line_from(item, slug, clock, false, false, 0, &WorktreeIds::new())
}

/// One item of the list: state, headline and when, then each command that
/// closes it on a line of its own under the headline, `indent` being the
/// column the item starts at. The closing command must run as printed from
/// where the reader is: `away` from the worktree (another directory, or a
/// removed row) it names the slug.
fn item_line_from(
    item: &OwedItem,
    slug: &str,
    clock: LocalClock,
    away: bool,
    removed: bool,
    indent: usize,
    names: &WorktreeIds,
) -> String {
    // Under the headline, past the state column.
    let under = format!("\n{:indent$}         ", "");
    let mut line = format!(
        "{:<8} {} ({})",
        state_word(item),
        wt_core::sanitize_terminal_text(&item.headline()),
        item.for_reader(&|slug: &str| names.get(slug).copied())
            .when_words(clock)
    );
    // An unlisted pull request has no check to name yet: its text says it.
    if let Some(provided) = item
        .provided
        .as_ref()
        .filter(|provided| provided.check_id.is_some())
    {
        line.push_str(&format!(
            " · {}",
            wt_core::sanitize_terminal_text(&provided.label())
        ));
    }
    if item.before_release {
        line.push_str(" · before release");
    }
    if item.unconfirmed {
        line.push_str(" · wake sent, delivery not confirmed");
    }
    if let Some(problem) = &item.problem {
        line.push_str(&format!(
            "{under}problem: {}",
            wt_core::sanitize_terminal_text(problem)
        ));
    }
    if let Some(by) = item.by.as_deref().filter(|by| *by != slug) {
        line.push_str(&format!(" · by {by}"));
    }
    if removed {
        line.push_str(" · removed row");
    }
    // The provider keeps the result: its own commands, as it gave them.
    if let Some(provided) = &item.provided {
        if let Some(note) = &provided.note {
            line.push_str(&format!(
                "{under}what went wrong: {}",
                wt_core::sanitize_terminal_text(note)
            ));
        }
        for (label, command) in provided.commands() {
            line.push_str(&format!(
                "{under}{label}: {}",
                wt_core::sanitize_terminal_text(command)
            ));
        }
    }
    if item.state == OwedState::Due
        && let Some(target) = item.done_target()
    {
        // Runs as printed, with only the evidence to fill in.
        line.push_str(&format!("{under}wt done {target}"));
        if away {
            line.push_str(&format!(" --slug {slug}"));
        }
        line.push_str(" -m \"<evidence>\"");
        // Putting a check off is a form of the same command; a separate
        // wake would leave the check due beside it.
        if item.kind == OwedKind::Check {
            line.push_str(&format!("{under}not yet: wt done {target}"));
            if away {
                line.push_str(&format!(" --slug {slug}"));
            }
            line.push_str(" --again <time>");
        }
    }
    line
}

/// The list as every list-changing command prints it. `who` is "This
/// worktree" or the slug of another one.
pub(crate) fn owed_text(who: &str, slug: &str, owed: &RowOwed, clock: LocalClock) -> String {
    let mut text = if owed.items.is_empty() {
        format!("{who} owes nothing.")
    } else {
        format!("{who} owes:")
    };
    for item in &owed.items {
        let line = item_line_from(item, slug, clock, who != OWN, false, 2, &owed.names);
        text.push_str(&format!("\n  {line}"));
    }
    if owed.landing.is_unknown() {
        text.push_str(&format!("\n  {LANDING_UNKNOWN}"));
    }
    if let Some(error) = &owed.provider_error {
        text.push_str(&format!(
            "\n  the verification provider could not be read just now, so its checks are as last known: {error}"
        ));
    }
    text
}

/// What a list says when the row's landing could not be read: what is
/// listed as waiting for a stage may already be due there.
pub(crate) const LANDING_UNKNOWN: &str = "landing unknown: GitHub could not be read, so whether this work has merged is not known and what waits for a stage may already be due";

/// How the list names the worktree it is about: "This worktree" when the
/// command runs inside it, else `B4 <slug>`.
pub(crate) fn who(inventory: &Inventory, record: &WorktreeRecord) -> String {
    let own = inventory
        .current()
        .is_some_and(|own| !own.is_main && own.target.slug() == record.target.slug());
    if own {
        OWN.to_owned()
    } else {
        inventory.label(record.target.slug())
    }
}

/// How the list names a removed worktree: by the ID it held last.
async fn removed_who(ctx: &AppContext, slug: &str) -> String {
    format!(
        "{} (removed)",
        wt_ops::commands::resolve::last_worktree_label(ctx, slug).await
    )
}

/// What the live worktree owes right now, read fresh.
pub(crate) async fn read(ctx: &AppContext, record: &WorktreeRecord) -> Result<RowOwed> {
    read_for(ctx, record, Want::Lists).await
}

/// [`read`] for a surface that also reports the row's phase, which needs
/// the landing of a row that owes nothing too.
async fn read_for(ctx: &AppContext, record: &WorktreeRecord, want: Want) -> Result<RowOwed> {
    Ok(read_with_state(ctx, record, want).await?.1)
}

/// [`read_for`], with the state it was read from: a command that goes on to
/// decide from that state does not parse it a second time.
async fn read_with_state(
    ctx: &AppContext,
    record: &WorktreeRecord,
    want: Want,
) -> Result<(Value, RowOwed)> {
    let state = ctx
        .database
        .call(|store| Ok(store.read_wt_state()?))
        .await?;
    let owed = read_from(ctx, record, &state, want).await;
    Ok((state, owed))
}

/// Read the verification provider for this worktree before listing what it
/// owes, so a result recorded there a moment ago shows now and not at the
/// engine's next read. Only `wt owed` and `wt done` ask: every other
/// command that prints the list takes the engine's last read, and none of
/// them waits on a provider that is slow. Returns why it could not be read.
async fn read_provider(ctx: &AppContext, record: &WorktreeRecord) -> Option<String> {
    wt_ops::provider::refresh(ctx, record.target.slug())
        .await
        .err()
}

async fn read_from(
    ctx: &AppContext,
    record: &WorktreeRecord,
    state: &Value,
    want: Want,
) -> RowOwed {
    let landing = landing::read_one(ctx, record, state, want).await;
    derive(state, record.target.slug(), landing, super::watch::now_ms())
}

/// [`print_list`] from a state the command read after its last write to
/// what the list is derived from.
pub(crate) async fn print_list_from(
    ctx: &AppContext,
    inventory: &Inventory,
    slug: &str,
    state: &Value,
) {
    let Some(record) = inventory.worktree(slug) else {
        return;
    };
    let owed = read_from(ctx, record, state, Want::Lists).await;
    println!(
        "{}",
        owed_text(&who(inventory, record), slug, &owed, clock())
    );
}

/// Print what `slug` owes: how every command that changed the list ends.
/// A worktree that is gone, or a list that cannot be read, prints nothing:
/// the command's own result stands.
pub(crate) async fn print_list(ctx: &AppContext, inventory: &Inventory, slug: &str) {
    let Some(record) = inventory.worktree(slug) else {
        return;
    };
    print_record_list(ctx, inventory, record).await;
}

pub(crate) async fn print_record_list(
    ctx: &AppContext,
    inventory: &Inventory,
    record: &WorktreeRecord,
) {
    let Ok(owed) = read(ctx, record).await else {
        return;
    };
    let slug = record.target.slug();
    let who = who(inventory, record);
    println!("{}", owed_text(&who, slug, &owed, clock()));
}

#[derive(Debug, Clone, Args)]
pub struct OwedArgs {
    /// Every worktree's list, grouped by what each item waits for: due,
    /// staging, production, a time, other work.
    #[arg(long)]
    pub all: bool,
    /// Print JSON: the worktree (slug, id, kind, landing, owed_phase, owes),
    /// whose owes is an array of items (id, kind, state, stage, when, what,
    /// before_release, overdue, due_at), or with --all an array of
    /// worktrees (slug, id, kind, landing, owed_phase, owes).
    #[arg(long)]
    pub json: bool,
    /// The worktree whose list to show, by slug, branch or ID (default: the
    /// current one). A removed worktree's slug or last ID shows what its
    /// record still owes.
    #[arg(long, value_name = "SLUG", conflicts_with = "all")]
    pub slug: Option<String>,
}

async fn removed_entries(ctx: &AppContext, live: BTreeSet<String>) -> Result<Vec<RemovedWorktree>> {
    ctx.database
        .call(move |store| {
            let mut removed = store.read_removed_worktrees()?;
            removed.retain(|entry| !live.contains(&entry.slug));
            Ok(removed)
        })
        .await
}

/// The slug a removed worktree's `--slug` names: its slug, or the ID
/// it held last.
async fn removed_slug(ctx: &AppContext, input: &str) -> String {
    wt_ops::commands::resolve::slug_of_last_id(ctx, input)
        .await
        .unwrap_or_else(|| input.to_owned())
}

async fn removed_entry(ctx: &AppContext, slug: &str) -> Result<Option<RemovedWorktree>> {
    let wanted = slug.to_owned();
    Ok(removed_entries(ctx, BTreeSet::new())
        .await?
        .into_iter()
        .find(|entry| entry.slug == wanted))
}

pub async fn run_owed(ctx: &AppContext, args: &OwedArgs) -> Result<i32> {
    let clock = clock();
    let inventory = Inventory::read(ctx).await;
    // Outside a worktree there is no "this worktree": show them all.
    let record = if args.all {
        None
    } else {
        let resolved = match &inventory {
            Ok(inventory) => inventory.resolve(args.slug.as_deref()),
            Err(error) => Err(anyhow::anyhow!("{error:#}")),
        };
        match resolved {
            Ok(record) if !record.is_main => Some(record),
            Ok(_) | Err(_) if args.slug.is_none() => None,
            Ok(_) => {
                eprintln!(
                    "the main clone is not a worktree and owes nothing: pass a worktree's slug"
                );
                return Ok(1);
            }
            Err(error) => {
                let slug = &removed_slug(ctx, args.slug.as_deref().unwrap_or_default()).await;
                let Some(entry) = removed_entry(ctx, slug).await? else {
                    eprintln!("{error}");
                    return Ok(1);
                };
                let owed = derive_removed(
                    &entry,
                    ctx.config.branch.separate_production(),
                    clock.now_ms,
                );
                if args.json {
                    let id = wt_ops::commands::resolve::last_worktree_id(ctx, slug).await;
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&row_json(slug, id, "removed", &owed, clock))?
                    );
                } else {
                    println!(
                        "{}",
                        owed_text(&removed_who(ctx, slug).await, slug, &owed, clock)
                    );
                }
                return Ok(0);
            }
        }
    };
    if let Some(record) = record {
        let slug = record.target.slug();
        let provider_error = read_provider(ctx, &record).await;
        if args.json {
            let mut owed = read_for(ctx, &record, Want::Phases).await?;
            owed.provider_error = provider_error;
            let id = inventory
                .as_ref()
                .ok()
                .and_then(|inventory| inventory.id(slug));
            println!(
                "{}",
                serde_json::to_string_pretty(&row_json(slug, id, "live", &owed, clock))?
            );
            return Ok(0);
        }
        let mut owed = read(ctx, &record).await?;
        owed.provider_error = provider_error;
        let who = who(&inventory?, &record);
        println!("{}", owed_text(&who, slug, &owed, clock));
        return Ok(0);
    }
    let rows = inventory?.worktrees().cloned().collect::<Vec<_>>();
    let provider_error = wt_ops::provider::refresh_all(ctx).await.err();
    let state = ctx
        .database
        .call(|store| Ok(store.read_wt_state()?))
        .await?;
    // The JSON reports every row's phase; the text only what is listed.
    let want = if args.json { Want::Phases } else { Want::Lists };
    let landings = landing::read(ctx, &rows, &state, want).await;
    let mut fleet = rows
        .iter()
        .map(|row| {
            let slug = row.target.slug();
            let landing = landings
                .get(slug)
                .copied()
                .unwrap_or(RowLanding::known(Landing::NONE));
            (
                slug.to_owned(),
                "live",
                derive(&state, slug, landing, clock.now_ms),
            )
        })
        .collect::<Vec<_>>();
    let live = fleet.iter().map(|(slug, ..)| slug.clone()).collect();
    for entry in removed_entries(ctx, live).await? {
        let owed = derive_removed(
            &entry,
            ctx.config.branch.separate_production(),
            clock.now_ms,
        );
        if !owed.items.is_empty() {
            fleet.push((entry.slug.clone(), "removed", owed));
        }
    }
    if args.json {
        let mut listing = fleet
            .iter()
            .map(|(slug, kind, owed)| {
                let id = wt_store::last_worktree_id(&state, slug);
                row_json(slug, id, kind, owed, clock)
            })
            .collect::<Vec<_>>();
        // Checks with no worktree are one more entry, of a kind of its own,
        // so a reader of the worktree entries sees nothing new.
        let (_, unowned) = unowned_items(&state, clock.now_ms);
        if !unowned.is_empty() {
            listing.push(json!({
                "slug": Value::Null,
                "id": Value::Null,
                "kind": "no-worktree",
                "owes": owes_json(&unowned, clock),
            }));
        }
        println!("{}", serde_json::to_string_pretty(&listing)?);
        return Ok(0);
    }
    let mut text = fleet_text(&fleet, &state, clock);
    let unowned = unowned_text(&state, clock);
    if !unowned.is_empty() {
        if !text.is_empty() {
            text.push_str("\n\n");
        }
        text.push_str(&unowned);
    }
    if text.is_empty() {
        println!("no worktree owes anything");
    } else {
        println!("{text}");
    }
    let unknown = fleet
        .iter()
        .filter(|(.., owed)| owed.landing.is_unknown())
        .map(|(slug, ..)| slug.as_str())
        .collect::<Vec<_>>();
    if !unknown.is_empty() {
        println!("\n{LANDING_UNKNOWN}: {}", unknown.join(", "));
    }
    if let Some(error) = provider_error {
        println!(
            "\nthe verification provider could not be read just now, so its checks are as last known: {error}"
        );
    }
    Ok(0)
}

/// The pull requests the provider lists as the user's with something open
/// and no worktree to do it in, each with its checks.
fn unowned_items(state: &Value, now_ms: i64) -> (String, Vec<OwedItem>) {
    let mirror = wt_store::stored_provided(state);
    let prs: Vec<_> = wt_core::provided::unowned(&mirror)
        .into_iter()
        .cloned()
        .collect();
    let provided = wt_core::provided::RowProvided {
        source: mirror.source.clone(),
        prs,
        stale_since_ms: mirror.stale_since_ms(),
    };
    let items = wt_core::owed_items(None, &Landing::NONE, &[], &[], &provided, now_ms);
    (mirror.source, items)
}

fn unowned_text(state: &Value, clock: LocalClock) -> String {
    let (source, items) = unowned_items(state, clock.now_ms);
    if items.is_empty() {
        return String::new();
    }
    let lines = items
        .iter()
        .map(|item| {
            let mut line = format!(
                "  {}",
                item_line_from(item, "", clock, true, false, 2, &WorktreeIds::new())
            );
            // No row on the board opens this one's page.
            if let Some(url) = item.provided.as_ref().and_then(|p| p.url.as_deref()) {
                line.push_str(&format!("\n           page: {url}"));
            }
            line
        })
        .collect::<Vec<_>>();
    format!(
        "No worktree · listed by {source} for pull requests of yours\n{}",
        lines.join("\n")
    )
}

fn fleet_text(fleet: &[(String, &str, RowOwed)], state: &Value, clock: LocalClock) -> String {
    let labels = fleet
        .iter()
        .map(|(slug, ..)| {
            let id = wt_store::last_worktree_id(state, slug);
            (slug.as_str(), wt_core::worktree_display_name(id, slug))
        })
        .collect::<std::collections::BTreeMap<_, _>>();
    let labels = &labels;
    let width = fleet
        .iter()
        .filter(|(.., owed)| !owed.items.is_empty())
        .map(|(slug, ..)| labels[slug.as_str()].chars().count())
        .max()
        .unwrap_or(0);
    let mut sections = Vec::new();
    // The board's blocks, by the same reading of each item.
    for block in wt_core::OwedBlock::ALL {
        let title = block.title();
        let lines = fleet
            .iter()
            .flat_map(|(slug, kind, owed)| {
                owed.items
                    .iter()
                    .filter(move |item| wt_core::OwedBlock::of_item(item) == block)
                    .map(move |item| {
                        let line = item_line_from(
                            item,
                            slug,
                            clock,
                            true,
                            *kind == "removed",
                            width + 4,
                            &owed.names,
                        );
                        let label = &labels[slug.as_str()];
                        format!("  {label:<width$}  {line}")
                    })
            })
            .collect::<Vec<_>>();
        if !lines.is_empty() {
            sections.push(format!("{title}\n{}", lines.join("\n")));
        }
    }
    sections.join("\n\n")
}

#[derive(Debug, Clone, Args)]
pub struct DoneArgs {
    /// What to close: a due step's id, or staging / production for the
    /// check owed there (wt owed lists both). Default: the one item that is
    /// due.
    #[arg(value_name = "ID_OR_STAGE")]
    pub targets: Vec<String>,
    /// What you did and what you saw. It is the evidence kept in the
    /// worktree's history, and required to close anything.
    #[arg(
        short = 'm',
        long = "message",
        value_name = "EVIDENCE",
        allow_hyphen_values = true
    )]
    pub message: Option<String>,
    /// Put it off instead of closing it; give this last. A due step becomes
    /// a wake again with the same note and these conditions (as wt wake
    /// reads them). A wake still waiting and a check take one time (3h,
    /// 17:00, "tomorrow 09:00"): the wake keeps its other conditions and a
    /// check stays owed, and neither comes before then.
    #[arg(long, value_name = "CONDITION", num_args = 1..)]
    pub again: Vec<String>,
    /// The worktree that owes it, by slug, branch or ID (default: the current
    /// one). A removed worktree's slug or last ID closes what its record
    /// still owes.
    #[arg(long, value_name = "SLUG")]
    pub slug: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Target {
    Check(VerifyStage),
    Step(String),
}

impl Target {
    fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "staging" => Self::Check(VerifyStage::Staging),
            "production" => Self::Check(VerifyStage::Production),
            _ => Self::Step(raw.trim().to_owned()),
        }
    }

    fn of(item: &OwedItem) -> Option<Self> {
        item.done_target().map(|target| Self::parse(&target))
    }
}

/// The verified status that closing a row's last check asserts: the same
/// record `wt status verified -m` writes.
pub(crate) fn verified_record(
    head: Option<&str>,
    note: Option<String>,
) -> Result<wt_store::WorkStatusRecord> {
    let mut verified = WorkStatusRecord::new(WorkState::Verified, now_iso());
    verified.sha = head.map(str::to_owned);
    verified.by = agent();
    verified.note = note;
    serde_json::from_value(serde_json::to_value(&verified)?).context("encode status record")
}

/// What closing checks did, as wt status verified and wt done both say it.
pub(crate) fn print_checks_closed(
    slug: &str,
    closed: &[(VerifyStage, wt_core::Check)],
    remaining: &[(VerifyStage, wt_core::Check)],
    kept_state: Option<&str>,
    removed: bool,
) {
    for line in
        wt_ops::status_checks::checks_closed_lines(slug, closed, remaining, kept_state, removed)
    {
        println!("{line}");
    }
}

pub async fn run_done(ctx: &AppContext, args: &DoneArgs) -> Result<i32> {
    let again = !args.again.is_empty();
    let evidence = args
        .message
        .as_deref()
        .map(wt_core::sanitize_work_note)
        .filter(|text| !text.is_empty());
    if again && args.message.is_some() {
        eprintln!(
            "--again puts it off instead of closing it, so there is no evidence to record: drop -m"
        );
        return Ok(2);
    }
    if !again && evidence.is_none() {
        eprintln!(
            "-m needs what you did and what you saw: wt done <id|staging|production> -m \"<evidence>\" (to put it off instead: --again <condition>)"
        );
        return Ok(2);
    }
    let clock = clock();
    let inventory = Inventory::read(ctx).await?;
    let record = match inventory.resolve(args.slug.as_deref()) {
        Ok(record) if !record.is_main => Some(record),
        Ok(_) => {
            eprintln!("the main clone is not a worktree and owes nothing: pass --slug <slug>");
            return Ok(1);
        }
        Err(error) => {
            let Some(slug) = args.slug.as_deref() else {
                eprintln!("not inside a worktree: run this in one, or pass --slug <slug>");
                return Ok(1);
            };
            let slug = &removed_slug(ctx, slug).await;
            // A removed row keeps what it owed: it is closed on its record.
            if removed_entry(ctx, slug).await?.is_none() {
                eprintln!("{error}");
                return Ok(1);
            }
            None
        }
    };
    let slug = match &record {
        Some(record) => record.target.slug().to_owned(),
        None => removed_slug(ctx, args.slug.as_deref().unwrap_or_default()).await,
    };
    let mut seen = None;
    let owed = match &record {
        Some(record) => {
            let provider_error = read_provider(ctx, record).await;
            let (state, mut owed) = read_with_state(ctx, record, Want::Lists).await?;
            owed.provider_error = provider_error;
            seen = Some(state);
            owed
        }
        None => {
            let entry = removed_entry(ctx, &slug)
                .await?
                .context("the removal record disappeared")?;
            derive_removed(
                &entry,
                ctx.config.branch.separate_production(),
                clock.now_ms,
            )
        }
    };
    let who = match &record {
        Some(record) => who(&inventory, record),
        None => removed_who(ctx, &slug).await,
    };
    // A verification provider's check is recorded with the provider: wt
    // closes nothing for it and gives the command that does.
    let own_check = |stage: VerifyStage| {
        owed.items.iter().any(|item| {
            item.kind == OwedKind::Check && item.provided.is_none() && item.stage == Some(stage)
        })
    };
    let asked_stages: Vec<VerifyStage> = args
        .targets
        .iter()
        .filter_map(|raw| match Target::parse(raw) {
            Target::Check(stage) => Some(stage),
            Target::Step(_) => None,
        })
        .collect();
    let provided_only = |item: &&OwedItem| {
        item.provided.is_some()
            && if asked_stages.is_empty() {
                item.state == OwedState::Due
            } else {
                item.stage
                    .is_some_and(|stage| asked_stages.contains(&stage) && !own_check(stage))
            }
    };
    let mut redirected: Vec<&OwedItem> = owed.items.iter().filter(provided_only).collect();
    let recordable = |item: &&OwedItem| {
        item.provided
            .as_ref()
            .is_some_and(|provided| !provided.commands().is_empty())
    };
    if redirected.iter().any(recordable) {
        redirected.retain(recordable);
    }
    let nothing_own_due = !owed
        .items
        .iter()
        .any(|item| item.state == OwedState::Due && item.provided.is_none());
    if !redirected.is_empty() && (!asked_stages.is_empty() || nothing_own_due) {
        let source = redirected[0]
            .provided
            .as_ref()
            .map(|provided| provided.source.clone())
            .unwrap_or_default();
        eprintln!(
            "{source} keeps the result of {}, so wt done closes nothing here. Record it there:",
            if redirected.len() == 1 {
                "this check"
            } else {
                "these checks"
            }
        );
        for item in redirected {
            eprintln!(
                "  {}",
                item_line_from(item, &slug, clock, record.is_none(), false, 2, &owed.names)
            );
        }
        return Ok(1);
    }
    let targets = if args.targets.is_empty() {
        // A removed row's deploys cannot be read: every check it still
        // owes can be closed.
        let closable = owed
            .items
            .iter()
            .filter(|item| {
                item.state == OwedState::Due || (record.is_none() && item.kind == OwedKind::Check)
            })
            .filter_map(Target::of)
            .collect::<Vec<_>>();
        match closable.as_slice() {
            [only] => vec![only.clone()],
            [] => {
                eprintln!(
                    "nothing {slug} owes is due. Name what to close: a check by its stage (wt done staging -m ...), a step by its id once it is due."
                );
                println!("{}", owed_text(&who, &slug, &owed, clock));
                return Ok(1);
            }
            _ => {
                eprintln!("{slug} has several things due: name the ones to close.");
                println!("{}", owed_text(&who, &slug, &owed, clock));
                return Ok(1);
            }
        }
    } else {
        let mut targets = Vec::new();
        for target in args.targets.iter().map(|raw| Target::parse(raw)) {
            if !targets.contains(&target) {
                targets.push(target);
            }
        }
        targets
    };
    let failed = if again {
        put_off(
            ctx,
            &inventory,
            &slug,
            record.is_some(),
            &targets,
            &args.again,
            clock,
        )
        .await?
    } else {
        close(
            ctx,
            &slug,
            record.as_ref(),
            &targets,
            evidence.unwrap_or_default(),
            seen,
        )
        .await?
    };
    match &record {
        Some(record) => print_record_list(ctx, &inventory, record).await,
        None => {
            if let Some(entry) = removed_entry(ctx, &slug).await? {
                let owed = derive_removed(
                    &entry,
                    ctx.config.branch.separate_production(),
                    clock.now_ms,
                );
                println!("{}", owed_text(&who, &slug, &owed, clock));
            }
        }
    }
    Ok(i32::from(failed))
}

/// Why a step id closes nothing, when a watch with that id still waits.
async fn missing_step(ctx: &AppContext, slug: &str, id: &str) -> String {
    if waiting(ctx, slug, id).await {
        format!(
            "{id} is still waiting for its conditions, so there is nothing to close yet (to move it: wt done {id} --again <time>; to drop it: wt watch cancel {id})"
        )
    } else {
        format!("{slug} has no due step {id} (wt owed lists what it owes)")
    }
}

/// Close each target with the evidence. Returns whether any could not be.
async fn close(
    ctx: &AppContext,
    slug: &str,
    record: Option<&WorktreeRecord>,
    targets: &[Target],
    evidence: String,
    seen: Option<Value>,
) -> Result<bool> {
    let mut failed = false;
    let mut wrote = false;
    let by = agent();
    for target in targets {
        let Target::Step(id) = target else {
            continue;
        };
        let (owner, step, text, who) = (slug.to_owned(), id.clone(), evidence.clone(), by.clone());
        let closed = ctx
            .database
            .call(move |store| Ok(store.close_owed(&owner, &step, &text, who.as_deref())?))
            .await?;
        match closed {
            Some(closed) => {
                wrote = true;
                println!(
                    "✓ {slug} closed {id}{}: {}",
                    if closed.removed { " (removed row)" } else { "" },
                    wt_app_core::watch_view::headline(&closed.step.what)
                );
            }
            None => {
                eprintln!("{}", missing_step(ctx, slug, id).await);
                failed = true;
            }
        }
    }
    let stages = targets
        .iter()
        .filter_map(|target| match target {
            Target::Check(stage) => Some(*stage),
            Target::Step(_) => None,
        })
        .collect::<Vec<_>>();
    if stages.is_empty() {
        return Ok(failed);
    }
    let mut previous_note = None;
    if let Some(record) = record {
        // The state the command began from still stands unless a step was
        // closed since. The landing is judged from it here and not again:
        // the close below re-reads only which checks the status still owes,
        // under its own write, and closes none that is gone by then.
        let state = match seen.filter(|_| !wrote) {
            Some(state) => state,
            None => {
                ctx.database
                    .call(|store| Ok(store.read_wt_state()?))
                    .await?
            }
        };
        let landing = landing::read_one_live(ctx, record, &state, Want::Lists).await;
        let stored = wt_core::parse_work_status(&state["slugs"][slug]["work"]);
        previous_note = stored.as_ref().and_then(|work| work.note.clone());
        let owed = stored.map(|work| work.open_checks()).unwrap_or_default();
        let asked = stages
            .iter()
            .copied()
            .filter(|stage| owed.iter().any(|(owed, _)| owed == stage))
            .collect::<Vec<_>>();
        if let Some(refusal) = not_merged_refusal(slug, landing, &asked) {
            eprintln!("{refusal}");
            return Ok(true);
        }
    }
    let verified = verified_record(
        record.and_then(|record| record.head_sha.as_deref()),
        Some(evidence.clone()),
    )?;
    let targets = CheckTargets::Stages(stages.clone());
    let owner = slug.to_owned();
    let not_owed = || {
        eprintln!(
            "{slug} owes no check in {} (wt owed lists what it owes)",
            stages
                .iter()
                .map(|stage| stage.as_str())
                .collect::<Vec<_>>()
                .join(" or ")
        );
    };
    if record.is_some() {
        let closed = ctx
            .database
            .call(move |store| {
                Ok(store.close_checks(&owner, &targets, &verified, Some(&evidence))?)
            })
            .await?;
        match closed {
            ChecksClosed::Closed {
                closed,
                remaining,
                record,
                cancelled_watches,
            } => {
                print_checks_closed(slug, &closed, &remaining, Some(&record.state), false);
                // The last check closed: the evidence is the status note now.
                if remaining.is_empty() {
                    super::status::report_replaced_note(
                        previous_note.as_deref(),
                        record.note.as_deref(),
                        false,
                    );
                }
                super::status::report_cancelled_watches(&cancelled_watches);
                failed |= closed.len() < stages.len();
            }
            ChecksClosed::Missing | ChecksClosed::NotOwed => {
                not_owed();
                failed = true;
            }
        }
    } else {
        let closed = ctx
            .database
            .call(move |store| {
                Ok(store.close_removed_checks(&owner, &targets, &verified, Some(&evidence))?)
            })
            .await?;
        match closed {
            RemovedChecksClosed::Closed { closed, remaining } => {
                print_checks_closed(slug, &closed, &remaining, None, true);
                failed |= closed.len() < stages.len();
            }
            RemovedChecksClosed::Missing | RemovedChecksClosed::NotOwed => {
                not_owed();
                failed = true;
            }
        }
    }
    Ok(failed)
}

/// Put each target off until the conditions. Returns whether any could not
/// be.
async fn put_off(
    ctx: &AppContext,
    inventory: &Inventory,
    slug: &str,
    live: bool,
    targets: &[Target],
    conditions: &[String],
    clock: LocalClock,
) -> Result<bool> {
    let read = match super::watch::read_conditions(ctx, inventory, conditions, clock).await {
        Ok(read) => read,
        Err(message) => {
            eprintln!("{message}");
            return Ok(true);
        }
    };
    let mut failed = false;
    for target in targets {
        match target {
            Target::Check(stage) => {
                // A check already waits for its stage; only a time can put
                // it off further.
                let [only] = read.when.as_slice() else {
                    eprintln!(
                        "a check is put off to one time: wt done {} --again 3h (or 17:00, \"tomorrow 09:00\")",
                        stage.as_str()
                    );
                    failed = true;
                    continue;
                };
                let Condition::At { at_ms } = only.cond else {
                    eprintln!(
                        "a check already waits for its stage, so --again takes a time for it: wt done {} --again 3h",
                        stage.as_str()
                    );
                    failed = true;
                    continue;
                };
                let when = wt_core::watch::when_described(&read.when, clock);
                let (owner, stage, words, by) = (slug.to_owned(), *stage, when, agent());
                let deferred = ctx
                    .database
                    .call(move |store| {
                        Ok(store.defer_check(&owner, stage, at_ms, &words, by.as_deref())?)
                    })
                    .await?;
                match deferred {
                    Some(_) => println!(
                        "✓ {slug} still owes the check in {}, not before {}",
                        stage.as_str(),
                        wt_core::watch::describe_instant_with_utc(at_ms, clock)
                    ),
                    None => {
                        eprintln!("{slug} owes no check in {}", stage.as_str());
                        failed = true;
                    }
                }
            }
            Target::Step(id) if !live => {
                eprintln!(
                    "{slug} is removed: there is no session left to wake for {id}. Close it with -m, or do it from another worktree."
                );
                failed = true;
            }
            Target::Step(id) => {
                let (owner, step, when, by) =
                    (slug.to_owned(), id.clone(), read.when.clone(), author());
                let set = ctx
                    .database
                    .call(move |store| {
                        Ok(store.rearm_owed(
                            &owner,
                            &step,
                            when,
                            &by,
                            clock.utc_offset_minutes,
                            clock.now_ms,
                        )?)
                    })
                    .await?;
                match set {
                    Some(Ok(watch)) => {
                        println!(
                            "✓ {slug} set {id} again: wakes {slug} {} (watch {})",
                            watch.when_summary_with_utc(),
                            watch.id
                        );
                        read.print();
                    }
                    Some(Err(refusal)) => {
                        eprintln!("{id} was not set again: {refusal}");
                        failed = true;
                    }
                    None => failed |= !move_waiting(ctx, slug, id, &read).await?,
                }
            }
        }
    }
    Ok(failed)
}

/// Move the wake `id` that still waits for its conditions to the one time
/// `--again` gave, keeping the rest of what it waits for. Returns whether
/// it moved.
async fn move_waiting(
    ctx: &AppContext,
    slug: &str,
    id: &str,
    read: &super::watch::ReadConditions,
) -> Result<bool> {
    let at = match read.when.as_slice() {
        [only] if matches!(only.cond, Condition::At { .. }) => only.clone(),
        _ => {
            let message = if waiting(ctx, slug, id).await {
                format!(
                    "{id} is still waiting for its conditions, so --again moves it to one time and keeps the rest: wt done {id} --again \"tomorrow 09:00\" (to wait for something else: wt watch cancel {id}, then wt wake)"
                )
            } else {
                missing_step(ctx, slug, id).await
            };
            eprintln!("{message}");
            return Ok(false);
        }
    };
    let (owner, watch, by) = (slug.to_owned(), id.to_owned(), author());
    let moved = ctx
        .database
        .call(move |store| Ok(store.move_wake(&owner, &watch, at, &by)?))
        .await?;
    match moved {
        Some(Ok(watch)) => {
            println!(
                "✓ {slug} moved {id}: wakes {slug} {}",
                watch.when_summary_with_utc()
            );
            read.print();
            Ok(true)
        }
        Some(Err(MoveRefusal::ClearsGate)) => {
            eprintln!(
                "{id} was not moved: it clears {slug}'s gate, so what it waits for is set with wt status --slug {slug} --until <condition>..."
            );
            Ok(false)
        }
        Some(Err(refusal)) => {
            eprintln!("{id} was not moved: {refusal}");
            Ok(false)
        }
        None => {
            eprintln!("{}", missing_step(ctx, slug, id).await);
            Ok(false)
        }
    }
}

/// Whether `slug` has a pending watch `id`.
async fn waiting(ctx: &AppContext, slug: &str, id: &str) -> bool {
    let wanted = slug.to_owned();
    ctx.database
        .call(move |store| Ok(store.list_watches(Some(&wanted))?))
        .await
        .ok()
        .is_some_and(|watches| watches.iter().any(|watch| watch.id == id))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::status::{StatusArgs, run as status};
    use wt_app_core::test_support::{CommandFixture, git};
    use wt_core::OwnerLanding;
    use wt_ops::commands::resolve::resolve_worktree;

    /// Land worktree "one": its own commit is on the base branch the origin
    /// advertises.
    async fn land(fixture: &CommandFixture) {
        let ctx = &fixture.ctx;
        fixture.add_empty_origin().await;
        let anchor = git(ctx, &["rev-parse", "HEAD"]).await;
        ctx.database
            .call(move |store| {
                store.set_slug_base("one", Some(("main", Some(&anchor))))?;
                Ok(())
            })
            .await
            .unwrap();
        std::fs::write(ctx.cwd.join("work.txt"), "landed work\n").unwrap();
        git(ctx, &["add", "work.txt"]).await;
        git(ctx, &["commit", "-m", "feature work"]).await;
        git(ctx, &["push", "origin", "HEAD:refs/heads/main"]).await;
    }

    async fn work(ctx: &AppContext) -> Value {
        ctx.database
            .call(|store| Ok(store.read_wt_state()?))
            .await
            .unwrap()["slugs"]["one"]["work"]
            .clone()
    }

    fn owing(staging: Option<&str>, production: Option<&str>) -> StatusArgs {
        StatusArgs {
            positionals: vec!["ready".into()],
            risk: Some("low".into()),
            verify_in_staging: staging.map(str::to_owned),
            verify_in_production: production.map(str::to_owned),
            ..Default::default()
        }
    }

    fn done(targets: &[&str], message: Option<&str>) -> DoneArgs {
        DoneArgs {
            targets: targets.iter().map(|target| (*target).to_owned()).collect(),
            message: message.map(str::to_owned),
            again: Vec::new(),
            slug: None,
        }
    }

    /// A wake delivered after landing: a due step with this prompt.
    async fn due_step(ctx: &AppContext, prompt: &'static str) -> String {
        let clock = clock();
        ctx.database
            .call(move |store| {
                let watch = store
                    .add_watch(
                        wt_store::NewWatch {
                            slug: "one".into(),
                            by: "one".into(),
                            utc_offset_minutes: clock.utc_offset_minutes,
                            when: vec![wt_core::watch::parse("merged", clock).unwrap()],
                            then: wt_core::watch::WatchActions {
                                wake: Some(prompt.into()),
                                ..Default::default()
                            },
                            before_release: true,
                        },
                        clock.now_ms,
                    )?
                    .unwrap();
                store.complete_wake(&watch.id, OwnerLanding::Landed, false, clock.now_ms)?;
                Ok(watch.id)
            })
            .await
            .unwrap()
    }

    async fn events(ctx: &AppContext) -> Vec<String> {
        ctx.database
            .call(|store| Ok(store.read_worktree_events("one", 200)?))
            .await
            .unwrap()
            .iter()
            .rev()
            .filter_map(|event| wt_core::owed_sentence(&event.event))
            .collect()
    }

    #[tokio::test]
    async fn two_checks_close_one_at_a_time_and_the_row_is_verified_only_at_the_last() {
        let fixture = CommandFixture::new().await.unwrap();
        let ctx = &fixture.ctx;
        // Both flags together: each sets its own stage's check.
        let both = owing(Some("1. check staging"), Some("1. check prod"));
        assert_eq!(status(ctx, &both).await.unwrap(), 0);
        let stored = work(ctx).await;
        assert_eq!(stored["checks"]["staging"]["steps"], "1. check staging");
        assert_eq!(stored["checks"]["production"]["steps"], "1. check prod");
        // The legacy fields mirror the first check, for older builds.
        assert_eq!(stored["verifyAfterMerge"], "1. check staging");
        assert_eq!(stored["checksMirror"], "staging");
        // A fresh assertion carries both; new steps for one leave the other.
        let working = StatusArgs {
            positionals: vec!["working".into()],
            verify_in_production: Some("2. check prod again".into()),
            ..Default::default()
        };
        assert_eq!(status(ctx, &working).await.unwrap(), 0);
        let stored = work(ctx).await;
        assert_eq!(stored["checks"]["staging"]["steps"], "1. check staging");
        assert_eq!(
            stored["checks"]["production"]["steps"],
            "2. check prod again"
        );

        // Nothing has landed, so nothing is due: verified closes the
        // earliest check and the status stays what it was.
        let verified = |note: &str| StatusArgs {
            positionals: vec!["verified".into()],
            note: Some(note.into()),
            ..Default::default()
        };
        assert_eq!(status(ctx, &verified("staging is fine")).await.unwrap(), 0);
        let stored = work(ctx).await;
        assert_eq!(stored["state"], "working");
        assert!(stored["checks"].get("staging").is_none(), "{stored}");
        assert_eq!(stored["verifyIn"], "production");
        // The last one makes the row verified, with the evidence as its note.
        assert_eq!(status(ctx, &verified("prod is fine")).await.unwrap(), 0);
        let stored = work(ctx).await;
        assert_eq!(stored["state"], "verified");
        assert_eq!(stored["note"], "prod is fine");
        assert_eq!(stored["checks"], json!({}));
        assert_eq!(
            events(ctx).await,
            [
                "done: production check: 2. check prod again: prod is fine",
                "done: staging check: 1. check staging: staging is fine",
            ]
        );
        // Verified with nothing owed is an ordinary assertion.
        assert_eq!(status(ctx, &verified("again")).await.unwrap(), 0);
        assert_eq!(work(ctx).await["note"], "again");

        // wt done closes by stage through the same path.
        assert_eq!(status(ctx, &both).await.unwrap(), 0);
        assert_eq!(
            run_done(ctx, &done(&["production"], Some("prod first")))
                .await
                .unwrap(),
            0
        );
        let stored = work(ctx).await;
        assert_eq!(stored["state"], "ready");
        assert!(stored["checks"].get("production").is_none());
        // A stage that owes nothing is a failure, not a silent success.
        assert_eq!(
            run_done(ctx, &done(&["production"], Some("again")))
                .await
                .unwrap(),
            1
        );
        assert_eq!(
            run_done(ctx, &done(&["staging"], Some("staging too")))
                .await
                .unwrap(),
            0
        );
        let stored = work(ctx).await;
        assert_eq!(stored["state"], "verified");
        assert_eq!(stored["note"], "staging too");

        // Dropping a check without running it leaves the other one.
        assert_eq!(status(ctx, &both).await.unwrap(), 0);
        let drop = StatusArgs {
            no_verify_in_staging: true,
            ..Default::default()
        };
        assert_eq!(status(ctx, &drop).await.unwrap(), 0);
        let stored = work(ctx).await;
        assert_eq!(stored["state"], "ready");
        assert!(stored["checks"].get("staging").is_none());
        assert_eq!(stored["checks"]["production"]["steps"], "1. check prod");
        assert_eq!(
            events(ctx).await[0],
            "dropped: staging check: 1. check staging"
        );
        // Dropping what is not owed says so with its exit code.
        assert_eq!(status(ctx, &drop).await.unwrap(), 1);
        fixture.close().await.unwrap();
    }

    #[tokio::test]
    async fn done_without_a_target_closes_the_one_thing_that_is_due() {
        let fixture = CommandFixture::new().await.unwrap();
        let ctx = &fixture.ctx;
        // Nothing owed, then a check that is not due yet: nothing to close.
        assert_eq!(run_done(ctx, &done(&[], Some("did it"))).await.unwrap(), 1);
        assert_eq!(
            status(ctx, &owing(Some("1. check staging"), None))
                .await
                .unwrap(),
            0
        );
        assert_eq!(run_done(ctx, &done(&[], Some("did it"))).await.unwrap(), 1);
        assert_eq!(work(ctx).await["state"], "ready");
        // Evidence is required, and --again takes none.
        assert_eq!(run_done(ctx, &done(&["staging"], None)).await.unwrap(), 2);
        assert_eq!(
            run_done(ctx, &done(&["staging"], Some("  ")))
                .await
                .unwrap(),
            2
        );

        land(&fixture).await;
        let record = resolve_worktree(ctx, None).await.unwrap();
        let owed = read(ctx, &record).await.unwrap();
        assert_eq!(owed.phase, Some(OwedPhase::Due));
        assert_eq!(
            owed_text("This worktree", "one", &owed, clock()),
            "This worktree owes:\n  due      check: 1. check staging (due in staging)\n           wt done staging -m \"<evidence>\"\n           not yet: wt done staging --again <time>"
        );
        // One due: closed without naming it.
        assert_eq!(
            run_done(ctx, &done(&[], Some("opened the page, 200")))
                .await
                .unwrap(),
            0
        );
        let stored = work(ctx).await;
        assert_eq!(stored["state"], "verified");
        assert_eq!(stored["note"], "opened the page, 200");
        // The phase of a row that owes nothing is read only where asked for.
        let owed = read_for(ctx, &record, Want::Phases).await.unwrap();
        assert_eq!(owed.phase, Some(OwedPhase::Done));
        assert_eq!(
            owed_text("This worktree", "one", &owed, clock()),
            "This worktree owes nothing."
        );

        // Two due: they must be named.
        let first = due_step(ctx, "confirm the logs\nthen report").await;
        let second = due_step(ctx, "retire the flag").await;
        assert_eq!(run_done(ctx, &done(&[], Some("both"))).await.unwrap(), 1);
        assert_eq!(read(ctx, &record).await.unwrap().items.len(), 2);
        assert_eq!(
            run_done(ctx, &done(&[&first, "nosuch"], Some("logs clean")))
                .await
                .unwrap(),
            1
        );
        let left = read(ctx, &record).await.unwrap();
        assert_eq!(left.items.len(), 1);
        assert_eq!(left.items[0].id.as_deref(), Some(second.as_str()));
        assert!(
            item_line(&left.items[0], "one", clock()).ends_with(&format!(
                ") · before release\n         wt done {second} -m \"<evidence>\""
            )),
            "{}",
            item_line(&left.items[0], "one", clock())
        );
        assert_eq!(
            run_done(ctx, &done(&[], Some("flag gone"))).await.unwrap(),
            0
        );
        assert!(read(ctx, &record).await.unwrap().items.is_empty());
        assert_eq!(
            events(ctx).await[..2],
            [
                "done: retire the flag: flag gone".to_owned(),
                "done: confirm the logs: logs clean".to_owned()
            ]
        );
        fixture.close().await.unwrap();
    }

    #[tokio::test]
    async fn again_puts_a_step_or_a_check_off_instead_of_closing_it() {
        let fixture = CommandFixture::new().await.unwrap();
        let ctx = &fixture.ctx;
        let again = |targets: &[&str], conditions: &[&str]| DoneArgs {
            again: conditions.iter().map(|arg| (*arg).to_owned()).collect(),
            ..done(targets, None)
        };
        let step = due_step(ctx, "rerun the renewal check").await;
        // Evidence and --again do not go together.
        let mut both = again(&[&step], &["3h"]);
        both.message = Some("later".into());
        assert_eq!(run_done(ctx, &both).await.unwrap(), 2);
        assert_eq!(run_done(ctx, &again(&[&step], &["3h"])).await.unwrap(), 0);
        let (watches, owed) = ctx
            .database
            .call(|store| {
                Ok((
                    store.list_watches(Some("one"))?,
                    store.list_owed(Some("one"))?,
                ))
            })
            .await
            .unwrap();
        // The step is a wake again, with the same note, and is not due.
        assert!(owed.is_empty());
        assert_eq!(watches.len(), 1);
        assert_eq!(
            watches[0].then.wake.as_deref(),
            Some("rerun the renewal check")
        );
        assert!(watches[0].before_release());
        assert!(
            events(ctx).await[0].starts_with("again at "),
            "{:?}",
            events(ctx).await
        );
        // It is no longer something to close.
        assert_eq!(
            run_done(ctx, &done(&[&step], Some("done"))).await.unwrap(),
            1
        );

        // A check takes one time and stays owed.
        assert_eq!(
            status(ctx, &owing(Some("1. check staging"), None))
                .await
                .unwrap(),
            0
        );
        assert_eq!(
            run_done(ctx, &again(&["staging"], &["merged"]))
                .await
                .unwrap(),
            1
        );
        assert_eq!(
            run_done(ctx, &again(&["staging"], &["3h", "4h"]))
                .await
                .unwrap(),
            1
        );
        assert!(
            work(ctx).await["checks"]["staging"]
                .get("notBeforeMs")
                .is_none()
        );
        let before = clock().now_ms;
        assert_eq!(
            run_done(ctx, &again(&["staging"], &["3h"])).await.unwrap(),
            0
        );
        let stored = work(ctx).await;
        assert_eq!(stored["state"], "ready");
        let not_before = stored["checks"]["staging"]["notBeforeMs"].as_i64().unwrap();
        assert!(
            not_before >= before + 3 * 3_600_000 - 60_000,
            "{not_before}"
        );
        // Landed or not, it reads waiting until then.
        land(&fixture).await;
        let record = resolve_worktree(ctx, None).await.unwrap();
        let owed = read(ctx, &record).await.unwrap();
        let check = owed
            .items
            .iter()
            .find(|item| item.kind == OwedKind::Check)
            .unwrap();
        assert_eq!(check.state, OwedState::Waiting);
        assert_eq!(owed.phase, Some(OwedPhase::Waiting));
        // No session is left to wake on a removed row.
        assert_eq!(
            run_done(ctx, &again(&["production"], &["3h"]))
                .await
                .unwrap(),
            1
        );
        fixture.close().await.unwrap();
    }

    #[tokio::test]
    async fn again_moves_a_wake_still_waiting_and_keeps_what_else_it_waits_for() {
        let fixture = CommandFixture::new().await.unwrap();
        let ctx = &fixture.ctx;
        let again = |targets: &[&str], conditions: &[&str], slug: Option<&str>| DoneArgs {
            again: conditions.iter().map(|arg| (*arg).to_owned()).collect(),
            slug: slug.map(str::to_owned),
            ..done(targets, None)
        };
        let clock = clock();
        let set = ctx
            .database
            .call(move |store| {
                Ok(store
                    .add_watch(
                        wt_store::NewWatch {
                            slug: "one".into(),
                            by: "one".into(),
                            utc_offset_minutes: clock.utc_offset_minutes,
                            when: ["merged", "3h"]
                                .iter()
                                .map(|arg| wt_core::watch::parse(arg, clock).unwrap())
                                .collect(),
                            then: wt_core::watch::WatchActions {
                                wake: Some("run the smoke test".into()),
                                ..Default::default()
                            },
                            before_release: false,
                        },
                        clock.now_ms,
                    )?
                    .unwrap())
            })
            .await
            .unwrap();
        let watches = || async {
            ctx.database
                .call(|store| Ok(store.list_watches(Some("one"))?))
                .await
                .unwrap()
        };
        let time = |watch: &wt_core::watch::Watch| {
            watch
                .when
                .iter()
                .find_map(|cond| match cond.cond {
                    Condition::At { at_ms } => Some(at_ms),
                    _ => None,
                })
                .unwrap()
        };
        // Closing it is refused, and so is waiting for something else.
        assert_eq!(
            run_done(ctx, &done(&[&set.id], Some("done")))
                .await
                .unwrap(),
            1
        );
        assert_eq!(
            run_done(ctx, &again(&[&set.id], &["merged"], None))
                .await
                .unwrap(),
            1
        );
        // From the worktree, then from elsewhere by its slug.
        for (later, slug) in [("2d", None), ("3d", Some("one"))] {
            let before = super::clock().now_ms;
            assert_eq!(
                run_done(ctx, &again(&[&set.id], &[later], slug))
                    .await
                    .unwrap(),
                0
            );
            let [moved] = watches().await.try_into().unwrap();
            assert_eq!(moved.id, set.id);
            assert_eq!(moved.by, "one");
            assert_eq!(moved.then, set.then);
            assert_eq!(moved.when.len(), 2);
            assert_eq!(
                moved.when[0].cond,
                Condition::Own(wt_core::watch::RowState::Merged)
            );
            let days = later.trim_end_matches('d').parse::<i64>().unwrap();
            assert!(time(&moved) >= before + days * 86_400_000 - 60_000);
            assert!(!moved.is_met());
        }
        let record = resolve_worktree(ctx, None).await.unwrap();
        let owed = read(ctx, &record).await.unwrap();
        assert!(
            owed.items
                .iter()
                .any(|item| item.state == OwedState::Waiting && item.what == "run the smoke test"),
            "{:?}",
            owed.items
        );
        assert!(
            events(ctx).await[0].starts_with("again when "),
            "{:?}",
            events(ctx).await
        );

        // A step already due is set again as before: a new wake.
        let step = due_step(ctx, "rerun the renewal check").await;
        assert_eq!(
            run_done(ctx, &again(&[&step], &["3h"], None))
                .await
                .unwrap(),
            0
        );
        let rearmed = watches().await;
        assert_eq!(rearmed.len(), 2);
        assert!(rearmed.iter().all(|watch| watch.id != step));
        fixture.close().await.unwrap();
    }

    #[tokio::test]
    async fn a_removed_row_closes_what_its_record_still_owes() {
        let fixture = CommandFixture::new().await.unwrap();
        let ctx = &fixture.ctx;
        let removed_at = now_iso();
        ctx.database
            .call(move |store| {
                let mut state = store.read_wt_state()?;
                state["removed"] = json!([{
                    "slug": "gone",
                    "branch": "feature/gone",
                    "removedAt": removed_at,
                    "landedOnAtRemoval": "base",
                    "work": {
                        "state": "ready", "at": "2026-01-01T00:00:00Z",
                        "verifyAfterMerge": "1. check staging", "verifyIn": "staging",
                        "checks": {},
                    },
                    "checks": {
                        "staging": {"steps": "1. check staging"},
                        "production": {"steps": "1. check prod"},
                    },
                    "checksMirror": "staging",
                    "owed": [{
                        "id": "abc234", "slug": "gone", "by": "gone",
                        "what": "confirm the logs", "whenText": "merged",
                        "dueAtMs": 1_700_000_000_000_i64, "utcOffsetMinutes": 0,
                    }],
                }]);
                store.write_repository_state_json(&state.to_string())?;
                Ok(())
            })
            .await
            .unwrap();
        let entry = || async { removed_entry(ctx, "gone").await.unwrap().unwrap() };
        let owed = derive_removed(&entry().await, false, clock().now_ms);
        assert_eq!(owed.items.len(), 3);
        assert_eq!(owed.phase, Some(OwedPhase::Due));
        // Behind a separate production branch the production check waits
        // until the record says the work got there.
        let production = |entry: &RemovedWorktree| {
            derive_removed(entry, true, clock().now_ms)
                .items
                .iter()
                .find(|item| item.stage == Some(VerifyStage::Production))
                .map(|item| item.state)
        };
        let mut promoted = entry().await;
        assert_eq!(production(&promoted), Some(OwedState::Waiting));
        promoted
            .extra
            .insert("landedOn".into(), json!("production"));
        assert_eq!(production(&promoted), Some(OwedState::Due));
        let gone = |targets: &[&str], message: Option<&str>| DoneArgs {
            slug: Some("gone".into()),
            ..done(targets, message)
        };
        // Several things owed: they must be named.
        assert_eq!(run_done(ctx, &gone(&[], Some("all"))).await.unwrap(), 1);
        assert_eq!(
            run_done(ctx, &gone(&["abc234"], Some("logs clean")))
                .await
                .unwrap(),
            0
        );
        assert!(entry().await.owed().is_empty());
        // A step on a removed row cannot be set again: nothing to wake.
        assert_eq!(
            run_done(ctx, &gone(&["staging"], Some("page loads")))
                .await
                .unwrap(),
            0
        );
        let left = entry().await;
        assert_eq!(
            left.open_checks()
                .iter()
                .map(|(stage, _)| *stage)
                .collect::<Vec<_>>(),
            [VerifyStage::Production]
        );
        assert_eq!(left.work.as_ref().unwrap().state, "ready");
        // The one thing left is closed without naming it.
        assert_eq!(
            run_done(ctx, &gone(&[], Some("prod fine"))).await.unwrap(),
            0
        );
        let settled = entry().await;
        assert!(!settled.owes_anything());
        assert_eq!(settled.work.as_ref().unwrap().state, "verified");
        assert_eq!(run_done(ctx, &gone(&[], Some("again"))).await.unwrap(), 1);
        // A slug that names nothing is an error, not an empty list.
        let nowhere = DoneArgs {
            slug: Some("nowhere".into()),
            ..done(&[], Some("x"))
        };
        assert_eq!(run_done(ctx, &nowhere).await.unwrap(), 1);
        fixture.close().await.unwrap();
    }

    #[tokio::test]
    async fn the_list_and_its_json_say_the_same_thing_everywhere() {
        let fixture = CommandFixture::new().await.unwrap();
        let ctx = &fixture.ctx;
        let gated = StatusArgs {
            positionals: vec!["ready".into()],
            risk: Some("low".into()),
            blocked_on: Some("mobile release".into()),
            verify_in_production: Some("1. check prod\n2. check logs".into()),
            ..Default::default()
        };
        assert_eq!(status(ctx, &gated).await.unwrap(), 0);
        let step = due_step(ctx, "confirm the logs").await;
        let record = resolve_worktree(ctx, None).await.unwrap();
        let owed = read(ctx, &record).await.unwrap();
        // Not landed: the row's asserted status says where it stands.
        assert_eq!(owed.phase, None);
        let clock = clock();
        let listed = owes_json(&owed.items, clock);
        assert_eq!(listed.as_array().unwrap().len(), 3);
        assert_eq!(
            listed[0]
                .as_object()
                .unwrap()
                .keys()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            [
                "before_release",
                "due_at",
                "id",
                "kind",
                "overdue",
                "stage",
                "state",
                "what",
                "when"
            ]
        );
        assert_eq!(
            (&listed[0]["id"], &listed[0]["kind"], &listed[0]["state"]),
            (&json!(step), &json!("step"), &json!("due"))
        );
        assert_eq!(listed[0]["before_release"], true);
        assert!(listed[0]["due_at"].as_str().unwrap().ends_with('Z'));
        assert_eq!(
            listed[1],
            json!({
                "id": null, "kind": "gate", "state": "waiting", "stage": null,
                "when": "until a person clears it", "what": "mobile release",
                "before_release": false, "overdue": false, "due_at": null,
            })
        );
        assert_eq!(
            (&listed[2]["kind"], &listed[2]["stage"], &listed[2]["when"]),
            (
                &json!("check"),
                &json!("production"),
                &json!("in production")
            )
        );
        assert_eq!(phase_json(owed.phase), Value::Null);
        assert_eq!(phase_json(Some(OwedPhase::Waiting)), "waiting");
        let text = owed_text("one", "one", &owed, clock);
        let lines = text.lines().collect::<Vec<_>>();
        assert_eq!(lines[0], "one owes:");
        assert!(lines[1].starts_with("  due      confirm the logs (due since "));
        // Read from elsewhere, the closing command names the worktree.
        assert!(lines[1].ends_with(") · before release"), "{text}");
        assert_eq!(
            lines[2],
            format!("           wt done {step} --slug one -m \"<evidence>\"")
        );
        // No GitHub answers here and Git shows no landing: the list says
        // the landing is unknown instead of calling the work unmerged.
        assert_eq!(
            lines[3..],
            [
                "  gate     mobile release (until a person clears it)",
                // A list names a check by the first line its author wrote.
                "  waiting  check: 1. check prod (in production)",
                &format!("  {LANDING_UNKNOWN}"),
            ]
        );
        // The fleet view groups by what is due and what each item waits for.
        let fleet = [("one".to_owned(), "live", owed)];
        let state = ctx
            .database
            .call(|store| Ok(store.read_wt_state()?))
            .await
            .unwrap();
        let grouped = fleet_text(&fleet, &state, clock);
        // Each line names its worktree by ID and slug.
        let id = wt_store::stored_worktree_id(&state, "one").unwrap();
        let label = id.to_string();
        assert!(
            grouped.contains(&format!("\n  {label} one  due ")),
            "{grouped}"
        );
        let titles = grouped
            .lines()
            .filter(|line| !line.starts_with(' ') && !line.is_empty())
            .collect::<Vec<_>>();
        assert_eq!(
            titles,
            ["Due", "Waiting for production", "Waiting on other work"]
        );
        // The closing command sits under the headline, past the label and
        // the state column.
        let under = " ".repeat(2 + label.len() + " one".len() + 2 + 9);
        assert!(
            grouped.contains(&format!(
                "\n{under}wt done {step} --slug one -m \"<evidence>\""
            )),
            "{grouped}"
        );
        assert_eq!(
            run_owed(
                ctx,
                &OwedArgs {
                    all: true,
                    json: true,
                    slug: None
                }
            )
            .await
            .unwrap(),
            0
        );
        assert_eq!(
            run_owed(
                ctx,
                &OwedArgs {
                    all: false,
                    json: false,
                    slug: Some("two".into())
                }
            )
            .await
            .unwrap(),
            0
        );
        assert_eq!(
            run_owed(
                ctx,
                &OwedArgs {
                    all: false,
                    json: false,
                    slug: Some("nowhere".into())
                }
            )
            .await
            .unwrap(),
            1
        );
        fixture.close().await.unwrap();
    }

    /// A status write by v0.1.74: it writes the fields it knows and
    /// carries every other key of the stored record over.
    async fn previous_release_writes(ctx: &AppContext, legacy: Value) {
        const KNOWN: [&str; 9] = [
            "state",
            "at",
            "note",
            "risk",
            "sha",
            "by",
            "blockedOn",
            "verifyAfterMerge",
            "verifyIn",
        ];
        ctx.database
            .call(move |store| {
                let mut state: Value =
                    serde_json::from_str(&store.read_repository_state_json()?.unwrap())?;
                let mut next = legacy;
                for (key, value) in state["slugs"]["one"]["work"]
                    .as_object()
                    .cloned()
                    .unwrap_or_default()
                {
                    if !KNOWN.contains(&key.as_str()) {
                        next[key] = value;
                    }
                }
                state["slugs"]["one"]["work"] = next;
                store.write_repository_state_json(&state.to_string())?;
                Ok(())
            })
            .await
            .unwrap();
    }

    async fn raw(ctx: &AppContext) -> Value {
        ctx.database
            .call(|store| {
                Ok(serde_json::from_str(
                    &store.read_repository_state_json()?.unwrap(),
                )?)
            })
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn state_from_the_previous_release_is_read_and_stays_readable_by_it() {
        let fixture = CommandFixture::new().await.unwrap();
        let ctx = &fixture.ctx;
        let clock = clock();
        // As v0.1.74 left it: one check in the two fields it knows, a wake
        // still waiting among the watches, and neither "checks" nor "owed".
        let wake = ctx
            .database
            .call(move |store| {
                let watch = store
                    .add_watch(
                        wt_store::NewWatch {
                            slug: "one".into(),
                            by: "one".into(),
                            utc_offset_minutes: clock.utc_offset_minutes,
                            when: vec![wt_core::watch::parse("production", clock).unwrap()],
                            then: wt_core::watch::WatchActions {
                                wake: Some("retire the flag".into()),
                                ..Default::default()
                            },
                            before_release: false,
                        },
                        clock.now_ms,
                    )?
                    .unwrap();
                Ok(watch.id)
            })
            .await
            .unwrap();
        previous_release_writes(
            ctx,
            json!({
                "state": "ready", "at": now_iso(), "by": "one", "risk": "low",
                "verifyAfterMerge": "1. check prod", "verifyIn": "production",
            }),
        )
        .await;
        let before = raw(ctx).await;
        assert!(before.get("owed").is_none(), "{before}");
        assert!(before["slugs"]["one"]["work"].get("checks").is_none());
        assert_eq!(before["watches"].as_array().unwrap().len(), 1);

        // This build shows the right list from it, before writing anything.
        let brief = |landing: Landing| {
            derive(&before, "one", RowLanding::known(landing), clock.now_ms)
                .items
                .iter()
                .map(|item| item_line(item, "one", clock))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            brief(Landing::NONE),
            [
                "waiting  check: 1. check prod (in production)",
                "waiting  retire the flag (when in production)",
            ]
        );
        assert_eq!(
            brief(Landing::new(true, true, true))[0],
            "due      check: 1. check prod (due in production)\n         wt done production -m \"<evidence>\"\n         not yet: wt done production --again <time>"
        );

        // This build writes: a fresh assertion that carries the check. The
        // fields the previous release reads still say what it owes, and the
        // wake it would deliver is untouched.
        let working = StatusArgs {
            positionals: vec!["working".into()],
            ..Default::default()
        };
        assert_eq!(status(ctx, &working).await.unwrap(), 0);
        let after = raw(ctx).await;
        let stored = &after["slugs"]["one"]["work"];
        assert_eq!(stored["state"], "working");
        assert_eq!(stored["verifyAfterMerge"], "1. check prod");
        assert_eq!(stored["verifyIn"], "production");
        assert_eq!(
            stored["checks"],
            json!({"production": {"steps": "1. check prod"}})
        );
        assert_eq!(stored["checksMirror"], "production");
        assert_eq!(after["watches"], before["watches"]);

        // A second check, which the previous release cannot hold: its two
        // fields name the first one still owed.
        assert_eq!(
            status(ctx, &owing(Some("1. check staging"), None))
                .await
                .unwrap(),
            0
        );
        let stored = work(ctx).await;
        assert_eq!(stored["verifyAfterMerge"], "1. check staging");
        assert_eq!(stored["verifyIn"], "staging");
        assert_eq!(stored["checks"]["production"]["steps"], "1. check prod");

        // The previous release asserts a status: it carries the one check
        // it sees. Both are still owed here.
        previous_release_writes(
            ctx,
            json!({
                "state": "review", "at": now_iso(), "by": "one",
                "verifyAfterMerge": "1. check staging", "verifyIn": "staging",
            }),
        )
        .await;
        let record = resolve_worktree(ctx, None).await.unwrap();
        let listed = |owed: &RowOwed| {
            owed.items
                .iter()
                .filter(|item| item.kind == OwedKind::Check)
                .filter_map(|item| item.stage)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            listed(&read(ctx, &record).await.unwrap()),
            [VerifyStage::Staging, VerifyStage::Production]
        );
        // It discharges the check it sees without verifying the row: only
        // that stage goes, and its fields then name the other.
        previous_release_writes(
            ctx,
            json!({"state": "review", "at": now_iso(), "by": "one"}),
        )
        .await;
        assert_eq!(
            listed(&read(ctx, &record).await.unwrap()),
            [VerifyStage::Production]
        );
        assert_eq!(status(ctx, &working).await.unwrap(), 0);
        let stored = work(ctx).await;
        assert_eq!(stored["verifyAfterMerge"], "1. check prod");
        assert_eq!(stored["verifyIn"], "production");
        assert_eq!(
            stored["checks"],
            json!({"production": {"steps": "1. check prod"}})
        );

        // Its wake, delivered by this build after the work landed, leaves
        // the watches as the previous release would have left them and
        // stays owed under a key it does not read.
        ctx.database
            .call(move |store| {
                store.complete_wake(&wake, OwnerLanding::Landed, false, clock.now_ms)?;
                Ok(())
            })
            .await
            .unwrap();
        let after = raw(ctx).await;
        assert_eq!(after["watches"], json!([]));
        assert_eq!(after["owed"][0]["what"], "retire the flag");
        let owed = read(ctx, &record).await.unwrap();
        assert!(
            owed.items
                .iter()
                .any(|item| item.kind == OwedKind::Step && item.state == OwedState::Due)
        );
        fixture.close().await.unwrap();
    }

    #[test]
    fn a_check_is_not_closed_on_a_worktree_known_not_to_have_merged() {
        let stages = [VerifyStage::Staging, VerifyStage::Production];
        let unmerged = RowLanding::known(Landing::NONE);
        assert_eq!(
            not_merged_refusal("one", unmerged, &stages).as_deref(),
            Some(
                "one has not merged, so the check in staging and production cannot be closed yet: a check is run once the change is deployed there. To stop owing it instead: wt status --no-verify-in-staging"
            )
        );
        // Merged, or not known either way: closing goes ahead.
        let merged = RowLanding::known(Landing::new(true, false, true));
        assert_eq!(not_merged_refusal("one", merged, &stages), None);
        let unknown = RowLanding::unknown(Landing::NONE);
        assert_eq!(not_merged_refusal("one", unknown, &stages), None);
        // Nothing named that is owed: the ordinary "owes no check" answer.
        assert_eq!(not_merged_refusal("one", unmerged, &[]), None);
    }

    #[test]
    fn the_list_names_another_worktree_by_its_id() {
        let clock = clock();
        let watch = wt_core::watch::Watch {
            id: "abc234".into(),
            slug: "one".into(),
            incarnation: None,
            by: "one".into(),
            created_at_ms: clock.now_ms,
            utc_offset_minutes: clock.utc_offset_minutes,
            when: vec![wt_core::watch::parse("wt:two:merged", clock).unwrap()],
            then: wt_core::watch::WatchActions {
                wake: Some("rebase".into()),
                ..Default::default()
            },
            met_at_ms: None,
            last_error: None,
            extra: Default::default(),
        };
        let state = json!({
            "slugs": {"one": {}},
            "watches": [watch],
            "worktreeIds": {"bySlug": {"two": "FN"}},
        });
        let owed = derive(
            &state,
            "one",
            RowLanding::known(Landing::NONE),
            clock.now_ms,
        );
        let text = owed_text(OWN, "one", &owed, clock);
        assert!(text.contains("rebase (when FN two merged)"), "{text}");
    }

    #[test]
    fn one_worktree_and_the_fleet_print_the_same_json_object() {
        let owed = RowOwed {
            items: Vec::new(),
            phase: Some(OwedPhase::Done),
            landing: RowLanding::known(Landing::new(true, false, true)),
            names: WorktreeIds::new(),
            provider_error: None,
        };
        assert_eq!(
            row_json(
                "one",
                wt_core::WorktreeId::parse("B4"),
                "live",
                &owed,
                clock()
            ),
            json!({
                "slug": "one", "id": "B4", "kind": "live", "landing": "landed",
                "owed_phase": "done", "owes": [],
            })
        );
    }
}
