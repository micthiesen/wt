//! What the engine reads from a live harness's transcript: whether it moved
//! and when its latest entry was written. Session activity uses the time for
//! automation quiescence and the change to ask for rediscovery.

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HarnessOutputTarget {
    pub slug: String,
    pub cwd: std::path::PathBuf,
    pub session_id: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HarnessOutputUpdate {
    pub slug: String,
    pub session_id: String,
    /// The transcript was replaced or re-seeded: forget the old time first.
    pub reset: bool,
    /// The newest time among the entries read that carry visible text, or
    /// `None` when none did.
    pub latest_ms: Option<i64>,
}

/// An entry counts as activity only when its text has a non-blank line.
pub(crate) fn has_text(text: &str) -> bool {
    text.lines().any(|line| !line.trim().is_empty())
}
