//! Supervised background work and the shared query layer: push-driven
//! sources with provenance, a disposable per-source cache, confirmed-only
//! inputs for safety decisions, and one optimistic-update engine. It knows
//! `wt_core::Domain` and nothing else of what the data means: what is read,
//! how, and how often belongs to the crate that starts the source.

mod cache;
#[cfg(any(test, feature = "testing"))]
pub mod conformance;
mod keyed;
mod pending;
mod scope;
mod snapshot;
mod source;
mod stamp;

pub use cache::{CacheStore, DiskCache, MAX_CACHE_AGE, MAX_CACHE_BYTES, scope_difference};
pub use keyed::{KeyedPolicy, KeyedReader, start_keyed_source};
pub use pending::{
    Deadlines, Expired, Mutation, Pending, PendingLimits, PendingPhase, PendingView, Target,
};
pub use scope::{ShutdownError, TaskScope};
pub use snapshot::{
    Confirmed, DomainMap, DomainMeta, KeyedStamps, Provenance, SourceSnapshot, SourceState,
    hold_for_settlement, merge_domains, settling, stamps_advanced,
};
pub use source::{
    Demand, DerivedPublisher, Fetched, LeafHandle, LeafPublisher, Persistence, RefreshPolicy,
    RelayPublisher, RelaySnapshots, Request, Scoped, SourceHandle, SourceInfo, SourceKind,
    SourceSpec, derived_channel, leaf_channel, relay_channel, start_demanded_source,
    start_observed_source, start_requested_source, start_skippable_source, start_source,
};
pub use stamp::Stamp;
