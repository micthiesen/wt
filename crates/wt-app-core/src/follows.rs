//! Following links for sessions: turning the links in a text into the
//! follows of the `mcp.event` rules that take them (`[automations.follow]`),
//! and telling the engine, which holds each rule's one subscription, that
//! they changed. The hook command (a person's prompt) and `wt follow` both
//! come through here.

use std::path::PathBuf;

use anyhow::{Context, Result};
use wt_config::{AutomationDef, Config};
use wt_core::follow::{Follow, MANAGER_OWNER, links_in};

use crate::database::Database;

/// One link taken by one rule.
#[derive(Clone, Debug, PartialEq)]
pub struct Followed {
    pub rule: String,
    pub follow: Follow,
    /// Not followed by this owner before.
    pub new: bool,
    pub quiet_days: f64,
    pub note: Option<String>,
}

/// The rules that follow links.
pub fn rules(config: &Config) -> impl Iterator<Item = (&AutomationDef, &wt_config::McpFollow)> {
    config
        .automations
        .iter()
        .filter_map(|rule| Some((rule, rule.follow.as_ref()?)))
}

/// A file whose change tells the engine a rule's follows changed. The
/// follows live in the state database, which says nothing when another
/// process writes it; this is only the nudge.
pub fn stamp_path(config: &Config) -> PathBuf {
    config.paths.cache_root.join("mcp-follows.stamp")
}

pub fn nudge(config: &Config) {
    let path = stamp_path(config);
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::write(path, crate::feeds::epoch_ms().to_string());
}

/// Who a session's follows belong to: its worktree, or the manager. Other
/// sessions (a slot, a person's own terminal) own none.
pub fn session_owner() -> Option<String> {
    let var = |name: &str| {
        std::env::var(name)
            .ok()
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
    };
    let agent = var("WT_AGENT")?;
    if var("WT_ID").is_some() {
        return Some(agent);
    }
    (agent == "manager").then(|| MANAGER_OWNER.to_owned())
}

/// The owner as a person reads it.
pub fn owner_name(owner: &str) -> &str {
    if owner == MANAGER_OWNER {
        "the manager"
    } else {
        owner
    }
}

/// What `wt follow <link>` asks for beyond what a link in a prompt gets.
#[derive(Clone, Copy, Debug, Default)]
pub struct Asked<'a> {
    /// A link to a place (a channel) follows everything there. A prompt
    /// never asks this: a pasted channel link would bring a session every
    /// message in it.
    pub places: bool,
    /// Why the owner follows it, delivered with each event.
    pub note: Option<&'a str>,
}

/// The note as a follow keeps it: one bounded run of printable text.
pub fn kept_note(note: &str) -> Option<String> {
    let note = wt_core::sanitize_terminal_text(note.trim())
        .chars()
        .take(wt_core::follow::NOTE_CHARS)
        .collect::<String>();
    (!note.is_empty()).then_some(note)
}

/// Follow, for `owner`, every link in `text` that a rule takes.
pub async fn follow_links(
    config: &Config,
    database: &Database,
    owner: &str,
    text: &str,
    now_ms: i64,
    asked: Asked<'_>,
) -> Result<Vec<Followed>> {
    let note = asked.note.and_then(kept_note);
    let mut wanted = Vec::new();
    for (rule, shape) in rules(config) {
        for url in links_in(text, &shape.link) {
            let follow = Follow::from_link(shape.shape(), url, owner, now_ms).or_else(|| {
                asked
                    .places
                    .then(|| Follow::place_from_link(shape.shape(), url, owner, now_ms))?
            });
            if let Some(mut follow) = follow {
                follow.note.clone_from(&note);
                wanted.push((
                    rule.id.clone(),
                    follow,
                    shape.quiet_days,
                    shape.note.clone(),
                ));
            }
        }
    }
    if wanted.is_empty() {
        return Ok(Vec::new());
    }
    let followed = database
        .call(move |store| {
            let mut followed = Vec::new();
            for (rule, follow, quiet_days, note) in wanted {
                let new = store.add_mcp_follow(&rule, &follow)?;
                followed.push(Followed {
                    rule,
                    follow,
                    new,
                    quiet_days,
                    note,
                });
            }
            Ok(followed)
        })
        .await
        .context("record the followed links")?;
    nudge(config);
    Ok(followed)
}

/// One followed link as a row's pane shows it: the name an event gave it,
/// or its address without the query until one has, then the start of what
/// it follows there, which tells two threads of one channel apart.
pub fn display_line(follow: &Follow) -> String {
    let address = || {
        let url = follow.url.split(['?', '#']).next().unwrap_or_default();
        url.split_once("://")
            .map_or(url, |(_, rest)| rest)
            .to_owned()
    };
    let name = follow.label.clone().unwrap_or_else(address);
    let which = if follow.is_place() {
        "all of it".to_owned()
    } else {
        follow
            .require
            .values()
            .next()
            .map(|value| value.chars().take(8).collect::<String>())
            .unwrap_or_default()
    };
    wt_core::sanitize_terminal_text(&format!("{name} · {which}"))
}

/// The lines for everything `owner` follows, in rule order.
pub fn display_lines(config: &Config, state: &serde_json::Value, owner: &str) -> Vec<String> {
    rules(config)
        .flat_map(|(rule, _)| {
            wt_core::follow::stored_follows(state, &rule.id)
                .into_iter()
                .filter(|follow| follow.owner == owner)
                .map(|follow| display_line(&follow))
                .collect::<Vec<_>>()
        })
        .collect()
}

