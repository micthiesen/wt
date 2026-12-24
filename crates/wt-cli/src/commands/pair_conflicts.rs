//! Which worktrees will conflict with each other, as the running wt last
//! compared them (`wt_sources::pair_conflicts`). A command reads the saved
//! answer and merges nothing itself.

use std::collections::BTreeMap;

use serde_json::{Value, json};
use wt_app_core::context::AppContext;
use wt_core::WorktreeId;
use wt_ops::commands::resolve::Inventory;
use wt_sources::pair_conflicts::{Conflict, PairConflicts};

/// Files named in a line of text before the rest are counted.
const NAMED_FILES: usize = 3;

/// Where each live worktree is now, by slug.
type Heads = BTreeMap<String, Option<String>>;

pub(super) fn heads(inventory: &Inventory) -> Heads {
    inventory
        .worktrees()
        .map(|record| (record.target.slug().to_owned(), record.head_sha.clone()))
        .collect()
}

pub(super) async fn recorded(ctx: &AppContext) -> Option<PairConflicts> {
    let ctx = ctx.clone();
    tokio::task::spawn_blocking(move || PairConflicts::recorded(&ctx))
        .await
        .ok()
        .flatten()
}

/// `wt fleet --json`'s `pair_conflicts` for one worktree: `null` when it has
/// not been compared at its HEAD, which is not "none".
pub(super) fn fleet_json(
    recorded: Option<&PairConflicts>,
    slug: &str,
    heads: &Heads,
    id: impl Fn(&str) -> Option<WorktreeId>,
) -> Value {
    let Some(conflicts) = recorded.and_then(|recorded| recorded.of(slug, heads)) else {
        return Value::Null;
    };
    conflicts
        .iter()
        .map(|other| {
            json!({
                "slug": other.key, "id": id(other.key),
                "files": other.files, "file_count": other.file_count,
            })
        })
        .collect()
}

fn files_text(conflict: &Conflict<'_>) -> String {
    let named = conflict
        .files
        .iter()
        .take(NAMED_FILES)
        .map(|file| wt_core::sanitize_terminal_text(file))
        .collect::<Vec<_>>();
    match conflict.file_count.saturating_sub(named.len()) {
        0 => named.join(", "),
        more => format!("{} and {more} more", named.join(", ")),
    }
}

/// What `wt status` tells a worktree's agent, one line per other worktree.
pub(super) async fn own_lines(ctx: &AppContext, inventory: &Inventory, slug: &str) -> Vec<String> {
    let Some(recorded) = recorded(ctx).await else {
        return Vec::new();
    };
    recorded
        .of(slug, &heads(inventory))
        .unwrap_or_default()
        .iter()
        .map(|other| {
            format!(
                "will conflict with {} on {}; whichever merges second resolves it",
                inventory.label(other.key),
                files_text(other)
            )
        })
        .collect()
}

/// Every conflicting pair once, for `wt edge`.
pub(super) fn pair_lines(recorded: &PairConflicts, inventory: &Inventory) -> Vec<String> {
    let heads = heads(inventory);
    heads
        .keys()
        .flat_map(|slug| {
            recorded
                .of(slug, &heads)
                .unwrap_or_default()
                .into_iter()
                .filter(|other| slug.as_str() < other.key)
                .map(|other| {
                    format!(
                        "{} and {} on {}",
                        inventory.label(slug),
                        inventory.label(other.key),
                        files_text(&other)
                    )
                })
                .collect::<Vec<_>>()
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use wt_app_core::test_support::CommandFixture;

    /// Save what the running wt would have, for `one` and `two` at `head`.
    fn save(ctx: &AppContext, head: &str) {
        let side =
            |slug: &str| json!({"key": slug, "branch": format!("feature/{slug}"), "head": head});
        let files = ["a.rs", "b.rs", "c.rs", "d.rs"];
        std::fs::create_dir_all(ctx.caches.directory()).unwrap();
        let saved = json!({
            "format": 1, "name": "pair-conflicts", "scope": ctx.caches.scope(),
            "saved_at_ms": wt_app_core::feeds::epoch_ms(),
            "data": {
                "rows": {
                    "one": {"head": head, "complete": true},
                    "two": {"head": head, "complete": true},
                },
                "pairs": [{"sides": [side("one"), side("two")], "files": files, "file_count": 9}],
            },
        });
        std::fs::write(
            ctx.caches.directory().join("pair-conflicts.json"),
            saved.to_string(),
        )
        .unwrap();
    }

    #[tokio::test]
    async fn every_command_reads_the_saved_answer_for_these_heads_only() {
        let fixture = CommandFixture::new().await.unwrap();
        let ctx = &fixture.ctx;
        let inventory = Inventory::read(ctx).await.unwrap();
        let heads = heads(&inventory);
        let fleet = |recorded: Option<&PairConflicts>| {
            fleet_json(recorded, "one", &heads, |slug| inventory.id(slug))
        };
        assert_eq!(recorded(ctx).await, None);
        assert_eq!(fleet(None), Value::Null);
        assert!(own_lines(ctx, &inventory, "one").await.is_empty());

        save(ctx, heads["one"].as_deref().unwrap());
        assert_eq!(recorded(ctx).await, None, "no engine keeps it current");
        let paths = &ctx.config.paths;
        let engine = wt_ops::host_facts::directory(&paths.cache_root, &ctx.config.repo_id);
        let _writer = wt_ops::host_facts::Writer::acquire(&engine).unwrap();
        let found = recorded(ctx).await.unwrap();
        assert_eq!(
            fleet(Some(&found)),
            json!([{
                "slug": "two", "id": inventory.id("two"),
                "files": ["a.rs", "b.rs", "c.rs", "d.rs"], "file_count": 9
            }])
        );
        let (one, two) = (inventory.label("one"), inventory.label("two"));
        let files = "a.rs, b.rs, c.rs and 6 more";
        assert_eq!(
            own_lines(ctx, &inventory, "one").await,
            [format!(
                "will conflict with {two} on {files}; whichever merges second resolves it"
            )]
        );
        assert_eq!(
            pair_lines(&found, &inventory),
            [format!("{one} and {two} on {files}")]
        );

        // Compared at other commits: not known, rather than none.
        save(ctx, "moved");
        let found = recorded(ctx).await.unwrap();
        assert_eq!(fleet(Some(&found)), Value::Null);
        assert!(pair_lines(&found, &inventory).is_empty());
        fixture.close().await.unwrap();
    }
}
