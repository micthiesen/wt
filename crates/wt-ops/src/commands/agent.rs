use std::{
    fs::File,
    io::{self, IsTerminal, Read},
    os::fd::{AsRawFd, FromRawFd, OwnedFd},
    time::Duration,
};

use anyhow::{Context, Result, bail};
use clap::{Args, Subcommand};
use wt_harness::{
    ClaudeInjectFailureKind, ClaudeMessageOutcome, ClaudeModSkip, ClaudeModSkipKind,
    HarnessMessageOutcome,
};

use wt_app_core::{
    context::AppContext,
    harness::{
        AgentRoute, AgentTargetKind, AppHarness, SelectionSource, retired_slot_message,
        unavailable_source_message,
    },
};

const MAX_STDIN_BYTES: usize = 1024 * 1024;

#[derive(Debug, Clone, Args)]
pub struct AgentArgs {
    #[command(subcommand)]
    pub command: AgentCommand,
}

#[derive(Debug, Clone, Subcommand)]
pub enum AgentCommand {
    /// List addressable targets and selected/live harnesses.
    Ls {
        /// Print machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Send text to the active harness, or the configured primary if none is live.
    ///
    /// TARGET is a worktree (by slug, branch or ID), or a special session:
    /// `manager`, `wt` (with `paths.wt_source`) or `dotfiles`; `wt agent ls`
    /// lists the ones available. With no TEXT the message is read from stdin
    /// (up to 1 MiB), or prompted for on a terminal.
    #[command(after_help = "Examples:
  wt agent send B4 \"rebase on main: the API moved\"
  wt agent send manager \"B4 and NH both rewrite the schema; which merges first?\"
  wt agent send feature/auth-ui < review.md")]
    Send {
        /// A worktree (by slug, branch or ID; `B4@name` in another listed
        /// repository), or `manager`, `wt`, `dotfiles`.
        target: String,
        /// Attach this maintenance hold's ID, so the receiver can check it
        /// with `wt hold check`.
        #[arg(long)]
        hold: Option<String>,
        /// Deliver into the agent's running turn, once the tool calls under
        /// way finish, instead of queueing behind it (Claude Code; OpenCode
        /// queues it and says so). Interrupts nothing. For feedback on the
        /// work in progress; a new task belongs in the queue.
        #[arg(long)]
        steer: bool,
        /// The message, joined with spaces; omit to read it from stdin.
        #[arg(trailing_var_arg = true)]
        text: Vec<String>,
    },
    /// Start a worktree's agent on its brief, with the bundled start skill.
    Start {
        /// The worktree, by slug, branch or ID.
        target: String,
        /// Start the Claude Code session on this model family, such as
        /// `fable` or `opus` (its latest version). Only for a session that
        /// is not running yet, and only when a specific model was asked for.
        #[arg(long, value_name = "NAME")]
        model: Option<String>,
    },
}

pub async fn run(context: &AppContext, args: &AgentArgs) -> Result<i32> {
    let app = AppHarness::new(context);
    let routes = app.routes(context).await?;
    if routes
        .iter()
        .any(|route| route.choice.source == SelectionSource::Unavailable)
    {
        bail!("could not inspect wt's tmux session registry; no harness was selected or started");
    }
    match &args.command {
        AgentCommand::Ls { json } => list(&routes, *json),
        AgentCommand::Send {
            target,
            hold,
            steer,
            text,
        } => {
            let mut text = read_message(text, &context.cancellation).await?;
            if let Some(code) =
                sent_elsewhere(context, target, &text, hold.as_deref(), *steer).await?
            {
                return Ok(code);
            }
            let target = &numbered_target(context, target, &routes).await?;
            let Some(route) = AppHarness::target_for(target, &routes) else {
                if target == "wt"
                    && context
                        .config
                        .paths
                        .wt_source
                        .as_ref()
                        .is_none_or(|path| !path.is_dir())
                {
                    bail!("{}", unavailable_source_message());
                }
                if let Some(message) = retired_slot_message(target) {
                    bail!("{message}");
                }
                bail!("unknown agent target: {target}; run `wt agent ls` to see available targets");
            };
            send_route(
                context,
                &app,
                route,
                &mut text,
                hold.as_deref(),
                *steer,
                None,
            )
            .await
        }
        AgentCommand::Start { target, model } => {
            let target = &numbered_target(context, target, &routes).await?;
            let Some(route) = AppHarness::target_for(target, &routes) else {
                if target == "wt" && context.config.paths.wt_source.is_none() {
                    bail!("{}", unavailable_source_message());
                }
                if let Some(message) = retired_slot_message(target) {
                    bail!("{message}");
                }
                bail!("unknown agent target: {target}");
            };
            if route.target.kind != AgentTargetKind::Worktree {
                bail!(
                    "wt agent start is worktree-only: {} is a special session",
                    route.target.slug
                );
            }
            let harness = route
                .choice
                .selected
                .context("harness selection is unavailable")?;
            let app = match model {
                Some(model) => {
                    let model = claude_model_alias(model)?;
                    if harness != wt_harness::HarnessId::Claude {
                        bail!(
                            "--model applies to Claude Code only; {} would start another harness",
                            route.target.slug
                        );
                    }
                    if route
                        .choice
                        .live
                        .as_ref()
                        .is_some_and(|live| live.contains(&wt_harness::HarnessId::Claude))
                    {
                        bail!(
                            "{} already has a running Claude session, which keeps the model it started with; --model applies only when wt starts the session",
                            route.target.slug
                        );
                    }
                    app.with_claude_model(&route.target, &model)
                }
                None => app,
            };
            crate::catch_up::before_start(context, route).await;
            let prompt = wt_app_core::skills::start_prompt(context, harness).await?;
            let mut body = prompt;
            // The start prompt is a whole skill; its history line says what it is.
            send_route(context, &app, route, &mut body, None, false, Some("start")).await
        }
    }
}

/// A model family name as Claude Code's `--model` takes it. Only a bare
/// family is accepted, so a session always gets that family's latest
/// version and never a pinned one.
pub fn claude_model_alias(name: &str) -> Result<String> {
    let name = name.trim().to_ascii_lowercase();
    if name.is_empty() || name.len() > 24 || !name.bytes().all(|byte| byte.is_ascii_lowercase()) {
        bail!(
            "--model takes a model family name such as fable or opus, not a version or a full model id"
        );
    }
    Ok(name)
}

/// A send another listed repository's wt makes: one to `B4@name`, and one to
/// the manager from a repository that is not the primary. `None` when the
/// target is this repository's own.
async fn sent_elsewhere(
    context: &AppContext,
    requested: &str,
    text: &str,
    hold: Option<&str>,
    steer: bool,
) -> Result<Option<i32>> {
    // `B4@relay`: a worktree of another listed repository, as the board
    // writes it. That repository's wt delivers it.
    if let Some(hosted) = wt_core::HostedWorktreeId::parse(requested)
        && let Some(repo) = context
            .config
            .other_repos()
            .find(|repo| repo.name == hosted.host())
    {
        if hold.is_some() {
            bail!(
                "a hold belongs to one repository; send it from a session in {}",
                repo.name
            );
        }
        let status = tokio::process::Command::new(
            std::env::current_exe().context("find the wt executable")?,
        )
        .args(["--repo", &repo.name, "agent", "send"])
        .args(steer.then_some("--steer"))
        .arg(hosted.on_host())
        .arg("--")
        .arg(text)
        .current_dir(&repo.main_clone)
        .env_remove("WT_AGENT")
        .env_remove("WT_ID")
        .env_remove("WT_REPO_CONFIG")
        .stdin(std::process::Stdio::null())
        .status()
        .await
        .with_context(|| format!("run wt for {}", repo.name))?;
        return Ok(Some(status.code().unwrap_or(1)));
    }
    if requested == "manager" && !context.config.is_primary() {
        let body = text.trim().to_owned();
        if body.is_empty() && hold.is_none() {
            bail!("message body is empty");
        }
        if hold.is_some() {
            bail!(
                "a hold belongs to one repository, and the manager is the primary's; send the message without --hold"
            );
        }
        let sender = std::env::var("WT_AGENT")
            .ok()
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty());
        if let Some(sent) =
            super::manager::forward_to_primary(context, "", sender.as_deref(), &body, steer, false)
                .await
        {
            return Ok(Some(sent?.code));
        }
    }
    Ok(None)
}

