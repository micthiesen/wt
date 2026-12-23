//! Transactional mutations for wt's durable JSON state.
//!
//! These pure value transforms preserve keys unknown to this build. Each
//! public `Store` mutation runs against a freshly read snapshot inside one
//! `BEGIN IMMEDIATE` transaction, replacing the old file-lock read/modify/write
//! boundary without exposing a blocking mutex to async callers.

use std::collections::BTreeSet;

use serde_json::{Map, Number, Value, json};

use wt_core::{MergeArm, WorktreeEventKind};

use crate::{
    GuideRecord, MergeEdge, RemovedWorktree, Store, StoreError, TitleSource, TitleWrite,
    WorkStatusRecord, WorkStatusWrite, WtState,
};

const GROUP_INBOX: &str = "\0inbox";
const STACK_PREFIX: &str = "\0stack:";
/// Marks a state whose sections were adopted as explicit (see
/// `adopt_explicit_sections`).
const EXPLICIT_SECTIONS: &str = "explicitSections";
/// When each named section last held a row or took one in, in ms by name.
/// The board shows a section only while a row is drawn in it; the rest are
/// remembered for the move picker until they age out.
pub const SECTIONS_USED: &str = "sectionsUsed";
/// How long a section no row is filed in is remembered.
pub const SECTION_MEMORY_MS: i64 = 30 * 24 * 60 * 60 * 1000;
/// The most sections remembered with no row filed in them.
const REMEMBERED_SECTIONS_MAX: usize = 32;
const MERGE_ARM: &str = "mergeArm";
const REMOVED_MAX_ENTRIES: usize = 30;
const REMOVED_MAX_AGE_MS: i64 = 14 * 24 * 60 * 60 * 1000;
const MAX_SAFE_INTEGER: u64 = 9_007_199_254_740_991;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BaseUpdate {
    Updated,
    Stale,
    Cycle,
}

/// Outcome of dismissing a failed removal against the record the user saw.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ClearFailedRemoval {
    /// The reviewed failed record was deleted.
    Cleared,
    /// The record is gone, active again, or names another job, path or branch.
    Changed,
    /// The record matched, but its checkout exists again; nothing was written.
    CheckoutPresent,
}

/// Outcome of a flip that carries the value the user saw.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SeenToggle {
    /// The flag now holds this value.
    Set(bool),
    /// The stored flag no longer read what the caller saw; nothing was written.
    Stale { current: bool },
}

impl SeenToggle {
    pub(crate) fn stale(current: bool, seen: Option<bool>) -> Option<Self> {
        seen.is_some_and(|seen| seen != current)
            .then_some(Self::Stale { current })
    }

    /// The written value; a witnessless flip is never stale.
    fn applied(self) -> bool {
        match self {
            Self::Set(value) | Self::Stale { current: value } => value,
        }
    }
}

pub(crate) fn empty_state() -> WtState {
    json!({
        "version": crate::CURRENT_WT_STATE_VERSION,
        "slugs": {},
        "remoteLayouts": {},
        "sectionsOrder": [],
        "foldedSections": [],
        "pausedStacks": [],
        "automationsPaused": false,
        "attentionSeenTs": 0,
        "removed": [],
        "branchTips": {},
        "edges": []
    })
}

pub(crate) fn normalize_state(value: Value) -> WtState {
    let version = crate::raw_wt_state_version(&value);
    let mut state = match value {
        Value::Object(map) => map,
        _ => Map::new(),
    };
    for (key, fallback) in [
        ("slugs", json!({})),
        ("remoteLayouts", json!({})),
        ("sectionsOrder", json!([])),
        ("foldedSections", json!([])),
        ("pausedStacks", json!([])),
        ("removed", json!([])),
        ("branchTips", json!({})),
        ("edges", json!([])),
    ] {
        if !state.get(key).is_some_and(|value| match fallback {
            Value::Object(_) => value.is_object(),
            Value::Array(_) => value.is_array(),
            _ => false,
        }) {
            state.insert(key.to_owned(), fallback);
        }
    }
    state
        .entry("automationsPaused")
        .or_insert(Value::Bool(false));
    state
        .entry("attentionSeenTs")
        .or_insert(Value::Number(Number::from(0)));
    let incoming_order = state
        .get("sectionsOrder")
        .and_then(Value::as_array)
        .into_iter()
        .flat_map(|order| order.iter())
        .filter_map(Value::as_str)
        .filter(|key| !key.trim().is_empty())
        .map(str::to_owned)
        .collect::<Vec<_>>();
    let has_inbox = incoming_order.iter().any(|key| key == GROUP_INBOX);
    let mut order = Vec::<Value>::new();
    let mut seen = BTreeSet::new();
    if !has_inbox {
        order.push(json!(GROUP_INBOX));
        seen.insert(GROUP_INBOX.to_owned());
    }
    for key in incoming_order {
        if !has_inbox && key.starts_with(STACK_PREFIX) {
            continue;
        }
        if seen.insert(key.clone()) {
            order.push(json!(key));
        }
    }
    let referenced = state
        .get("slugs")
        .and_then(Value::as_object)
        .into_iter()
        .flat_map(|slugs| slugs.values())
        .chain(
            state
                .get("remoteLayouts")
                .and_then(Value::as_object)
                .into_iter()
                .flat_map(|layouts| layouts.values()),
        )
        .filter_map(|entry| entry.get("section")?.as_str())
        .filter(|section| !section.trim().is_empty())
        .map(str::to_owned)
        .collect::<Vec<_>>();
    for section in referenced {
        if seen.insert(section.clone()) {
            order.push(json!(section));
        }
    }
    state.insert("sectionsOrder".to_owned(), Value::Array(order));
    let folded = state
        .get("foldedSections")
        .and_then(Value::as_array)
        .into_iter()
        .flat_map(|items| items.iter())
        .filter_map(Value::as_str)
        .filter(|key| !key.trim().is_empty())
        .map(str::to_owned)
        .collect::<Vec<_>>();
    let mut folded_seen = BTreeSet::new();
    let mut folded_unique = Vec::new();
    for key in folded {
        if folded_seen.insert(key.clone()) {
            folded_unique.push(json!(key));
        }
    }
    state.insert("foldedSections".to_owned(), Value::Array(folded_unique));
    if version <= crate::CURRENT_WT_STATE_VERSION {
        state.insert(
            "version".to_owned(),
            Value::Number(Number::from(crate::CURRENT_WT_STATE_VERSION)),
        );
    }
    Value::Object(state)
}

/// Write the removal record of one accepted attempt into `state`. False,
/// with nothing written, while another attempt for `key` is active.
pub(crate) fn begin_removal_entry(
    state: &mut WtState,
    key: &str,
    job_id: &str,
    path: &str,
    branch: &str,
    landed: bool,
) -> bool {
    let removals = object_mut(state, "removals");
    if removals
        .get(key)
        .is_some_and(|entry| entry["error"].is_null())
    {
        return false;
    }
    let mut entry = removals
        .get(key)
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    // A retry of a failed attempt keeps where the board drew the row
    // before the first one: a row drawn as landed stays there whatever
    // this attempt can prove. Read before this attempt writes its own job
    // id into the entry.
    let retried = entry.contains_key("jobId");
    entry.insert("jobId".into(), json!(job_id));
    entry.insert("path".into(), json!(path));
    entry.insert("branch".into(), json!(branch));
    let landed = landed || (retried && entry.get("landed") == Some(&json!(true)));
    entry.insert("error".into(), Value::Null);
    // Written by builds that archived a row while removing it.
    entry.remove("wasArchived");
    if landed {
        entry.insert("landed".into(), json!(true));
    } else {
        entry.remove("landed");
    }
    removals.insert(key.into(), Value::Object(entry));
    true
}

impl Store {
    /// Claim one accepted removal. A failed attempt can be replaced by a retry.
    pub fn begin_removal(
        &mut self,
        key: &str,
        job_id: &str,
        path: &str,
        branch: &str,
    ) -> Result<bool, StoreError> {
        self.begin_removal_of(key, job_id, path, branch, false)
    }

    /// [`Self::begin_removal`], recording whether the row's work had landed,
    /// which decides where the board draws it. A removal deletes the
    /// checkout, and every Git fact with it, before the row goes, so the
    /// board could not tell otherwise.
    pub fn begin_removal_of(
        &mut self,
        key: &str,
        job_id: &str,
        path: &str,
        branch: &str,
        landed: bool,
    ) -> Result<bool, StoreError> {
        self.mutate_wt_state(|state| {
            let begun = begin_removal_entry(state, key, job_id, path, branch, landed);
            Ok((begun, begun))
        })
    }

    /// Only the current attempt can publish its result. Keep failed attempts
    /// even when inventory no longer contains their partly removed checkout.
    pub fn finish_removal(
        &mut self,
        key: &str,
        job_id: &str,
        error: Option<&str>,
    ) -> Result<bool, StoreError> {
        self.mutate_wt_state(|state| {
            let removals = object_mut(state, "removals");
            let Some(entry) = removals.get_mut(key) else {
                return Ok((false, false));
            };
            if entry["jobId"].as_str() != Some(job_id) {
                return Ok((false, false));
            }
            if let Some(error) = error {
                entry["error"] = json!(error);
            } else {
                removals.remove(key);
            }
            Ok((true, true))
        })
    }

    /// Forget a failed removal whose checkout is already gone. Deletes only the
    /// record the caller reviewed: the same job, path and branch, still failed.
    /// An active attempt, a newer retry or a reused key is left untouched.
    /// `checkout_absent` runs inside the write transaction, so no removal can
    /// begin between the caller's final absence check and the delete.
    pub fn clear_failed_removal(
        &mut self,
        key: &str,
        job_id: &str,
        path: &str,
        branch: &str,
        checkout_absent: impl FnOnce() -> bool,
    ) -> Result<ClearFailedRemoval, StoreError> {
        self.mutate_wt_state(|state| {
            let removals = object_mut(state, "removals");
            let matches = removals.get(key).is_some_and(|entry| {
                entry["jobId"].as_str() == Some(job_id)
                    && entry["path"].as_str() == Some(path)
                    && entry["branch"].as_str() == Some(branch)
                    && entry["error"].is_string()
            });
            if !matches {
                return Ok((ClearFailedRemoval::Changed, false));
            }
            if !checkout_absent() {
                return Ok((ClearFailedRemoval::CheckoutPresent, false));
            }
            removals.remove(key);
            Ok((ClearFailedRemoval::Cleared, true))
        })
    }

    pub fn read_slug_dev_port(&mut self, slug: &str) -> Result<Option<u16>, StoreError> {
        let state = self.read_wt_state()?;
        Ok(state
            .get("slugs")
            .and_then(|slugs| slugs.get(slug))
            .and_then(|entry| entry.get("devPort"))
            .and_then(Value::as_u64)
            .and_then(|port| u16::try_from(port).ok()))
    }

    pub fn read_removed_worktrees(&mut self) -> Result<Vec<RemovedWorktree>, StoreError> {
        let state = self.read_wt_state()?;
        let removed: Vec<RemovedWorktree> = state
            .get("removed")
            .and_then(Value::as_array)
            .into_iter()
            .flat_map(|items| items.iter())
            .filter_map(|item| serde_json::from_value(item.clone()).ok())
            .collect();
        Ok(removed)
    }

    /// A row removed after it reached production was recorded as landed on
    /// base only, so its production check never came due. Its history holds
    /// the landing: keep it on the record. Only a row that still owes a
    /// check is looked up, and only while the removal is the last thing its
    /// slug's history holds: a later worktree with the slug has a history
    /// of its own. Returns how many records changed. A write of its own,
    /// run once when a process that acts on removed rows starts, never as
    /// part of reading them.
    pub fn heal_removed_landings(&mut self) -> Result<usize, StoreError> {
        let removed = self.read_removed_worktrees()?;
        let mut proven = Vec::new();
        for entry in &removed {
            let in_production = crate::removed_landing(entry, true).production;
            if in_production || !is_merged_removal(entry) || entry.open_checks().is_empty() {
                continue;
            }
            let landed = self.connection().is_some_and(|db| {
                let log = crate::events::EventLog::new(db, &self.identity().id);
                log.removed(&entry.slug).unwrap_or(false)
                    && log.landed_in_production(&entry.slug).unwrap_or(false)
            });
            if landed {
                proven.push((entry.slug.clone(), entry.removed_at.clone()));
            }
        }
        if !proven.is_empty() {
            self.record_removed_production_landings(&proven)?;
        }
        Ok(proven.len())
    }

    pub fn recently_removed_worktrees(
        &mut self,
        live_slugs: &BTreeSet<String>,
        now_ms: i64,
    ) -> Result<Vec<RemovedWorktree>, StoreError> {
        let cutoff = now_ms.saturating_sub(48 * 60 * 60 * 1000);
        let mut entries: Vec<_> = self
            .read_removed_worktrees()?
            .into_iter()
            .filter(|entry| {
                !live_slugs.contains(&entry.slug)
                    && parse_timestamp_ms(&entry.removed_at).is_some_and(|at| at >= cutoff)
            })
            .collect();
        entries.sort_by(|a, b| b.removed_at.cmp(&a.removed_at));
        Ok(entries)
    }

    pub fn is_section_folded(&mut self, section_key: &str) -> Result<bool, StoreError> {
        let state = self.read_wt_state()?;
        Ok(state
            .get("foldedSections")
            .and_then(Value::as_array)
            .is_some_and(|keys| keys.iter().any(|key| key.as_str() == Some(section_key))))
    }

    pub fn read_slug_state(&mut self, slug: &str) -> Result<Option<Value>, StoreError> {
        Ok(self
            .read_wt_state()?
            .get("slugs")
            .and_then(|slugs| slugs.get(slug))
            .cloned())
    }

    /// Put back a whole slug entry read earlier with `read_slug_state`,
    /// replacing whatever is stored for it now. Returns whether it changed.
    pub fn restore_slug_state(&mut self, slug: &str, entry: Value) -> Result<bool, StoreError> {
        self.mutate_wt_state(|state| {
            let slugs = object_mut(state, "slugs");
            if slugs.get(slug) == Some(&entry) {
                return Ok((false, false));
            }
            slugs.insert(slug.to_owned(), entry);
            Ok((true, true))
        })
    }

    pub fn clear_slug_state(&mut self, slug: &str) -> Result<bool, StoreError> {
        self.mutate_wt_state(|state| {
            let sessions = crate::sessions::clear(state, slug);
            if state["slugs"].get(slug).is_none() {
                return Ok((sessions, sessions));
            }
            release_followers(state, slug);
            forget_mcp_follows(state, slug);
            object_mut(state, "slugs").remove(slug);
            Ok((true, true))
        })
    }

    pub fn place_slug(
        &mut self,
        slug: &str,
        section: Option<&str>,
        at_top: bool,
    ) -> Result<(), StoreError> {
        self.mutate_wt_state(|state| {
            if stored_section(state, slug) != section {
                release_followers(state, slug);
            }
            if let Some(section) = section {
                ensure_section(state, section);
            }
            let order = edge_order(state, section, at_top);
            let collection = if slug.starts_with("@remote/") {
                "remoteLayouts"
            } else {
                "slugs"
            };
            let mut entry = state
                .get(collection)
                .and_then(|slugs| slugs.get(slug))
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            entry.insert(
                "section".to_owned(),
                section.map_or(Value::Null, |s| json!(s)),
            );
            entry.insert("order".to_owned(), number(order));
            entry.remove(UNIT_IDENTITY);
            entry.remove(UNFILED);
            object_mut(state, collection).insert(slug.to_owned(), Value::Object(entry));
            Ok(((), true))
        })
    }

    /// Set the section for a local slug or controller-owned remote ledger key.
    /// Remote keys are stored only in `remoteLayouts`; operational slug state
    /// remains on the worker that owns the checkout.
    pub fn set_worktree_section(
        &mut self,
        key: &str,
        section: Option<&str>,
    ) -> Result<(), StoreError> {
        if !key.starts_with("@remote/") {
            return self.place_slug(key, section, false);
        }
        self.mutate_wt_state(|state| {
            if stored_section(state, key) != section {
                release_followers(state, key);
            }
            if let Some(section) = section {
                ensure_section(state, section);
            }
            let order = max_layout_order(state, section).map_or(0.0, |max| max + 1.0);
            let mut layout = state
                .get("remoteLayouts")
                .and_then(|layouts| layouts.get(key))
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            layout.insert(
                "section".to_owned(),
                section.map_or(Value::Null, |s| json!(s)),
            );
            layout.insert("order".to_owned(), number(order));
            layout.remove(UNIT_IDENTITY);
            object_mut(state, "remoteLayouts").insert(key.to_owned(), Value::Object(layout));
            Ok(((), true))
        })
    }

