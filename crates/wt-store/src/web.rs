//! What the phone page (`[web]`, the wt-web crate) must not lose: the phones
//! signed in, the one sign-in code that may be open, and every message a
//! phone handed over, by the id the phone gave it.
//!
//! A message row is written before the phone is told wt has it, and moved to
//! `delivering` before wt hands it to the session. So a phone that sends an
//! id again is answered from the row, and a process that died mid-send
//! leaves a row that says the message may have arrived.

use rusqlite::{Connection, OptionalExtension, Row, TransactionBehavior, params};
use serde::Serialize;

use crate::{Store, StoreError, store::now_ms};

const ALREADY_SETTLED: &str =
    "The first one arrived or was sent again already, so this copy was not sent.";
pub(crate) const WEB_SCHEMA: &str = "CREATE TABLE IF NOT EXISTS web_devices (
         repo_id TEXT NOT NULL REFERENCES repositories(repo_id) ON DELETE CASCADE,
         id TEXT NOT NULL,
         token_hash TEXT NOT NULL UNIQUE,
         name TEXT NOT NULL,
         paired_at INTEGER NOT NULL,
         seen_at INTEGER NOT NULL,
         PRIMARY KEY (repo_id, id)
     );
     CREATE TABLE IF NOT EXISTS web_pairing (
         repo_id TEXT PRIMARY KEY REFERENCES repositories(repo_id) ON DELETE CASCADE,
         code_hash TEXT NOT NULL,
         expires_at INTEGER NOT NULL,
         tries_left INTEGER NOT NULL
     );
     CREATE TABLE IF NOT EXISTS web_messages (
         seq INTEGER PRIMARY KEY AUTOINCREMENT,
         repo_id TEXT NOT NULL REFERENCES repositories(repo_id) ON DELETE CASCADE,
         id TEXT NOT NULL,
         device TEXT NOT NULL,
         text TEXT NOT NULL,
         steer INTEGER NOT NULL,
         state TEXT NOT NULL,
         detail TEXT,
         accepted_at INTEGER NOT NULL,
         started_at INTEGER,
         updated_at INTEGER NOT NULL,
         UNIQUE (repo_id, id)
     );";

/// A phone not used for this long is signed out.
pub const WEB_DEVICE_IDLE_MS: i64 = 90 * 24 * 60 * 60 * 1000;
/// Wrong codes one sign-in code survives.
pub const WEB_PAIRING_TRIES: i64 = 5;
/// A settled message is kept this long, so an id sent again after a phone
/// was off for months is still known.
const SETTLED_KEPT_MS: i64 = 365 * 24 * 60 * 60 * 1000;
/// The newest messages read back to match a transcript against.
const RECENT_MESSAGES: i64 = 200;

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct WebDevice {
    pub id: String,
    pub name: String,
    pub paired_at: i64,
    pub seen_at: i64,
}

/// How far a message from a phone is known to have come.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum WebMessageState {
    /// Stored here; nothing was handed to the session.
    Accepted,
    /// Being handed over, or the hand-over ended without an answer.
    Delivering,
    /// The session's harness took it; the conversation does not show it yet.
    Submitted,
    /// The conversation records it as queued behind the running turn.
    Queued,
    /// In the conversation.
    Entered,
    /// It may have arrived and nothing shows it did. Never sent again by wt.
    Uncertain,
    /// Taken back before anything was handed over.
    Cancelled,
    /// An uncertain one the person has dealt with.
    Dismissed,
}

impl WebMessageState {
    const ALL: [Self; 8] = [
        Self::Accepted,
        Self::Delivering,
        Self::Submitted,
        Self::Queued,
        Self::Entered,
        Self::Uncertain,
        Self::Cancelled,
        Self::Dismissed,
    ];