pub async fn send_to(
    context: &AppContext,
    requested: &str,
    text: &str,
    hold: Option<&str>,
    steer: bool,
) -> Result<i32> {
    if let Some(code) = sent_elsewhere(context, requested, text, hold, steer).await? {
        return Ok(code);
    }
    let app = AppHarness::new(context);
    let routes = app.routes(context).await?;
    if routes
        .iter()
        .any(|route| route.choice.source == SelectionSource::Unavailable)
    {
        bail!("could not inspect wt's tmux session registry; no harness was selected or started");
    }
    let Some(route) = AppHarness::target_for(requested, &routes) else {
        if requested == "wt"
            && context
                .config
                .paths
                .wt_source
                .as_ref()
                .is_none_or(|path| !path.is_dir())
        {
            bail!("{}", unavailable_source_message());
        }
        if let Some(message) = retired_slot_message(requested) {
            bail!("{message}");
        }
        bail!("unknown agent target: {requested}; run `wt agent ls` to see available targets");
    };
    if route.target.remote {
        bail!(
            "remote agent messaging is not wired to the remote runtime yet; refusing local delivery to {}",
            route.target.slug
        );
    }
    let mut body = text.trim().to_owned();
    send_route(context, &app, route, &mut body, hold, steer, None).await
}

async fn send_route(
    context: &AppContext,
    app: &AppHarness,
    route: &AgentRoute,
    body: &mut String,
    hold: Option<&str>,
    steer: bool,
    history_text: Option<&str>,
) -> Result<i32> {
    if route.target.remote {
        bail!(
            "remote agent messaging is not wired to the remote runtime yet; refusing local delivery to {}",
            route.target.slug
        );
    }
    // A hold reference is a complete message on its own.
    if body.is_empty() && hold.is_none() {
        bail!("message body is empty");
    }
    if let Some(id) = hold {
        *body = super::hold::prepare_hold_message(&super::hold::hold_path(context), id, body)?;
    }
    let sender = std::env::var("WT_AGENT")
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty());
    let record = wt_app_core::harness::MessageRecord {
        from: sender.as_deref(),
        text: history_text,
    };
    let outcome = app
        .send_recorded(
            route,
            body.as_str(),
            sender.as_deref(),
            steer,
            record,
            context,
        )
        .await?;
    log_claude_delivery(&route.target.slug, &outcome);
    if let Some(notice) = app.claude_auth_restart_notice(route, context).await {
        eprintln!("note: {notice}");
    }
    let who = super::resolve::worktree_label(context, &route.target.slug).await;
    print_delivery(context, &who, outcome, steer)
}

