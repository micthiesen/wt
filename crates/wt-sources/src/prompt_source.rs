//! The prompts agents' sessions have open, on the board: what a person
//! answers from there (`wt_harness::claude_prompts`).

use std::{path::PathBuf, sync::Arc, time::Duration};

use wt_app_core::{context::AppContext, harness::AppHarness};
use wt_board::{Board, SessionTarget};
use wt_harness::claude_prompts::{self, PromptRecord};
use wt_runtime::{
    Persistence, SourceHandle, SourceSpec, Stamp, TaskScope, derived_channel, leaf_channel,
};

/// How often the records are listed: one directory, empty but for the
/// prompts open now.
const TICK: Duration = Duration::from_millis(250);

pub fn overlay(
    scope: &TaskScope,
    context: &AppContext,
    board: SourceHandle<Board>,
    prompts: SourceHandle<Vec<PromptRecord>>,
) -> SourceHandle<Board> {
    let slots: Vec<(SessionTarget, String)> = AppHarness::new(context)
        .slot_agents()
        .into_iter()
        .map(|(target, agent)| (target, agent.slug))
        .collect();
    let (output, mut publisher) = derived_channel(scope, "prompt-board");
    let cancellation = scope.token();
    scope.spawn(async move {
        let mut boards = board.subscribe();
        let mut updates = prompts.subscribe();
        boards.mark_changed();
        updates.mark_changed();
        loop {
            tokio::select! {
                biased;
                _ = cancellation.cancelled() => break,
                request = publisher.requested() => {
                    if request.is_none() { break; }
                    let demand = publisher.take_demand();
                    board.forward(&demand);
                    prompts.forward(&demand);
                    continue;
                }
                changed = boards.changed() => if changed.is_err() { break; },
                changed = updates.changed() => if changed.is_err() { break; },
            }
            let base = boards.borrow_and_update().clone();
            let open = updates.borrow_and_update().clone();
            let data = base.data().map(|board| {
                let mut board = board.as_ref().clone();
                place(&mut board, open.data().map_or(&[], |open| open), &slots);
                Arc::new(board)
            });
            publisher.publish_if_changed(base.with_data(data).with_input(&open));
        }
    });
    output
}

pub fn start(scope: &TaskScope, context: &AppContext) -> SourceHandle<Vec<PromptRecord>> {
    let dir: PathBuf = claude_prompts::prompt_dir(&context.config.paths.cache_root);
    let (source, mut publisher) = leaf_channel(
        scope,
        SourceSpec {
            name: "open-prompts",
            domain: wt_core::Domain::Sessions,
            persistence: Persistence::Never("a prompt is open only while its session shows it"),
            policy: Default::default(),
        },
    );
    let cancellation = scope.token();
    scope.spawn(async move {
        let mut last: Option<Vec<PromptRecord>> = None;
        loop {
            let started = Stamp::now();
            let listed = dir.clone();
            let open = tokio::task::spawn_blocking(move || claude_prompts::open_prompts(&listed))
                .await
                .unwrap_or_default();
            if last.as_ref() != Some(&open) {
                publisher.publish_live(open.clone(), started);
                last = Some(open);
            }
            tokio::select! {
                _ = cancellation.cancelled() => break,
                requested = publisher.requested() => {
                    if requested.is_none() { break; }
                    // Someone waits for a read that started from here on.
                    last = None;
                }
                _ = tokio::time::sleep(TICK) => {}
            }
        }
    });
    source.view()
}

/// Put each prompt on the row, or the special session, whose tmux session
/// it is open in. One no row here has is on another repository's board.
fn place(board: &mut Board, open: &[PromptRecord], slots: &[(SessionTarget, String)]) {
    board.prompts.clear();
    for record in open {
        let name = &record.tmux_session;
        let row = board.rows.iter_mut().find(|row| {
            row.host.is_none() && !row.is_main && claude_prompts::is_session_of(name, &row.slug)
        });
        let key = if let Some(row) = row {
            row.needs_attention = true;
            wt_board::session_menu_key(Some(&row.key), SessionTarget::Harness)
        } else if let Some((target, _)) = slots
            .iter()
            .find(|(_, slug)| claude_prompts::is_session_of(name, slug))
        {
            wt_board::session_menu_key(None, *target)
        } else {
            continue;
        };
        board
            .prompts
            .entry(key)
            .or_default()
            .push(record.prompt.clone());
    }
}

#[cfg(test)]
mod tests {
    use wt_board::BoardRow;
    use wt_core::prompt::{OpenPrompt, PromptBody};

    use super::*;

    fn record(session: &str) -> PromptRecord {
        let prompt = OpenPrompt {
            id: session.into(),
            tool: "Bash".into(),
            agent: None,
            asked_at: 1,
            body: PromptBody::Plan {
                plan: String::new(),
                choices: Vec::new(),
            },
            open_only: None,
        };
        serde_json::from_value(serde_json::json!({
            "schema": 1,
            "pid": 7,
            "tmuxSession": session,
            "registry": "",
            "prompt": prompt,
        }))
        .unwrap()
    }

    #[test]
    fn a_prompt_is_placed_on_the_session_it_is_open_in() {
        let row = |key: &str, host: Option<&str>| BoardRow {
            key: key.into(),
            slug: "same".into(),
            host: host.map(str::to_owned),
            ..Default::default()
        };
        let mut board = Board {
            rows: vec![
                row("@box/same", Some("box")),
                row("same", None),
                BoardRow {
                    key: "same-2".into(),
                    slug: "same-2".into(),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        board.prompts.insert("same-2".into(), Vec::new());
        let slots = [(SessionTarget::Manager, "manager".to_owned())];
        let open = [record("same"), record("manager"), record("elsewhere")];
        place(&mut board, &open, &slots);
        let placed: Vec<(&str, &str)> = board
            .prompts
            .iter()
            .map(|(key, prompts)| (key.as_str(), prompts[0].id.as_str()))
            .collect();
        // Another repository's row of the same name takes none of it, and
        // one no longer open is gone.
        assert_eq!(placed, [("\0Manager", "manager"), ("same", "same")]);
        assert!(board.rows[1].needs_attention && !board.rows[0].needs_attention);
    }
}
