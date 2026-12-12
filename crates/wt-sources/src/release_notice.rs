//! The attention line that says wt was updated, written once per update by
//! the engine (the wt service, or a board with the service off).

use wt_core::{
    feed::FeedEvent,
    releases::{Release, Version, between},
};

use wt_app_core::context::AppContext;

/// Record the running release; when it is an update, say so on the
/// attention feed and have the board reread the state that marks what came
/// with it.
pub async fn announce(context: &AppContext, refresh: impl FnOnce()) {
    let Some(running) = Version::parse(wt_app_core::build_info::version()) else {
        return;
    };
    match context
        .database
        .call(move |store| Ok(store.note_running_release(running)?))
        .await
    {
        Ok(Some(from)) => {
            wt_app_core::feeds::record(
                "wt",
                None,
                updated(wt_core::releases::all(), from, running),
            );
            refresh();
        }
        Ok(None) => {}
        Err(error) => tracing::debug!(%error, "could not record the running release"),
    }
}

fn updated(releases: &[Release], from: Version, to: Version) -> FeedEvent {
    let came = between(releases, from, to).count();
    FeedEvent::Updated {
        from: from.to_string(),
        to: to.to_string(),
        title: releases
            .iter()
            .find(|release| release.version == to)
            .map(|release| release.title.clone()),
        releases: came,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn release(version: &str, title: &str) -> Release {
        Release {
            version: Version::parse(version).unwrap(),
            date: "2026-12-12".into(),
            title: title.into(),
            highlights: Vec::new(),
        }
    }

    #[test]
    fn skipped_releases_make_one_line_naming_the_newest() {
        let releases = [
            release("0.2.38", "Newest"),
            release("0.2.37", "Middle"),
            release("0.2.36", "Oldest"),
            release("0.2.35", "Before"),
        ];
        let version = |text| Version::parse(text).unwrap();
        assert_eq!(
            updated(&releases, version("0.2.35"), version("0.2.38")),
            FeedEvent::Updated {
                from: "0.2.35".into(),
                to: "0.2.38".into(),
                title: Some("Newest".into()),
                releases: 3,
            }
        );
        // A build whose notes lack its own entry still says it updated.
        assert_eq!(
            updated(&releases, version("0.2.38"), version("0.2.39")),
            FeedEvent::Updated {
                from: "0.2.38".into(),
                to: "0.2.39".into(),
                title: None,
                releases: 0,
            }
        );
    }
}