fn inspector_disabled() -> bool {
    std::env::var("WT_INSPECT").is_ok_and(|value| value.eq_ignore_ascii_case("off"))
}

/// What the app log records about a Claude send: the fallback that replaced
/// prompt delivery, and whether the transcript confirmed arrival. A disabled
/// inspector is a choice, not a fallback.
fn claude_delivery_record(
    outcome: &ClaudeMessageOutcome,
    inspector_disabled: bool,
) -> (Option<(ClaudeInjectFailureKind, String)>, bool) {
    match outcome {
        ClaudeMessageOutcome::Sent {
            delivered,
            fallback,
            fallback_reason,
            ..
        } => (
            fallback.filter(|_| !inspector_disabled).map(|kind| {
                (
                    kind,
                    fallback_reason
                        .clone()
                        .unwrap_or_else(|| "no reason reported".into()),
                )
            }),
            *delivered != Some(true),
        ),
        ClaudeMessageOutcome::Failed { .. } => (None, false),
    }
}

/// Write a Claude send's fallback, failure or missing receipt to the app
/// log. The sender sees these only on its own terminal, so a Claude Code
/// release that breaks prompt delivery otherwise leaves no trace across the
/// fleet.
pub fn log_claude_delivery(slug: &str, outcome: &HarnessMessageOutcome) {
    let HarnessMessageOutcome::Claude(outcome) = outcome else {
        return;
    };
    if let ClaudeMessageOutcome::Failed {
        reason,
        maybe_submitted,
    } = outcome
    {
        tracing::warn!(slug, maybe_submitted, reason, "Claude delivery failed");
        return;
    }
    if let ClaudeMessageOutcome::Sent {
        mod_skip: Some(skip),
        ..
    } = outcome
    {
        // A mod that is loaded and does not take a message is a fault; a
        // session without the mod, or a stopped one, is expected.
        if skip.kind == ClaudeModSkipKind::Unclaimed {
            tracing::warn!(slug, reason = %skip.reason, "Claude send was not taken by wt's mod");
        } else {
            tracing::info!(slug, kind = ?skip.kind, reason = %skip.reason, "Claude send did not use wt's mod");
        }
    }
    let (fallback, unconfirmed) = claude_delivery_record(outcome, inspector_disabled());
    if let Some((kind, reason)) = fallback {
        // No socket is every send to Claude Code 2.1.339 and later that
        // the mod did not take, since they cannot open one: recorded, and
        // not a warning.
        if kind == ClaudeInjectFailureKind::Absent {
            tracing::info!(slug, reason, "Claude send was typed into the terminal");
        } else {
            tracing::warn!(
                slug,
                fallback = ?kind,
                reason,
                "Claude send fell back from the prompt route to the terminal"
            );
        }
    }
    if unconfirmed {
        tracing::info!(slug, "Claude delivery was not confirmed in the transcript");
    }
}