    fn as_str(self) -> &'static str {
        match self {
            Self::Accepted => "accepted",
            Self::Delivering => "delivering",
            Self::Submitted => "submitted",
            Self::Queued => "queued",
            Self::Entered => "entered",
            Self::Uncertain => "uncertain",
            Self::Cancelled => "cancelled",
            Self::Dismissed => "dismissed",
        }
    }

    /// A state a later build wrote says only that this one cannot vouch for
    /// the message.
    fn parse(text: &str) -> Self {
        Self::ALL
            .into_iter()
            .find(|state| state.as_str() == text)
            .unwrap_or(Self::Uncertain)
    }

    /// Nothing more will happen to it.
    pub fn settled(self) -> bool {
        matches!(self, Self::Entered | Self::Cancelled | Self::Dismissed)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WebMessage {
    #[serde(skip)]
    pub seq: i64,
    pub id: String,
    #[serde(skip)]
    pub device: String,
    pub text: String,
    /// Asked to join the running turn instead of waiting behind it.
    pub steer: bool,
    pub state: WebMessageState,
    /// Why it waits or is uncertain, for the person.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    pub accepted_at: i64,
    /// When the last hand-over began.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub started_at: Option<i64>,
    pub updated_at: i64,
}

/// What storing a message found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WebAccept {
    /// New, or the same message again: the row as it stands.
    Row(WebMessage),
    /// The id names a message with another text.
    Conflict,
}

const MESSAGE_COLUMNS: &str =
    "seq, id, device, text, steer, state, detail, accepted_at, started_at, updated_at";

fn message(row: &Row<'_>) -> rusqlite::Result<WebMessage> {
    Ok(WebMessage {
        seq: row.get(0)?,
        id: row.get(1)?,
        device: row.get(2)?,
        text: row.get(3)?,
        steer: row.get(4)?,
        state: WebMessageState::parse(&row.get::<_, String>(5)?),
        detail: row.get(6)?,
        accepted_at: row.get(7)?,
        started_at: row.get(8)?,
        updated_at: row.get(9)?,
    })
}

fn device(row: &Row<'_>) -> rusqlite::Result<WebDevice> {
    Ok(WebDevice {
        id: row.get(0)?,
        name: row.get(1)?,
        paired_at: row.get(2)?,
        seen_at: row.get(3)?,
    })
}

fn find_message(
    db: &Connection,
    repo_id: &str,
    id: &str,
) -> Result<Option<WebMessage>, StoreError> {
    Ok(db
        .query_row(
            &format!("SELECT {MESSAGE_COLUMNS} FROM web_messages WHERE repo_id = ?1 AND id = ?2"),
            params![repo_id, id],
            message,
        )
        .optional()?)
}

impl Store {
    /// Open sign-in for one code, replacing any open one.
    pub fn web_open_pairing(&mut self, code_hash: &str, expires_at: i64) -> Result<(), StoreError> {
        let (db, repo_id) = self.web_writer()?;
        db.execute(
            "INSERT OR REPLACE INTO web_pairing (repo_id, code_hash, expires_at, tries_left) VALUES (?1, ?2, ?3, ?4)",
            params![repo_id, code_hash, expires_at, WEB_PAIRING_TRIES],
        )?;
        Ok(())
    }

    /// Whether a code is open, so that without one a sign-in costs a read.
    pub fn web_pairing_open(&self) -> Result<bool, StoreError> {
        let Some((db, repo_id)) = self.web_reader() else {
            return Ok(false);
        };
        Ok(db
            .query_row(
                "SELECT 1 FROM web_pairing WHERE repo_id = ?1 AND expires_at > ?2",
                params![repo_id, now_ms()],
                |_| Ok(()),
            )
            .optional()?
            .is_some())
    }

