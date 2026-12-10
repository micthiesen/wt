//! One versioned stream for the shared host service. Terminal handoff remains
//! local to the controller; all data and ordinary command replies are portable.
use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use wt_board::{Board, UiAction, UiReply};
use wt_runtime::SourceState;

/// 4: concurrent command replies and cancellation of read-only preparations.
/// 5: boards carry the action catalog and facts the palettes are built from;
/// `RunAction` carries what its palette showed, and palette preparation is
/// gone from the wire.
/// 6: boards carry every host's session pickers, terminals, reviewer pool
/// and merge-queue removals; a host no longer prepares those menus, and
/// fleet-wide cleanup planning is gone from the wire.
/// 7: session pickers say whether a session's state is its live process's
/// own status and whether a terminal is attached, and `CloseIdleSessions`
/// carries the sessions an idle-close confirmation showed.
/// 8: `RestackIdle` carries the stacks an idle-restack confirmation showed,
/// with each row's head.
pub const HOST_PROTOCOL: u32 = 8;
pub const MAX_FRAME_BYTES: usize = 8 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RowLayout {
    pub base_branch: Option<String>,
    pub work: Option<wt_core::WorkStatusRecord>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct HostSnapshot {
    pub board: Option<Board>,
    pub state: HostState,
    /// The host board's per-domain provenance and observation stamps, on the
    /// host's own process clock. Equality ignores stamps, so a refetch that
    /// changes nothing is not a new frame.
    pub domains: wt_runtime::DomainMap,
    /// Only facts used in cross-host layout. Controller sections and ordering
    /// stay in its own database, independent of the worker's personal layout.
    pub layout: BTreeMap<String, RowLayout>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum HostState {
    Empty,
    Refreshing,
    Ready,
    Failed(String),
}

impl From<&SourceState> for HostState {
    fn from(state: &SourceState) -> Self {
        match state {
            SourceState::Empty => Self::Empty,
            SourceState::Refreshing => Self::Refreshing,
            SourceState::Ready => Self::Ready,
            SourceState::Failed(error) => Self::Failed(error.to_string()),
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct HostViews {
    pub history: bool,
    pub perf: bool,
    pub perf_continuous: bool,
    pub perf_revision: u64,
    /// The key (on this host) of the row the terminal is showing, reread on
    /// a short period while shown, with the terminal's key count, which
    /// resets that period's back-off.
    #[serde(default)]
    pub selected: Option<String>,
    #[serde(default)]
    pub selected_input: u64,
}

#[derive(Debug, Serialize, Deserialize)]
pub enum ClientFrame {
    Hello {
        protocol: u32,
    },
    Refresh,
    /// Close command admission and drain accepted mutations while replies
    /// remain readable. Does not cancel any accepted mutation.
    Shutdown,
    /// Read subscriptions are idempotent connection state, never mutations.
    Views(HostViews),
    CancelPreparation {
        id: u64,
    },
    Command {
        id: u64,
        action: UiAction,
    },
}

#[derive(Debug, Serialize, Deserialize)]
#[allow(
    clippy::large_enum_variant,
    reason = "Frames cross bounded channels and most are snapshots; inline frames avoid an allocation for each one."
)]
pub enum ServerFrame {
    Hello { protocol: u32, build: String },
    Snapshot(HostSnapshot),
    Reply { id: u64, reply: UiReply },
}

impl HostSnapshot {
    /// Whether sending `other` after `self` would change nothing anyone sees.
    /// Stamps alone count only while a write waits for confirmation.
    pub fn same_frame(&self, other: &Self) -> bool {
        self == other
            && !(wt_runtime::settling()
                && wt_runtime::stamps_advanced(&self.domains, &other.domains))
    }

    /// Drop what must not outlive the connection on this machine's disk.
    /// Argument values people ran actions with can be private (ticket text,
    /// paths); the controller holds them for its pickers and never saves
    /// them.
    pub fn scrub_for_cache(&mut self) {
        if let Some(board) = &mut self.board {
            board.actions.recent_args.clear();
            for actions in board.host_actions.values_mut() {
                actions.recent_args.clear();
            }
        }
    }

    pub fn validate(&self) -> Result<()> {
        if let Some(board) = &self.board {
            let mut seen = std::collections::BTreeSet::new();
            for row in &board.rows {
                if row.key.is_empty()
                    || row.key.starts_with('@')
                    || row.key.chars().any(char::is_control)
                    || !seen.insert(&row.key)
                {
                    bail!(
                        "host snapshot has invalid or duplicate local row identity {:?}",
                        row.key
                    );
                }
            }
            if self.layout.keys().any(|key| !seen.contains(key)) {
                bail!("host snapshot contains layout for an absent row");
            }
            let mut removed = std::collections::BTreeSet::new();
            let mut reviews = std::collections::BTreeSet::new();
            for review in &board.review_requests {
                if review.number == 0
                    || review.url.is_empty()
                    || review.branch.is_empty()
                    || [&review.url, &review.branch, &review.updated_at]
                        .iter()
                        .any(|value| value.len() > 4096 || value.chars().any(char::is_control))
                    || !reviews.insert(&review.url)
                {
                    bail!("host snapshot contains an invalid or duplicate review request");
                }
            }
            for row in &board.removed_history.rows {
                if row.key.is_empty()
                    || row.key.starts_with('@')
                    || row.key.chars().any(char::is_control)
                    || !removed.insert(&row.key)
                {
                    bail!(
                        "host snapshot has invalid or duplicate removed row identity {:?}",
                        row.key
                    );
                }
            }
        } else if !self.layout.is_empty() {
            bail!("host snapshot has layout without a board");
        }
        Ok(())
    }
}

pub fn encode<T: Serialize>(value: &T) -> Result<Vec<u8>> {
    encode_within(value, MAX_FRAME_BYTES)
}

/// [`encode`] for a stream with its own bound.
pub fn encode_within<T: Serialize>(value: &T, limit: usize) -> Result<Vec<u8>> {
    let mut bytes = serde_json::to_vec(value)?;
    if bytes.len() >= limit {
        bail!(
            "a protocol frame of {} MiB exceeds the {} MiB limit",
            bytes.len().div_ceil(1024 * 1024),
            limit / (1024 * 1024)
        );
    }
    bytes.push(b'\n');
    Ok(bytes)
}

/// `read_until` alone can allocate without bound on a damaged SSH stream.
/// Read through `take` before deserializing and reject truncated frames.
pub async fn read<T: serde::de::DeserializeOwned, R: tokio::io::AsyncBufRead + Unpin>(
    reader: &mut R,
) -> Result<Option<T>> {
    read_within(reader, MAX_FRAME_BYTES).await
}

/// [`read`] for a stream with its own bound.
pub async fn read_within<T: serde::de::DeserializeOwned, R: tokio::io::AsyncBufRead + Unpin>(
    reader: &mut R,
    limit: usize,
) -> Result<Option<T>> {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt};
    let mut bytes = Vec::new();
    let length = reader
        .take((limit + 1) as u64)
        .read_until(b'\n', &mut bytes)
        .await?;
    if length == 0 {
        return Ok(None);
    }
    if length > limit || bytes.last() != Some(&b'\n') {
        bail!("truncated or oversized protocol frame");
    }
    Ok(Some(serde_json::from_slice(&bytes)?))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn fragmented_frames_are_complete_and_truncation_is_an_error() {
        use tokio::io::{AsyncWriteExt, BufReader};
        let (mut writer, reader) = tokio::io::duplex(16);
        let task = tokio::spawn(async move {
            for byte in encode(&ClientFrame::Command {
                id: 1,
                action: UiAction::Create {
                    placement: None,
                    input: "quoted task".into(),
                },
            })
            .unwrap()
            {
                writer.write_all(&[byte]).await.unwrap();
            }
            writer.write_all(b"{\"Hello\":").await.unwrap();
        });
        let mut reader = BufReader::new(reader);
        assert!(matches!(
            read::<ClientFrame, _>(&mut reader).await.unwrap(),
            Some(ClientFrame::Command { id: 1, .. })
        ));
        assert!(read::<ClientFrame, _>(&mut reader).await.is_err());
        task.await.unwrap();
    }
    #[test]
    fn a_cached_snapshot_holds_no_argument_values() {
        let mut board = Board::default();
        let value = wt_board::ArgValue {
            value: "SECRET-1 customer text".into(),
            shown: "SECRET-1 customer text".into(),
            label: Some("Customer".into()),
        };
        board
            .actions
            .recent_args
            .insert("file-ticket".into(), vec![value]);
        board
            .actions
            .slots_blocked
            .insert("wt".into(), "paths.wt_source not set".into());
        let mut snapshot = HostSnapshot {
            board: Some(board),
            state: HostState::Ready,
            domains: Default::default(),
            layout: BTreeMap::new(),
        };
        // The frame carries them, so the picker opens with its history.
        assert!(
            String::from_utf8(encode(&snapshot).unwrap())
                .unwrap()
                .contains("SECRET-1")
        );
        snapshot.scrub_for_cache();
        let saved = serde_json::to_string(&snapshot).unwrap();
        assert!(
            !saved.contains("SECRET-1") && !saved.contains("Customer"),
            "{saved}"
        );
        // Nothing else of the palette state is dropped.
        assert!(saved.contains("paths.wt_source not set"));
    }

    #[test]
    fn duplicate_or_remote_keys_reject_the_entire_snapshot() {
        let row = wt_board::BoardRow {
            key: "one".into(),
            ..Default::default()
        };
        let mut snapshot = HostSnapshot {
            board: Some(Board {
                rows: vec![row.clone(), row],
                ..Default::default()
            }),
            state: HostState::Ready,
            domains: Default::default(),
            layout: BTreeMap::new(),
        };
        assert!(snapshot.validate().is_err());
        snapshot.board.as_mut().unwrap().rows.pop();
        snapshot.validate().unwrap();
        snapshot.board.as_mut().unwrap().rows[0].key = "@remote/other/one".into();
        assert!(snapshot.validate().is_err());
    }
}