fn list(routes: &[AgentRoute], json: bool) -> Result<i32> {
    if json {
        let value = routes
            .iter()
            .map(|route| {
                serde_json::json!({
                    "target": route.target.slug,
                    "kind": match route.target.kind { AgentTargetKind::Special => "special", AgentTargetKind::Worktree => "worktree" },
                    "branch": route.target.branch,
                    "cwd": route.target.cwd,
                    "active_harnesses": route.choice.live,
                    "selected_harness": route.choice.selected.map(|id| id.as_str()),
                    "selection": match route.choice.source { SelectionSource::Live => "live", SelectionSource::Primary => "primary", SelectionSource::Pinned => "pinned", SelectionSource::Sticky => "last-used", SelectionSource::Unavailable => "unavailable", SelectionSource::RemoteUnavailable => "remote-unavailable" },
                })
            })
            .collect::<Vec<_>>();
        println!("{}", serde_json::to_string_pretty(&value)?);
    } else {
        for route in routes {
            let kind = if route.target.kind == AgentTargetKind::Special {
                " [special]"
            } else {
                ""
            };
            let harness = route
                .choice
                .selected
                .map(|id| id.as_str())
                .unwrap_or("unavailable");
            let reason = match route.choice.source {
                SelectionSource::Live
                    if route
                        .choice
                        .live
                        .as_ref()
                        .is_some_and(|live| live.len() > 1) =>
                {
                    "multiple live; primary preference"
                }
                SelectionSource::Live => "active session",
                SelectionSource::Primary => "configured primary; no active session",
                SelectionSource::Pinned => "pinned by harness.wt_session",
                SelectionSource::Sticky => "last used here; no active session",
                SelectionSource::Unavailable => "tmux inventory unavailable",
                SelectionSource::RemoteUnavailable => "remote runtime unavailable",
            };
            println!("{}{kind}  {harness}  ({reason})", route.target.slug);
        }
    }
    Ok(0)
}

async fn read_message(
    args: &[String],
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<String> {
    if !args.is_empty() {
        if args.len() == 1 && matches!(args[0].as_str(), "-" | "/dev/stdin" | "/dev/fd/0") {
            bail!(
                "{} is not a message body; omit it to read piped stdin",
                args[0]
            );
        }
        return Ok(args.join(" ").trim().to_owned());
    }
    let bytes = read_bounded_stdin(cancel).await?;
    if bytes.len() > MAX_STDIN_BYTES {
        bail!("message stdin exceeds the {MAX_STDIN_BYTES}-byte limit");
    }
    String::from_utf8(bytes)
        .context("message stdin is not UTF-8")
        .map(|text| text.trim().to_owned())
}

#[cfg(unix)]
async fn read_bounded_stdin(cancel: &tokio_util::sync::CancellationToken) -> Result<Vec<u8>> {
    if std::io::stdin().is_terminal() {
        return wt_app_core::prompt::read_line("Message: ", cancel)
            .await?
            .map(String::into_bytes)
            .context("message input cancelled");
    }
    // SAFETY: fstat only writes to this initialized stack value.
    let mut stat = unsafe { std::mem::zeroed::<libc::stat>() };
    // SAFETY: stdin is a valid process descriptor and stat points to writable memory.
    if unsafe { libc::fstat(libc::STDIN_FILENO, &mut stat) } == -1 {
        return Err(io::Error::last_os_error()).context("inspect message stdin");
    }
    // Duplicate stdin so this reader owns its descriptor. A pipe/socket is
    // read through AsyncFd; regular files use bounded async fs work.
    // SAFETY: dup creates a new owned descriptor on success.
    let raw = unsafe { libc::dup(libc::STDIN_FILENO) };
    if raw == -1 {
        return Err(io::Error::last_os_error()).context("duplicate message stdin");
    }
    // SAFETY: raw is a new descriptor returned by dup and ownership transfers here.
    let owned = unsafe { OwnedFd::from_raw_fd(raw) };
    let file = File::from(owned);
    let file_type = stat.st_mode & libc::S_IFMT;
    if file_type == libc::S_IFREG {
        let task = tokio::task::spawn_blocking(move || {
            let mut bytes = Vec::new();
            file.take((MAX_STDIN_BYTES + 1) as u64)
                .read_to_end(&mut bytes)?;
            Ok::<_, io::Error>(bytes)
        });
        return tokio::select! {
            biased;
            _ = cancel.cancelled() => bail!("reading message stdin cancelled"),
            result = tokio::time::timeout(Duration::from_secs(30), task) => result
                .context("reading message stdin timed out")?
                .context("message stdin reader failed")?
                .context("read message stdin"),
        };
    }
    read_nonblocking(file, cancel).await
}

#[cfg(unix)]
async fn read_nonblocking(
    file: File,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<Vec<u8>> {
    use tokio::io::unix::AsyncFd;

    let fd = file.as_raw_fd();
    // `dup` shares file status flags with stdin. Record and restore O_NONBLOCK
    // through the duplicate before it closes so callers keep their flags.
    // SAFETY: fcntl F_GETFL reads status flags from the owned descriptor.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags == -1 {
        return Err(io::Error::last_os_error()).context("read message stdin flags");
    }
    // SAFETY: fcntl F_SETFL applies status flags to the valid owned descriptor.
    if unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } == -1 {
        return Err(io::Error::last_os_error()).context("make message stdin nonblocking");
    }
    let owned = NonblockingInput {
        file,
        original_flags: flags,
    };
    // SAFETY: `owned` holds the open file and always reports its descriptor,
    // and the `AsyncFd` owns it until it is dropped.
    let async_fd = unsafe { AsyncFd::register(owned) }
        .map_err(io::Error::from)
        .context("register message stdin")?;
    let mut output = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        let mut ready = tokio::select! {
            biased;
            _ = cancel.cancelled() => bail!("reading message stdin cancelled"),
            _ = tokio::time::sleep_until(deadline) => bail!("reading message stdin timed out"),
            ready = async_fd.readable() => ready.context("wait for message stdin")?,
        };
        let mut buffer = [0u8; 16 * 1024];
        let result = ready.try_io(|fd| {
            let count = unsafe {
                libc::read(
                    fd.get_ref().file.as_raw_fd(),
                    buffer.as_mut_ptr().cast(),
                    buffer.len(),
                )
            };
            if count == -1 {
                Err(io::Error::last_os_error())
            } else {
                Ok(count as usize)
            }
        });
        let count = match result {
            Ok(Ok(count)) => count,
            Ok(Err(error)) => return Err(error).context("read message stdin"),
            Err(_) => continue,
        };
        if count == 0 {
            break;
        }
        output.extend_from_slice(&buffer[..count]);
        if output.len() > MAX_STDIN_BYTES {
            bail!("message stdin exceeds the {MAX_STDIN_BYTES}-byte limit");
        }
    }
    Ok(output)
}