    /// Exchange the open code for a device. A code works once; a wrong one
    /// costs a try, and the last try closes sign-in. `None` never says which
    /// of these it was.
    pub fn web_redeem(
        &mut self,
        code_hash: &str,
        token_hash: &str,
        name: &str,
    ) -> Result<Option<WebDevice>, StoreError> {
        let id = crate::watches::candidate_ids()?.swap_remove(0);
        let now = now_ms();
        let (db, repo_id) = self.web_writer()?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let open: Option<(String, i64)> = tx
            .query_row(
                "SELECT code_hash, tries_left FROM web_pairing WHERE repo_id = ?1 AND expires_at > ?2",
                params![repo_id, now],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let paired = match open {
            Some((open, _)) if open == code_hash => {
                tx.execute("DELETE FROM web_pairing WHERE repo_id = ?1", [&repo_id])?;
                tx.execute(
                    "INSERT INTO web_devices (repo_id, id, token_hash, name, paired_at, seen_at) VALUES (?1, ?2, ?3, ?4, ?5, ?5)",
                    params![repo_id, id, token_hash, name, now],
                )?;
                Some(WebDevice {
                    id,
                    name: name.to_owned(),
                    paired_at: now,
                    seen_at: now,
                })
            }
            Some((_, tries)) if tries > 1 => {
                tx.execute(
                    "UPDATE web_pairing SET tries_left = tries_left - 1 WHERE repo_id = ?1",
                    [&repo_id],
                )?;
                None
            }
            _ => {
                tx.execute("DELETE FROM web_pairing WHERE repo_id = ?1", [&repo_id])?;
                None
            }
        };
        tx.commit()?;
        Ok(paired)
    }

    /// The device a credential belongs to, unless it is unknown, revoked or
    /// unused for too long.
    pub fn web_device(&self, token_hash: &str) -> Result<Option<WebDevice>, StoreError> {
        let Some((db, repo_id)) = self.web_reader() else {
            return Ok(None);
        };
        Ok(db
            .query_row(
                "SELECT id, name, paired_at, seen_at FROM web_devices WHERE repo_id = ?1 AND token_hash = ?2 AND seen_at > ?3",
                params![repo_id, token_hash, now_ms() - WEB_DEVICE_IDLE_MS],
                device,
            )
            .optional()?)
    }

    pub fn web_device_seen(&mut self, id: &str) -> Result<(), StoreError> {
        let (db, repo_id) = self.web_writer()?;
        db.execute(
            "UPDATE web_devices SET seen_at = ?3 WHERE repo_id = ?1 AND id = ?2",
            params![repo_id, id, now_ms()],
        )?;
        Ok(())
    }

    pub fn web_devices(&self) -> Result<Vec<WebDevice>, StoreError> {
        let Some((db, repo_id)) = self.web_reader() else {
            return Ok(Vec::new());
        };
        let mut rows = db.prepare(
            "SELECT id, name, paired_at, seen_at FROM web_devices WHERE repo_id = ?1 AND seen_at > ?2 ORDER BY paired_at",
        )?;
        let devices = rows
            .query_map(params![repo_id, now_ms() - WEB_DEVICE_IDLE_MS], device)?
            .collect::<Result<_, _>>()?;
        Ok(devices)
    }

    /// Sign out one device, or all of them with any open code, and take back
    /// what they sent that was not handed over yet: a lost phone's messages
    /// must not run after it was signed out. Returns the devices signed out.
    pub fn web_revoke(&mut self, only: Option<&str>) -> Result<Vec<WebDevice>, StoreError> {
        let (db, repo_id) = self.web_writer()?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let gone: Vec<WebDevice> = {
            let mut rows = tx.prepare(
                "DELETE FROM web_devices WHERE repo_id = ?1 AND (?2 IS NULL OR id = ?2) RETURNING id, name, paired_at, seen_at",
            )?;
            rows.query_map(params![repo_id, only], device)?
                .collect::<Result<_, _>>()?
        };
        for device in &gone {
            tx.execute(
                "UPDATE web_messages SET state = 'cancelled', detail = NULL, updated_at = ?3 WHERE repo_id = ?1 AND device = ?2 AND state = 'accepted'",
                params![repo_id, device.id, now_ms()],
            )?;
        }
        if only.is_none() {
            tx.execute("DELETE FROM web_pairing WHERE repo_id = ?1", [&repo_id])?;
        }
        tx.commit()?;
        Ok(gone)
    }

    /// Store a message once, however often its id is sent. The sender's
    /// device is checked in the same transaction, so a revocation that
    /// committed first wins; `None` is a device no longer signed in.
    /// `replaces` is the uncertain message this one is sent instead of: it
    /// is given up in the same transaction, and once it was settled any other
    /// way the new one is stored as cancelled, with why in its detail.
    pub fn web_accept(
        &mut self,
        id: &str,
        device: &str,
        text: &str,
        steer: bool,
        replaces: Option<&str>,
    ) -> Result<Option<WebAccept>, StoreError> {
        let now = now_ms();
        let (db, repo_id) = self.web_writer()?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let signed_in = tx
            .query_row(
                "SELECT 1 FROM web_devices WHERE repo_id = ?1 AND id = ?2",
                params![repo_id, device],
                |_| Ok(()),
            )
            .optional()?
            .is_some();
        if !signed_in {
            return Ok(None);
        }
        let new = tx.execute(
            "INSERT OR IGNORE INTO web_messages (repo_id, id, device, text, steer, state, accepted_at, updated_at) VALUES (?1, ?2, ?3, ?4, ?5, 'accepted', ?6, ?6)",
            params![repo_id, id, device, text, steer, now],
        )? > 0;
        if let Some(old) = replaces.filter(|_| new) {
            let given_up = tx.execute(
                "UPDATE web_messages SET state = 'dismissed', updated_at = ?3 WHERE repo_id = ?1 AND id = ?2 AND state = 'uncertain'",
                params![repo_id, old, now],
            )? > 0;
            if !given_up {
                tx.execute(
                    "UPDATE web_messages SET state = 'cancelled', detail = ?3 WHERE repo_id = ?1 AND id = ?2",
                    params![repo_id, id, ALREADY_SETTLED],
                )?;
            }
        }
        tx.execute(
            "DELETE FROM web_messages WHERE repo_id = ?1 AND updated_at < ?2 AND state IN ('entered', 'cancelled', 'dismissed')",
            params![repo_id, now - SETTLED_KEPT_MS],
        )?;
        let row = find_message(&tx, &repo_id, id)?;
        tx.commit()?;
        Ok(row.map(|row| {
            if row.text == text || (row.state == WebMessageState::Cancelled && row.text.is_empty())
            {
                WebAccept::Row(row)
            } else {
                WebAccept::Conflict
            }
        }))
    }

    /// Take a message back if nothing was handed over yet, and return it as
    /// it then stands. An id never seen is stored as taken back, so a copy of
    /// the send still on its way is not delivered.
    pub fn web_cancel(&mut self, id: &str, device: &str) -> Result<WebMessage, StoreError> {
        let now = now_ms();
        let (db, repo_id) = self.web_writer()?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT OR IGNORE INTO web_messages (repo_id, id, device, text, steer, state, accepted_at, updated_at) VALUES (?1, ?2, ?3, '', 0, 'cancelled', ?4, ?4)",
            params![repo_id, id, device, now],
        )?;
        tx.execute(
            "UPDATE web_messages SET state = 'cancelled', detail = NULL, updated_at = ?3 WHERE repo_id = ?1 AND id = ?2 AND state = 'accepted'",
            params![repo_id, id, now],
        )?;
        let row = find_message(&tx, &repo_id, id)?.ok_or(rusqlite::Error::QueryReturnedNoRows)?;
        tx.commit()?;
        Ok(row)
    }