    /// Record an explicit position for a new row without changing its neighbors.
    /// The anchor must still belong to the section where creation started.
    /// `unfiled` marks a local worktree made with the board's `n`: it sits
    /// in the Inbox until someone files it, and the mark goes when it is.
    pub fn place_new_worktree(
        &mut self,
        key: &str,
        section: Option<&str>,
        after: Option<&str>,
        unfiled: bool,
    ) -> Result<bool, StoreError> {
        self.mutate_wt_state(|state| {
            let collection_for = |key: &str| {
                if key.starts_with("@remote/") {
                    "remoteLayouts"
                } else {
                    "slugs"
                }
            };
            if let Some(anchor) = after {
                let actual = state[collection_for(anchor)][anchor]["section"]
                    .as_str()
                    .filter(|name| !name.is_empty());
                if actual != section || anchor == key {
                    return Ok((false, false));
                }
            }
            if let Some(section) = section {
                let exists = state["sectionsOrder"]
                    .as_array()
                    .is_some_and(|names| names.iter().any(|name| name.as_str() == Some(section)))
                    || all_layouts(state).any(|layout| layout["section"].as_str() == Some(section));
                if !exists {
                    return Ok((false, false));
                }
            }
            let collection = collection_for(key);
            let mut entry = state[collection][key]
                .as_object()
                .cloned()
                .unwrap_or_default();
            entry.insert(
                "section".into(),
                section.map_or(Value::Null, |name| json!(name)),
            );
            entry.insert("order".into(), Value::Null);
            entry.insert(
                "creationAfter".into(),
                after.map_or(Value::Null, |key| json!(key)),
            );
            if unfiled && section.is_none() && collection == "slugs" {
                entry.insert(UNFILED.into(), Value::Bool(true));
            } else {
                entry.remove(UNFILED);
            }
            object_mut(state, collection).insert(key.to_owned(), Value::Object(entry));
            let section_key = section.unwrap_or(GROUP_INBOX);
            array_mut(state, "foldedSections").retain(|name| name.as_str() != Some(section_key));
            if let Some(section) = section {
                use_section(state, section, crate::store::now_ms());
            }
            Ok((true, true))
        })
    }

    /// File a merge unit atomically. Re-read each layout in the transaction so
    /// unrelated concurrent title/status writes survive and an already-filed
    /// member keeps its position.
    pub fn move_worktrees_to_section(
        &mut self,
        keys: &[String],
        section: Option<&str>,
    ) -> Result<Vec<String>, StoreError> {
        self.mutate_wt_state(|state| {
            let changed = move_to_section(state, keys, section);
            let mutated = !changed.is_empty();
            Ok((changed, mutated))
        })
    }

    /// `move_worktrees_to_section` for a caller holding a witness of the
    /// layout it was shown. `check` reads the stored state inside the write's
    /// own transaction, so no other process can change the layout between
    /// the compare and the move. An `Err` from `check` refuses: nothing is
    /// written.
    pub fn move_worktrees_to_section_checked<E>(
        &mut self,
        keys: &[String],
        section: Option<&str>,
        check: impl FnOnce(&WtState) -> Result<(), E>,
    ) -> Result<Result<Vec<String>, E>, StoreError> {
        self.mutate_wt_state(|state| {
            if let Err(refusal) = check(state) {
                return Ok((Err(refusal), false));
            }
            let changed = move_to_section(state, keys, section);
            let mutated = !changed.is_empty();
            Ok((Ok(changed), mutated))
        })
    }

    pub fn set_slug_github_issue(
        &mut self,
        slug: &str,
        issue: Option<u64>,
    ) -> Result<(), StoreError> {
        self.mutate_wt_state(|state| {
            if issue.is_none() && !has_slug(state, slug) {
                return Ok(((), false));
            }
            let mut entry = slug_entry(state, slug);
            if let Some(issue) = issue {
                entry.insert("githubIssue".to_owned(), json!(issue));
            } else {
                entry.remove("githubIssue");
            }
            object_mut(state, "slugs").insert(slug.to_owned(), Value::Object(entry));
            Ok(((), true))
        })
    }

    /// `None` clears the tracker override, while `Some("")` persists an
    /// explicit no-issue assertion instead of falling back to the slug.
    pub fn set_slug_issue_id(
        &mut self,
        slug: &str,
        issue_id: Option<&str>,
    ) -> Result<(), StoreError> {
        self.mutate_wt_state(|state| {
            if issue_id.is_none() && !has_slug(state, slug) {
                return Ok(((), false));
            }
            let mut entry = slug_entry(state, slug);
            if let Some(issue_id) = issue_id {
                entry.insert("issueId".to_owned(), json!(issue_id.trim().to_uppercase()));
            } else {
                entry.remove("issueId");
            }
            object_mut(state, "slugs").insert(slug.to_owned(), Value::Object(entry));
            Ok(((), true))
        })
    }

    pub fn set_slug_examined(
        &mut self,
        slug: &str,
        examined: Option<Value>,
    ) -> Result<(), StoreError> {
        self.mutate_wt_state(|state| {
            if examined.is_none() && !has_slug(state, slug) {
                return Ok(((), false));
            }
            let mut entry = slug_entry(state, slug);
            if let Some(examined) = examined {
                let mut examined = examined;
                preserve_unknown_fields(
                    entry.get("examined"),
                    &mut examined,
                    &["sha", "baseSha", "verdict", "by", "at"],
                );
                entry.insert("examined".to_owned(), examined);
            } else {
                entry.remove("examined");
            }
            object_mut(state, "slugs").insert(slug.to_owned(), Value::Object(entry));
            Ok(((), true))
        })
    }

    pub fn rename_section(&mut self, old_name: &str, new_name: &str) -> Result<(), StoreError> {
        let new_name = new_name.trim().to_owned();
        if new_name.is_empty() || new_name == old_name {
            return Ok(());
        }
        self.mutate_wt_state(|state| {
            let referenced = all_layouts(state)
                .any(|layout| layout.get("section").and_then(Value::as_str) == Some(old_name));
            let order_has_old = array_mut(state, "sectionsOrder")
                .iter()
                .any(|key| key.as_str() == Some(old_name));
            if !referenced && !order_has_old {
                return Ok(((), false));
            }
            let merge = new_name != old_name
                && (array_mut(state, "sectionsOrder")
                    .iter()
                    .any(|key| key.as_str() == Some(&new_name))
                    || all_layouts(state).any(|layout| {
                        layout.get("section").and_then(Value::as_str) == Some(&new_name)
                    }));
            if merge {
                let mut sources = layout_refs_for_section(state, old_name);
                sources.sort_by(|a, b| a.2.total_cmp(&b.2));
                let mut order = max_layout_order(state, Some(&new_name)).map_or(0.0, |n| n + 1.0);
                for (remote, key, _) in sources {
                    let collection = if remote { "remoteLayouts" } else { "slugs" };
                    if let Some(layout) = state
                        .get_mut(collection)
                        .and_then(Value::as_object_mut)
                        .and_then(|map| map.get_mut(&key))
                        .and_then(Value::as_object_mut)
                    {
                        layout.insert("section".to_owned(), json!(new_name));
                        layout.insert("order".to_owned(), number(order));
                        order += 1.0;
                    }
                }
                array_mut(state, "sectionsOrder").retain(|key| key.as_str() != Some(old_name));
                array_mut(state, "foldedSections").retain(|key| key.as_str() != Some(old_name));
            } else {
                for (remote, key, _) in layout_refs_for_section(state, old_name) {
                    let collection = if remote { "remoteLayouts" } else { "slugs" };
                    if let Some(layout) = state
                        .get_mut(collection)
                        .and_then(Value::as_object_mut)
                        .and_then(|map| map.get_mut(&key))
                        .and_then(Value::as_object_mut)
                    {
                        layout.insert("section".to_owned(), json!(new_name));
                    }
                }
                for key in array_mut(state, "sectionsOrder") {
                    if key.as_str() == Some(old_name) {
                        *key = json!(new_name);
                    }
                }
                for key in array_mut(state, "foldedSections") {
                    if key.as_str() == Some(old_name) {
                        *key = json!(new_name);
                    }
                }
            }
            object_mut(state, SECTIONS_USED).remove(old_name);
            use_section(state, &new_name, crate::store::now_ms());
            Ok(((), true))
        })
    }

    /// One-time switch to explicit sections. Returns whether anything
    /// changed; later calls are no-ops.
    pub fn adopt_explicit_sections(&mut self) -> Result<bool, StoreError> {
        self.mutate_wt_state(|state| {
            let changed = adopt_explicit_sections(state, crate::store::now_ms());
            Ok((changed, changed))
        })
    }

    pub fn remove_section(&mut self, name: &str) -> Result<usize, StoreError> {
        self.mutate_wt_state(|state| Ok(remove_section_from(state, name)))
    }

    /// `remove_section` for a caller holding a witness of the section's
    /// members. `check` reads the stored state inside the write's own
    /// transaction; an `Err` from it refuses and nothing is written.
    pub fn remove_section_checked<E>(
        &mut self,
        name: &str,
        check: impl FnOnce(&WtState) -> Result<(), E>,
    ) -> Result<Result<usize, E>, StoreError> {
        self.mutate_wt_state(|state| {
            if let Err(refusal) = check(state) {
                return Ok((Err(refusal), false));
            }
            let (moved, mutated) = remove_section_from(state, name);
            Ok((Ok(moved), mutated))
        })
    }

    /// Move a unit of a section to the far side of the unit drawn next to
    /// it, for a caller that was shown the section. The layout shown is
    /// compared with the stored one inside the write's own transaction, so a
    /// unit filed elsewhere, or two stored the other way round, refuses and
    /// nothing is written. What is written draws the section as shown with
    /// only that unit moved.
    pub fn swap_shown_units(
        &mut self,
        shown: ShownSection<'_>,
        unit: &str,
        past: &str,
    ) -> Result<Result<(), LayoutChanged>, StoreError> {
        self.mutate_wt_state(|state| {
            let drawn = as_stored(state, shown.drawn);
            let at = |key: &str| drawn.iter().position(|drawn| drawn.key == key);
            let (Some(unit_at), Some(past_at)) = (at(unit), at(past)) else {
                return Ok((Err(LayoutChanged::Filed(unit.to_owned())), false));
            };
            let band = drawn[unit_at].band;
            if let Err(changed) = check_shown(state, shown.name, &drawn, band) {
                return Ok((Err(changed), false));
            }
            if unit_at == past_at {
                return Ok((Ok(()), false));
            }
            // The section as it is drawn once the unit has passed.
            let mut after: Vec<&ShownUnit> = drawn.iter().collect();
            let moved = after.remove(unit_at);
            let behind = usize::from(unit_at < past_at);
            let past_now = after
                .iter()
                .position(|drawn| drawn.key == past)
                .unwrap_or(past_at);
            after.insert(past_now + behind, moved);
            // A unit at its creation position has no order to exchange: the
            // anchors restated below are what carries the move.
            if !drawn[unit_at].anchored && !drawn[past_at].anchored {
                let placed: Vec<&ShownUnit> = after
                    .iter()
                    .copied()
                    .filter(|drawn| !drawn.anchored)
                    .collect();
                if !trade_orders(state, &placed, unit, past) {
                    let sequence = manual_order(state, &placed, band, Some(unit));
                    let sequence = with_unlisted(state, shown.name, sequence, Some(unit));
                    write_sequence(state, shown.name, &sequence);
                }
            }
            restate_anchors(state, &after);
            Ok((Ok(()), true))
        })
    }

    /// Move a unit out of the section it was shown in, to the top or the
    /// bottom of the next one, as one write. `rows` are the unit's rows and
    /// `unit` the one that carries its position. Refused, with nothing
    /// written, when either section is not laid out as shown, when a row is
    /// no longer filed in `from`, or when `to` is a named section that is
    /// gone. The unit is drawn first or last among the units of `to` that
    /// share its band. `join` names the units of `to` the rows are stacked
    /// with.
    pub fn move_shown_unit(
        &mut self,
        rows: &[String],
        unit: &str,
        from: ShownSection<'_>,
        to: ShownSection<'_>,
        at_top: bool,
        join: Join<'_>,
    ) -> Result<Result<Vec<String>, LayoutChanged>, StoreError> {
        self.mutate_wt_state(|state| {
            if let Some(row) = rows
                .iter()
                .find(|row| stored_section(state, row) != from.name)
            {
                return Ok((Err(LayoutChanged::Filed(row.clone())), false));
            }
            if let Some(name) = to.name
                && !sections_order(state).iter().any(|stored| stored == name)
            {
                return Ok((Err(LayoutChanged::Section(name.to_owned())), false));
            }
            let (leaving, entering) = (as_stored(state, from.drawn), as_stored(state, to.drawn));
            let Some(band) = leaving
                .iter()
                .find(|drawn| drawn.key == unit)
                .map(|drawn| drawn.band)
            else {
                return Ok((Err(LayoutChanged::Filed(unit.to_owned())), false));
            };
            if let Err(changed) = check_shown(state, from.name, &leaving, band)
                .and_then(|()| check_shown(state, to.name, &entering, band))
            {
                return Ok((Err(changed), false));
            }
            // A unit never ordered is drawn before every ordered one of its
            // band, so an order below the stored ones would not be the top:
            // every unit there is numbered, with this one first. Whatever
            // its band: a row stacked on the unit and filed there joins it,
            // and may change the band it is drawn in. Read before the rows
            // arrive, so they are not taken for rows filed there.
            let numbered = (at_top
                && entering
                    .iter()
                    .any(|drawn| !drawn.anchored && stored_order(state, &drawn.key).is_none()))
            .then(|| {
                let placed: Vec<&ShownUnit> =
                    entering.iter().filter(|drawn| !drawn.anchored).collect();
                let mut sequence = with_unlisted(
                    state,
                    to.name,
                    manual_order(state, &placed, band, None),
                    None,
                );
                sequence.retain(|placed| placed != unit);
                sequence.insert(0, unit.to_owned());
                sequence
            });
            let moved = move_to_section(state, rows, to.name);
            match numbered {
                Some(sequence) => write_sequence(state, to.name, &sequence),
                None => {
                    let order = edge_order(state, to.name, at_top);
                    set_layout_order(state, unit, order);
                }
            }
            // A unit left behind at its creation position named the unit
            // drawn before it, which may be the one that left. Where the
            // caller lists it as any other unit (manual sort), it takes an
            // order with the rest of its section instead.
            let staying: Vec<&ShownUnit> =
                leaving.iter().filter(|drawn| drawn.key != unit).collect();
            if staying.iter().any(|drawn| {
                !drawn.anchored
                    && stored_order(state, &drawn.key).is_none()
                    && state[layout_collection(&drawn.key)][&drawn.key]
                        .get("creationAfter")
                        .is_some()
            }) {
                let placed: Vec<&ShownUnit> = staying
                    .iter()
                    .copied()
                    .filter(|drawn| !drawn.anchored)
                    .collect();
                let sequence = manual_order(state, &placed, band, None);
                let sequence = with_unlisted(state, from.name, sequence, None);
                write_sequence(state, from.name, &sequence);
            }
            restate_anchors(state, &staying);
            // And one there may follow the place of a row that is gone,
            // found by the orders just rewritten: each names the unit it is
            // drawn behind, which the unit entering at the edge leaves so.
            // A unit stacked on the moving rows leaves its place to join
            // them, and so does one at its creation position created after
            // a row of theirs, which is drawn behind them and keeps its
            // anchor. The unit they are stacked on stays. The rest close up.
            let mut block: Vec<&str> = rows.iter().chain(join.rows).map(String::as_str).collect();
            let mut remaining: Vec<&ShownUnit> = Vec::new();
            for drawn in &entering {
                let stays = join.onto == Some(drawn.key.as_str());
                let follows = drawn.anchored
                    && state[layout_collection(&drawn.key)][&drawn.key]
                        .get("creationAfter")
                        .and_then(Value::as_str)
                        .is_some_and(|after| block.contains(&after));
                if !stays && (follows || join.rows.contains(&drawn.key)) {
                    block.push(&drawn.key);
                } else {
                    remaining.push(drawn);
                }
            }
            restate_anchors(state, &remaining);
            Ok((Ok(moved), true))
        })
    }

    /// Move a section past another one. `shown` is the sections that can
    /// move, in the order the caller was shown them; one that is gone, or
    /// two stored the other way round, refuses and nothing is written.
    pub fn move_group_past(
        &mut self,
        key: &str,
        past_key: &str,
        before: bool,
        shown: &[String],
    ) -> Result<Result<bool, LayoutChanged>, StoreError> {
        self.mutate_wt_state(|state| {
            let current = sections_order(state);
            let mut last: Option<(usize, &String)> = None;
            for name in shown {
                let Some(at) = current.iter().position(|stored| stored == name) else {
                    return Ok((Err(LayoutChanged::Section(name.clone())), false));
                };
                if let Some((earlier_at, earlier)) = last
                    && at < earlier_at
                {
                    return Ok((
                        Err(LayoutChanged::Order(earlier.clone(), name.clone())),
                        false,
                    ));
                }
                last = Some((at, name));
            }
            if key == past_key {
                return Ok((Ok(false), false));
            }
            let mut order = current.clone();
            if !order.iter().any(|entry| entry == key) {
                return Ok((Ok(false), false));
            }
            order.retain(|entry| entry != key);
            let Some(index) = order.iter().position(|entry| entry == past_key) else {
                return Ok((Ok(false), false));
            };
            order.insert(if before { index } else { index + 1 }, key.to_owned());
            if order == current {
                return Ok((Ok(false), false));
            }
            state["sectionsOrder"] = json!(order);
            Ok((Ok(true), true))
        })
    }

    pub fn reap_wt_state(&mut self, live_slugs: &BTreeSet<String>) -> Result<bool, StoreError> {
        self.mutate_wt_state(|state| {
            let slugs = state
                .get("slugs")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let edges = state
                .get("edges")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let mut next_edges: Vec<Value> = edges
                .iter()
                .filter(|edge| {
                    edge.get("from")
                        .and_then(Value::as_str)
                        .is_some_and(|slug| live_slugs.contains(slug))
                        && edge
                            .get("to")
                            .and_then(Value::as_str)
                            .is_some_and(|slug| live_slugs.contains(slug))
                })
                .cloned()
                .collect();
            let sessions_reaped = crate::sessions::reap(state, live_slugs);
            let changed = slugs.keys().any(|slug| !live_slugs.contains(slug))
                || next_edges.len() != edges.len();
            if !changed {
                return Ok((sessions_reaped, sessions_reaped));
            }
            for gone in slugs.keys().filter(|slug| !live_slugs.contains(*slug)) {
                release_followers(state, gone);
            }
            let kept = state["slugs"]
                .as_object()
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .filter(|(slug, _)| live_slugs.contains(slug))
                .collect::<Map<_, _>>();
            state["slugs"] = Value::Object(kept);
            state["edges"] = Value::Array(std::mem::take(&mut next_edges));
            Ok((true, true))
        })
    }