#[cfg(not(unix))]
async fn read_bounded_stdin(cancel: &tokio_util::sync::CancellationToken) -> Result<Vec<u8>> {
    let bytes = tokio::select! {
        biased;
        _ = cancel.cancelled() => bail!("reading message stdin cancelled"),
        result = tokio::time::timeout(Duration::from_secs(30), tokio::task::spawn_blocking(|| {
            let mut bytes = Vec::new();
            std::io::stdin()
                .take((MAX_STDIN_BYTES + 1) as u64)
                .read_to_end(&mut bytes)
                .map(|_| bytes)
        })) => result.context("reading message stdin timed out")?.context("message stdin reader failed")?.context("read message stdin")?,
    };
    if bytes.len() > MAX_STDIN_BYTES {
        bail!("message stdin exceeds the {MAX_STDIN_BYTES}-byte limit");
    }
    Ok(bytes)
}

#[cfg(unix)]
struct NonblockingInput {
    file: File,
    original_flags: i32,
}

#[cfg(unix)]
impl AsRawFd for NonblockingInput {
    fn as_raw_fd(&self) -> std::os::fd::RawFd {
        self.file.as_raw_fd()
    }
}

#[cfg(unix)]
impl Drop for NonblockingInput {
    fn drop(&mut self) {
        // SAFETY: the descriptor remains open until the file field is dropped.
        unsafe {
            libc::fcntl(self.file.as_raw_fd(), libc::F_SETFL, self.original_flags);
        }
    }
}

/// `target` as [`AppHarness::target_for`] reads it: a worktree ID (`b4`,
/// `B4`) that names no route stands for the slug of the live worktree
/// holding it. Another host's ID (`B4@cachy`) is refused with the
/// command that reaches that host.
pub async fn numbered_target(
    context: &AppContext,
    target: &str,
    routes: &[AgentRoute],
) -> Result<String> {
    if AppHarness::target_for(target, routes).is_some() {
        return Ok(target.to_owned());
    }
    super::resolve::refuse_hosted_id(target)?;
    let Some(id) = wt_core::parse_worktree_id(target) else {
        return Ok(target.to_owned());
    };
    Ok(super::resolve::stored_worktree_ids(context)
        .await
        .into_iter()
        .find_map(|(slug, held)| (held == id).then_some(slug))
        .unwrap_or_else(|| target.to_owned()))
}

fn print_delivery(
    context: &AppContext,
    who: &str,
    outcome: HarnessMessageOutcome,
    steer: bool,
) -> Result<i32> {
    let unsteerable = |harness: &str| {
        if steer {
            println!(
                "note: {harness} cannot take a message into a running turn, so this one waits for the turn to end"
            );
        }
    };
    match outcome {
        HarnessMessageOutcome::Claude(ClaudeMessageOutcome::Sent {
            transport,
            cold_started,
            delivered,
            resent,
            fallback,
            fallback_reason: _,
            mod_skip,
            unsteered,
        }) => {
            let steered = steer && unsteered.is_none();
            println!(
                "{}",
                claude_sent_line(who, transport, cold_started, steered, delivered, resent)
            );
            if let Some(reason) = unsteered {
                println!("note: not steered, so it waits for the turn to end: {reason}");
            }
            for (level, advice) in claude_fallback_advice(
                &context.config.paths.cache_root,
                mod_skip.as_ref(),
                fallback,
                inspector_disabled(),
            ) {
                println!("{level}: {advice}");
            }
            Ok(0)
        }
        HarnessMessageOutcome::Claude(ClaudeMessageOutcome::Failed {
            reason,
            maybe_submitted,
        }) => {
            bail!(
                "Claude delivery to {} failed (maybe_submitted={maybe_submitted}): {reason}",
                who
            )
        }
        HarnessMessageOutcome::OpenCode(outcome) => {
            println!(
                "sent to {} through OpenCode (cold_started={})",
                who, outcome.cold_started
            );
            unsteerable("OpenCode");
            Ok(0)
        }
    }
}

