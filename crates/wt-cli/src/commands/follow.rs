use anyhow::Result;
use clap::Args;
use serde_json::json;
use wt_app_core::{context::AppContext, follows};
use wt_core::follow::{Follow, MANAGER_OWNER};
use wt_ops::commands::resolve::resolve_worktree;

#[derive(Debug, Clone, Args, Default)]
pub struct FollowArgs {
    /// Links to follow, or with --rm to stop following. None: list. A link
    /// to a place (a chat channel) and to nothing in it follows everything
    /// that happens there.
    #[arg(value_name = "LINK")]
    pub links: Vec<String>,
    /// Stop following the links, or everything when none is given.
    #[arg(long)]
    pub rm: bool,
    /// The worktree whose session follows, by slug or ID, instead of this
    /// session's.
    #[arg(long = "for", value_name = "WORKTREE", conflicts_with = "manager")]
    pub worktree: Option<String>,
    /// The manager session follows, instead of this session.
    #[arg(long)]
    pub manager: bool,
    /// List what every session follows.
    #[arg(long, conflicts_with_all = ["rm", "worktree", "manager"])]
    pub all: bool,
    /// Why the session follows the links, in a sentence or two: delivered
    /// to it with each event, so the reason outlives its context.
    #[arg(long, value_name = "TEXT", conflicts_with_all = ["rm", "all"], requires = "links")]
    pub note: Option<String>,
    /// Print machine-readable JSON.
    #[arg(long, conflicts_with = "rm")]
    pub json: bool,
}

/// Whose follows the command is about: the one named, else the session it
/// runs in, else the worktree it runs in.
async fn owner(ctx: &AppContext, args: &FollowArgs) -> Result<String, String> {
    if args.manager {
        return Ok(MANAGER_OWNER.to_owned());
    }
    if args.worktree.is_none()
        && let Some(owner) = follows::session_owner()
    {
        return Ok(owner);
    }
    match resolve_worktree(ctx, args.worktree.as_deref()).await {
        Ok(record) if !record.is_main => Ok(record.target.slug().to_owned()),
        Ok(_) => Err("not in a worktree's session: pass --for <worktree> or --manager".into()),
        Err(error) => Err(format!("{error} (or --for <worktree>, --manager, --all)")),
    }
}