    pub fn reap_remote_layouts(
        &mut self,
        host: &str,
        live_slugs: &BTreeSet<String>,
    ) -> Result<bool, StoreError> {
        let prefix = format!("@remote/{host}/");
        self.mutate_wt_state(|state| {
            let layouts = object_mut(state, "remoteLayouts");
            let stale: Vec<String> = layouts
                .keys()
                .filter(|key| key.starts_with(&prefix))
                .filter(|key| {
                    let suffix = key.strip_prefix(&prefix).unwrap_or_default();
                    let slug = percent_decode(suffix).unwrap_or_else(|| suffix.to_owned());
                    !live_slugs.contains(&slug)
                })
                .cloned()
                .collect();
            if stale.is_empty() {
                return Ok((false, false));
            }
            for key in &stale {
                release_followers(state, key);
            }
            let layouts = object_mut(state, "remoteLayouts");
            for key in stale {
                layouts.remove(&key);
            }
            Ok((true, true))
        })
    }

    /// Save a worktree title from `source`. A lower source never replaces a
    /// higher one (see [`TitleSource::may_replace`]); `expected_revision`
    /// refuses a write after any other title change.
    pub fn set_slug_title(
        &mut self,
        slug: &str,
        title: &str,
        source: TitleSource,
        expected_revision: Option<u64>,
    ) -> Result<TitleWrite, StoreError> {
        self.write_slug_title(slug, title, source, expected_revision, false)
    }

    /// Title a worktree's next PR. The old title, even a person's, names work
    /// that has landed, so precedence does not apply.
    pub fn reset_slug_title(
        &mut self,
        slug: &str,
        title: &str,
        source: TitleSource,
    ) -> Result<TitleWrite, StoreError> {
        self.write_slug_title(slug, title, source, None, true)
    }

    fn write_slug_title(
        &mut self,
        slug: &str,
        title: &str,
        source: TitleSource,
        expected_revision: Option<u64>,
        reset: bool,
    ) -> Result<TitleWrite, StoreError> {
        let title = title.trim().to_owned();
        if title.is_empty() || title.chars().any(char::is_control) {
            return Err(StoreError::InvalidTitle {
                slug: slug.to_owned(),
            });
        }
        self.mutate_wt_state(|state| {
            let previous = state
                .get("slugs")
                .and_then(|slugs| slugs.get(slug))
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let revision = previous
                .get("manualTitleRevision")
                .and_then(Value::as_u64)
                .filter(|revision| *revision <= MAX_SAFE_INTEGER)
                .unwrap_or(0);
            if expected_revision.is_some_and(|expected| revision != expected) {
                return Ok((TitleWrite::Stale, false));
            }
            let current = crate::stored_title(state, slug).map(|(_, source)| source);
            if !reset && !source.may_replace(current) {
                return Ok((TitleWrite::Outranked(current.unwrap_or(source)), false));
            }
            if revision >= MAX_SAFE_INTEGER {
                return Err(StoreError::TitleRevisionExhausted {
                    slug: slug.to_owned(),
                });
            }
            let mut next = previous;
            next.entry("section").or_insert(Value::Null);
            next.entry("order").or_insert(json!(0));
            next.insert("manualTitle".to_owned(), json!(title));
            next.insert("titleSource".to_owned(), json!(source.as_str()));
            next.insert("manualTitleRevision".to_owned(), json!(revision + 1));
            object_mut(state, "slugs").insert(slug.to_owned(), Value::Object(next));
            Ok((TitleWrite::Saved, true))
        })
    }

    /// Retire a controller-owned title after its exact revision was migrated
    /// to the host that owns the worktree. A concurrent edit must survive.
    pub fn clear_slug_manual_title(
        &mut self,
        slug: &str,
        expected_revision: u64,
    ) -> Result<bool, StoreError> {
        self.mutate_wt_state(|state| {
            let Some(previous) = state
                .get("slugs")
                .and_then(|all| all.get(slug))
                .and_then(Value::as_object)
            else {
                return Ok((false, false));
            };
            let revision = previous
                .get("manualTitleRevision")
                .and_then(Value::as_u64)
                .filter(|revision| *revision <= MAX_SAFE_INTEGER)
                .unwrap_or(0);
            if revision != expected_revision || !previous.contains_key("manualTitle") {
                return Ok((false, false));
            }
            if revision >= MAX_SAFE_INTEGER {
                return Err(StoreError::TitleRevisionExhausted {
                    slug: slug.to_owned(),
                });
            }
            let mut next = previous.clone();
            next.remove("manualTitle");
            next.remove("titleSource");
            next.insert("manualTitleRevision".into(), json!(revision + 1));
            object_mut(state, "slugs").insert(slug.to_owned(), Value::Object(next));
            Ok((true, true))
        })
    }

    /// Claim the first candidate no other live worktree has reserved.
    /// `live_slugs` is the caller's worktree inventory: a reservation held by
    /// a slug outside it belongs to a removed worktree and blocks nothing.
    pub fn claim_dev_port(
        &mut self,
        slug: &str,
        candidates: &[u16],
        live_slugs: &BTreeSet<String>,
    ) -> Result<Option<u16>, StoreError> {
        self.mutate_wt_state(|state| {
            let claimed: BTreeSet<u16> = state
                .get("slugs")
                .and_then(Value::as_object)
                .into_iter()
                .flat_map(|slugs| slugs.iter())
                .filter(|(key, _)| key.as_str() != slug && live_slugs.contains(key.as_str()))
                .filter_map(|(_, value)| value.get("devPort")?.as_u64()?.try_into().ok())
                .collect();
            let Some(port) = candidates
                .iter()
                .copied()
                .find(|port| !claimed.contains(port))
            else {
                return Ok((None, false));
            };
            let mut entry = slug_entry(state, slug);
            entry.insert("devPort".to_owned(), json!(port));
            object_mut(state, "slugs").insert(slug.to_owned(), Value::Object(entry));
            Ok((Some(port), true))
        })
    }

    pub fn set_slug_dev_port(&mut self, slug: &str, port: Option<u16>) -> Result<(), StoreError> {
        self.mutate_wt_state(|state| {
            if port.is_none() && !has_slug(state, slug) {
                return Ok(((), false));
            }
            let mut entry = slug_entry(state, slug);
            if let Some(port) = port {
                entry.insert("devPort".to_owned(), json!(port));
            } else {
                entry.remove("devPort");
            }
            object_mut(state, "slugs").insert(slug.to_owned(), Value::Object(entry));
            Ok(((), true))
        })
    }

    pub fn set_slug_dev_started_sha(
        &mut self,
        slug: &str,
        sha: Option<&str>,
    ) -> Result<(), StoreError> {
        self.mutate_wt_state(|state| {
            if sha.is_none() && !has_slug(state, slug) {
                return Ok(((), false));
            }
            let mut entry = slug_entry(state, slug);
            if let Some(sha) = sha {
                entry.insert("devStartedSha".to_owned(), json!(sha));
            } else {
                entry.remove("devStartedSha");
            }
            object_mut(state, "slugs").insert(slug.to_owned(), Value::Object(entry));
            Ok(((), true))
        })
    }

    /// Record `branch` as the one the worktree is for. A different branch
    /// recorded before was left behind on purpose (`wt next`): it is no
    /// longer one of the worktree's other branches.
    pub fn set_slug_branch(&mut self, slug: &str, branch: &str) -> Result<(), StoreError> {
        self.mutate_wt_state(|state| {
            let mut entry = slug_entry(state, slug);
            let previous = entry
                .get(wt_core::RECORDED_BRANCH)
                .and_then(Value::as_str)
                .map(str::to_owned);
            if previous.as_deref() == Some(branch) {
                return Ok(((), false));
            }
            let mut left: Vec<Value> = entry
                .get(wt_core::LEFT_BRANCHES)
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            left.retain(|name| name.as_str() != Some(branch));
            if let Some(previous) = previous.filter(|previous| !previous.is_empty())
                && !left.iter().any(|name| name.as_str() == Some(&previous))
            {
                left.push(json!(previous));
            }
            if left.is_empty() {
                entry.remove(wt_core::LEFT_BRANCHES);
            } else {
                entry.insert(
                    wt_core::LEFT_BRANCHES.to_owned(),
                    Value::Array(left.clone()),
                );
            }
            if let Some(others) = entry
                .get_mut(wt_core::OTHER_BRANCHES)
                .and_then(Value::as_object_mut)
            {
                others.retain(|name, _| {
                    name != branch && !left.iter().any(|left| left.as_str() == Some(name))
                });
            }
            entry.insert(wt_core::RECORDED_BRANCH.to_owned(), json!(branch));
            object_mut(state, "slugs").insert(slug.to_owned(), Value::Object(entry));
            crate::babysat::drop_babysat(state, slug, Some(branch));
            Ok(((), true))
        })
    }

    /// Record the other branches seen for a worktree, and `recorded` as its
    /// own branch when none is recorded yet. A branch already recorded keeps
    /// its answer unless `seen` brings one from GitHub that differs or is
    /// over two minutes newer. An answer observed before the recorded one,
    /// or not from GitHub at all, never replaces it: a stale snapshot's "no
    /// PR" must not hide a pull request a later read found. Returns whether
    /// anything was written.
    pub fn record_other_branches(
        &mut self,
        slug: &str,
        recorded: Option<&str>,
        seen: &[wt_core::OtherBranch],
    ) -> Result<bool, StoreError> {
        const RECHECK_MS: i64 = 2 * 60 * 1000;
        self.mutate_wt_state(|state| {
            let mut entry = slug_entry(state, slug);
            let mut changed = false;
            if let Some(recorded) = recorded.filter(|recorded| !recorded.is_empty())
                && entry
                    .get(wt_core::RECORDED_BRANCH)
                    .and_then(Value::as_str)
                    .is_none_or(str::is_empty)
            {
                entry.insert(wt_core::RECORDED_BRANCH.to_owned(), json!(recorded));
                changed = true;
            }
            let mut others = entry
                .get(wt_core::OTHER_BRANCHES)
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            for other in seen {
                let stored: Option<wt_core::OtherBranch> = others
                    .get(&other.branch)
                    .and_then(|stored| serde_json::from_value(stored.clone()).ok());
                let keep = stored.is_some_and(|stored| {
                    let same = stored.state == other.state
                        && stored.number == other.number
                        && stored.draft == other.draft;
                    other.state == wt_core::OtherPrState::Unknown
                        || match (stored.checked_at_ms, other.checked_at_ms) {
                            (Some(stored), Some(new)) => {
                                new < stored || (same && new - stored < RECHECK_MS)
                            }
                            (Some(_), None) => true,
                            (None, new) => same && new.is_none(),
                        }
                });
                if !keep {
                    others.insert(other.branch.clone(), serde_json::to_value(other)?);
                    changed = true;
                }
            }
            if !changed {
                return Ok((false, false));
            }
            if !others.is_empty() {
                entry.insert(wt_core::OTHER_BRANCHES.to_owned(), Value::Object(others));
            }
            object_mut(state, "slugs").insert(slug.to_owned(), Value::Object(entry));
            Ok((true, true))
        })
    }

    /// Drop the record of an other branch that no longer exists anywhere,
    /// unless a newer answer was recorded for it since `seen` was read.
    pub fn forget_other_branch(
        &mut self,
        slug: &str,
        seen: &wt_core::OtherBranch,
    ) -> Result<bool, StoreError> {
        self.mutate_wt_state(|state| {
            let mut entry = slug_entry(state, slug);
            let Some(others) = entry
                .get_mut(wt_core::OTHER_BRANCHES)
                .and_then(Value::as_object_mut)
            else {
                return Ok((false, false));
            };
            let unchanged = others.get(&seen.branch).is_some_and(|stored| {
                serde_json::from_value::<wt_core::OtherBranch>(stored.clone())
                    .is_ok_and(|stored| stored.checked_at_ms <= seen.checked_at_ms)
            });
            if !unchanged {
                return Ok((false, false));
            }
            others.remove(&seen.branch);
            object_mut(state, "slugs").insert(slug.to_owned(), Value::Object(entry));
            Ok((true, true))
        })
    }

    /// Give back the claim on the notice for `branch` after it could not
    /// be delivered, so a later observation sends it again.
    pub fn release_off_branch_notice(
        &mut self,
        slug: &str,
        branch: &str,
    ) -> Result<bool, StoreError> {
        self.mutate_wt_state(|state| {
            let mut entry = slug_entry(state, slug);
            if entry
                .get(wt_core::OFF_BRANCH_NOTICE)
                .and_then(Value::as_str)
                != Some(branch)
            {
                return Ok((false, false));
            }
            entry.remove(wt_core::OFF_BRANCH_NOTICE);
            object_mut(state, "slugs").insert(slug.to_owned(), Value::Object(entry));
            Ok((true, true))
        })
    }

    /// Claim the one notice a session gets for its worktree sitting on
    /// `branch`. False when it was already told about that branch.
    pub fn claim_off_branch_notice(
        &mut self,
        slug: &str,
        branch: &str,
    ) -> Result<bool, StoreError> {
        self.mutate_wt_state(|state| {
            let mut entry = slug_entry(state, slug);
            if entry
                .get(wt_core::OFF_BRANCH_NOTICE)
                .and_then(Value::as_str)
                == Some(branch)
            {
                return Ok((false, false));
            }
            entry.insert(wt_core::OFF_BRANCH_NOTICE.to_owned(), json!(branch));
            object_mut(state, "slugs").insert(slug.to_owned(), Value::Object(entry));
            Ok((true, true))
        })
    }

    pub fn set_slug_base(
        &mut self,
        slug: &str,
        branch: Option<(&str, Option<&str>)>,
    ) -> Result<(), StoreError> {
        self.mutate_wt_state(|state| {
            if branch.is_none() && !has_slug(state, slug) {
                return Ok(((), false));
            }
            let mut entry = slug_entry(state, slug);
            entry.remove("baseBranch");
            entry.remove("baseSha");
            // Where it sorted in a stack that is not its stack any more.
            entry.remove(UNIT_IDENTITY);
            if let Some((branch, sha)) = branch {
                entry.insert("baseBranch".to_owned(), json!(branch));
                if let Some(sha) = sha.filter(|sha| !sha.is_empty()) {
                    entry.insert("baseSha".to_owned(), json!(sha));
                }
            }
            object_mut(state, "slugs").insert(slug.to_owned(), Value::Object(entry));
            Ok(((), true))
        })
    }

    /// Set a user-chosen base only while the observed anchor still matches.
    /// Check the complete parent chain within the write transaction, so two
    /// simultaneous edits cannot each create one half of a cycle.
    pub fn set_slug_base_checked(
        &mut self,
        slug: &str,
        expected: (Option<&str>, Option<&str>),
        branch: &str,
        sha: &str,
        branches: &std::collections::BTreeMap<String, String>,
    ) -> Result<BaseUpdate, StoreError> {
        self.mutate_wt_state(|state| {
            let mut entry = slug_entry(state, slug);
            if (
                entry.get("baseBranch").and_then(Value::as_str),
                entry.get("baseSha").and_then(Value::as_str),
            ) != expected
            {
                return Ok((BaseUpdate::Stale, false));
            }
            let mut cursor = branch;
            let mut visited = BTreeSet::new();
            while let Some(parent_slug) = branches.get(cursor) {
                if parent_slug == slug || !visited.insert(cursor) {
                    return Ok((BaseUpdate::Cycle, false));
                }
                let Some(next) = state["slugs"][parent_slug]["baseBranch"].as_str() else {
                    break;
                };
                cursor = next;
            }
            entry.insert("baseBranch".into(), json!(branch));
            entry.insert("baseSha".into(), json!(sha));
            entry.remove(UNIT_IDENTITY);
            object_mut(state, "slugs").insert(slug.to_owned(), Value::Object(entry));
            Ok((BaseUpdate::Updated, true))
        })
    }

    pub fn advance_base_anchor(
        &mut self,
        slug: &str,
        expected_parent: &str,
        sha: &str,
    ) -> Result<bool, StoreError> {
        self.mutate_wt_state(|state| {
            let Some(mut entry) = state
                .get("slugs")
                .and_then(Value::as_object)
                .and_then(|slugs| slugs.get(slug))
                .and_then(Value::as_object)
                .cloned()
            else {
                return Ok((false, false));
            };
            if entry.get("baseBranch").and_then(Value::as_str) != Some(expected_parent) {
                return Ok((false, false));
            }
            entry.insert("baseSha".to_owned(), json!(sha));
            object_mut(state, "slugs").insert(slug.to_owned(), Value::Object(entry));
            Ok((true, true))
        })
    }

    pub fn reparent_base_references(
        &mut self,
        branch: &str,
        trunk: &str,
        deleted_slug: Option<&str>,
    ) -> Result<Vec<String>, StoreError> {
        self.mutate_wt_state(|state| {
            let slugs = state
                .get("slugs")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let affected: Vec<String> = slugs
                .iter()
                .filter(|(slug, value)| {
                    Some(slug.as_str()) != deleted_slug
                        && value.get("baseBranch").and_then(Value::as_str) == Some(branch)
                })
                .map(|(slug, _)| slug.clone())
                .collect();
            let deleted_base = deleted_slug
                .and_then(|slug| slugs.get(slug))
                .and_then(|record| record.get("baseBranch"))
                .and_then(Value::as_str)
                .filter(|base| *base != branch)
                .unwrap_or(trunk)
                .to_owned();
            let placed = deleted_slug.is_some_and(|deleted| {
                keep_places_of_stack(state, deleted, &deleted_base, &affected)
            });
            if affected.is_empty() {
                return Ok((affected, placed));
            }
            let records = object_mut(state, "slugs");
            for slug in &affected {
                if let Some(entry) = records.get_mut(slug).and_then(Value::as_object_mut) {
                    entry.insert("baseBranch".to_owned(), json!(deleted_base));
                    // baseSha intentionally survives reparenting.
                }
            }
            Ok((affected, true))
        })
    }