fn claude_sent_line(
    slug: &str,
    transport: wt_harness::ClaudeMessageTransport,
    cold_started: bool,
    steered: bool,
    delivered: Option<bool>,
    resent: bool,
) -> String {
    let transport = match transport {
        wt_harness::ClaudeMessageTransport::Mod => "wt's mod",
        wt_harness::ClaudeMessageTransport::Inspector => "its prompt",
        wt_harness::ClaudeMessageTransport::Terminal => "its terminal",
    };
    let receipt = match delivered {
        Some(true) => "delivered: confirmed in its transcript",
        Some(false) => {
            "not confirmed: the idle session recorded nothing within 8s; check it before resending"
        }
        None => "submitted: the session has not recorded it yet",
    };
    let mut notes = Vec::new();
    if cold_started {
        notes.push("started the session");
    }
    if steered {
        notes.push("as a steering message");
    }
    if resent {
        notes.push("pasted twice before the terminal showed it");
    }
    let notes = if notes.is_empty() {
        String::new()
    } else {
        format!(" ({})", notes.join(", "))
    };
    format!("sent to {slug} through {transport}{notes}; {receipt}")
}

/// Why a send took a later route, first wt's mod and then the inspector.
fn claude_fallback_advice(
    cache_root: &std::path::Path,
    mod_skip: Option<&ClaudeModSkip>,
    fallback: Option<ClaudeInjectFailureKind>,
    inspector_disabled: bool,
) -> Vec<(&'static str, String)> {
    if inspector_disabled {
        return vec![(
            "info",
            "wt's mod and Claude prompt injection were intentionally disabled by WT_INSPECT=off; terminal delivery was expected".into(),
        )];
    }
    let mut advice = Vec::new();
    if let Some(skip) = mod_skip {
        advice.push(claude_mod_advice(skip));
    }
    advice.extend(claude_inspector_advice(
        cache_root,
        fallback,
        mod_skip.is_some(),
    ));
    advice
}

fn claude_mod_advice(skip: &ClaudeModSkip) -> (&'static str, String) {
    let reason = &skip.reason;
    match skip.kind {
        ClaudeModSkipKind::Unclaimed => (
            "warning",
            format!("{reason}; restart the session from wt if this repeats"),
        ),
        ClaudeModSkipKind::NotLoaded => (
            "info",
            format!(
                "{reason}. Sessions this wt starts load it; `wt claude selftest` shows which have it"
            ),
        ),
        ClaudeModSkipKind::Disabled
        | ClaudeModSkipKind::LeftOut
        | ClaudeModSkipKind::SlashText
        | ClaudeModSkipKind::Dropped
        | ClaudeModSkipKind::Refused => ("info", reason.clone()),
    }
}