/// `3 days`, `1 day`, `12 hours`.
pub fn quiet_words(days: f64) -> String {
    let plural = |count: f64, unit: &str| {
        let count = (count * 10.0).round() / 10.0;
        let number = if count.fract() == 0.0 {
            format!("{count:.0}")
        } else {
            format!("{count:.1}")
        };
        format!("{number} {unit}{}", if count == 1.0 { "" } else { "s" })
    };
    if days >= 1.0 {
        plural(days, "day")
    } else {
        plural(days * 24.0, "hour")
    }
}

/// What a session is told when a prompt made it follow something new.
pub fn context_note(followed: &[Followed]) -> Option<String> {
    let lines = followed
        .iter()
        .filter(|followed| followed.new)
        .map(|followed| {
            let mut line = format!(
                "wt now follows {} for this session (rule {}): what happens there arrives here as a message, until it has been quiet for {} or `wt follow --rm <link>` ends it.",
                followed.follow.url,
                followed.rule,
                quiet_words(followed.quiet_days)
            );
            if let Some(note) = &followed.note {
                line.push(' ');
                line.push_str(note);
            }
            line
        })
        .collect::<Vec<_>>();
    (!lines.is_empty()).then(|| lines.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn links_in_a_text_become_follows_once_and_the_note_names_only_new_ones() {
        let mut fixture = crate::test_support::CommandFixture::new().await.unwrap();
        let mut config = (*fixture.ctx.config).clone();
        config.automations = vec![AutomationDef {
            id: "threads".into(),
            on: wt_config::AutomationTrigger::McpEvent,
            follow: Some(wt_config::McpFollow {
                link: "https://app.example.com/chats".into(),
                require: [("parentMessageId".to_owned(), "{{thread}}".to_owned())].into(),
                arguments: [("channel_ids".to_owned(), vec!["{{channel}}".to_owned()])].into(),
                note: Some("Read the whole thread first.".into()),
                ..Default::default()
            }),
            ..Default::default()
        }];
        fixture.ctx.config = std::sync::Arc::new(config);
        let (config, database) = (&fixture.ctx.config, &fixture.ctx.database);
        let text = "thoughts? https://app.example.com/chats?channel=c1&thread=t1 and https://other.example.com/x";
        let first = follow_links(config, database, "one", text, 100, Asked::default())
            .await
            .unwrap();
        assert_eq!(first.len(), 1);
        assert!(first[0].new);
        assert_eq!(first[0].follow.require["parentMessageId"], "t1");
        assert!(stamp_path(config).exists());
        let note = context_note(&first).unwrap();
        assert!(note.starts_with("wt now follows https://app.example.com/chats?channel=c1&thread=t1 for this session (rule threads)"), "{note}");
        assert!(
            note.ends_with(
                "quiet for 3 days or `wt follow --rm <link>` ends it. Read the whole thread first."
            ),
            "{note}"
        );

        let again = follow_links(config, database, "one", text, 200, Asked::default())
            .await
            .unwrap();
        assert!(!again[0].new);
        assert_eq!(context_note(&again), None);
        let other = follow_links(config, database, MANAGER_OWNER, text, 300, Asked::default())
            .await
            .unwrap();
        assert!(other[0].new);
        assert!(
            follow_links(config, database, "one", "no links", 400, Asked::default())
                .await
                .unwrap()
                .is_empty()
        );
        // A link to the channel follows nothing unless that is asked for,
        // and a note given again replaces the one kept.
        let channel = "https://app.example.com/chats?channel=c9";
        assert!(
            follow_links(config, database, "two", channel, 500, Asked::default())
                .await
                .unwrap()
                .is_empty()
        );
        let asked = |note| Asked {
            places: true,
            note: Some(note),
        };
        let place = follow_links(
            config,
            database,
            "two",
            channel,
            500,
            asked(" cover \u{1b}[31mQA "),
        )
        .await
        .unwrap();
        assert!(place[0].new && place[0].follow.is_place());
        assert_eq!(place[0].follow.arguments["channel_ids"], ["c9"]);
        assert_eq!(
            display_line(&place[0].follow),
            "app.example.com/chats · all of it"
        );
        follow_links(config, database, "two", channel, 600, asked("until Friday"))
            .await
            .unwrap();
        follow_links(
            config,
            database,
            "two",
            channel,
            700,
            Asked {
                places: true,
                note: None,
            },
        )
        .await
        .unwrap();

        let state = database
            .call(|store| Ok(store.read_wt_state()?))
            .await
            .unwrap();
        let stored = wt_core::follow::stored_follows(&state, "threads");
        assert_eq!(stored.len(), 3);
        assert_eq!(stored[2].note.as_deref(), Some("until Friday"));
        assert_eq!(kept_note("  "), None);
        assert_eq!(
            (stored[0].created_at_ms, stored[0].active_at_ms),
            (100, 200)
        );
        assert_eq!(
            display_lines(config, &state, "one"),
            ["app.example.com/chats · t1"]
        );
        let mut named = stored[0].clone();
        named.label = Some("QA".into());
        assert_eq!(display_line(&named), "QA · t1");
        assert_eq!(quiet_words(1.0), "1 day");
        assert_eq!(quiet_words(0.5), "12 hours");
        assert_eq!(owner_name(MANAGER_OWNER), "the manager");
    }
}
