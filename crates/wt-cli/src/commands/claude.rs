use anyhow::{Context, Result, bail};
use clap::{Args, Subcommand};
use serde_json::json;
use wt_harness::ClaudeSelftestOutcome;

use wt_app_core::{
    context::AppContext,
    harness::{
        AgentRoute, AppHarness, SelectionSource, retired_slot_message, unavailable_source_message,
    },
};
use wt_ops::commands::agent::send_to;

#[derive(Debug, Clone, Args)]
pub struct ClaudeArgs {
    #[command(subcommand)]
    pub command: ClaudeCommand,
}

#[derive(Debug, Clone, Subcommand)]
pub enum ClaudeCommand {
    /// Deprecated: runs `wt agent send`, which picks the live harness.
    Send {
        /// A worktree (by slug, branch or ID) or a special session.
        target: String,
        /// The message, joined with spaces.
        #[arg(trailing_var_arg = true)]
        text: Vec<String>,
    },
    /// List live Claude sessions.
    Ls {
        /// Print machine-readable JSON with each session's details.
        #[arg(long)]
        json: bool,
    },
    /// Check how wt delivers messages to live Claude sessions: its mod, then
    /// the private Inspector transport.
    Selftest {
        /// Check only this worktree's sessions, by slug or branch (default:
        /// every live one).
        slug: Option<String>,
    },
    /// Stop the primary Claude session for a target.
    #[command(alias = "kill")]
    Stop {
        /// The worktree, by slug, branch or ID.
        target: String,
    },
}

pub async fn run(context: &AppContext, args: &ClaudeArgs) -> Result<i32> {
    if let ClaudeCommand::Send { target, text } = &args.command {
        eprintln!("`wt claude send` is deprecated; routing through `wt agent send`");
        return send_to(context, target, &text.join(" "), None, false).await;
    }
    if let ClaudeCommand::Stop { target } = &args.command
        && let Some((remote, slug)) = remote_claude_target(context, target)?
    {
        return wt_ops::remote::remote_admin_command(
            context,
            remote,
            &["claude".into(), "stop".into(), slug],
        )
        .await;
    }
    let app = AppHarness::new(context);
    let routes = app.routes(context).await?;
    if routes
        .iter()
        .any(|route| route.choice.source == SelectionSource::Unavailable)
    {
        bail!("could not inspect wt's tmux session registry");
    }
    match &args.command {
        ClaudeCommand::Send { .. } => unreachable!(),
        ClaudeCommand::Ls { json: as_json } => list_claude(context, &app, &routes, *as_json).await,
        ClaudeCommand::Selftest { slug } => selftest(context, &app, &routes, slug.as_deref()).await,
        ClaudeCommand::Stop { target } => {
            let target =
                &wt_ops::commands::agent::numbered_target(context, target, &routes).await?;
            let route = resolve_target(context, target, &routes)?;
            if route.target.remote {
                bail!(
                    "remote Claude stops require a canonical @remote/<host>/<slug> target; refusing to stop a local session for {}",
                    route.target.slug
                );
            }
            app.stop_claude(
                &route.target.slug,
                &route.target.cwd,
                route.target.managed_name.clone(),
                context,
            )
            .await?;
            println!("✓ stopped {}'s Claude session", route.target.slug);
            Ok(0)
        }
    }
}

fn remote_claude_target<'a>(
    context: &'a AppContext,
    target: &str,
) -> Result<Option<(&'a wt_config::RemoteConfig, String)>> {
    if !target.starts_with("@remote/") {
        return Ok(None);
    }
    let wt_core::WorktreeRef::Remote { host, slug } =
        wt_core::parse_worktree_ledger_key(target).context("invalid remote worktree key")?
    else {
        bail!("Claude remote target must use a remote worktree key");
    };
    let remote = configured_remote(&context.config.remotes, &host)
        .context("remote host is not configured")?;
    Ok(Some((remote, slug)))
}

/// The configured remote a ledger key names. Its identity includes the
/// remote's config, so two remotes on one SSH host stay apart.
fn configured_remote<'a>(
    remotes: &'a [wt_config::RemoteConfig],
    key: &str,
) -> Option<&'a wt_config::RemoteConfig> {
    remotes.iter().find(|remote| remote.key() == key)
}

fn resolve_target<'a>(
    context: &AppContext,
    target: &str,
    routes: &'a [AgentRoute],
) -> Result<&'a AgentRoute> {
    AppHarness::target_for(target, routes).with_context(|| {
        if target == "wt"
            && context
                .config
                .paths
                .wt_source
                .as_ref()
                .is_none_or(|path| !path.is_dir())
        {
            unavailable_source_message().to_owned()
        } else {
            retired_slot_message(target)
                .unwrap_or_else(|| format!("no live worktree or special session named {target}"))
        }
    })
}