    /// Start handing over the oldest accepted message. Its row says so
    /// before this returns. A phone signed out during a hand-over that then
    /// sent nothing left its message accepted: that one is cancelled here.
    pub fn web_begin_delivery(&mut self) -> Result<Option<WebMessage>, StoreError> {
        let now = now_ms();
        let (db, repo_id) = self.web_writer()?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "UPDATE web_messages SET state = 'cancelled', detail = NULL, updated_at = ?2 WHERE repo_id = ?1 AND state = 'accepted' \
             AND device NOT IN (SELECT id FROM web_devices WHERE repo_id = ?1)",
            params![repo_id, now],
        )?;
        let begun = tx
            .query_row(
                &format!(
                    "UPDATE web_messages SET state = 'delivering', detail = NULL, started_at = ?2, updated_at = ?2 \
                     WHERE seq = (SELECT MIN(seq) FROM web_messages WHERE repo_id = ?1 AND state = 'accepted') \
                     RETURNING {MESSAGE_COLUMNS}"
                ),
                params![repo_id, now],
                message,
            )
            .optional()?;
        tx.commit()?;
        Ok(begun)
    }

    /// Move a message on from one of the states in `from`. False when it had
    /// moved already.
    pub fn web_advance(
        &mut self,
        id: &str,
        from: &[WebMessageState],
        to: WebMessageState,
        detail: Option<&str>,
    ) -> Result<bool, StoreError> {
        let from = from
            .iter()
            .map(|state| format!("'{}'", state.as_str()))
            .collect::<Vec<_>>()
            .join(", ");
        let (db, repo_id) = self.web_writer()?;
        let changed = db.execute(
            &format!(
                "UPDATE web_messages SET state = ?3, detail = ?4, updated_at = ?5 WHERE repo_id = ?1 AND id = ?2 AND state IN ({from})"
            ),
            params![repo_id, id, to.as_str(), detail, now_ms()],
        )?;
        Ok(changed > 0)
    }

    /// Say why accepted messages wait. True when that changed anything.
    pub fn web_hold_reason(&mut self, detail: Option<&str>) -> Result<bool, StoreError> {
        let (db, repo_id) = self.web_writer()?;
        let changed = db.execute(
            "UPDATE web_messages SET detail = ?2 WHERE repo_id = ?1 AND state = 'accepted' AND detail IS NOT ?2",
            params![repo_id, detail],
        )?;
        Ok(changed > 0)
    }

    /// The newest messages and every unsettled one, in the order they were
    /// accepted.
    pub fn web_messages(&self) -> Result<Vec<WebMessage>, StoreError> {
        let Some((db, repo_id)) = self.web_reader() else {
            return Ok(Vec::new());
        };
        let mut rows = db.prepare(&format!(
            "SELECT {MESSAGE_COLUMNS} FROM web_messages WHERE repo_id = ?1 AND (\
                 state NOT IN ('entered', 'cancelled', 'dismissed') \
                 OR seq > (SELECT COALESCE(MAX(seq), 0) - ?2 FROM web_messages WHERE repo_id = ?1)) \
             ORDER BY seq"
        ))?;
        let messages = rows
            .query_map(params![repo_id, RECENT_MESSAGES], message)?
            .collect::<Result<_, _>>()?;
        Ok(messages)
    }
}