/// `after_mod`: the mod's line already said why it was not used, so an
/// absent socket, expected on Claude Code 2.1.339 and later, needs no more.
fn claude_inspector_advice(
    cache_root: &std::path::Path,
    fallback: Option<ClaudeInjectFailureKind>,
    after_mod: bool,
) -> Option<(&'static str, String)> {
    let kind = fallback?;
    if kind == ClaudeInjectFailureKind::Absent {
        let stale = wt_harness::stale_harness_shims(cache_root);
        if !stale.is_empty() {
            return Some((
                "warning",
                format!(
                    "stale {} harness shim(s) in {}; these can interfere with managed harness launches and may explain the missing Claude inspector socket. Remove them and start a new wt-managed session",
                    stale.join(", "),
                    cache_root.join("shims").display()
                ),
            ));
        }
    }
    if kind == ClaudeInjectFailureKind::Absent && after_mod {
        return None;
    }
    let (level, advice) = match kind {
        ClaudeInjectFailureKind::Absent => (
            "info",
            "this Claude session has no inspector socket, so the message was typed into its terminal; Claude Code 2.1.339 and later cannot open one".into(),
        ),
        ClaudeInjectFailureKind::Stale => (
            "info",
            "this session's inspector socket is dead, so the message was typed into its terminal; restart the session from wt to restore prompt delivery".into(),
        ),
        ClaudeInjectFailureKind::NotReady => (
            "info",
            "wt could not find Claude's prompt through the inspector, so the message was typed into its terminal. If `wt claude selftest` reports this session broken, this Claude Code version needs a newer wt".into(),
        ),
        ClaudeInjectFailureKind::Blocked => (
            "info",
            "Claude is waiting on a human; terminal fallback does not indicate an inspector failure".into(),
        ),
        ClaudeInjectFailureKind::SubmittedUnknown => (
            "warning",
            "the inspector submit may have been accepted; check the target transcript before retrying".into(),
        ),
        ClaudeInjectFailureKind::Failed => (
            "warning",
            "the inspector call failed, so the message was typed into its terminal; restart the session from wt if this repeats".into(),
        ),
    };
    Some((level, advice))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `wt agent send B4@cachy` reaches no local agent: it names the host.
    #[tokio::test]
    async fn another_hosts_id_is_refused_with_the_command_for_that_host() {
        let fixture = wt_app_core::test_support::CommandFixture::new()
            .await
            .unwrap();
        let error = numbered_target(&fixture.ctx, "B4@cachy", &[])
            .await
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "B4@cachy is a worktree of cachy; run the command for it: `wt --repo cachy <command> B4`"
        );
        assert_eq!(
            numbered_target(&fixture.ctx, "some-slug", &[])
                .await
                .unwrap(),
            "some-slug"
        );
        fixture.close().await.unwrap();
    }

    #[test]
    fn a_model_is_named_by_family_never_by_version() {
        assert_eq!(claude_model_alias("fable").unwrap(), "fable");
        assert_eq!(claude_model_alias(" Opus ").unwrap(), "opus");
        for refused in [
            "",
            "claude-fable-5-2",
            "opus4",
            "fable --dangerously",
            "opus[1m]",
        ] {
            assert!(claude_model_alias(refused).is_err(), "{refused:?}");
        }
    }

    #[tokio::test]
    async fn stdin_is_bounded_and_text_arguments_preserve_spaces() {
        let cancel = tokio_util::sync::CancellationToken::new();
        assert_eq!(
            read_message(&["a".into(), "b c".into()], &cancel)
                .await
                .unwrap(),
            "a b c"
        );
    }

    #[test]
    fn special_session_start_is_not_accepted_as_worktree_start() {
        let route = AgentRoute {
            target: wt_app_core::harness::AgentTarget {
                sessions: Default::default(),
                slug: "manager".into(),
                kind: AgentTargetKind::Special,
                branch: None,
                cwd: "/main".into(),
                managed_name: Some("manager".into()),
                remote: false,
            },
            choice: wt_app_core::harness::HarnessChoice {
                selected: Some(wt_core::HarnessId::Claude),
                source: SelectionSource::Primary,
                live: Some(vec![]),
            },
        };
        assert_eq!(route.target.kind, AgentTargetKind::Special);
    }

    #[test]
    fn a_sent_line_states_the_receipt_in_words() {
        use wt_harness::ClaudeMessageTransport::{Inspector, Mod, Terminal};
        assert_eq!(
            claude_sent_line("task", Inspector, false, false, Some(true), false),
            "sent to task through its prompt; delivered: confirmed in its transcript"
        );
        assert_eq!(
            claude_sent_line("task", Mod, false, false, Some(true), false),
            "sent to task through wt's mod; delivered: confirmed in its transcript"
        );
        assert_eq!(
            claude_sent_line("task", Mod, false, true, Some(true), false),
            "sent to task through wt's mod (as a steering message); delivered: confirmed in its transcript"
        );
        let unconfirmed = claude_sent_line("task", Terminal, true, false, None, true);
        assert!(
            unconfirmed.starts_with(
                "sent to task through its terminal (started the session, pasted twice"
            )
        );
        assert!(unconfirmed.ends_with("submitted: the session has not recorded it yet"));
        assert!(!unconfirmed.contains("None"));
    }

    #[test]
    fn the_log_records_a_fallback_with_its_reason_and_an_unconfirmed_send() {
        use wt_harness::ClaudeMessageTransport::{Inspector, Terminal};
        let sent = |transport, delivered, fallback: Option<ClaudeInjectFailureKind>| {
            ClaudeMessageOutcome::Sent {
                transport,
                cold_started: false,
                delivered,
                resent: false,
                fallback,
                fallback_reason: fallback.map(|_| "prompt element not found".to_owned()),
                mod_skip: None,
                unsteered: None,
            }
        };
        let fell_back = sent(
            Terminal,
            Some(true),
            Some(ClaudeInjectFailureKind::NotReady),
        );
        assert_eq!(
            claude_delivery_record(&fell_back, false),
            (
                Some((
                    ClaudeInjectFailureKind::NotReady,
                    "prompt element not found".to_owned()
                )),
                false
            )
        );
        // Terminal delivery chosen with WT_INSPECT=off is not a fallback.
        assert_eq!(claude_delivery_record(&fell_back, true), (None, false));
        assert_eq!(
            claude_delivery_record(&sent(Inspector, Some(true), None), false),
            (None, false)
        );
        for receipt in [None, Some(false)] {
            assert_eq!(
                claude_delivery_record(&sent(Inspector, receipt, None), false),
                (None, true)
            );
        }
    }

    #[test]
    fn fallback_advice_distinguishes_intentional_disable_and_stale_shims() {
        let cache = tempfile::tempdir().unwrap();
        let disabled = claude_fallback_advice(
            cache.path(),
            None,
            Some(ClaudeInjectFailureKind::Failed),
            true,
        );
        assert_eq!(disabled.len(), 1);
        assert_eq!(disabled[0].0, "info");
        assert!(disabled[0].1.contains("WT_INSPECT=off"));

        let shim_dir = cache.path().join("shims");
        std::fs::create_dir_all(&shim_dir).unwrap();
        std::fs::write(shim_dir.join("claude"), "stale").unwrap();
        let advice = claude_fallback_advice(
            cache.path(),
            None,
            Some(ClaudeInjectFailureKind::Absent),
            false,
        );
        assert_eq!(advice[0].0, "warning");
        assert!(advice[0].1.contains(&shim_dir.display().to_string()));

        let intentional = claude_fallback_advice(
            cache.path(),
            None,
            Some(ClaudeInjectFailureKind::Absent),
            true,
        );
        assert_eq!(intentional[0].0, "info");
        assert!(intentional[0].1.contains("intentionally disabled"));
    }

    /// A session without the mod is expected and says so once; a loaded
    /// mod that does not take a message is a warning.
    #[test]
    fn fallback_advice_says_why_wts_mod_was_not_used() {
        let cache = tempfile::tempdir().unwrap();
        let skip = |kind| ClaudeModSkip {
            kind,
            reason: "wt's Claude Code mod has never checked in for this session".into(),
        };
        let absent = claude_fallback_advice(
            cache.path(),
            Some(&skip(ClaudeModSkipKind::NotLoaded)),
            Some(ClaudeInjectFailureKind::Absent),
            false,
        );
        assert_eq!(absent.len(), 1, "{absent:?}");
        assert_eq!(absent[0].0, "info");
        assert!(absent[0].1.contains("never checked in"));
        assert!(absent[0].1.contains("wt claude selftest"));

        let unclaimed = claude_fallback_advice(
            cache.path(),
            Some(&skip(ClaudeModSkipKind::Unclaimed)),
            Some(ClaudeInjectFailureKind::Absent),
            false,
        );
        assert_eq!(unclaimed.len(), 1);
        assert_eq!(unclaimed[0].0, "warning");

        // A stale inspector is still reported after the mod's line.
        let stale = claude_fallback_advice(
            cache.path(),
            Some(&skip(ClaudeModSkipKind::Dropped)),
            Some(ClaudeInjectFailureKind::Stale),
            false,
        );
        assert_eq!(stale.len(), 2);
        assert!(stale[1].1.contains("inspector socket is dead"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cancelling_pipe_read_restores_flags_and_does_not_wait_for_eof() {
        use std::os::fd::{FromRawFd, OwnedFd};
        let mut pipe = [0; 2];
        // SAFETY: pipe writes two valid descriptors to the initialized array.
        assert_eq!(unsafe { libc::pipe(pipe.as_mut_ptr()) }, 0);
        // Keep the writer open: the reader can finish only when cancelled.
        // SAFETY: pipe returned distinct owned descriptors.
        let reader = File::from(unsafe { OwnedFd::from_raw_fd(pipe[0]) });
        let sentinel = unsafe { libc::dup(reader.as_raw_fd()) };
        assert_ne!(sentinel, -1);
        // SAFETY: dup returned an independently owned descriptor.
        let _sentinel = unsafe { OwnedFd::from_raw_fd(sentinel) };
        // SAFETY: the second pipe descriptor is independently owned.
        let _writer = unsafe { OwnedFd::from_raw_fd(pipe[1]) };
        let before = unsafe { libc::fcntl(sentinel, libc::F_GETFL) };
        let cancel = tokio_util::sync::CancellationToken::new();
        let task_cancel = cancel.clone();
        let task = tokio::spawn(async move { read_nonblocking(reader, &task_cancel).await });
        for _ in 0..100 {
            if unsafe { libc::fcntl(sentinel, libc::F_GETFL) } & libc::O_NONBLOCK != 0 {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert_ne!(
            unsafe { libc::fcntl(sentinel, libc::F_GETFL) } & libc::O_NONBLOCK,
            0
        );
        cancel.cancel();
        let error = tokio::time::timeout(Duration::from_millis(500), task)
            .await
            .expect("cancelled read should finish without pipe EOF")
            .unwrap()
            .unwrap_err();
        assert!(error.to_string().contains("cancelled"));
        assert_eq!(unsafe { libc::fcntl(sentinel, libc::F_GETFL) }, before);
    }
}
