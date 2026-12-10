//! `wt section`: the sections themselves live in wt-ops; this resolves
//! which worktrees have landed, so a move here takes the rows a move on
//! the board does.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::Result;
use wt_app_core::context::AppContext;
use wt_config::InstanceRole;
use wt_ops::commands::section::{SectionArgs, SectionCommand};

use super::landing::{self, RowLanding, Want};

pub async fn run(ctx: &AppContext, args: &SectionArgs) -> Result<i32> {
    if wt_ops::commands::section::lists(args) && ctx.config.instance.role != InstanceRole::Worker {
        return list(ctx, args).await;
    }
    let moves_stacks = matches!(args.command, Some(SectionCommand::Mv { only: false, .. }))
        && ctx.config.instance.role != InstanceRole::Worker;
    // A landed row is drawn by what it owes wherever it is filed: a move of
    // one is told so.
    let hints = matches!(args.command, Some(SectionCommand::Mv { .. }))
        && ctx.config.instance.role != InstanceRole::Worker;
    if !moves_stacks && !hints {
        return wt_ops::commands::section::run(ctx, args, &BTreeSet::new()).await;
    }
    let rows = ctx.repository.inventory(&ctx.cancellation).await?;
    let state = ctx
        .database
        .call(|store| Ok(store.read_wt_state()?))
        .await?;
    let landings = landing::read(ctx, &rows, &state, Want::Phases).await;
    let detached = if moves_stacks {
        landed(&landings)
    } else {
        BTreeSet::new()
    };
    let code = wt_ops::commands::section::run(ctx, args, &detached).await?;
    if let (0, true, Some(SectionCommand::Mv { positionals, .. })) = (code, hints, &args.command) {
        let now_ms = super::watch::now_ms();
        for name in &positionals[..positionals.len().saturating_sub(1)] {
            let Some((slug, landing)) = landings.get_key_value(name) else {
                continue;
            };
            let owed = super::owed::derive(&state, slug, *landing, now_ms);
            if let Some(hint) = block_hint(slug, owed.phase, landing.ended()) {
                println!("{hint}");
            }
        }
    }
    Ok(code)
}

/// List the sections, telling the ones the board shows from those it only
/// remembers: a section whose worktrees are all drawn under Landed is not
/// shown. A landing that cannot be read counts as not landed, so such a
/// section reads as shown.
async fn list(ctx: &AppContext, args: &SectionArgs) -> Result<i32> {
    let rows = ctx.repository.inventory(&ctx.cancellation).await?;
    let state = ctx
        .database
        .call(|store| Ok(store.read_wt_state()?))
        .await?;
    let landings = landing::read(ctx, &rows, &state, Want::Phases).await;
    let now_ms = super::watch::now_ms();
    let in_landed: BTreeSet<String> = landings
        .iter()
        .filter(|(slug, landing)| {
            super::owed::derive(&state, slug, **landing, now_ms)
                .phase
                .is_some()
        })
        .map(|(slug, _)| slug.clone())
        .collect();
    wt_ops::commands::section::list(ctx, args, &in_landed).await
}

/// What a move of a landed row is told: the board draws every landed row,
/// and every row whose work ended with nothing to land, in its one derived
/// block. `None` for a row that is neither.
fn block_hint(slug: &str, phase: Option<wt_core::OwedPhase>, ended: bool) -> Option<String> {
    phase?;
    let why = if ended {
        "ended with nothing to land"
    } else {
        "has landed"
    };
    Some(format!(
        "  {slug} {why}: the board shows it under {}, whatever section it is filed in",
        wt_tui::LANDED_TITLE,
    ))
}

/// The worktrees a move detaches from their stacks: those known to have
/// landed. An unknown landing detaches nothing, so the whole stack moves.
fn landed(landings: &BTreeMap<String, RowLanding>) -> BTreeSet<String> {
    landings
        .iter()
        .filter(|(_, landing)| landing.is_landed())
        .map(|(slug, _)| slug.clone())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use wt_core::Landing;

    #[test]
    fn moving_a_landed_row_says_where_the_board_shows_it() {
        use wt_core::OwedPhase;
        assert_eq!(block_hint("open", None, false), None);
        for phase in [OwedPhase::Done, OwedPhase::Waiting, OwedPhase::Due] {
            assert_eq!(
                block_hint("beta", Some(phase), false).as_deref(),
                Some(
                    "  beta has landed: the board shows it under Landed, whatever section it is filed in"
                )
            );
        }
    }

    #[test]
    fn only_a_known_landing_detaches_a_row_from_its_stack() {
        let landings = BTreeMap::from([
            (
                "squashed".to_owned(),
                RowLanding::known(Landing::new(true, false, true)),
            ),
            ("open".to_owned(), RowLanding::known(Landing::NONE)),
            ("unread".to_owned(), RowLanding::unknown(Landing::NONE)),
        ]);
        assert_eq!(landed(&landings), BTreeSet::from(["squashed".to_owned()]));
    }
}