    pub fn set_slug_work_status(
        &mut self,
        slug: &str,
        record: Option<&WorkStatusRecord>,
    ) -> Result<bool, StoreError> {
        self.mutate_wt_state_logged(|state, log| {
            let discharged = crate::owed::discharged_by_an_older_build(state, slug);
            let previous = stored_work_status(state, slug);
            let written = write_work_status(state, slug, previous.as_ref(), record)?;
            let changed = written.changed;
            if changed {
                log.best_effort(|log| {
                    log_incarnation(log, state, slug)?;
                    crate::owed::log_discharged(log, slug, &discharged)?;
                    crate::owed::log_checks_left(
                        log,
                        slug,
                        previous.as_ref(),
                        record,
                        record.and_then(|record| record.by.as_deref()),
                    )?;
                    log_status(log, slug, previous.as_ref(), record, None)?;
                    crate::watches::log_cancelled(
                        log,
                        &written.cancelled_watches,
                        record.and_then(|record| record.by.as_deref()),
                    )
                });
            }
            Ok((changed, changed))
        })
    }

    /// Clear a worktree's status, recording who cleared it (`None` for the
    /// person). Returns whether a status was stored.
    pub fn clear_slug_work_status(
        &mut self,
        slug: &str,
        by: Option<&str>,
    ) -> Result<bool, StoreError> {
        self.mutate_wt_state_logged(|state, log| {
            let previous = stored_work_status(state, slug);
            let written = write_work_status(state, slug, previous.as_ref(), None)?;
            // The stamp goes with the status; one not yet earned goes too.
            let changed = crate::stamps::clear_pending(state, slug) || written.changed;
            if written.changed {
                log.best_effort(|log| {
                    log_incarnation(log, state, slug)?;
                    crate::owed::log_checks_left(log, slug, previous.as_ref(), None, by)?;
                    log_status(log, slug, previous.as_ref(), None, by)?;
                    crate::watches::log_cancelled(log, &written.cancelled_watches, by)
                });
            }
            Ok((previous.is_some(), changed))
        })
    }

    /// Replace a worktree's status with one computed from the record stored
    /// at the moment of writing. `update` runs inside the write's own
    /// transaction, so a witness it compares and anything it carries over
    /// from the previous record cannot be overtaken by another process
    /// before the write lands. An `Err` from `update` refuses: nothing is
    /// written.
    ///
    /// A check an earlier pull request left owed is never replaced by other
    /// steps: it becomes a wake in the same transaction, returned as
    /// [`WorkStatusWrite::displaced`].
    pub fn update_slug_work_status<E>(
        &mut self,
        slug: &str,
        update: impl FnOnce(Option<&WorkStatusRecord>) -> Result<Option<WorkStatusRecord>, E>,
    ) -> Result<Result<WorkStatusWrite, E>, StoreError> {
        self.update_slug_work_status_local(slug, 0, update)
    }

    /// [`Self::update_slug_work_status`] for a writer that knows its local
    /// UTC offset, which a wake set by the write shows its times in.
    pub fn update_slug_work_status_local<E>(
        &mut self,
        slug: &str,
        utc_offset_minutes: i32,
        update: impl FnOnce(Option<&WorkStatusRecord>) -> Result<Option<WorkStatusRecord>, E>,
    ) -> Result<Result<WorkStatusWrite, E>, StoreError> {
        self.mutate_wt_state_logged(|state, log| {
            let discharged = crate::owed::discharged_by_an_older_build(state, slug);
            let previous = stored_work_status(state, slug);
            let record = match update(previous.as_ref()) {
                Ok(record) => record.map(|mut record| {
                    record.normalize();
                    crate::owed::begin_checks(&mut record, previous.as_ref());
                    record
                }),
                Err(refusal) => return Ok((Err(refusal), false)),
            };
            let written = write_work_status(state, slug, previous.as_ref(), record.as_ref())?;
            let changed = written.changed;
            let displaced = match record.as_ref().filter(|_| changed) {
                Some(record) => crate::owed::displace_checks(
                    state,
                    log,
                    slug,
                    previous.as_ref(),
                    record,
                    utc_offset_minutes,
                )?,
                None => Vec::new(),
            };
            if changed {
                log.best_effort(|log| {
                    log_incarnation(log, state, slug)?;
                    crate::owed::log_discharged(log, slug, &discharged)?;
                    crate::owed::log_checks_left(
                        log,
                        slug,
                        previous.as_ref(),
                        record.as_ref(),
                        record.as_ref().and_then(|record| record.by.as_deref()),
                    )?;
                    log_status(log, slug, previous.as_ref(), record.as_ref(), None)?;
                    crate::watches::log_cancelled(
                        log,
                        &written.cancelled_watches,
                        record.as_ref().and_then(|record| record.by.as_deref()),
                    )
                });
            }
            let expired = crate::stamps::drop_expired_pending(state, slug);
            let stamped = record
                .as_ref()
                .and_then(|record| crate::stamps::earn(state, log, slug, record));
            let wrote = changed || stamped.is_some() || expired;
            Ok((
                Ok(WorkStatusWrite {
                    previous,
                    record,
                    changed,
                    cancelled_watches: written.cancelled_watches,
                    stamped,
                    displaced,
                }),
                wrote,
            ))
        })
    }

    /// Record or clear a worktree's change guide. Returns whether it changed.
    pub fn set_slug_guide(
        &mut self,
        slug: &str,
        guide: Option<&GuideRecord>,
    ) -> Result<bool, StoreError> {
        let next = guide.map(serde_json::to_value).transpose()?;
        self.mutate_wt_state(|state| {
            if next.is_none() && !has_slug(state, slug) {
                return Ok((false, false));
            }
            let mut entry = slug_entry(state, slug);
            if entry.get("guide") == next.as_ref() {
                return Ok((false, false));
            }
            match &next {
                Some(guide) => entry.insert("guide".to_owned(), guide.clone()),
                None => entry.remove("guide"),
            };
            object_mut(state, "slugs").insert(slug.to_owned(), Value::Object(entry));
            Ok((true, true))
        })
    }

    /// Record that wt armed a worktree's pull request to merge, replacing
    /// any earlier arming. Returns whether the record changed.
    pub fn set_slug_merge_arm(&mut self, slug: &str, arm: &MergeArm) -> Result<bool, StoreError> {
        let next = serde_json::to_value(arm)?;
        self.mutate_wt_state(|state| {
            let mut entry = slug_entry(state, slug);
            if entry.get(MERGE_ARM) == Some(&next) {
                return Ok((false, false));
            }
            entry.insert(MERGE_ARM.to_owned(), next.clone());
            object_mut(state, "slugs").insert(slug.to_owned(), Value::Object(entry));
            Ok((true, true))
        })
    }

    /// Record that GitHub was seen holding the merge armed at
    /// `armed_at_ms`. Written once: a later sighting, or one of another
    /// arming, changes nothing. Returns whether the record changed.
    pub fn note_slug_merge_arm_seen(
        &mut self,
        slug: &str,
        armed_at_ms: i64,
        seen_at_ms: i64,
    ) -> Result<bool, StoreError> {
        self.mutate_wt_state(|state| {
            let Some(arm) = state
                .get_mut("slugs")
                .and_then(|slugs| slugs.get_mut(slug))
                .and_then(|entry| entry.get_mut(MERGE_ARM))
                .and_then(Value::as_object_mut)
                .filter(|arm| {
                    arm.get("armedAtMs").and_then(Value::as_i64) == Some(armed_at_ms)
                        && !arm.contains_key("seenArmedAtMs")
                })
            else {
                return Ok((false, false));
            };
            arm.insert("seenArmedAtMs".to_owned(), seen_at_ms.into());
            Ok((true, true))
        })
    }

    /// Forget a worktree's armed merge: it was cancelled, or it ended. With
    /// `armed_at_ms`, only the arming made then is forgotten, so a later
    /// arming survives a caller that saw the earlier one end. Returns
    /// whether a record was removed.
    pub fn clear_slug_merge_arm(
        &mut self,
        slug: &str,
        armed_at_ms: Option<i64>,
    ) -> Result<bool, StoreError> {
        self.mutate_wt_state(|state| {
            let Some(entry) = state
                .get_mut("slugs")
                .and_then(|slugs| slugs.get_mut(slug))
                .and_then(Value::as_object_mut)
            else {
                return Ok((false, false));
            };
            let stored = entry
                .get(MERGE_ARM)
                .map(|arm| arm.get("armedAtMs").and_then(Value::as_i64));
            let matches = match (stored, armed_at_ms) {
                (None, _) => false,
                (Some(_), None) => true,
                (Some(stored), Some(wanted)) => stored == Some(wanted),
            };
            if matches {
                entry.remove(MERGE_ARM);
            }
            Ok((matches, matches))
        })
    }

    pub fn set_attention_seen(&mut self, timestamp_ms: u64) -> Result<(), StoreError> {
        self.mutate_wt_state(|state| {
            let previous = state
                .get("attentionSeenTs")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            if timestamp_ms <= previous {
                return Ok(((), false));
            }
            state["attentionSeenTs"] = json!(timestamp_ms);
            Ok(((), true))
        })
    }

    pub fn set_branch_tip(&mut self, branch: &str, sha: &str) -> Result<bool, StoreError> {
        self.mutate_wt_state(|state| {
            let tips = object_mut(state, "branchTips");
            if tips.get(branch).and_then(Value::as_str) == Some(sha) {
                return Ok((false, false));
            }
            tips.insert(branch.to_owned(), json!(sha));
            Ok((true, true))
        })
    }

    /// Record one `events/poll` result for an automation rule's MCP
    /// subscription: the new cursor and the events not yet pending.
    /// `subscription` names what the cursor belongs to (server, event and
    /// arguments); a cursor recorded for another subscription is replaced,
    /// never resumed. Pending events wait here until their fire starts, so a
    /// crash between poll and dispatch replays them instead of losing them.
    /// Events the rule's filter dropped are only counted, per `day` and the
    /// field that decided, in the same write that moves the cursor past them.
    #[allow(clippy::too_many_arguments)]
    pub fn record_mcp_poll(
        &mut self,
        rule: &str,
        subscription: &str,
        cursor: Option<&str>,
        events: &[Value],
        filtered: &std::collections::BTreeMap<String, u64>,
        day: &str,
        now_ms: i64,
    ) -> Result<usize, StoreError> {
        self.mutate_wt_state(|state| {
            let rules = object_mut(state, "mcpEvents");
            let mut entry = rules
                .get(rule)
                .and_then(Value::as_object)
                .filter(|entry| {
                    entry.get("subscription").and_then(Value::as_str) == Some(subscription)
                })
                .cloned()
                .unwrap_or_default();
            let mut pending = entry
                .get("pending")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            for event in events {
                let id = event.get("eventId");
                if id.is_some() && !pending.iter().any(|seen| seen.get("eventId") == id) {
                    pending.push(event.clone());
                }
            }
            let before = pending.len();
            // A fire the engine skipped for good leaves its event here; its
            // ledger key already stops it firing again.
            pending.retain(|event| {
                event
                    .get("receivedAtMs")
                    .and_then(Value::as_i64)
                    .is_none_or(|at| now_ms.saturating_sub(at) < MCP_PENDING_MAX_AGE_MS)
            });
            if pending.len() > MCP_PENDING_MAX {
                let excess = pending.len() - MCP_PENDING_MAX;
                pending.drain(..excess);
            }
            let discarded = before - pending.len();
            if !filtered.is_empty() {
                let days = object_entry(&mut entry, "filtered");
                let counts = object_entry(days, day);
                for (field, count) in filtered {
                    let total = counts
                        .get(field)
                        .and_then(Value::as_u64)
                        .unwrap_or_default()
                        + count;
                    counts.insert(field.clone(), json!(total));
                }
                let mut seen = days.keys().cloned().collect::<Vec<_>>();
                seen.sort();
                let stale = seen.len().saturating_sub(MCP_FILTERED_DAYS);
                for old in &seen[..stale] {
                    days.remove(old);
                }
            }
            entry.insert("subscription".into(), json!(subscription));
            entry.insert("cursor".into(), json!(cursor));
            entry.insert("pending".into(), Value::Array(pending));
            let next = Value::Object(entry);
            if rules.get(rule) == Some(&next) {
                return Ok((discarded, false));
            }
            rules.insert(rule.to_owned(), next);
            Ok((discarded, true))
        })
    }

    /// Drop a rule's pending MCP event once its fire has started.
    pub fn drop_mcp_event(&mut self, rule: &str, event_id: &str) -> Result<(), StoreError> {
        self.mutate_wt_state(|state| {
            let Some(pending) = state
                .get_mut("mcpEvents")
                .and_then(|rules| rules.get_mut(rule))
                .and_then(|entry| entry.get_mut("pending"))
                .and_then(Value::as_array_mut)
            else {
                return Ok(((), false));
            };
            let before = pending.len();
            pending.retain(|event| event.get("eventId").and_then(Value::as_str) != Some(event_id));
            Ok(((), pending.len() != before))
        })
    }

    /// Drop `rule`'s pending copies made for a follow that has since
    /// ended, so nothing arrives about what a session stopped following.
    pub fn drop_unfollowed_mcp_events(
        &mut self,
        rule: &str,
        follows: &[wt_core::follow::Follow],
    ) -> Result<(), StoreError> {
        self.mutate_wt_state(|state| {
            let Some(pending) = state
                .get_mut("mcpEvents")
                .and_then(|rules| rules.get_mut(rule))
                .and_then(|entry| entry.get_mut("pending"))
                .and_then(Value::as_array_mut)
            else {
                return Ok(((), false));
            };
            let before = pending.len();
            pending.retain(|event| {
                let Some(owner) = event.get("follower").and_then(Value::as_str) else {
                    return true;
                };
                let key = event.get("followed").and_then(Value::as_str);
                follows
                    .iter()
                    .any(|follow| follow.owner == owner && key.is_none_or(|key| key == follow.key))
            });
            Ok(((), pending.len() != before))
        })
    }

    /// Record that `follow.owner` follows `follow.key` under `rule`.
    /// Following it again refreshes when it was last active, its link,
    /// what it adds to the subscription and, when one is given, its note.
    /// Returns whether it is new.
    pub fn add_mcp_follow(
        &mut self,
        rule: &str,
        follow: &wt_core::follow::Follow,
    ) -> Result<bool, StoreError> {
        self.mutate_wt_state(|state| {
            let mut follows = wt_core::follow::stored_follows(state, rule);
            let known = follows
                .iter_mut()
                .find(|known| known.key == follow.key && known.owner == follow.owner);
            let new = known.is_none();
            match known {
                Some(known) => {
                    known.active_at_ms = known.active_at_ms.max(follow.active_at_ms);
                    known.url.clone_from(&follow.url);
                    known.arguments.clone_from(&follow.arguments);
                }
                None => follows.push(follow.clone()),
            }
            object_mut(state, "mcpFollows").insert(rule.to_owned(), json!(follows));
            let id = wt_core::follow::note_id(&follow.owner, &follow.key);
            match &follow.note {
                Some(note) => {
                    let notes = object_mut(state, "mcpFollowNotes");
                    if !notes.get(rule).is_some_and(Value::is_object) {
                        notes.insert(rule.to_owned(), json!({}));
                    }
                    notes[rule][id] = json!(note);
                }
                // A build from before notes may have ended the follow this
                // note was for: it does not come back with a new one.
                None if new => forget_mcp_follow_notes(state, rule, |known| known == id),
                None => {}
            }
            Ok((new, true))
        })
    }

    /// End the follows of `rule` that `gone` names, and return them.
    pub fn remove_mcp_follows(
        &mut self,
        rule: &str,
        gone: impl Fn(&wt_core::follow::Follow) -> bool,
    ) -> Result<Vec<wt_core::follow::Follow>, StoreError> {
        self.mutate_wt_state(|state| {
            let (removed, kept): (Vec<_>, Vec<_>) = wt_core::follow::stored_follows(state, rule)
                .into_iter()
                .partition(|follow| gone(follow));
            if removed.is_empty() {
                return Ok((removed, false));
            }
            let rules = object_mut(state, "mcpFollows");
            if kept.is_empty() {
                rules.remove(rule);
            } else {
                rules.insert(rule.to_owned(), json!(kept));
            }
            forget_mcp_follow_notes(state, rule, |id| {
                removed
                    .iter()
                    .any(|follow| id == wt_core::follow::note_id(&follow.owner, &follow.key))
            });
            Ok((removed, true))
        })
    }

    /// An event arrived for what `keys` name under `rule`: every follow of
    /// one is active as of `now_ms`, under the name the event gave it.
    pub fn touch_mcp_follows(
        &mut self,
        rule: &str,
        keys: &std::collections::BTreeMap<String, Option<String>>,
        now_ms: i64,
    ) -> Result<(), StoreError> {
        self.mutate_wt_state(|state| {
            let mut follows = wt_core::follow::stored_follows(state, rule);
            let mut changed = false;
            for follow in &mut follows {
                let Some(label) = keys.get(&follow.key) else {
                    continue;
                };
                changed = true;
                follow.active_at_ms = follow.active_at_ms.max(now_ms);
                if label.is_some() {
                    follow.label.clone_from(label);
                }
            }
            if changed {
                object_mut(state, "mcpFollows").insert(rule.to_owned(), json!(follows));
            }
            Ok(((), changed))
        })
    }

