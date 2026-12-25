use serde_json::Value;
use wt_board::{Board, BoardRow};
use wt_config::Config;
use wt_core::parse_work_status;
use wt_vcs::WorktreeSnapshot;

pub fn board(config: &Config, inventory: &[WorktreeSnapshot], state: &Value) -> Board {
    let mut rows = Vec::with_capacity(inventory.len());
    for snapshot in inventory
        .iter()
        .filter(|snapshot| !snapshot.worktree.is_main)
    {
        let target = &snapshot.worktree.target;
        let stored = &state["slugs"][target.slug()];
        let work = parse_work_status(&stored["work"]);
        let (title, title_source) = wt_store::stored_title(state, target.slug()).map_or_else(
            || {
                (
                    wt_app_core::issue_identity::slug_title(target.slug()),
                    wt_board::TitleSource::Slug,
                )
            },
            |(title, source)| (title, crate::titles::presented(source)),
        );
        let mut details = Vec::new();
        let mut badge = String::new();
        if stored["automationsPaused"].as_bool() == Some(true) {
            badge.push_str("  auto paused");
            details.push("Automations paused for this worktree".into());
        }
        rows.push(BoardRow {
            key: wt_core::worktree_target_key(target),
            base_branch: state["slugs"][target.slug()]["baseBranch"]
                .as_str()
                .map(str::to_owned),
            is_main: snapshot.worktree.is_main,
            detached: snapshot.worktree.detached,
            slug: clean_text(target.slug()),
            id: wt_store::stored_worktree_id(state, target.slug()),
            title: clean_text(&title),
            title_source,
            branch: clean_text(&target.branch),
            path: clean_text(&target.path),
            badge,
            work_rank: wt_core::work_record_rank(work.as_ref()),
            work: work.as_ref().map(|record| {
                let mut record = record.clone();
                record.note = record.note.as_deref().map(clean_text);
                record.blocked_on = record.blocked_on.as_deref().map(clean_text);
                record.verify_after_merge = record.verify_after_merge.as_deref().map(clean_text);
                wt_board::WorkPresentation {
                    record: Some(record.clone()),
                    effective_state: Some(record.state),
                    blocked: wt_core::is_gated(Some(&record)),
                    stale: record
                        .sha
                        .as_deref()
                        .zip(
                            snapshot
                                .status
                                .as_ref()
                                .and_then(|status| status.head_sha.as_deref())
                                .or(snapshot.worktree.head_sha.as_deref()),
                        )
                        .map(|(recorded, current)| recorded != current),
                    ..wt_board::WorkPresentation::default()
                }
            }),
            git: wt_board::GitPresentation {
                head_sha: snapshot
                    .status
                    .as_ref()
                    .and_then(|status| status.head_sha.clone())
                    .or_else(|| snapshot.worktree.head_sha.clone()),
                error: snapshot.error.as_deref().map(clean_text),
                tracked_changes: snapshot
                    .status
                    .as_ref()
                    .map(|status| status.tracked_changes),
                untracked_files: snapshot
                    .status
                    .as_ref()
                    .map(|status| status.untracked_files),
                upstream: snapshot
                    .status
                    .as_ref()
                    .and_then(|status| status.upstream.as_deref())
                    .map(clean_text),
                ahead: snapshot.status.as_ref().and_then(|status| status.ahead),
                behind: snapshot.status.as_ref().and_then(|status| status.behind),
                ..wt_board::GitPresentation::default()
            },
            automations_paused: stored["automationsPaused"].as_bool() == Some(true),
            babysat: wt_store::stored_babysat(state, target.slug(), &target.branch).is_some(),
            guide: serde_json::from_value::<wt_store::GuideRecord>(stored["guide"].clone())
                .ok()
                .filter(|guide| !guide.url.chars().any(char::is_control))
                .map(|guide| {
                    let head = snapshot
                        .status
                        .as_ref()
                        .and_then(|status| status.head_sha.as_deref())
                        .or(snapshot.worktree.head_sha.as_deref());
                    wt_board::GuideView {
                        current: guide.sha.as_deref().zip(head).map(|(at, head)| at == head),
                        url: guide.url,
                    }
                }),
            follows: wt_app_core::follows::display_lines(config, state, target.slug()),
            // The work overlay owns the status contribution: only it knows
            // whether a landed row's owed check is due or still waiting.
            needs_attention: false,
            details,
            issue_id: issue_id(&stored["issueId"], target.slug()),
            issue_url: issue_id(&stored["issueId"], target.slug())
                .filter(|id| !id.starts_with("GH-"))
                .and_then(|id| {
                    config
                        .issue_tracker
                        .as_ref()?
                        .url_template
                        .as_ref()
                        .map(|template| template.replace("{id}", &id))
                }),
            ..BoardRow::default()
        });
    }
    apply_removals(&mut rows, state);
    let mut board = Board {
        name: clean_text(&config.repo_id),
        automations_paused: wt_store::stored_global_pause(state)
            .active(wt_app_core::feeds::epoch_ms() as i64),
        automations_pause: wt_store::stored_global_pause(state),
        full_width_activity: config.ui.activity_pane == wt_config::ActivityPane::FullWidth,
        display: display_policy(config),
        release: wt_board::ReleaseView {
            running: wt_app_core::build_info::version().to_owned(),
            previous: wt_store::stored_release_seen(state)
                .previous
                .map(|version| version.to_string()),
        },
        rows,
        today: crate::board_layout::today(),
        ..Board::default()
    };
    crate::board_layout::prepare(&mut board, state, &config.branch.base);
    board
}