async fn list_claude(
    context: &AppContext,
    app: &AppHarness,
    routes: &[AgentRoute],
    as_json: bool,
) -> Result<i32> {
    let inventory = app.session_inventory(context).await?;
    let mut rows = Vec::new();
    for route in routes {
        let live_names = inventory
            .iter()
            .filter(|session| {
                session.name == route.target.slug
                    || session.name.starts_with(&format!("{}~", route.target.slug))
            })
            .collect::<Vec<_>>();
        if live_names.is_empty() {
            continue;
        }
        let mut claude_route = route.clone();
        claude_route.choice.selected = Some(wt_core::HarnessId::Claude);
        claude_route.choice.source = SelectionSource::Live;
        let discovered = app.discover(&claude_route, context).await?;
        for session in discovered.into_iter().filter(|entry| {
            live_names
                .iter()
                .any(|live| live.name == entry.tmux_session_name)
        }) {
            let tmux = live_names
                .iter()
                .find(|live| live.name == session.tmux_session_name)
                .expect("filtered live entry");
            let typed = wt_harness::session_state_of(&session.extras);
            rows.push(json!({
                "slug": route.target.slug,
                "name": session.extras.managed_name,
                "session_id": session.session_id,
                "cwd": route.target.cwd,
                "tmux_session": tmux.name,
                "alive": true,
                "last_activity_ms": session.last_active_ms,
                "status": wt_harness::DerivedState::of(&typed),
                "state": typed.list_state().word(),
                "pending": typed.pending,
                "waiting_for": session.extras.waiting_for,
            }));
        }
    }
    rows.sort_by(|a, b| a["slug"].as_str().cmp(&b["slug"].as_str()));
    if as_json {
        println!("{}", serde_json::to_string_pretty(&rows)?);
    } else if rows.is_empty() {
        println!("no live Claude sessions");
    } else {
        for row in rows {
            let slug = row["slug"].as_str().unwrap_or_default();
            let name = row["name"].as_str();
            println!(
                "{}",
                name.map_or_else(|| slug.to_owned(), |name| format!("{slug} ~{name}"))
            );
        }
    }
    Ok(0)
}

async fn selftest(
    context: &AppContext,
    app: &AppHarness,
    routes: &[AgentRoute],
    wanted: Option<&str>,
) -> Result<i32> {
    let inventory = app.session_inventory(context).await?;
    let mut entries = Vec::new();
    for route in routes {
        if wanted.is_some_and(|wanted| {
            route.target.slug != wanted && route.target.branch.as_deref() != Some(wanted)
        }) {
            continue;
        }
        for session in &inventory {
            if session.name == route.target.slug
                || session.name.starts_with(&format!("{}~", route.target.slug))
            {
                entries.push((route.target.slug.as_str(), session.name.as_str()));
            }
        }
    }
    entries.sort_by(|a, b| a.1.cmp(b.1));
    if entries.is_empty() {
        println!(
            "{}",
            wanted.map_or_else(
                || "no live Claude sessions".into(),
                |slug| format!("no live Claude session for {slug}")
            )
        );
        return Ok(if wanted.is_some() { 1 } else { 0 });
    }
    let total = entries.len();
    let (mut broken, mut uninspectable) = (0, 0);
    for (_, tmux_name) in entries {
        let liveness = wt_harness::inbox_liveness_now(&context.config.paths.cache_root, tmux_name);
        let (verdict, line) = match mod_line(&liveness) {
            Ok(line) => (SelftestVerdict::Reachable, line),
            Err(why) => {
                let (verdict, line) = selftest_line(&app.claude_selftest(tmux_name, context).await);
                (verdict, format!("{why}; {line}"))
            }
        };
        match verdict {
            SelftestVerdict::Reachable => println!("✓ {tmux_name}: {line}"),
            SelftestVerdict::Uninspectable => {
                uninspectable += 1;
                println!("– {tmux_name}: {line}");
            }
            SelftestVerdict::Broken => {
                broken += 1;
                println!("✗ {tmux_name}: {line}");
            }
        }
    }
    if broken + uninspectable > 0 {
        println!(
            "{} of {total} session(s) take messages by terminal typing instead of prompt delivery; messages still arrive, but a half-typed draft in that session can be disturbed",
            broken + uninspectable
        );
    }
    // A session wt cannot inspect is not a fault unless it is the one asked about.
    Ok(i32::from(
        broken > 0 || (wanted.is_some() && uninspectable > 0),
    ))
}