    pub fn set_merge_edge(&mut self, edge: &MergeEdge) -> Result<(), StoreError> {
        let mut edge = serde_json::to_value(edge)?;
        self.mutate_wt_state(|state| {
            let edges = array_mut(state, "edges");
            if let Some(previous) = edges.iter().find(|existing| {
                existing.get("from") == edge.get("from") && existing.get("to") == edge.get("to")
            }) {
                preserve_unknown_fields(
                    Some(previous),
                    &mut edge,
                    &[
                        "from", "to", "kind", "strength", "at", "by", "why", "fromSha", "toSha",
                    ],
                );
            }
            edges.retain(|existing| {
                existing.get("from") != edge.get("from") || existing.get("to") != edge.get("to")
            });
            edges.push(edge);
            Ok(((), true))
        })
    }

    pub fn remove_merge_edge(&mut self, from: &str, to: &str) -> Result<bool, StoreError> {
        self.mutate_wt_state(|state| {
            let edges = array_mut(state, "edges");
            let previous = edges.len();
            edges.retain(|edge| {
                edge.get("from").and_then(Value::as_str) != Some(from)
                    || edge.get("to").and_then(Value::as_str) != Some(to)
            });
            let changed = previous != edges.len();
            Ok((changed, changed))
        })
    }

    pub fn prune_merge_edges(&mut self, live_slugs: &BTreeSet<String>) -> Result<bool, StoreError> {
        self.mutate_wt_state(|state| {
            let edges = array_mut(state, "edges");
            let previous = edges.len();
            edges.retain(|edge| {
                edge.get("from")
                    .and_then(Value::as_str)
                    .is_some_and(|slug| live_slugs.contains(slug))
                    && edge
                        .get("to")
                        .and_then(Value::as_str)
                        .is_some_and(|slug| live_slugs.contains(slug))
            });
            let changed = previous != edges.len();
            Ok((changed, changed))
        })
    }

    pub fn toggle_global_automations_paused(&mut self, now_ms: i64) -> Result<bool, StoreError> {
        Ok(self
            .toggle_global_automations_paused_seen(None, now_ms)?
            .applied())
    }

    /// Flip the global pause as it reads at `now_ms` (a lapsed end time reads
    /// as running). With `seen`, refuse unless it still reads `seen`; the
    /// compare and the write share one transaction. Either way the end time
    /// and exceptions go: a pause set here is indefinite and holds everything.
    pub fn toggle_global_automations_paused_seen(
        &mut self,
        seen: Option<bool>,
        now_ms: i64,
    ) -> Result<SeenToggle, StoreError> {
        self.mutate_wt_state(|state| {
            let current = stored_global_pause(state).active(now_ms);
            if let Some(stale) = SeenToggle::stale(current, seen) {
                return Ok((stale, false));
            }
            write_global_pause(state, &wt_core::GlobalPause::toggled(!current));
            Ok((SeenToggle::Set(!current), true))
        })
    }

    /// Pause all automations, replacing any pause already set.
    pub fn pause_global_automations(
        &mut self,
        pause: &wt_core::GlobalPause,
    ) -> Result<(), StoreError> {
        self.mutate_wt_state(|state| {
            write_global_pause(state, pause);
            Ok(((), true))
        })
    }

    /// End the global pause, its end time and exceptions with it. Returns
    /// whether it still held anything at `now_ms`.
    pub fn resume_global_automations(&mut self, now_ms: i64) -> Result<bool, StoreError> {
        self.mutate_wt_state(|state| {
            let pause = stored_global_pause(state);
            let changed = pause != wt_core::GlobalPause::default();
            if changed {
                write_global_pause(state, &wt_core::GlobalPause::default());
            }
            Ok((pause.active(now_ms), changed))
        })
    }

    pub fn toggle_slug_automations_paused(&mut self, slug: &str) -> Result<bool, StoreError> {
        Ok(self
            .toggle_slug_automations_paused_seen(slug, None)?
            .applied())
    }

    /// Flip one worktree's pause flag, refusing a `seen` value that no longer
    /// matches inside the same transaction.
    pub fn toggle_slug_automations_paused_seen(
        &mut self,
        slug: &str,
        seen: Option<bool>,
    ) -> Result<SeenToggle, StoreError> {
        self.mutate_wt_state(|state| {
            let current = slug_automations_paused(state, slug);
            if let Some(stale) = SeenToggle::stale(current, seen) {
                return Ok((stale, false));
            }
            set_slug_automations_paused(state, slug, !current);
            Ok((SeenToggle::Set(!current), true))
        })
    }

    pub fn toggle_stack_automations_paused(
        &mut self,
        stack_id: &str,
        member_slugs: &[String],
    ) -> Result<bool, StoreError> {
        Ok(self
            .toggle_stack_automations_paused_seen(stack_id, member_slugs, None)?
            .applied())
    }

    /// Pause or resume a whole stack: the stack marker and every member land on
    /// one state in one transaction. With `seen = Some((row, flag))`, the
    /// target is `!flag` and the write is refused unless `row`'s own flag still
    /// reads `flag`. Without it, the stack marker decides the flip.
    ///
    /// Both are kept because a stack's ID is its root branch: the marker covers
    /// members added later, the flags those left when the root lands and the
    /// ID changes.
    pub fn toggle_stack_automations_paused_seen(
        &mut self,
        stack_id: &str,
        member_slugs: &[String],
        seen: Option<(&str, bool)>,
    ) -> Result<SeenToggle, StoreError> {
        self.mutate_wt_state(|state| {
            let paused = match seen {
                Some((row, seen)) => {
                    let current = slug_automations_paused(state, row);
                    if let Some(stale) = SeenToggle::stale(current, Some(seen)) {
                        return Ok((stale, false));
                    }
                    !seen
                }
                None => !array_mut(state, "pausedStacks")
                    .iter()
                    .any(|id| id.as_str() == Some(stack_id)),
            };
            let paused_stacks = array_mut(state, "pausedStacks");
            paused_stacks.retain(|id| id.as_str() != Some(stack_id));
            if paused {
                paused_stacks.push(json!(stack_id));
            }
            for slug in member_slugs {
                set_slug_automations_paused(state, slug, paused);
            }
            Ok((SeenToggle::Set(paused), true))
        })
    }

    pub fn toggle_removed_automations_paused(
        &mut self,
        slug: &str,
    ) -> Result<Option<bool>, StoreError> {
        Ok(self
            .toggle_removed_automations_paused_seen(slug, None)?
            .map(SeenToggle::applied))
    }

    /// Flip a removed worktree's pause flag, refusing a `seen` value that no
    /// longer matches inside the same transaction. `None` when the slug has
    /// no removed record. A removed worktree can still have a fire to come: a
    /// run that needs no checkout outlives it.
    pub fn toggle_removed_automations_paused_seen(
        &mut self,
        slug: &str,
        seen: Option<bool>,
    ) -> Result<Option<SeenToggle>, StoreError> {
        self.mutate_wt_state(|state| {
            let Some(entry) = array_mut(state, "removed")
                .iter_mut()
                .find(|entry| entry.get("slug").and_then(Value::as_str) == Some(slug))
            else {
                return Ok((None, false));
            };
            let current = entry.get("automationsPaused").and_then(Value::as_bool) == Some(true);
            if let Some(stale) = SeenToggle::stale(current, seen) {
                return Ok((Some(stale), false));
            }
            if current {
                if let Some(object) = entry.as_object_mut() {
                    object.remove("automationsPaused");
                }
            } else {
                entry["automationsPaused"] = Value::Bool(true);
            }
            Ok((Some(SeenToggle::Set(!current)), true))
        })
    }

    pub fn toggle_section_folded(&mut self, section_key: &str) -> Result<bool, StoreError> {
        self.mutate_wt_state(|state| {
            let folded = array_mut(state, "foldedSections");
            let is_folded = folded.iter().any(|key| key.as_str() == Some(section_key));
            if is_folded {
                folded.retain(|key| key.as_str() != Some(section_key));
            } else {
                folded.push(json!(section_key));
            }
            Ok((!is_folded, true))
        })
    }

    pub fn set_section_folded(
        &mut self,
        section_key: &str,
        folded: bool,
    ) -> Result<bool, StoreError> {
        self.mutate_wt_state(|state| Ok((folded, fold_section(state, section_key, folded))))
    }

    /// Set rows aside for later, or bring them back. Only the board reads
    /// the mark: it lists a marked row in its own view instead of in the
    /// row's section, which stays stored as it was. Returns the keys whose
    /// mark changed.
    pub fn set_worktrees_later(
        &mut self,
        keys: &[String],
        later: bool,
    ) -> Result<Vec<String>, StoreError> {
        self.mutate_wt_state(|state| {
            let mut changed = Vec::new();
            for key in keys {
                let collection = layout_collection(key);
                if (state[collection][key][LATER] == true) == later {
                    continue;
                }
                let layout = object_entry(object_mut(state, collection), key);
                if later {
                    layout.insert(LATER.to_owned(), Value::Bool(true));
                } else {
                    layout.remove(LATER);
                }
                changed.push(key.clone());
            }
            let mutated = !changed.is_empty();
            Ok((changed, mutated))
        })
    }

    /// Leave a note for `slug`'s agent. Returns it as stored, or `None` for
    /// an empty one.
    pub fn add_worktree_note(
        &mut self,
        slug: &str,
        text: &str,
        at_ms: i64,
    ) -> Result<Option<wt_core::WorktreeNote>, StoreError> {
        let text = text.trim();
        if text.is_empty() {
            return Ok(None);
        }
        self.mutate_wt_state(|state| {
            let mut notes = wt_core::stored_notes(&state["slugs"][slug]);
            // The time names the note; two written in one millisecond differ.
            let mut id = at_ms;
            while notes.iter().any(|note| note.id == id.to_string()) {
                id += 1;
            }
            let note = wt_core::WorktreeNote {
                id: id.to_string(),
                text: text.to_owned(),
                at: at_ms,
            };
            notes.push(note.clone());
            object_entry(object_mut(state, "slugs"), slug)
                .insert(wt_core::WORKTREE_NOTES.to_owned(), json!(notes));
            Ok((Some(note), true))
        })
    }

    /// Drop the notes `ids` name from `slug`'s inbox: delivered, or deleted
    /// by the person. Returns how many it dropped and how many still wait.
    pub fn remove_worktree_notes(
        &mut self,
        slug: &str,
        ids: &[String],
    ) -> Result<(usize, usize), StoreError> {
        self.mutate_wt_state(|state| {
            let mut notes = wt_core::stored_notes(&state["slugs"][slug]);
            let before = notes.len();
            notes.retain(|note| !ids.contains(&note.id));
            let dropped = before - notes.len();
            if dropped > 0 {
                let entry = object_entry(object_mut(state, "slugs"), slug);
                if notes.is_empty() {
                    entry.remove(wt_core::WORKTREE_NOTES);
                } else {
                    entry.insert(wt_core::WORKTREE_NOTES.to_owned(), json!(notes));
                }
            }
            Ok(((dropped, notes.len()), dropped > 0))
        })
    }

    pub fn record_slug_created(&mut self, slug: &str, at: &str) -> Result<bool, StoreError> {
        let began = parse_timestamp_ms(at).unwrap_or_else(crate::store::now_ms);
        self.record_slug_created_since(slug, at, began)
    }

    /// Record a finished creation that began at `began_ms`. The history's
    /// `created` event is dated then, not now: the row is in the Git
    /// inventory while its checkout is still being prepared, and a status
    /// write, an automation fire or an observation made in that window
    /// belongs to this incarnation, after its creation.
    pub fn record_slug_created_since(
        &mut self,
        slug: &str,
        at: &str,
        began_ms: i64,
    ) -> Result<bool, StoreError> {
        self.mutate_wt_state_logged(|state, log| {
            let mut entry = slug_entry(state, slug);
            if entry.get("createdAt").and_then(Value::as_str).is_some() {
                return Ok((false, false));
            }
            entry.insert("createdAt".to_owned(), json!(at));
            let base = entry
                .get("baseBranch")
                .and_then(Value::as_str)
                .map(str::to_owned);
            object_mut(state, "slugs").insert(slug.to_owned(), Value::Object(entry));
            log.best_effort(|log| {
                log.append_created(slug, began_ms.min(crate::store::now_ms()), base, at)
            });
            Ok((true, true))
        })
    }

    pub fn record_removed_worktrees(
        &mut self,
        incoming: &[RemovedWorktree],
        now_ms: i64,
    ) -> Result<(), StoreError> {
        if incoming.is_empty() {
            return Ok(());
        }
        self.mutate_wt_state_logged(|state, log| {
            let current_slugs = state
                .get("slugs")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let mut by_slug: std::collections::BTreeMap<String, Value> =
                array_mut(state, "removed")
                    .iter()
                    .filter_map(|entry| {
                        Some((entry.get("slug")?.as_str()?.to_owned(), entry.clone()))
                    })
                    .collect();
            for incoming in incoming {
                let mut next = by_slug
                    .get(&incoming.slug)
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                let previous = by_slug.get(&incoming.slug);
                next.insert("slug".to_owned(), json!(incoming.slug));
                next.insert("branch".to_owned(), json!(incoming.branch));
                next.insert("removedAt".to_owned(), json!(incoming.removed_at));
                // The ID it held, so history still names it that way after
                // the ID is retired.
                if let Some(id) = crate::stored_worktree_id(state, &incoming.slug) {
                    next.insert("id".to_owned(), json!(id));
                }
                merge_optional(
                    &mut next,
                    "work",
                    &incoming.work,
                    || {
                        current_slugs
                            .get(&incoming.slug)
                            .and_then(|slug| slug.get("work"))
                            .cloned()
                    },
                    previous,
                );
                // A live slug entry is authoritative: unpausing removes its
                // flag, so absence there means "not paused", not "unknown".
                let paused = incoming
                    .automations_paused
                    .or_else(|| {
                        current_slugs.get(&incoming.slug).map(|slug| {
                            slug.get("automationsPaused").and_then(Value::as_bool) == Some(true)
                        })
                    })
                    .or_else(|| {
                        previous
                            .and_then(|prev| prev.get("automationsPaused"))?
                            .as_bool()
                    });
                match paused {
                    Some(true) => {
                        next.insert("automationsPaused".to_owned(), Value::Bool(true));
                    }
                    Some(false) => {
                        next.remove("automationsPaused");
                    }
                    None => {}
                }
                for (key, value) in &incoming.extra {
                    // What the row owes belongs to the record in the store:
                    // a caller's copy of it may predate a check or a step
                    // closed there since.
                    if !crate::owed::REMOVED_OWNED.contains(&key.as_str()) {
                        next.insert(key.clone(), value.clone());
                    }
                }
                // An earlier removal of this slug does not name this one.
                if !incoming.extra.contains_key(wt_core::RemovedBy::KEY) {
                    next.remove(wt_core::RemovedBy::KEY);
                }
                // These values can change while a removal confirmation or
                // detached worker is pending. Refresh them from the current
                // slug state in the same transaction as the history insert,
                // so a stale presentation snapshot cannot undo a newer edit.
                if let Some(title) = current_slugs
                    .get(&incoming.slug)
                    .and_then(|slug| slug.get("manualTitle"))
                    .and_then(Value::as_str)
                    .filter(|title| !title.trim().is_empty())
                {
                    next.insert("title".to_owned(), Value::String(title.to_owned()));
                }
                if let Some(current_slug) = current_slugs.get(&incoming.slug) {
                    match current_slug.get("issueId").and_then(Value::as_str) {
                        Some(issue_id) => {
                            next.insert("issueId".to_owned(), Value::String(issue_id.to_owned()));
                        }
                        None => {
                            // The live override was cleared after dispatch.
                            // Let history resolve an issue from the slug.
                            next.remove("issueId");
                        }
                    }
                }
                if let Some(current_slug) = current_slugs.get(&incoming.slug) {
                    if let Some(github_issue) = current_slug.get("githubIssue") {
                        next.insert("githubIssue".to_owned(), github_issue.clone());
                    } else {
                        next.remove("githubIssue");
                    }
                }
                // The removal's own verdict says base at most; the history
                // knows whether the work had reached production.
                if log.landed_in_production(&incoming.slug).unwrap_or(false) {
                    next.insert(crate::owed::LANDED_ON.to_owned(), json!("production"));
                }
                // A removal can be recorded again while it is confirmed;
                // it is one event.
                log.best_effort(|log| {
                    log_incarnation(log, state, &incoming.slug)?;
                    if log.removed(&incoming.slug)? {
                        return Ok(());
                    }
                    let landed =
                        serde_json::from_value::<RemovedWorktree>(Value::Object(next.clone()))
                            .is_ok_and(|entry| is_merged_removal(&entry));
                    let by = incoming
                        .extra
                        .get(wt_core::RemovedBy::KEY)
                        .and_then(|by| serde_json::from_value(by.clone()).ok());
                    log.append(&incoming.slug, &WorktreeEventKind::Removed { landed, by })
                });
                crate::owed::settle_removed_checks(
                    &mut next,
                    previous.filter(|_| incoming.work.is_none()),
                );
                crate::owed::move_to_removed(state, &mut next);
                by_slug.insert(incoming.slug.clone(), Value::Object(next));
            }
            let cutoff = now_ms.saturating_sub(REMOVED_MAX_AGE_MS);
            let mut removed: Vec<Value> = by_slug
                .into_values()
                .filter(|entry| {
                    entry
                        .get("removedAt")
                        .and_then(Value::as_str)
                        .and_then(parse_timestamp_ms)
                        .is_some_and(|removed_at| removed_at >= cutoff)
                })
                .collect();
            removed.sort_by(|a, b| {
                b.get("removedAt")
                    .and_then(Value::as_str)
                    .cmp(&a.get("removedAt").and_then(Value::as_str))
            });
            removed.truncate(REMOVED_MAX_ENTRIES);
            state["removed"] = Value::Array(removed);
            // A removed slug's port reservation would otherwise block every
            // later claim for it, and slug entries outlive their worktrees.
            if let Some(slugs) = state.get_mut("slugs").and_then(Value::as_object_mut) {
                for incoming in incoming {
                    if let Some(entry) =
                        slugs.get_mut(&incoming.slug).and_then(Value::as_object_mut)
                    {
                        entry.remove("devPort");
                    }
                }
            }
            Ok(((), true))
        })
    }