/// Keep accepted jobs visible until the worker records success, even when
/// partial deletion removes the checkout from Git inventory.
fn apply_removals(rows: &mut Vec<BoardRow>, state: &Value) {
    let Some(removals) = state["removals"].as_object() else {
        return;
    };
    for (key, removal) in removals {
        let (Some(path), Some(branch)) = (removal["path"].as_str(), removal["branch"].as_str())
        else {
            continue;
        };
        let listed = rows.iter().position(|row| row.key == *key);
        let index = if let Some(index) = listed {
            // A reused name cannot transfer a job to another checkout.
            if rows[index].path != path || rows[index].branch != branch {
                continue;
            }
            index
        } else {
            rows.push(BoardRow {
                key: key.clone(),
                slug: clean_text(key),
                title: clean_text(&wt_app_core::issue_identity::slug_title(key)),
                path: clean_text(path),
                branch: clean_text(branch),
                ..BoardRow::default()
            });
            rows.len() - 1
        };
        let row = &mut rows[index];
        let error = removal["error"].as_str().map(clean_text);
        row.removal = Some(wt_board::RemovalView {
            error: error.clone(),
            job_id: removal["jobId"]
                .as_str()
                .map(clean_text)
                .unwrap_or_default(),
            checkout_absent: listed.is_none(),
            landed: removal["landed"].as_bool().unwrap_or(false),
        });
        if let Some(error) = error {
            row.badge = "Removal failed".into();
            row.needs_attention = true;
            row.details.push(format!("Removal failed: {error}"));
            row.details.push(if listed.is_none() {
                "The checkout is gone. Press d to dismiss this failure; files and branches stay."
                    .into()
            } else {
                "Press d to review a retry. Current safety checks still apply.".into()
            });
        } else {
            row.badge = "Removing".into();
            row.busy = Some(wt_board::BusyView {
                op: "remove".into(),
                label: "removing".into(),
                ..Default::default()
            });
        }
    }
}

/// Configuration the renderer needs, resolved once per board.
pub fn display_policy(config: &Config) -> wt_board::DisplayPolicy {
    wt_board::DisplayPolicy {
        hidden_badges: config.ui.hidden_badges.iter().cloned().collect(),
        review_bot_carrot: config.review_bot.login == "coderabbitai",
        review_bot_checklist: config.review_bot.unresolved_via
            == wt_config::ReviewBotMode::Checklist,
        reviewers: config.github.reviewers,
        production: config.branch.production.is_some(),
        automations: !config.automations.is_empty(),
        primary_harness: config.harness.primary.as_str().to_owned(),
        primary: Some(config.harness.primary),
        harnesses: wt_core::HarnessId::ALL
            .into_iter()
            .filter(|harness| !config.harness.hidden.contains(harness))
            .collect(),
        trunk: config.branch.base.clone(),
        guides: config.guides.enabled,
        staging_probe: config
            .environments
            .get(wt_core::VerifyStage::Staging)
            .is_some(),
        production_probe: config
            .environments
            .get(wt_core::VerifyStage::Production)
            .is_some(),
        github_off: std::env::var("WT_GITHUB").as_deref() == Ok("off"),
        actions: action_catalog(config),
    }
}

/// The action definitions the palettes list, without their prompt and
/// command bodies.
fn action_catalog(config: &Config) -> wt_board::ActionCatalog {
    let entries = |surface: wt_board::ActionSurface| {
        wt_app_core::action_builtins::definitions(config, &surface)
            .iter()
            .map(action_entry)
            .collect()
    };
    wt_board::ActionCatalog {
        row: entries(wt_board::ActionSurface::Row { key: String::new() }),
        manager: entries(wt_board::ActionSurface::Manager { key: None }),
        // Every slot lists the same actions.
        slot: entries(wt_board::ActionSurface::Slot {
            target: wt_board::SessionTarget::WtSource,
        }),
        groups_last: config.ui.action_groups_last.clone(),
        dev_server: config.dev_server.is_some(),
    }
}