#[cfg(test)]
mod tests {
    use super::{WebMessageState as State, *};
    use crate::RepositoryIdentity;

    fn store(dir: &std::path::Path) -> Store {
        Store::open(
            dir.join("state.sqlite"),
            RepositoryIdentity::new("repo", "/repo"),
        )
        .unwrap()
    }

    fn signed_in(store: &mut Store) -> WebDevice {
        store.web_open_pairing("code", now_ms() + 60_000).unwrap();
        store
            .web_redeem("code", "token", "iPhone")
            .unwrap()
            .unwrap()
    }

    fn row(accept: Option<WebAccept>) -> WebMessage {
        match accept {
            Some(WebAccept::Row(row)) => row,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_code_works_once_and_dies_after_five_wrong_ones_or_its_time() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = store(dir.path());
        signed_in(&mut store);
        assert_eq!(store.web_redeem("code", "again", "x").unwrap(), None);

        store.web_open_pairing("code", now_ms() + 60_000).unwrap();
        for _ in 0..WEB_PAIRING_TRIES {
            assert_eq!(store.web_redeem("wrong", "t", "x").unwrap(), None);
        }
        assert_eq!(store.web_redeem("code", "t", "x").unwrap(), None);

        store.web_open_pairing("code", now_ms() - 1).unwrap();
        assert_eq!(store.web_redeem("code", "t", "x").unwrap(), None);
        assert_eq!(store.web_devices().unwrap().len(), 1);
    }

    #[test]
    fn a_message_sent_again_is_one_message_even_after_it_moved_on() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = store(dir.path());
        let device = signed_in(&mut store).id;
        row(store
            .web_accept("m1", &device, "hello", false, None)
            .unwrap());
        let started = store.web_begin_delivery().unwrap().unwrap();
        assert_eq!(started.state, State::Delivering);
        let again = row(store
            .web_accept("m1", &device, "hello", false, None)
            .unwrap());
        assert_eq!(again.state, State::Delivering);
        assert_eq!(store.web_begin_delivery().unwrap(), None);
        assert_eq!(
            store
                .web_accept("m1", &device, "other", false, None)
                .unwrap(),
            Some(WebAccept::Conflict)
        );
        assert_eq!(store.web_messages().unwrap().len(), 1);
    }