    pub fn clear_removed_worktree(&mut self, slug: &str) -> Result<bool, StoreError> {
        self.mutate_wt_state(|state| {
            let removed = array_mut(state, "removed");
            let previous = removed.len();
            removed.retain(|entry| entry.get("slug").and_then(Value::as_str) != Some(slug));
            let changed = removed.len() != previous;
            Ok((changed, changed))
        })
    }

    /// Record the outcome of a post-merge check owed by a removed row, as
    /// builds before per-stage checks did: one outcome for the row. Only a
    /// retained row that still owes a check is written; its removal record
    /// is otherwise left exactly as it was.
    ///
    /// A verified outcome closes the earliest stage's check, and is written
    /// as the row's status once no check remains. A dropped outcome drops
    /// every check. Any other outcome becomes the row's status and leaves
    /// its checks owed. Prefer [`Store::close_removed_checks`], which names
    /// the stages and records the evidence.
    pub fn settle_removed_verification(
        &mut self,
        slug: &str,
        outcome: &WorkStatusRecord,
    ) -> Result<RemovedSettle, StoreError> {
        let targets = match outcome.state.as_str() {
            "verified" => crate::CheckTargets::Earliest,
            "dropped" => crate::CheckTargets::All,
            _ => crate::CheckTargets::Stages(Vec::new()),
        };
        let closed = self.settle_removed(slug, &targets, outcome, None)?;
        Ok(match closed {
            crate::RemovedChecksClosed::Missing => RemovedSettle::Missing,
            crate::RemovedChecksClosed::NotOwed => RemovedSettle::NotOwed,
            crate::RemovedChecksClosed::Closed { closed, .. } => RemovedSettle::Settled {
                verify_after_merge: closed.into_iter().next().map(|(_, check)| check.steps),
            },
        })
    }

    /// Record that these removals (slug, removedAt) have since reached
    /// production. Returns whether any record changed.
    pub fn record_removed_production_landings(
        &mut self,
        landed: &[(String, String)],
    ) -> Result<bool, StoreError> {
        self.mutate_wt_state(|state| {
            let mut changed = false;
            for entry in array_mut(state, "removed").iter_mut() {
                let matches = landed.iter().any(|(slug, removed_at)| {
                    entry.get("slug").and_then(Value::as_str) == Some(slug)
                        && entry.get("removedAt").and_then(Value::as_str) == Some(removed_at)
                });
                if matches && entry.get("landedOn").and_then(Value::as_str) != Some("production") {
                    entry["landedOn"] = json!("production");
                    changed = true;
                }
            }
            Ok((changed, changed))
        })
    }

    /// Restore a removed-history row after a failed restore attempt, without
    /// replacing a newer removal record written for the same slug.
    pub fn restore_removed_worktree_if_absent(
        &mut self,
        slug: &str,
        entry: &RemovedWorktree,
    ) -> Result<bool, StoreError> {
        if entry.slug != slug {
            return Ok(false);
        }
        let value = serde_json::to_value(entry)?;
        let now_ms = time::OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000;
        let cutoff = i64::try_from(now_ms)
            .unwrap_or(i64::MAX)
            .saturating_sub(REMOVED_MAX_AGE_MS);
        self.mutate_wt_state(|state| {
            let removed = array_mut(state, "removed");
            if removed
                .iter()
                .any(|existing| existing.get("slug").and_then(Value::as_str) == Some(slug))
            {
                return Ok((false, false));
            }
            removed.push(value);
            removed.retain(|candidate| {
                candidate
                    .get("removedAt")
                    .and_then(Value::as_str)
                    .and_then(parse_timestamp_ms)
                    .is_some_and(|removed_at| removed_at >= cutoff)
            });
            removed.sort_by(|left, right| {
                right
                    .get("removedAt")
                    .and_then(Value::as_str)
                    .cmp(&left.get("removedAt").and_then(Value::as_str))
            });
            removed.truncate(REMOVED_MAX_ENTRIES);
            Ok((true, true))
        })
    }
}

pub fn is_merged_removal(entry: &RemovedWorktree) -> bool {
    match entry.extra.get("landedOnAtRemoval") {
        Some(proof) => matches!(proof.as_str(), Some("base" | "production")),
        // Older records predate revision-specific proof. Preserve their
        // historical classification, but never override an explicit verdict.
        None => {
            entry.extra.get("prState").and_then(Value::as_str) == Some("MERGED")
                || entry.extra.get("gitState").and_then(Value::as_str) == Some("merged")
        }
    }
}

/// Outcome of [`Store::settle_removed_verification`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RemovedSettle {
    /// No retained removal record has this slug.
    Missing,
    /// The record owes no post-merge check, so nothing was written.
    NotOwed,
    /// The owed check was settled; these were its steps.
    Settled { verify_after_merge: Option<String> },
}

/// Whether a removed row still had an outstanding post-merge check. This is
/// independent of whether the branch landed; absence of a status remains
/// unknown rather than being interpreted as an obligation.
pub fn verification_owed_at_removal(entry: &RemovedWorktree) -> bool {
    !entry.open_checks().is_empty()
}

/// Set a section's fold flag. Returns whether the state changed.
pub(crate) fn fold_section(state: &mut WtState, section_key: &str, folded: bool) -> bool {
    let keys = array_mut(state, "foldedSections");
    let current = keys.iter().any(|key| key.as_str() == Some(section_key));
    if current == folded {
        return false;
    }
    if folded {
        keys.push(json!(section_key));
    } else {
        keys.retain(|key| key.as_str() != Some(section_key));
    }
    true
}

/// Return a section's rows to the end of the Inbox and forget the section.
/// Returns the number of rows moved and whether the state changed.
fn remove_section_from(state: &mut WtState, name: &str) -> (usize, bool) {
    let local = layout_refs_for_section(state, name)
        .into_iter()
        .filter(|(remote, _, _)| !remote)
        .collect::<Vec<_>>();
    let remote = layout_refs_for_section(state, name)
        .into_iter()
        .filter(|(remote, _, _)| *remote)
        .collect::<Vec<_>>();
    let order_has = array_mut(state, "sectionsOrder")
        .iter()
        .any(|section| section.as_str() == Some(name));
    if local.is_empty() && remote.is_empty() && !order_has {
        return (0, false);
    }
    let mut order = max_layout_order(state, None).map_or(0.0, |max| max + 1.0);
    // In the order they had in the section: a row never ordered first.
    let mut rows: Vec<_> = local.iter().chain(remote.iter()).collect();
    rows.sort_by(|a, b| {
        let (a, b) = (stored_order(state, &a.1), stored_order(state, &b.1));
        match (a, b) {
            (Some(a), Some(b)) => a.total_cmp(&b),
            (a, b) => a.is_some().cmp(&b.is_some()),
        }
    });
    for (is_remote, key, _) in rows {
        let collection = if *is_remote { "remoteLayouts" } else { "slugs" };
        if let Some(layout) = state
            .get_mut(collection)
            .and_then(Value::as_object_mut)
            .and_then(|map| map.get_mut(key))
            .and_then(Value::as_object_mut)
        {
            layout.insert("section".to_owned(), Value::Null);
            // A row at its creation position goes on following the row it
            // was created after, which moves with it.
            if layout.contains_key("creationAfter")
                && !layout.get("order").is_some_and(Value::is_number)
            {
                continue;
            }
            layout.insert("order".to_owned(), number(order));
            order += 1.0;
        }
    }
    array_mut(state, "foldedSections").retain(|key| key.as_str() != Some(name));
    array_mut(state, "sectionsOrder").retain(|key| key.as_str() != Some(name));
    object_mut(state, SECTIONS_USED).remove(name);
    (local.len() + remote.len(), true)
}

/// File each key at the end of `section` unless it is already there. Returns
/// the keys that moved.
pub(crate) fn move_to_section(
    state: &mut WtState,
    keys: &[String],
    section: Option<&str>,
) -> Vec<String> {
    let mut changed = Vec::new();
    for key in keys {
        let collection = if key.starts_with("@remote/") {
            "remoteLayouts"
        } else {
            "slugs"
        };
        let mut layout = state[collection][key]
            .as_object()
            .cloned()
            .unwrap_or_default();
        if layout.get("section").and_then(Value::as_str) == section {
            continue;
        }
        release_followers(state, key);
        if let Some(section) = section {
            ensure_section(state, section);
        }
        let order = max_layout_order(state, section).map_or(0.0, |max| max + 1.0);
        layout.insert(
            "section".to_owned(),
            section.map_or(Value::Null, |s| json!(s)),
        );
        layout.insert("order".to_owned(), number(order));
        layout.remove(UNIT_IDENTITY);
        layout.remove(UNFILED);
        object_mut(state, collection).insert(key.clone(), Value::Object(layout));
        changed.push(key.clone());
    }
    changed
}

fn slug_automations_paused(state: &Value, slug: &str) -> bool {
    state
        .get("slugs")
        .and_then(|slugs| slugs.get(slug))
        .and_then(|entry| entry.get("automationsPaused"))
        .and_then(Value::as_bool)
        == Some(true)
}

fn set_slug_automations_paused(state: &mut Value, slug: &str, paused: bool) {
    let mut entry = slug_entry(state, slug);
    if paused {
        entry.insert("automationsPaused".to_owned(), Value::Bool(true));
    } else {
        entry.remove("automationsPaused");
    }
    object_mut(state, "slugs").insert(slug.to_owned(), Value::Object(entry));
}

const PAUSED_UNTIL: &str = "automationsPausedUntil";
const PAUSED_EXCEPT: &str = "automationsPausedExcept";

/// The global pause as stored. Ask it whether it holds at a time
/// ([`wt_core::GlobalPause::active`]); the stored flag alone outlives its
/// end time.
pub fn stored_global_pause(state: &Value) -> wt_core::GlobalPause {
    wt_core::GlobalPause {
        paused: state["automationsPaused"].as_bool() == Some(true),
        until_ms: state[PAUSED_UNTIL].as_i64(),
        except: state[PAUSED_EXCEPT]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect(),
    }
}

fn write_global_pause(state: &mut Value, pause: &wt_core::GlobalPause) {
    state["automationsPaused"] = json!(pause.paused);
    let Some(object) = state.as_object_mut() else {
        return;
    };
    match pause.until_ms.filter(|_| pause.paused) {
        Some(until) => object.insert(PAUSED_UNTIL.to_owned(), json!(until)),
        None => object.remove(PAUSED_UNTIL),
    };
    if pause.paused && !pause.except.is_empty() {
        object.insert(PAUSED_EXCEPT.to_owned(), json!(pause.except));
    } else {
        object.remove(PAUSED_EXCEPT);
    }
}

/// Events a rule may hold undispatched; a burst beyond this keeps the newest.
const MCP_PENDING_MAX: usize = 200;
/// Days of filtered-event counts an `mcp.event` rule keeps.
const MCP_FILTERED_DAYS: usize = 7;
const MCP_PENDING_MAX_AGE_MS: i64 = 7 * 24 * 3_600_000;

/// Drop the notes of `rule`'s follows that `gone` names by their id.
fn forget_mcp_follow_notes(state: &mut Value, rule: &str, gone: impl Fn(&str) -> bool) {
    let Some(rules) = state
        .get_mut("mcpFollowNotes")
        .and_then(Value::as_object_mut)
    else {
        return;
    };
    if let Some(notes) = rules.get_mut(rule).and_then(Value::as_object_mut) {
        notes.retain(|id, _| !gone(id));
        if notes.is_empty() {
            rules.remove(rule);
        }
    }
}

/// A worktree that is gone follows nothing.
fn forget_mcp_follows(state: &mut Value, owner: &str) {
    let rules = state["mcpFollowNotes"]
        .as_object()
        .map(|rules| rules.keys().cloned().collect::<Vec<_>>())
        .unwrap_or_default();
    let mine = format!("{owner} ");
    for rule in rules {
        forget_mcp_follow_notes(state, &rule, |id| id.starts_with(&mine));
    }
    if let Some(rules) = state.get_mut("mcpFollows").and_then(Value::as_object_mut) {
        for follows in rules.values_mut() {
            if let Some(follows) = follows.as_array_mut() {
                follows.retain(|follow| follow["owner"].as_str() != Some(owner));
            }
        }
        rules.retain(|_, follows| {
            follows
                .as_array()
                .is_some_and(|follows| !follows.is_empty())
        });
    }
    // Nor is it owed what was waiting for it: a later worktree of the same
    // name must not be handed another's thread.
    for entry in state
        .get_mut("mcpEvents")
        .and_then(Value::as_object_mut)
        .into_iter()
        .flat_map(|rules| rules.values_mut())
    {
        if let Some(pending) = entry.get_mut("pending").and_then(Value::as_array_mut) {
            pending.retain(|event| event["follower"].as_str() != Some(owner));
        }
    }
}

pub(crate) fn object_mut<'a>(state: &'a mut Value, key: &str) -> &'a mut Map<String, Value> {
    if !state.get(key).is_some_and(Value::is_object) {
        state[key] = Value::Object(Map::new());
    }
    state[key]
        .as_object_mut()
        .expect("object shape established")
}

fn object_entry<'a>(map: &'a mut Map<String, Value>, key: &str) -> &'a mut Map<String, Value> {
    let value = map.entry(key).or_insert_with(|| Value::Object(Map::new()));
    if !value.is_object() {
        *value = Value::Object(Map::new());
    }
    value.as_object_mut().expect("object shape established")
}

pub(crate) fn array_mut<'a>(state: &'a mut Value, key: &str) -> &'a mut Vec<Value> {
    if !state.get(key).is_some_and(Value::is_array) {
        state[key] = Value::Array(Vec::new());
    }
    state[key].as_array_mut().expect("array shape established")
}

pub(crate) fn has_slug(state: &Value, slug: &str) -> bool {
    state
        .get("slugs")
        .and_then(|slugs| slugs.get(slug))
        .is_some()
}

pub(crate) fn slug_entry(state: &Value, slug: &str) -> Map<String, Value> {
    let mut entry = state
        .get("slugs")
        .and_then(|slugs| slugs.get(slug))
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    entry.entry("section").or_insert(Value::Null);
    entry.entry("order").or_insert(json!(0));
    entry
}

fn all_layouts(state: &Value) -> impl Iterator<Item = &Value> {
    state
        .get("slugs")
        .and_then(Value::as_object)
        .into_iter()
        .flat_map(|slugs| slugs.values())
        .chain(
            state
                .get("remoteLayouts")
                .and_then(Value::as_object)
                .into_iter()
                .flat_map(|layouts| layouts.values()),
        )
}

fn ensure_section(state: &mut Value, section: &str) {
    let order = array_mut(state, "sectionsOrder");
    if !order.iter().any(|name| name.as_str() == Some(section)) {
        order.push(json!(section));
    }
    use_section(state, section, crate::store::now_ms());
}

/// When a section last held a row or took one in, if recorded.
pub fn section_last_used(state: &Value, name: &str) -> Option<i64> {
    state[SECTIONS_USED][name].as_i64()
}

/// Record that a row was filed in `section` now, and forget sections left
/// unused too long.
fn use_section(state: &mut Value, section: &str, now_ms: i64) {
    object_mut(state, SECTIONS_USED).insert(section.to_owned(), json!(now_ms));
    forget_unused_sections(state, now_ms);
}

/// A section rows are filed in is in use now. One no row is filed in keeps
/// the time it was last used (from now, for one recorded before times were
/// kept) and is forgotten once unused for `SECTION_MEMORY_MS`, or when more
/// than `REMEMBERED_SECTIONS_MAX` newer ones are remembered. Forgetting
/// drops only its name, order and fold: no row is filed in it.
pub(crate) fn forget_unused_sections(state: &mut Value, now_ms: i64) {
    let filed: BTreeSet<String> = all_layouts(state)
        .filter_map(|layout| layout["section"].as_str())
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
        .collect();
    let mut unused: Vec<(i64, String)> = Vec::new();
    for name in sections_order(state) {
        if name.starts_with('\0') {
            continue;
        }
        let used = if filed.contains(&name) {
            None
        } else {
            state[SECTIONS_USED][&name].as_i64()
        };
        let used = used.unwrap_or_else(|| {
            object_mut(state, SECTIONS_USED).insert(name.clone(), json!(now_ms));
            now_ms
        });
        if !filed.contains(&name) {
            unused.push((used, name));
        }
    }
    unused.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    let forget: BTreeSet<String> = unused
        .into_iter()
        .enumerate()
        .filter(|(rank, (used, _))| {
            *rank >= REMEMBERED_SECTIONS_MAX || now_ms.saturating_sub(*used) > SECTION_MEMORY_MS
        })
        .map(|(_, (_, name))| name)
        .collect();
    let gone = |entry: &Value| entry.as_str().is_some_and(|name| forget.contains(name));
    array_mut(state, "sectionsOrder").retain(|entry| !gone(entry));
    array_mut(state, "foldedSections").retain(|entry| !gone(entry));
    let kept: BTreeSet<String> = sections_order(state).into_iter().collect();
    object_mut(state, SECTIONS_USED).retain(|name, _| kept.contains(name));
}

