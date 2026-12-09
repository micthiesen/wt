//! How a session learns its worktree's number (`WT-204`): the caller that
//! owns the state supplies a lookup, and each launch exports what it finds
//! as `WT_ID` beside `WT_AGENT`.

use std::sync::Arc;

type Lookup = dyn Fn(&str) -> Option<String> + Send + Sync;

/// A slug's `WT-204` label, looked up at launch. The default knows none,
/// and a session it launches has no `WT_ID`.
#[derive(Clone, Default)]
pub struct WorktreeIds(Option<Arc<Lookup>>);

impl WorktreeIds {
    pub fn new(lookup: impl Fn(&str) -> Option<String> + Send + Sync + 'static) -> Self {
        Self(Some(Arc::new(lookup)))
    }

    pub fn label(&self, slug: &str) -> Option<String> {
        self.0.as_ref().and_then(|lookup| lookup(slug))
    }
}

impl std::fmt::Debug for WorktreeIds {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_tuple("WorktreeIds")
            .field(&self.0.is_some())
            .finish()
    }
}
