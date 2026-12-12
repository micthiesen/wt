//! Which wt release this repository's engine last ran, so an update is
//! announced once on the attention feed however many processes restart
//! onto it, and the board can mark what came with it.

use serde_json::{Value, json};
use wt_core::releases::Version;

use crate::{Store, StoreError};

const RELEASE_SEEN: &str = "releaseSeen";

/// The newest release this repository has run, and the one it was
/// updated from, when an update has been seen.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ReleaseSeen {
    pub version: Option<Version>,
    pub previous: Option<Version>,
}

pub fn stored_release_seen(state: &Value) -> ReleaseSeen {
    let version = |key: &str| state[RELEASE_SEEN][key].as_str().and_then(Version::parse);
    ReleaseSeen {
        version: version("version"),
        previous: version("previous"),
    }
}

impl Store {
    /// Record that this repository runs `running` and return the release it
    /// was updated from when that is news. The first run with no record,
    /// the same release again and an older one (a rollback) are not, and a
    /// rollback keeps the record, so updating back is not news either.
    /// Reading and writing share one transaction, so of the engines that
    /// start on one build only the first is told.
    pub fn note_running_release(
        &mut self,
        running: Version,
    ) -> Result<Option<Version>, StoreError> {
        self.mutate_wt_state(|state| {
            let seen = stored_release_seen(state);
            match seen.version {
                Some(last) if last >= running => Ok((None, false)),
                last => {
                    let mut record = json!({ "version": running.to_string() });
                    if let Some(last) = last {
                        record["previous"] = json!(last.to_string());
                    }
                    state[RELEASE_SEEN] = record;
                    Ok((last, true))
                }
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::RepositoryIdentity;

    fn store(temp: &tempfile::TempDir) -> Store {
        Store::open(
            temp.path().join("state.sqlite"),
            RepositoryIdentity::new("repo", "/repo"),
        )
        .unwrap()
    }

    fn version(text: &str) -> Version {
        Version::parse(text).unwrap()
    }

    #[test]
    fn an_update_is_news_once_and_a_first_run_or_rollback_is_not() {
        let temp = tempfile::tempdir().unwrap();
        let mut store = store(&temp);
        assert_eq!(store.note_running_release(version("0.2.35")).unwrap(), None);
        assert_eq!(store.note_running_release(version("0.2.35")).unwrap(), None);
        // Three releases skipped: one answer, naming where it came from.
        assert_eq!(
            store.note_running_release(version("0.2.38")).unwrap(),
            Some(version("0.2.35"))
        );
        // The service and a board restarting onto the same build.
        let mut other = self::store(&temp);
        assert_eq!(other.note_running_release(version("0.2.38")).unwrap(), None);
        assert_eq!(store.note_running_release(version("0.2.37")).unwrap(), None);
        assert_eq!(store.note_running_release(version("0.2.38")).unwrap(), None);
        assert_eq!(
            stored_release_seen(&store.read_wt_state().unwrap()),
            ReleaseSeen {
                version: Some(version("0.2.38")),
                previous: Some(version("0.2.35")),
            }
        );
        assert_eq!(
            store.note_running_release(version("0.2.39")).unwrap(),
            Some(version("0.2.38"))
        );
    }
}