/// The mod's line when it takes this session's messages, else why not.
fn mod_line(liveness: &wt_harness::InboxLiveness) -> Result<String, String> {
    match liveness {
        wt_harness::InboxLiveness::Live => Ok(
            "wt's mod delivers messages as typed prompts; slash commands run and a typed draft is kept".into(),
        ),
        wt_harness::InboxLiveness::Disabled(reason)
        | wt_harness::InboxLiveness::NotLoaded(reason) => Err(reason.clone()),
    }
}

#[derive(Debug, Eq, PartialEq)]
enum SelftestVerdict {
    Reachable,
    Uninspectable,
    Broken,
}

/// One line per session saying what prompt delivery can do there and, when it
/// cannot, the single action that restores it.
fn selftest_line(outcome: &ClaudeSelftestOutcome) -> (SelftestVerdict, String) {
    use wt_harness::ClaudeInjectFailureKind as Kind;
    match outcome {
        ClaudeSelftestOutcome::Ready {
            found_input,
            found_caret,
        } => (
            SelftestVerdict::Reachable,
            match (found_input, found_caret) {
                (true, true) => "prompt delivery works; a typed draft and its caret are kept".into(),
                (true, false) => {
                    "prompt delivery works; a typed draft is kept but its caret moves".into()
                }
                (false, _) => {
                    "prompt delivery works, but a typed draft is lost when a message arrives"
                        .into()
                }
            },
        ),
        ClaudeSelftestOutcome::Failed { kind, reason } => match kind {
            Kind::Absent => (
                SelftestVerdict::Uninspectable,
                "no inspector socket, so wt types messages into its terminal; Claude Code 2.1.339 and later cannot open one".into(),
            ),
            Kind::Stale => (
                SelftestVerdict::Uninspectable,
                format!("its inspector socket is dead; restart the session from wt ({reason})"),
            ),
            Kind::NotReady => (
                SelftestVerdict::Broken,
                format!(
                    "wt cannot find the prompt in this Claude Code version ({reason}); update wt, or report it if wt is current"
                ),
            ),
            Kind::Blocked | Kind::SubmittedUnknown | Kind::Failed => (
                SelftestVerdict::Broken,
                format!("the inspector call failed ({reason}); rerun, then restart the session from wt if it repeats"),
            ),
        },
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn configured_remote_identity_includes_config_when_ssh_host_is_shared() {
        use wt_config::RemoteConfig;
        let first = RemoteConfig {
            host: "devbox".into(),
            label: "one".into(),
            wt_path: "~/one".into(),
            config: Some("/etc/wt-one.toml".into()),
            ..Default::default()
        };
        let second = RemoteConfig {
            host: "devbox".into(),
            label: "two".into(),
            wt_path: "~/two".into(),
            config: Some("/etc/wt-two.toml".into()),
            ..Default::default()
        };
        let remotes = [first, second];
        let first_key = remotes[0].key();
        let second_key = remotes[1].key();
        assert_ne!(first_key, second_key);
        assert_eq!(
            super::configured_remote(&remotes, &first_key)
                .unwrap()
                .label,
            "one"
        );
        assert_eq!(
            super::configured_remote(&remotes, &second_key)
                .unwrap()
                .label,
            "two"
        );
        assert!(super::configured_remote(&remotes, "devbox").is_none());
    }

    use super::*;
    use wt_harness::ClaudeInjectFailureKind as Kind;

    #[test]
    fn selftest_separates_sessions_it_cannot_inspect_from_broken_delivery() {
        let failed = |kind| ClaudeSelftestOutcome::Failed {
            kind,
            reason: "why".into(),
        };
        assert_eq!(
            selftest_line(&failed(Kind::Absent)).0,
            SelftestVerdict::Uninspectable
        );
        assert_eq!(
            selftest_line(&failed(Kind::Stale)).0,
            SelftestVerdict::Uninspectable
        );
        let (verdict, line) = selftest_line(&failed(Kind::NotReady));
        assert_eq!(verdict, SelftestVerdict::Broken);
        assert!(line.contains("update wt"));
        // Delivery submits without the input fiber; only the draft is at risk.
        let (verdict, line) = selftest_line(&ClaudeSelftestOutcome::Ready {
            found_input: false,
            found_caret: false,
        });
        assert_eq!(verdict, SelftestVerdict::Reachable);
        assert!(line.contains("draft is lost"));
    }

    #[test]
    fn a_session_whose_mod_checked_in_needs_no_inspector() {
        use wt_harness::InboxLiveness;
        assert!(mod_line(&InboxLiveness::Live).unwrap().contains("wt's mod"));
        assert_eq!(
            mod_line(&InboxLiveness::NotLoaded("never checked in".into())),
            Err("never checked in".into())
        );
    }
}