/// Why a reorder was refused: the stored layout is not the one the caller
/// was shown. Nothing was written.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum LayoutChanged {
    /// This row is no longer filed in the section it was shown in.
    Filed(String),
    /// These two are stored in the opposite order, first as shown.
    Order(String, String),
    /// This named section is no longer stored.
    Section(String),
}

fn layout_collection(key: &str) -> &'static str {
    if key.starts_with("@remote/") {
        "remoteLayouts"
    } else {
        "slugs"
    }
}

/// The named section a row is filed in; `None` is the Inbox.
fn stored_section<'a>(state: &'a Value, key: &str) -> Option<&'a str> {
    state[layout_collection(key)][key]["section"]
        .as_str()
        .filter(|name| !name.is_empty())
}

fn stored_order(state: &Value, key: &str) -> Option<f64> {
    state[layout_collection(key)][key]["order"].as_f64()
}

fn set_layout_order(state: &mut Value, key: &str, order: f64) {
    let collection = layout_collection(key);
    let mut entry = state[collection][key]
        .as_object()
        .cloned()
        .unwrap_or_default();
    entry.insert("order".to_owned(), number(order));
    entry.remove(UNIT_IDENTITY);
    object_mut(state, collection).insert(key.to_owned(), Value::Object(entry));
}

fn sections_order(state: &Value) -> Vec<String> {
    state["sectionsOrder"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect()
}

/// One unit of a section as its caller was shown it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ShownUnit {
    /// The row that carries the unit's stored order.
    pub key: String,
    /// What the board sorts by before the stored order: the unit's status
    /// under status sort, one value for every unit under manual sort.
    pub band: u8,
    /// Drawn behind the unit it was created after instead of by its band
    /// and order. A reorder leaves it without an order and restates which
    /// unit it follows. The caller's board can be behind a write that gave
    /// the unit an order, and then it is drawn by that.
    pub anchored: bool,
}

/// The units shown with what the store knows better than the board that
/// listed them: a unit with a stored order is drawn by it, whatever the
/// board still showed of its creation.
fn as_stored(state: &Value, drawn: &[ShownUnit]) -> Vec<ShownUnit> {
    drawn
        .iter()
        .map(|drawn| ShownUnit {
            anchored: drawn.anchored && stored_order(state, &drawn.key).is_none(),
            ..drawn.clone()
        })
        .collect()
}

/// How the rows of a unit crossing into a section meet the rows of their
/// stack drawn there.
#[derive(Clone, Copy, Debug, Default)]
pub struct Join<'a> {
    /// The rows drawn there that are drawn in one unit with the moving rows
    /// once they arrive: units stacked on them, which leave their place to
    /// join them, and the unit they are stacked on.
    pub rows: &'a [String],
    /// The unit drawn there that the moving unit is stacked on: the moving
    /// rows join it where it is drawn.
    pub onto: Option<&'a str>,
}

/// A section as its caller was shown it.
#[derive(Clone, Copy, Debug)]
pub struct ShownSection<'a> {
    /// The stored name; `None` is the Inbox.
    pub name: Option<&'a str>,
    /// Its units in the order drawn.
    pub drawn: &'a [ShownUnit],
}

/// Whether the stored layout of a section is the one shown: every unit
/// drawn is filed in it, and the stored orders of the units of `band` do
/// not fall along the order they were drawn in. Other bands are not
/// compared: a press moves within one, and a status that changed since the
/// look would refuse it for rows it does not touch. A unit never ordered is
/// drawn by what the store does not hold (its stack), so its place is not
/// compared.
fn check_shown(
    state: &Value,
    name: Option<&str>,
    drawn: &[ShownUnit],
    band: u8,
) -> Result<(), LayoutChanged> {
    if let Some(moved) = drawn
        .iter()
        .find(|drawn| stored_section(state, &drawn.key) != name)
    {
        return Err(LayoutChanged::Filed(moved.key.clone()));
    }
    let mut last: Option<(f64, &String)> = None;
    for drawn in drawn
        .iter()
        .filter(|drawn| drawn.band == band && !drawn.anchored)
    {
        let Some(order) = stored_order(state, &drawn.key) else {
            continue;
        };
        if let Some((earlier_order, earlier)) = last
            && order < earlier_order
        {
            return Err(LayoutChanged::Order(earlier.clone(), drawn.key.clone()));
        }
        last = Some((order, &drawn.key));
    }
    Ok(())
}

/// Exchange the stored orders of two units, when that alone moves one past
/// the other: every unit has an order of its own and no other unit's lies
/// between theirs. No other row is rewritten.
fn trade_orders(state: &mut Value, placed: &[&ShownUnit], unit: &str, past: &str) -> bool {
    let mut orders = Vec::with_capacity(placed.len());
    for drawn in placed {
        match stored_order(state, &drawn.key) {
            Some(order) => orders.push((order, drawn.key.as_str())),
            None => return false,
        }
    }
    orders.sort_by(|a, b| a.0.total_cmp(&b.0));
    if orders.windows(2).any(|pair| pair[0].0 >= pair[1].0) {
        return false;
    }
    let at = |key: &str| orders.iter().position(|(_, placed)| *placed == key);
    match (at(unit), at(past)) {
        (Some(unit_at), Some(past_at)) if unit_at.abs_diff(past_at) == 1 => {
            let (unit_order, past_order) = (orders[unit_at].0, orders[past_at].0);
            set_layout_order(state, unit, past_order);
            set_layout_order(state, past, unit_order);
            true
        }
        _ => false,
    }
}

/// One manual order for every unit of `placed`. The units of `band`, the
/// one the press is in and the one compared with the store, keep the order
/// they are listed in, which is how they are to be drawn. The other bands
/// were not compared: a status may have changed since the caller looked, or
/// another writer reordered them. They keep their stored order, with a unit
/// never ordered first, as the board draws it. Across bands, which the
/// board never draws against each other, the stored orders decide: a unit
/// never ordered, and `moved`, whose stored order is the place it left, go
/// where the ordered unit next to them in their band goes.
fn manual_order(
    state: &Value,
    placed: &[&ShownUnit],
    band: u8,
    moved: Option<&str>,
) -> Vec<String> {
    let mut bands: std::collections::BTreeMap<u8, Vec<(&str, Option<f64>)>> = Default::default();
    for drawn in placed {
        let order = stored_order(state, &drawn.key).filter(|_| moved != Some(drawn.key.as_str()));
        bands
            .entry(drawn.band)
            .or_default()
            .push((drawn.key.as_str(), order));
    }
    for (_, units) in bands.iter_mut().filter(|(other, _)| **other != band) {
        units.sort_by(|a, b| match (a.1, b.1) {
            (Some(a), Some(b)) => a.total_cmp(&b),
            (a, b) => a.is_some().cmp(&b.is_some()),
        });
    }
    // Each unit with the order it is merged by: its own, else that of the
    // next ordered unit of its band, else of the one before.
    let mut queues: Vec<std::collections::VecDeque<(&str, f64)>> = bands
        .into_values()
        .map(|band| {
            let mut next = None;
            let mut merged: Vec<(&str, Option<f64>)> = band
                .iter()
                .rev()
                .map(|&(key, order)| {
                    next = order.or(next);
                    (key, next)
                })
                .collect();
            merged.reverse();
            let mut before = None;
            merged
                .into_iter()
                .map(|(key, order)| {
                    before = order.or(before);
                    (key, before.unwrap_or(f64::NEG_INFINITY))
                })
                .collect()
        })
        .collect();
    let mut sequence = Vec::with_capacity(placed.len());
    while let Some(first) = queues
        .iter()
        .enumerate()
        .filter_map(|(band, queue)| Some((queue.front()?.1, band)))
        .min_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)))
        .map(|(_, band)| band)
    {
        if let Some((key, _)) = queues[first].pop_front() {
            sequence.push(key.to_owned());
        }
    }
    sequence
}

/// Where the row a new row was created after used to be, kept on the new
/// row once that row has left their section.
const CREATION_SLOT: &str = "creationSlot";

/// The name a row at its creation position sorts by among the rows created
/// after the same row, when it took the place of one that left.
const CREATION_AS: &str = "creationAs";

/// A unit identity longer than this is not extended: it starts again from
/// the stack's first branch.
const UNIT_IDENTITY_MAX: usize = 256;

/// The stored placement of a row that has one. Indexing would create it.
fn layout_mut<'a>(state: &'a mut Value, key: &str) -> Option<&'a mut Map<String, Value>> {
    state
        .get_mut(layout_collection(key))?
        .get_mut(key)?
        .as_object_mut()
}

/// What a removed stack root's unit sorted by among units never ordered,
/// kept on its record so that the place it held can still be found.
const UNIT_IDENTITY: &str = "unitIdentity";

/// Set on a worktree made with the board's `n` while nobody has filed it.
const UNFILED: &str = "unfiled";

/// Set on a row the board lists in its later view instead of in its section.
const LATER: &str = "later";

/// Call before `leaving` leaves its section or is forgotten. A row created
/// from the board and never ordered is drawn behind the row it was created
/// after. With that row gone it would be drawn first in the section, so
/// each such row takes what says where the leaving row was, and the board
/// goes on drawing it behind that place.
pub(crate) fn release_followers(state: &mut Value, leaving: &str) {
    let section = stored_section(state, leaving).map(str::to_owned);
    let left = state[layout_collection(leaving)][leaving].clone();
    let followers = created_after(state, leaving, section.as_deref());
    // A slot is one place and never holds another: a state that nested one
    // per generation of rows created after each other would be written
    // deeper than it can be read back.
    let flat = |from: &Value, key: &str| {
        let mut slot = json!({ "key": key, "order": from["order"].as_f64() });
        // The status status sort drew it by, and what its unit sorted by.
        for field in [UNIT_IDENTITY, "work"] {
            if let Some(value) = from.get(field) {
                slot[field] = value.clone();
            }
        }
        slot
    };
    let anchored = !left["order"].is_number() && left.get("creationAfter").is_some();
    for follower in followers {
        let collection = layout_collection(&follower);
        let Some(mut entry) = state[collection][&follower].as_object().cloned() else {
            continue;
        };
        if anchored {
            // The row that left was at its creation position itself: this
            // one is drawn in its place, behind what it followed and among
            // the rows created after that one where it sorted.
            entry.insert("creationAfter".to_owned(), left["creationAfter"].clone());
            match left.get(CREATION_SLOT).filter(|slot| slot.is_object()) {
                Some(slot) => {
                    let key = slot["key"].as_str().unwrap_or_default();
                    entry.insert(CREATION_SLOT.to_owned(), flat(slot, key))
                }
                None => entry.remove(CREATION_SLOT),
            };
            let sorted_as = left[CREATION_AS].as_str().unwrap_or(leaving);
            entry.insert(CREATION_AS.to_owned(), json!(sorted_as));
        } else {
            // Drawn by its order and status, which a remote row's host
            // knows and the controller does not. The slug may be given to a
            // new worktree, which this row was not created after: it names
            // no row any more, only where one was.
            let mut slot = flat(&left, leaving);
            if layout_collection(leaving) != "slugs" {
                slot.as_object_mut().map(|slot| slot.remove("work"));
            }
            entry.insert("creationAfter".to_owned(), Value::Null);
            entry.insert(CREATION_SLOT.to_owned(), slot);
            entry.remove(CREATION_AS);
        }
        object_mut(state, collection).insert(follower, Value::Object(entry));
    }
}

/// The branch a slug's record names, which is the slug's own where none is
/// recorded.
fn recorded_branch<'a>(state: &'a Value, slug: &'a str) -> &'a str {
    state["slugs"][slug][wt_core::RECORDED_BRANCH]
        .as_str()
        .unwrap_or(slug)
}

/// The rows of `section` at their creation position that were created after
/// `key`, local and remote.
fn created_after(state: &Value, key: &str, section: Option<&str>) -> Vec<String> {
    ["slugs", "remoteLayouts"]
        .into_iter()
        .filter_map(|collection| Some((collection, state[collection].as_object()?)))
        .flat_map(|(collection, layouts)| {
            layouts
                .iter()
                .filter(move |(other, _)| layout_collection(other) == collection)
        })
        .filter(|(other, layout)| {
            other.as_str() != key
                && layout["creationAfter"].as_str() == Some(key)
                && !layout["order"].is_number()
                && stored_section(state, other) == section
        })
        .map(|(other, _)| other.clone())
        .collect()
}

fn set_created_after(state: &mut Value, key: &str, after: &str) {
    if let Some(layout) = layout_mut(state, key) {
        layout.insert("creationAfter".to_owned(), json!(after));
        layout.remove(CREATION_SLOT);
        layout.remove(CREATION_AS);
    }
}

/// A removed row's stack is redrawn without it: call before the rows
/// stacked on it (`stacked`) are given its base, `base`. A section sorts and
/// moves a stack filed in it as one unit, at the place of its first row,
/// and a unit never ordered sorts by the first branch of its whole stack.
///
/// Removed from inside such a unit, the row leaves the unit where it is,
/// and the rows created after the removed row follow the row it was stacked
/// on. Removed as the first row, it leaves each row stacked on it a unit of
/// its own. They take its place in the order they were drawn in, and what
/// was created after any row of the unit stays behind all of them. Returns
/// whether anything was written.
fn keep_places_of_stack(state: &mut Value, removed: &str, base: &str, stacked: &[String]) -> bool {
    let section = stored_section(state, removed).map(str::to_owned);
    let section = section.as_deref();
    let on_branch = |state: &Value, branch: &str| {
        state["slugs"]
            .as_object()
            .into_iter()
            .flatten()
            .map(|(slug, _)| slug.as_str())
            .find(|slug| *slug != removed && recorded_branch(state, slug) == branch)
            .map(str::to_owned)
    };
    let set = |state: &mut Value, slug: &str, field: &str, value: Value| {
        if let Some(record) = layout_mut(state, slug) {
            record.insert(field.to_owned(), value);
        }
    };
    let below = on_branch(state, base);
    let following = created_after(state, removed, section);
    if let Some(below) = below
        .as_deref()
        .filter(|below| stored_section(state, below) == section)
    {
        for follower in &following {
            set_created_after(state, follower, below);
        }
        return !following.is_empty();
    }
    // What the removed row's unit sorted by: the first branch of its stack.
    let was = match state["slugs"][removed][UNIT_IDENTITY].as_str() {
        Some(kept) => kept.to_owned(),
        None => {
            let mut first = recorded_branch(state, removed).to_owned();
            let mut under = below.clone();
            // Bounded, so records that name each other end.
            for _ in 0..state["slugs"].as_object().map_or(0, Map::len) {
                let Some(slug) = under else { break };
                first = recorded_branch(state, &slug).to_owned();
                under = state["slugs"][&slug]["baseBranch"]
                    .as_str()
                    .and_then(|branch| on_branch(state, branch));
            }
            first
        }
    };
    // Every row stacked, however deep, on the removed one, with its path
    // from it: sorting by that keeps the rows in the order the board drew
    // the stack in, children by branch, and where the stack sorted.
    // A stack re-rooted over and over would grow it by a branch each time.
    let from = if was.len() > UNIT_IDENTITY_MAX {
        was.split('\0').next().unwrap_or_default()
    } else {
        was.as_str()
    };
    let mut paths: Vec<(String, String)> = stacked
        .iter()
        .map(|slug| {
            let path = format!("{from}\0{}", recorded_branch(state, slug));
            (slug.clone(), path)
        })
        .collect();
    let mut above: Vec<(String, String)> = Vec::new();
    while let Some((slug, path)) = paths.pop() {
        if above.iter().any(|(known, _)| *known == slug) {
            continue;
        }
        let branch = recorded_branch(state, &slug).to_owned();
        for (other, record) in state["slugs"].as_object().into_iter().flatten() {
            if other != removed && record["baseBranch"].as_str() == Some(&branch) {
                let path = format!("{path}\0{}", recorded_branch(state, other));
                paths.push((other.clone(), path));
            }
        }
        above.push((slug, path));
    }
    let mut written = false;
    // The first row of its whole stack: the rows left are stacks of their
    // own now, and those never ordered would sort by their own branches,
    // in whatever section they are filed.
    for (slug, path) in &above {
        if below.is_none() && !state["slugs"][slug]["order"].is_number() {
            set(state, slug, UNIT_IDENTITY, json!(path));
            written = true;
        }
    }
    // The rows stacked on it in its section, as the board drew them, and
    // the rest of what was its unit there.
    let mut stacked: Vec<(&String, &String)> = above
        .iter()
        .filter(|(slug, _)| stacked.contains(slug) && stored_section(state, slug) == section)
        .map(|(slug, path)| (slug, path))
        .collect();
    stacked.sort_by(|a, b| a.1.cmp(b.1));
    if stacked.is_empty() {
        if below.is_some() && !state["slugs"][removed]["order"].is_number() {
            set(state, removed, UNIT_IDENTITY, json!(was));
            written = true;
        }
        return written;
    }
    let in_unit = |state: &Value, slug: &str| {
        let mut at = slug.to_owned();
        for _ in 0..above.len() {
            if stacked.iter().any(|(first, _)| **first == at) {
                return true;
            }
            let Some(under) = state["slugs"][&at]["baseBranch"]
                .as_str()
                .and_then(|branch| on_branch(state, branch))
                .filter(|under| stored_section(state, under) == section)
            else {
                return false;
            };
            at = under;
        }
        false
    };
    let unit: Vec<&String> = above
        .iter()
        .map(|(slug, _)| slug)
        .filter(|slug| in_unit(state, slug))
        .collect();
    let mut following = following;
    for row in &unit {
        for follower in created_after(state, row, section) {
            if !unit.contains(&&follower) && !following.contains(&follower) {
                following.push(follower);
            }
        }
    }
    let order = state["slugs"][removed]["order"].clone();
    let anchored = !order.is_number() && state["slugs"][removed].get("creationAfter").is_some();
    if anchored {
        // At its creation position: each follows the one before, the first
        // where the removed row was, and what followed the unit the last.
        let mut after = removed.to_owned();
        for (slug, _) in &stacked {
            set(state, slug, "order", Value::Null);
            set_created_after(state, slug, &after);
            after = (*slug).clone();
        }
        for follower in &following {
            set_created_after(state, follower, &after);
        }
        set(state, removed, UNIT_IDENTITY, json!(was));
    } else {
        // Drawn by its order, or among the rows never ordered: each takes
        // that, and sorts by its path right behind where the unit sorted.
        // The removed row's place sorts behind them all, and what followed
        // the unit goes on following that.
        for (slug, path) in &stacked {
            set(state, slug, "order", order.clone());
            set(state, slug, UNIT_IDENTITY, json!(path));
            if let Some(record) = layout_mut(state, slug) {
                record.remove("creationAfter");
                record.remove(CREATION_SLOT);
                record.remove(CREATION_AS);
            }
        }
        for follower in &following {
            set_created_after(state, follower, removed);
        }
        set(
            state,
            removed,
            UNIT_IDENTITY,
            json!(format!("{was}\0\u{10ffff}")),
        );
    }
    true
}