pub async fn run(ctx: &AppContext, args: &FollowArgs) -> Result<i32> {
    let rules = follows::rules(&ctx.config).collect::<Vec<_>>();
    if rules.is_empty() {
        eprintln!(
            "no automation follows links: an mcp.event rule needs an [automations.follow] table with link (what followed links start with) and where (the event fields that must match)"
        );
        return Ok(2);
    }
    let owner = if args.all {
        None
    } else {
        match owner(ctx, args).await {
            Ok(owner) => Some(owner),
            Err(error) => {
                eprintln!("{error}");
                return Ok(1);
            }
        }
    };
    let now = wt_app_core::feeds::epoch_ms() as i64;
    if args.rm {
        let owner = owner.unwrap_or_default();
        // A link names what it follows whatever else its address carries.
        let mut keys = Vec::new();
        for link in &args.links {
            let named = rules
                .iter()
                .filter_map(|(_, shape)| {
                    Follow::from_link(shape.shape(), link, &owner, now)
                        .or_else(|| Follow::place_from_link(shape.shape(), link, &owner, now))
                })
                .map(|follow| follow.key)
                .collect::<Vec<_>>();
            if named.is_empty() {
                eprintln!("no rule follows this link: {link}");
                return Ok(2);
            }
            keys.extend(named);
        }
        let everything = args.links.is_empty();
        let mut ended = Vec::new();
        for (rule, _) in &rules {
            let (id, owner, keys) = (rule.id.clone(), owner.clone(), keys.clone());
            ended.extend(
                ctx.database
                    .call(move |store| {
                        Ok(store.remove_mcp_follows(&id, |follow| {
                            follow.owner == owner && (everything || keys.contains(&follow.key))
                        })?)
                    })
                    .await?,
            );
        }
        follows::nudge(&ctx.config);
        let name = follows::owner_name(&owner);
        if ended.is_empty() {
            println!(
                "{name} was not following {}",
                if everything { "anything" } else { "that" }
            );
        }
        for follow in ended {
            println!("✓ {name} no longer follows {}", follow.url);
        }
        return Ok(0);
    }
    if !args.links.is_empty() {
        let owner = owner.unwrap_or_default();
        let name = follows::owner_name(&owner);
        let mut code = 0;
        for link in &args.links {
            let asked = follows::Asked {
                places: true,
                note: args.note.as_deref(),
            };
            let followed =
                follows::follow_links(&ctx.config, &ctx.database, &owner, link, now, asked).await?;
            if followed.is_empty() {
                eprintln!(
                    "no rule follows this link: {link} (followed links start with {} and name a thread or a channel)",
                    rules
                        .iter()
                        .map(|(_, shape)| shape.link.as_str())
                        .collect::<Vec<_>>()
                        .join(" or ")
                );
                code = 2;
            }
            for one in followed {
                println!(
                    "✓ {name} {} {}{} (rule {}): what happens there arrives in its session until it has been quiet for {}{}",
                    if one.new {
                        "follows"
                    } else {
                        "already follows"
                    },
                    if one.follow.is_place() {
                        "everything at "
                    } else {
                        ""
                    },
                    one.follow.url,
                    one.rule,
                    follows::quiet_words(one.quiet_days),
                    one.note
                        .filter(|_| one.new)
                        .map_or_else(String::new, |note| format!(". {note}")),
                );
            }
        }
        return Ok(code);
    }
    let state = ctx
        .database
        .call(|store| Ok(store.read_wt_state()?))
        .await?;
    let mut listed = Vec::new();
    for (rule, shape) in &rules {
        for follow in wt_core::follow::stored_follows(&state, &rule.id) {
            if owner.as_ref().is_none_or(|owner| *owner == follow.owner) {
                let ends = follow.active_at_ms.saturating_add(shape.quiet_ms());
                listed.push((rule.id.clone(), follow, ends));
            }
        }
    }
    if args.json {
        let rows = listed
            .iter()
            .map(|(rule, follow, ends)| {
                json!({
                    "rule": rule,
                    "owner": if follow.for_manager() { "manager" } else { follow.owner.as_str() },
                    "url": follow.url,
                    "label": follow.label,
                    "place": follow.is_place(),
                    "note": follow.note,
                    "createdAtMs": follow.created_at_ms,
                    "activeAtMs": follow.active_at_ms,
                    "endsAtMs": ends,
                })
            })
            .collect::<Vec<_>>();
        println!("{}", json!(rows));
        return Ok(0);
    }
    if listed.is_empty() {
        match &owner {
            Some(owner) => println!("{} follows nothing", follows::owner_name(owner)),
            None => println!("no session follows anything"),
        }
    }
    for (rule, follow, ends) in listed {
        println!(
            "{}  {rule}  {}{}{}  last active {} ago, ends in {} if quiet{}",
            follows::owner_name(&follow.owner),
            follow
                .label
                .as_ref()
                .map_or_else(String::new, |label| format!("{label}  ")),
            if follow.is_place() { "all of " } else { "" },
            follow.url,
            wt_core::age(now.saturating_sub(follow.active_at_ms)),
            wt_core::countdown(ends.saturating_sub(now)),
            follow
                .note
                .as_ref()
                .map_or_else(String::new, |note| format!("\n    note: {note}")),
        );
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use wt_app_core::test_support::CommandFixture;

    #[tokio::test]
    async fn links_are_followed_listed_and_ended_for_the_owner_named() {
        let mut fixture = CommandFixture::new().await.unwrap();
        let none = FollowArgs::default();
        assert_eq!(run(&fixture.ctx, &none).await.unwrap(), 2);
        let mut config = (*fixture.ctx.config).clone();
        config.automations = vec![wt_config::AutomationDef {
            id: "threads".into(),
            on: wt_config::AutomationTrigger::McpEvent,
            follow: Some(wt_config::McpFollow {
                link: "https://app.example.com/chats".into(),
                require: [("parentMessageId".to_owned(), "{{thread}}".to_owned())].into(),
                arguments: [("channel_ids".to_owned(), vec!["{{channel}}".to_owned()])].into(),
                ..Default::default()
            }),
            ..Default::default()
        }];
        fixture.ctx.config = std::sync::Arc::new(config);
        let ctx = &fixture.ctx;
        let args = |links: &[&str], rm: bool| FollowArgs {
            links: links.iter().map(|link| (*link).to_owned()).collect(),
            rm,
            manager: true,
            ..Default::default()
        };
        let link = "https://app.example.com/chats?channel=c&thread=t1";
        assert_eq!(run(ctx, &args(&[link], false)).await.unwrap(), 0);
        assert_eq!(run(ctx, &args(&[link], false)).await.unwrap(), 0);
        assert_eq!(
            run(ctx, &args(&["https://x.example.com/"], false))
                .await
                .unwrap(),
            2
        );
        assert_eq!(run(ctx, &args(&[], false)).await.unwrap(), 0);
        let stored = |ctx: &AppContext| {
            let database = ctx.database.clone();
            async move {
                let state = database
                    .call(|store| Ok(store.read_wt_state()?))
                    .await
                    .unwrap();
                wt_core::follow::stored_follows(&state, "threads")
            }
        };
        let follows = stored(ctx).await;
        assert_eq!(follows.len(), 1);
        assert!(follows[0].for_manager());
        // Another address of the same thread ends it; one that names
        // nothing a rule follows is refused.
        assert_eq!(
            run(ctx, &args(&["https://x.example.com/"], true))
                .await
                .unwrap(),
            2
        );
        let other = "https://app.example.com/chats?thread=t1&message=m5";
        assert_eq!(run(ctx, &args(&[other], true)).await.unwrap(), 0);
        assert!(stored(ctx).await.is_empty());
        assert_eq!(run(ctx, &args(&[link], false)).await.unwrap(), 0);
        // A link to the channel follows all of it, with the reason kept;
        // ending the thread leaves the channel and the other way round.
        let channel = "https://app.example.com/chats?channel=c";
        let mut noted = args(&[channel], false);
        noted.note = Some("cover QA until Friday".into());
        assert_eq!(run(ctx, &noted).await.unwrap(), 0);
        assert_eq!(run(ctx, &args(&[], false)).await.unwrap(), 0);
        let follows = stored(ctx).await;
        assert_eq!(follows.len(), 2);
        assert!(follows[1].is_place());
        assert_eq!(follows[1].note.as_deref(), Some("cover QA until Friday"));
        assert_eq!(run(ctx, &args(&[link], true)).await.unwrap(), 0);
        assert!(stored(ctx).await[0].is_place());
        assert_eq!(run(ctx, &args(&[link], false)).await.unwrap(), 0);
        assert_eq!(
            run(ctx, &args(&[&format!("{channel}&brand=b")], true))
                .await
                .unwrap(),
            0
        );
        assert!(!stored(ctx).await[0].is_place());
        assert_eq!(run(ctx, &args(&[], true)).await.unwrap(), 0);
        assert!(stored(ctx).await.is_empty());
        fixture.close().await.unwrap();
    }
}