/// One definition as a palette lists it. The host checks a commit against
/// the entry it derives here from its own definition.
pub fn action_entry(definition: &wt_config::ActionDef) -> wt_board::ActionEntry {
    wt_board::ActionEntry {
        id: definition.id.clone(),
        name: definition.name.clone(),
        group: definition.group.clone(),
        key: definition.key.clone(),
        shell: definition.kind == wt_config::ActionKind::Shell,
        target: match definition.target {
            wt_config::ActionTarget::Headless => wt_board::ActionDelivery::Headless,
            wt_config::ActionTarget::Session => wt_board::ActionDelivery::Session,
            wt_config::ActionTarget::Manager => wt_board::ActionDelivery::Manager,
            wt_config::ActionTarget::Slot => wt_board::ActionDelivery::Slot,
        },
        requires: definition
            .requires
            .iter()
            .map(|requirement| match requirement {
                wt_config::RequireTag::Pr => wt_board::ActionRequirement::Pr,
                wt_config::RequireTag::PrReady => wt_board::ActionRequirement::PrReady,
                wt_config::RequireTag::IssueTracker => wt_board::ActionRequirement::IssueTracker,
            })
            .collect(),
        arg_prompt: definition
            .arg_prompt
            .as_ref()
            .map(|prompt| prompt.label.clone()),
        direct: wt_app_core::action_builtins::is_direct(&definition.id),
        fleet: wt_app_core::action_builtins::is_fleet(&definition.id),
    }
}

/// Strip terminal controls while preserving text and line structure. Log and
/// external-service fields must never be interpreted as terminal instructions.
fn clean_text(text: &str) -> String {
    wt_core::sanitize_terminal_text(text)
}

fn issue_id(stored: &serde_json::Value, slug: &str) -> Option<String> {
    wt_app_core::issue_identity::resolve(slug, stored.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn failed_removal_remains_without_inventory_and_success_clears_it() {
        let mut state = serde_json::json!({"removals": {"one": {
            "jobId": "1-a", "path": "/one", "branch": "feature/one", "error": null
        }}});
        let mut rows = Vec::new();
        apply_removals(&mut rows, &state);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].busy.as_ref().unwrap().op, "remove");

        state["removals"]["one"]["error"] = serde_json::json!("permission denied");
        let mut restarted = Vec::new();
        apply_removals(&mut restarted, &state);
        assert_eq!(
            restarted[0].removal.as_ref().unwrap().error.as_deref(),
            Some("permission denied")
        );
        assert!(restarted[0].busy.is_none());
        assert!(restarted[0].needs_attention);

        state["removals"] = serde_json::json!({});
        let mut completed = Vec::new();
        apply_removals(&mut completed, &state);
        assert!(completed.is_empty());
    }

    #[test]
    fn dismissing_a_failed_removal_without_a_checkout_removes_its_row() {
        let temp = tempfile::tempdir().unwrap();
        let mut store = wt_store::Store::open(
            temp.path().join("state.sqlite"),
            wt_store::RepositoryIdentity::new("repo", "/repo"),
        )
        .unwrap();
        store
            .begin_removal("one", "1-a", "/one", "feature/one")
            .unwrap();
        store
            .finish_removal("one", "1-a", Some("permission denied"))
            .unwrap();
        let listed = BoardRow {
            key: "one".into(),
            path: "/one".into(),
            branch: "feature/one".into(),
            ..Default::default()
        };
        let state = store.read_wt_state().unwrap();
        let mut rows = vec![listed];
        apply_removals(&mut rows, &state);
        let view = rows[0].removal.clone().unwrap();
        assert!(!view.checkout_absent, "a listed checkout reviews a retry");
        assert_eq!(view.job_id, "1-a");

        let mut rows = Vec::new();
        apply_removals(&mut rows, &state);
        assert!(rows[0].removal.as_ref().unwrap().checkout_absent);
        assert_eq!(
            store
                .clear_failed_removal("one", "1-a", "/one", "feature/one", || true)
                .unwrap(),
            wt_store::ClearFailedRemoval::Cleared
        );
        let mut rows = Vec::new();
        apply_removals(&mut rows, &store.read_wt_state().unwrap());
        assert!(rows.is_empty());
    }

    #[test]
    fn removal_does_not_transfer_to_a_reused_key_at_another_path() {
        let mut rows = vec![BoardRow {
            key: "one".into(),
            path: "/new".into(),
            branch: "feature/one".into(),
            ..Default::default()
        }];
        let state = serde_json::json!({"removals": {"one": {"path": "/old", "branch": "feature/one", "error": null}}});
        apply_removals(&mut rows, &state);
        assert!(rows[0].removal.is_none());
    }
    #[test]
    fn issue_resolution_keeps_asserted_none_distinct_from_absence() {
        assert_eq!(
            issue_id(&serde_json::Value::Null, "eng-123-fix"),
            Some("ENG-123".into())
        );
        assert_eq!(issue_id(&serde_json::json!(""), "eng-123-fix"), None);
        assert_eq!(issue_id(&serde_json::json!("   "), "eng-123-fix"), None);
        assert_eq!(
            issue_id(&serde_json::json!("other-2"), "eng-123-fix"),
            Some("OTHER-2".into())
        );
    }
}
