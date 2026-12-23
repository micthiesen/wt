//! Routines' durable records in the repository state (`wt_core::routine`),
//! by rule id. A record outlives its rule: one taken out of the configuration
//! and put back goes on where it was.

use std::collections::BTreeMap;

use serde_json::Value;
use wt_core::routine::{RoutineRecord, RoutineRun};

use crate::{Store, StoreError, WtState, mutations::object_mut};

const ROUTINES: &str = "routines";

/// Every routine's record. One that cannot be read is left out, and so starts
/// afresh without a run for the past.
pub fn stored_routines(state: &WtState) -> BTreeMap<String, RoutineRecord> {
    state
        .get(ROUTINES)
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .filter_map(|(id, record)| Some((id.clone(), serde_json::from_value(record.clone()).ok()?)))
        .collect()
}

/// The routine run a worktree was made for, over or not, with the routine's
/// id. What a run may do holds as long as its session can act.
pub fn stored_routine_run(state: &WtState, slug: &str) -> Option<(String, RoutineRun)> {
    stored_routines(state).into_iter().find_map(|(id, record)| {
        let run = record.runs.into_iter().rev().find(|run| run.slug == slug)?;
        Some((id, run))
    })
}

impl Store {
    /// Change one routine's record in a single transaction.
    pub fn change_routine<R>(
        &mut self,
        id: &str,
        change: impl FnOnce(&mut RoutineRecord) -> R,
    ) -> Result<R, StoreError> {
        self.mutate_wt_state(|state| {
            let before = stored_routines(state).remove(id).unwrap_or_default();
            let mut record = before.clone();
            let result = change(&mut record);
            let changed = record != before;
            if changed {
                object_mut(state, ROUTINES).insert(id.to_owned(), serde_json::to_value(&record)?);
            }
            Ok((result, changed))
        })
    }
}