    #[test]
    fn only_a_message_nothing_was_handed_over_of_can_be_taken_back() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = store(dir.path());
        let device = signed_in(&mut store).id;
        row(store.web_accept("a", &device, "one", false, None).unwrap());
        row(store.web_accept("b", &device, "two", false, None).unwrap());
        store.web_begin_delivery().unwrap();
        assert_eq!(
            store.web_cancel("a", &device).unwrap().state,
            State::Delivering
        );
        assert_eq!(
            store.web_cancel("b", &device).unwrap().state,
            State::Cancelled
        );
        // Cancelled before its send arrived: the late copy stays cancelled.
        store.web_cancel("late", &device).unwrap();
        let late = row(store
            .web_accept("late", &device, "three", false, None)
            .unwrap());
        assert_eq!(late.state, State::Cancelled);
        assert_eq!(store.web_begin_delivery().unwrap(), None);
    }

    #[test]
    fn signing_a_phone_out_stops_its_waiting_messages_and_later_sends() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = store(dir.path());
        let device = signed_in(&mut store).id;
        row(store.web_accept("a", &device, "one", false, None).unwrap());
        assert_eq!(store.web_revoke(None).unwrap().len(), 1);
        assert_eq!(store.web_device("token").unwrap(), None);
        assert_eq!(store.web_begin_delivery().unwrap(), None);
        assert_eq!(
            store.web_accept("b", &device, "two", false, None).unwrap(),
            None
        );
    }

    #[test]
    fn sending_an_uncertain_message_again_sends_one_more_copy_at_most() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = store(dir.path());
        let device = signed_in(&mut store).id;
        row(store.web_accept("a", &device, "one", false, None).unwrap());
        store.web_begin_delivery().unwrap().unwrap();
        store
            .web_advance("a", &[State::Delivering], State::Uncertain, None)
            .unwrap();
        for _ in 0..2 {
            let again = store.web_accept("b", &device, "one", false, Some("a"));
            assert_eq!(row(again.unwrap()).state, State::Accepted);
        }
        let third = row(store
            .web_accept("c", &device, "one", false, Some("a"))
            .unwrap());
        assert_eq!(third.state, State::Cancelled);
        assert_eq!(third.detail.as_deref(), Some(ALREADY_SETTLED));
        assert_eq!(store.web_messages().unwrap()[0].state, State::Dismissed);
    }

    #[test]
    fn signing_out_during_a_hand_over_that_sent_nothing_stops_the_retry() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = store(dir.path());
        let device = signed_in(&mut store).id;
        row(store.web_accept("a", &device, "one", false, None).unwrap());
        store.web_begin_delivery().unwrap().unwrap();
        store.web_revoke(Some(&device)).unwrap();
        store
            .web_advance("a", &[State::Delivering], State::Accepted, Some("busy"))
            .unwrap();
        assert_eq!(store.web_begin_delivery().unwrap(), None);
        assert_eq!(store.web_messages().unwrap()[0].state, State::Cancelled);
    }

    #[test]
    fn a_state_moves_only_from_where_the_caller_saw_it() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = store(dir.path());
        let device = signed_in(&mut store).id;
        row(store.web_accept("a", &device, "one", false, None).unwrap());
        store.web_begin_delivery().unwrap();
        assert!(
            store
                .web_advance("a", &[State::Delivering], State::Entered, None)
                .unwrap()
        );
        assert!(
            !store
                .web_advance("a", &[State::Delivering], State::Uncertain, Some("late"))
                .unwrap()
        );
        assert_eq!(store.web_messages().unwrap()[0].state, State::Entered);
    }
}