/// Store, for each unit drawn at its creation position, the unit it is
/// drawn behind in `drawn`; the first of a section follows none.
fn restate_anchors(state: &mut Value, drawn: &[&ShownUnit]) {
    for (index, unit) in drawn.iter().enumerate() {
        if !unit.anchored {
            continue;
        }
        let after = index
            .checked_sub(1)
            .map_or(Value::Null, |before| json!(drawn[before].key));
        let collection = layout_collection(&unit.key);
        let mut entry = state[collection][&unit.key]
            .as_object()
            .cloned()
            .unwrap_or_default();
        entry.insert("creationAfter".to_owned(), after);
        entry.remove(CREATION_SLOT);
        entry.remove(CREATION_AS);
        object_mut(state, collection).insert(unit.key.clone(), Value::Object(entry));
    }
}

/// `sequence` with the other rows of the section that have a stored order
/// put where that order places them: rows filed in it that the caller was
/// not shown, because the board draws them elsewhere (landed) or
/// they were filed since. Numbering the result keeps each of them on the
/// side of every shown unit it was on.
fn with_unlisted(
    state: &Value,
    section: Option<&str>,
    mut sequence: Vec<String>,
    moved: Option<&str>,
) -> Vec<String> {
    let mut unlisted: Vec<(f64, String)> = ["slugs", "remoteLayouts"]
        .into_iter()
        .filter_map(|collection| Some((collection, state[collection].as_object()?)))
        .flat_map(|(collection, layouts)| {
            layouts
                .keys()
                .filter(move |key| layout_collection(key) == collection)
        })
        .filter(|key| stored_section(state, key) == section && !sequence.contains(*key))
        .filter_map(|key| Some((stored_order(state, key)?, key.clone())))
        .collect();
    unlisted.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    for (order, key) in unlisted {
        // The stored order of the unit that moved is the place it left.
        let stored = |placed: &String| {
            stored_order(state, placed).filter(|_| moved != Some(placed.as_str()))
        };
        let at = sequence
            .iter()
            .rposition(|placed| stored(placed).is_some_and(|before| before <= order))
            .map(|last| last + 1)
            .or_else(|| sequence.iter().position(|placed| stored(placed).is_some()))
            .unwrap_or(sequence.len());
        sequence.insert(at, key);
    }
    sequence
}

/// Store `sequence` as the explicit order of its units in `section`.
fn write_sequence(state: &mut Value, section: Option<&str>, sequence: &[String]) {
    let baseline = all_layouts(state)
        .filter(|layout| layout.get("section").and_then(Value::as_str) == section)
        .filter_map(|layout| layout.get("order").and_then(Value::as_f64))
        .reduce(f64::min)
        .unwrap_or(0.0);
    for (index, key) in sequence.iter().enumerate() {
        let collection = layout_collection(key);
        let mut entry = state[collection][key]
            .as_object()
            .cloned()
            .unwrap_or_default();
        entry.insert(
            "section".to_owned(),
            section.map_or(Value::Null, |name| json!(name)),
        );
        entry.insert("order".to_owned(), number(baseline + index as f64));
        entry.remove(UNIT_IDENTITY);
        object_mut(state, collection).insert(key.clone(), Value::Object(entry));
    }
}

/// The order one past the stored orders of `section`, at either end.
fn edge_order(state: &Value, section: Option<&str>, at_top: bool) -> f64 {
    let orders = all_layouts(state)
        .filter(|layout| layout.get("section").and_then(Value::as_str) == section)
        .filter_map(|layout| layout.get("order").and_then(Value::as_f64));
    if at_top {
        orders.reduce(f64::min).map_or(0.0, |min| min - 1.0)
    } else {
        orders.reduce(f64::max).map_or(0.0, |max| max + 1.0)
    }
}

fn max_layout_order(state: &Value, section: Option<&str>) -> Option<f64> {
    all_layouts(state)
        .filter(|layout| layout.get("section").and_then(Value::as_str) == section)
        .filter_map(|layout| layout.get("order").and_then(Value::as_f64))
        .reduce(f64::max)
}

/// `(is_remote, key, order)` entries for the rows in a manual section.
fn layout_refs_for_section(state: &Value, section: &str) -> Vec<(bool, String, f64)> {
    let local = state
        .get("slugs")
        .and_then(Value::as_object)
        .into_iter()
        .flat_map(|map| map.iter())
        .filter(|(_, layout)| layout.get("section").and_then(Value::as_str) == Some(section))
        .map(|(key, layout)| {
            (
                false,
                key.clone(),
                layout.get("order").and_then(Value::as_f64).unwrap_or(0.0),
            )
        });
    let remote = state
        .get("remoteLayouts")
        .and_then(Value::as_object)
        .into_iter()
        .flat_map(|map| map.iter())
        .filter(|(_, layout)| layout.get("section").and_then(Value::as_str) == Some(section))
        .map(|(key, layout)| {
            (
                true,
                key.clone(),
                layout.get("order").and_then(Value::as_f64).unwrap_or(0.0),
            )
        });
    local.chain(remote).collect()
}

fn percent_decode(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let high = hex_value(*bytes.get(index + 1)?)?;
            let low = hex_value(*bytes.get(index + 2)?)?;
            decoded.push(high * 16 + low);
            index += 3;
        } else {
            decoded.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(decoded).ok()
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Sections are explicit: a stored one is remembered while no row is drawn
/// in it, instead of being dropped when its last worktree leaves. Adopting
/// that from a state written before keeps every stored section and stamps
/// the unstamped ones as used now, so the hidden ones age out as any other
/// unused section does. Once.
fn adopt_explicit_sections(state: &mut Value, now_ms: i64) -> bool {
    if state[EXPLICIT_SECTIONS] == true {
        return false;
    }
    forget_unused_sections(state, now_ms);
    state[EXPLICIT_SECTIONS] = Value::Bool(true);
    true
}

fn number(value: f64) -> Value {
    Number::from_f64(value).map_or(Value::Null, Value::Number)
}

fn preserve_unknown_fields(existing: Option<&Value>, next: &mut Value, known_fields: &[&str]) {
    let (Some(existing), Some(next)) = (existing.and_then(Value::as_object), next.as_object_mut())
    else {
        return;
    };
    for (key, value) in existing {
        if !known_fields.contains(&key.as_str()) {
            next.entry(key.clone()).or_insert_with(|| value.clone());
        }
    }
}

fn parse_timestamp_ms(value: &str) -> Option<i64> {
    use time::{OffsetDateTime, format_description::well_known::Rfc3339};
    let timestamp = OffsetDateTime::parse(value, &Rfc3339).ok()?;
    i64::try_from(timestamp.unix_timestamp_nanos() / 1_000_000).ok()
}

fn merge_optional(
    target: &mut Map<String, Value>,
    key: &str,
    explicit: &Option<WorkStatusRecord>,
    fallback: impl FnOnce() -> Option<Value>,
    previous: Option<&Value>,
) {
    if let Some(value) = explicit {
        if let Ok(mut value) = serde_json::to_value(value) {
            preserve_unknown_fields(
                target
                    .get(key)
                    .or_else(|| previous.and_then(|entry| entry.get(key))),
                &mut value,
                &[
                    "state",
                    "at",
                    "note",
                    "risk",
                    "sha",
                    "by",
                    "blockedOn",
                    "verifyAfterMerge",
                    "verifyIn",
                    "checks",
                    "checksMirror",
                ],
            );
            target.insert(key.to_owned(), value);
        }
    } else if let Some(value) = fallback() {
        target.insert(key.to_owned(), value);
    } else if let Some(value) = previous.and_then(|previous| previous.get(key)) {
        target.insert(key.to_owned(), value.clone());
    }
}

/// The slug's status with its checks reconciled against what an older
/// build may have written (see [`wt_core::normalize_checks`]).
pub(crate) fn stored_work_status(state: &WtState, slug: &str) -> Option<WorkStatusRecord> {
    let mut record = state
        .get("slugs")
        .and_then(|slugs| slugs.get(slug))
        .and_then(|slug| slug.get("work"))
        .and_then(|value| serde_json::from_value::<WorkStatusRecord>(value.clone()).ok())?;
    record.normalize();
    Some(record)
}

/// Open the slug's current incarnation in the log when its creation is not
/// there: the worktree predates the log, or a pinned older build created it.
/// Without this its events would continue the previous incarnation's
/// history. `createdAt` is the recorded creation time, not a guess.
pub(crate) fn log_incarnation(
    log: &crate::events::EventLog<'_>,
    state: &WtState,
    slug: &str,
) -> Result<(), StoreError> {
    let Some(entry) = state.get("slugs").and_then(|slugs| slugs.get(slug)) else {
        return Ok(());
    };
    let Some(created_at) = entry.get("createdAt").and_then(Value::as_str) else {
        return Ok(());
    };
    let Some(created) = parse_timestamp_ms(created_at) else {
        return Ok(());
    };
    // A creation past the retention age would be pruned by the very append
    // it precedes.
    if created < crate::store::now_ms().saturating_sub(crate::WORKTREE_EVENT_MAX_AGE_MS) {
        return Ok(());
    }
    match log.lifecycle(slug)? {
        // This incarnation's creation is recorded. Its event is dated when
        // creation began, so it is matched by the `createdAt` it was written
        // for and not by time.
        Some(latest) if !latest.removed && latest.created_at.as_deref() == Some(created_at) => {
            return Ok(());
        }
        // This incarnation's own removal, recorded a second time.
        Some(latest) if latest.removed && latest.at_ms >= created => return Ok(()),
        _ => {}
    }
    // At the cap the backdated event would be the oldest and the first one
    // pruned, on every write.
    if log.full(slug)? {
        return Ok(());
    }
    let base = entry
        .get("baseBranch")
        .and_then(Value::as_str)
        .map(str::to_owned);
    log.append_created(slug, created, base, created_at)
}

/// The history event for `record` following a status in state `from`. `None`
/// when a newer build wrote a state this one cannot name. Status writes and
/// the observer that catches statuses written by older builds both build
/// their event here, so they describe one status the same way.
pub fn work_status_event(
    from: Option<wt_core::WorkState>,
    record: &WorkStatusRecord,
) -> Option<WorktreeEventKind> {
    let mut event = WorktreeEventKind::Status {
        from,
        to: work_state(record)?,
        by: author(record.by.as_deref()),
        risk: record
            .risk
            .as_ref()
            .and_then(|risk| serde_json::from_value(json!(risk)).ok()),
        note: record
            .note
            .as_deref()
            .map(wt_core::event_text)
            .filter(|note| !note.is_empty()),
        blocked_on: record.blocked_on.clone(),
        verify_in: owed_stage(record),
    };
    crate::bound_worktree_event(&mut event);
    Some(event)
}

fn work_state(record: &WorkStatusRecord) -> Option<wt_core::WorkState> {
    serde_json::from_value(json!(record.state)).ok()
}

/// Where the record's first post-merge check is owed, if it has one: the
/// one stage a status event names.
/// The stages the record names a check in, as a status event says them:
/// `staging`, `production`, or `staging and production`.
fn owed_stage(record: &WorkStatusRecord) -> Option<String> {
    let stages = record
        .all_checks()
        .iter()
        .map(|(stage, _)| stage.as_str())
        .collect::<Vec<_>>();
    (!stages.is_empty()).then(|| stages.join(" and "))
}

/// Whether going from the stages `previous` names to those `next` names
/// only stopped owing checks. That is not a new assertion: each check that
/// left has its own event saying whether it was done or dropped.
pub fn only_checks_left(previous: Option<&str>, next: Option<&str>) -> bool {
    fn stages(text: Option<&str>) -> Vec<&str> {
        text.map(|text| text.split(" and ").collect())
            .unwrap_or_default()
    }
    let previous = stages(previous);
    stages(next).iter().all(|stage| previous.contains(stage))
}

/// The person is recorded as no author.
fn author(by: Option<&str>) -> Option<String> {
    by.map(str::trim)
        .filter(|by| !by.is_empty() && *by != "human")
        .map(str::to_owned)
}

/// Record a status write that changed the claim's state, risk, merge gate or
/// post-merge check. A change to the note alone is a re-assertion, not an
/// event. `cleared_by` names who cleared a status, which has no record.
pub(crate) fn log_status(
    log: &crate::events::EventLog<'_>,
    slug: &str,
    previous: Option<&WorkStatusRecord>,
    record: Option<&WorkStatusRecord>,
    cleared_by: Option<&str>,
) -> Result<(), StoreError> {
    let from = previous.and_then(work_state);
    let Some(record) = record else {
        if previous.is_some() {
            log.append(
                slug,
                &WorktreeEventKind::StatusCleared {
                    from,
                    by: author(cleared_by),
                },
            )?;
        }
        return Ok(());
    };
    if previous.is_some_and(|previous| {
        previous.state == record.state
            && previous.risk == record.risk
            && previous.blocked_on == record.blocked_on
            && only_checks_left(
                owed_stage(previous).as_deref(),
                owed_stage(record).as_deref(),
            )
    }) {
        return Ok(());
    }
    match work_status_event(from, record) {
        Some(event) => log.append(slug, &event),
        None => Ok(()),
    }
}

/// The key under which a status record keeps where its gate was asserted:
/// `{"state": <the state then>, "gate": <the gate's text>}`. Written beside
/// `blockedOn` by every build that knows it; a build that does not may
/// rewrite or clear `blockedOn` and leave this behind, which is why it
/// names the gate it is about and counts only while that is the gate set.
pub const GATE_ORIGIN: &str = "blockedOnState";

/// wt clears `slug`'s merge gate, keeping everything else of its status.
pub(crate) fn clear_gate(
    state: &mut WtState,
    log: &crate::events::EventLog<'_>,
    slug: &str,
) -> Result<(), StoreError> {
    let Some(previous) = stored_work_status(state, slug) else {
        return Ok(());
    };
    let mut next = previous.clone();
    next.blocked_on = None;
    next.extra.remove(GATE_ORIGIN);
    if write_work_status(state, slug, Some(&previous), Some(&next))?.changed {
        log.best_effort(|log| {
            log_incarnation(log, state, slug)?;
            log_status(log, slug, Some(&previous), Some(&next), None)
        });
    }
    Ok(())
}

#[derive(Default)]
pub(crate) struct StatusWritten {
    pub(crate) changed: bool,
    /// Watches that were to clear a gate this write removed or replaced.
    pub(crate) cancelled_watches: Vec<wt_core::watch::Watch>,
}

/// Write `record` as the slug's status. Its checks are normalized first, so
/// a record that sets only the fields older builds know is stored with the
/// check they name, and what is stored always mirrors its first check.
pub(crate) fn write_work_status(
    state: &mut WtState,
    slug: &str,
    previous: Option<&WorkStatusRecord>,
    record: Option<&WorkStatusRecord>,
) -> Result<StatusWritten, StoreError> {
    if record.is_none() && !has_slug(state, slug) {
        return Ok(StatusWritten::default());
    }
    let normalized = record.cloned().map(|mut record| {
        record.normalize();
        record
    });
    let record = normalized.as_ref();
    if let (Some(record), Some(previous)) = (record, previous)
        && previous.same_claim(record)
    {
        return Ok(StatusWritten::default());
    }
    let mut entry = slug_entry(state, slug);
    if let Some(record) = record {
        let mut next_work = serde_json::to_value(record)?;
        preserve_unknown_fields(
            entry.get("work"),
            &mut next_work,
            &[
                "state",
                "at",
                "note",
                "risk",
                "sha",
                "by",
                "blockedOn",
                "verifyAfterMerge",
                "verifyIn",
                "checks",
                "checksMirror",
                // The writer's to keep or drop with the gate it is about.
                GATE_ORIGIN,
            ],
        );
        entry.insert("work".to_owned(), next_work);
    } else {
        entry.remove("work");
    }
    object_mut(state, "slugs").insert(slug.to_owned(), Value::Object(entry));
    // Dropped work has no merge left to hold.
    if record.and_then(work_state) == Some(wt_core::WorkState::Dropped) {
        crate::babysat::drop_babysat(state, slug, None);
    }
    let cancelled_watches = crate::watches::gate_written(
        state,
        slug,
        previous.and_then(|previous| previous.blocked_on.as_deref()),
        record.and_then(|record| record.blocked_on.as_deref()),
    );
    Ok(StatusWritten {
        changed: true,
        cancelled_watches,
    })
}
