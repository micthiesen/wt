//! MCP Events (SEP-3415, extension `io.modelcontextprotocol/events`): one
//! subscription per `mcp.event` automation rule, delivered by `events/poll` or,
//! when the server's `delivery` allows and it offers push for the event, by
//! an `events/stream` of its own, up to the server's `max_streams`. A stream
//! is only another way to obtain the same events: every poll result and every
//! streamed event is written to wt state in one mutation, the new cursor
//! beside the events it carried, so a crash replays undispatched events
//! instead of losing them, and either mode resumes from the cursor the other
//! left. The automation engine fires
//! from those pending events; dedupe is the ledger's fire key (rule and
//! `eventId`), never the cursor. Webhook delivery is not used: a laptop has
//! no address the server can reach.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Value, json};
use wt_app_core::{
    context::AppContext,
    credentials::{self, CredentialDown},
};
use wt_config::{AutomationDef, AutomationTrigger, McpDelivery, McpServerConfig};
use wt_core::feed::{FeedEvent, McpDropped, McpHealth};
use wt_platform::process::{CommandSpec, ProcessError};

use crate::mcp_delivery::DeliveryBoard;

const PROTOCOL_VERSION: &str = "2026-07-28";
const EXTENSION: &str = "io.modelcontextprotocol/events";
const USER_AGENT: &str = "wt (+https://github.com/micthiesen/wt)";
/// The SEP's suggested floor: a server cannot drive a tighter loop.
const MIN_POLL: Duration = Duration::from_secs(1);
const DEFAULT_POLL: Duration = Duration::from_secs(60);
const MAX_POLL: Duration = Duration::from_secs(15 * 60);
const FIRST_RETRY: Duration = Duration::from_secs(30);
const TOKEN_TIMEOUT: Duration = Duration::from_secs(15);
const TOKEN_OUTPUT_LIMIT: usize = 16 * 1024;
const MAX_EVENTS: u64 = 50;
/// Polls one pass may make while the server reports `hasMore`.
const MAX_DRAIN: usize = 20;
const MAX_REPLY_BYTES: usize = 1024 * 1024;
/// Longest stored or prompted string in an event payload.
const MAX_FIELD_CHARS: usize = 2000;
/// `events/list` pages read before deciding how to deliver.
const MAX_LIST_PAGES: usize = 10;
/// The spec: a client that hears nothing for three granted heartbeats
/// treats the stream as dead.
const SILENCE_HEARTBEATS: u32 = 3;
/// The user is at their cap of open streams (Acme: `data.limit: "streams"`).
const STREAM_LIMITED: i64 = -32025;
/// The stream's arguments are wrong (Acme: it names nothing to watch).
const INVALID_PARAMS: i64 = -32602;
/// The event type is not offered over push.
const UNSUPPORTED: i64 = -32026;
/// wt's own code: the server confirmed a stream with no cursor to resume.
const NO_CURSOR: i64 = 0;
const POLL_CONFIGURED: &str = "delivery = \"poll\"";

/// Delays the delivery loop uses; tests shorten them.
#[derive(Clone, Copy, Debug)]
struct Timing {
    poll_retry: Duration,
    stream_retry: Duration,
    stream_max_retry: Duration,
    /// A stream that lived this long was working: its end restarts the
    /// backoff, and a failure streak before it is over.
    healthy_after: Duration,
    /// How long a stream refused at the server's stream limit waits.
    refused_retry: Duration,
    /// Failing this long without a healthy stream raises one notice.
    failing_notice: Duration,
    /// Until the first message: the server settles its first read and the
    /// stream slot before it answers.
    open_timeout: Duration,
    /// The spec's recommended interval when the server grants none.
    heartbeat: Duration,
    /// A stream due again this soon is waited for rather than polled around.
    stream_soon: Duration,
    /// How often a rule that follows links looks for the nudge that its
    /// follows changed: one `stat`.
    follows_glance: Duration,
}

impl Timing {
    const LIVE: Self = Self {
        poll_retry: FIRST_RETRY,
        stream_retry: Duration::from_secs(1),
        stream_max_retry: Duration::from_secs(5 * 60),
        healthy_after: Duration::from_secs(60),
        refused_retry: Duration::from_secs(10 * 60),
        failing_notice: Duration::from_secs(5 * 60),
        open_timeout: Duration::from_secs(30),
        heartbeat: Duration::from_secs(30),
        stream_soon: Duration::from_secs(5),
        follows_glance: Duration::from_secs(1),
    };
}

/// Start a delivery loop for each `mcp.event` rule. Each stops with `token`,
/// which drops an open stream's connection: that is how a client cancels one.
pub fn start(
    scope: &wt_runtime::TaskScope,
    ctx: &AppContext,
    token: tokio_util::sync::CancellationToken,
) {
    let rules = ctx
        .config
        .automations
        .iter()
        .filter(|rule| rule.on == AutomationTrigger::McpEvent)
        .collect::<Vec<_>>();
    // What a prompt must carry for the hook command to look further.
    let links = wt_app_core::follows::rules(&ctx.config)
        .map(|(_, follow)| follow.link.clone())
        .collect::<Vec<_>>();
    if let Err(error) =
        wt_harness::claude_hooks::list_follow_links(&ctx.config.paths.cache_root, &links)
    {
        tracing::warn!(%error, "cannot list the links sessions follow; a prompt will not follow one by itself");
    }
    if rules.is_empty() {
        return;
    }
    let board = Arc::new(DeliveryBoard::new(crate::mcp_delivery::report_path(
        &ctx.config,
    )));
    let mut servers = BTreeMap::<String, Arc<ServerShared>>::new();
    for rule in &rules {
        let Some((name, server)) = rule
            .server
            .as_ref()
            .and_then(|name| Some((name, ctx.config.mcp_servers.get(name)?)))
        else {
            continue;
        };
        let shared = servers
            .entry(name.clone())
            .or_insert_with(|| Arc::new(ServerShared::new(name, server.max_streams, &rules)))
            .clone();
        let poller = match Poller::new(
            ctx.clone(),
            (*rule).clone(),
            server.clone(),
            shared,
            board.clone(),
            Timing::LIVE,
        ) {
            Ok(poller) => poller,
            Err(error) => {
                attention_error(rule, &format!("{error:#}"));
                continue;
            }
        };
        let token = token.clone();
        scope.spawn(async move { poller.run(token).await });
    }
}

/// What the rules of one configured server share.
struct ServerShared {
    name: String,
    /// Each rule on this server with its event, in configuration order: the
    /// first `max_streams` whose event the server offers over push stream.
    rules: Vec<(String, String)>,
    max_streams: usize,
    /// Each event type's delivery modes, from `events/list`, read once.
    offers: tokio::sync::OnceCell<BTreeMap<String, Vec<String>>>,
    /// The server's stream limit was reported, so another rule refused at
    /// it polls without a second notice.
    limit_told: std::sync::atomic::AtomicBool,
}

impl ServerShared {
    fn new(name: &str, max_streams: u32, rules: &[&AutomationDef]) -> Self {
        Self {
            name: name.to_owned(),
            rules: rules
                .iter()
                .filter(|rule| rule.server.as_deref() == Some(name))
                .map(|rule| (rule.id.clone(), rule.event.clone().unwrap_or_default()))
                .collect(),
            max_streams: usize::try_from(max_streams).unwrap_or(usize::MAX),
            offers: tokio::sync::OnceCell::new(),
            limit_told: std::sync::atomic::AtomicBool::new(false),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
enum Plan {
    Stream,
    /// Poll, for this reason.
    Poll(String),
}

/// How a rule receives events, and a notice when that is not what its
/// server's `delivery` asked for.
fn decide(
    rule: &AutomationDef,
    delivery: McpDelivery,
    server: &ServerShared,
    offers: &BTreeMap<String, Vec<String>>,
) -> (Plan, Option<String>) {
    if delivery == McpDelivery::Poll {
        return (Plan::Poll(POLL_CONFIGURED.into()), None);
    }
    let pushes = |event: &str| {
        offers
            .get(event)
            .is_some_and(|modes| modes.iter().any(|mode| mode == "push"))
    };
    let event = rule.event.as_deref().unwrap_or_default();
    if !pushes(event) {
        let reason = format!("{} does not offer {event} over events/stream", server.name);
        let notice = (delivery == McpDelivery::Stream)
            .then(|| format!("delivery = \"stream\", but {reason}; polling instead"));
        return (Plan::Poll(reason), notice);
    }
    // One subscription is one stream, and servers cap the streams a user
    // holds (Acme: 5, 10 for admins), so a server gets `max_streams`.
    let holders = server
        .rules
        .iter()
        .filter(|(_, event)| pushes(event))
        .map(|(id, _)| id.as_str())
        .take(server.max_streams)
        .collect::<Vec<_>>();
    if holders.contains(&rule.id.as_str()) {
        return (Plan::Stream, None);
    }
    let held = match holders.as_slice() {
        [one] => format!("rule {one} holds {}'s stream", server.name),
        many => format!("rules {} hold {}'s streams", many.join(", "), server.name),
    };
    (
        Plan::Poll(format!("past max_streams = {}: {held}", server.max_streams)),
        None,
    )
}

/// How one `events/stream` request ended.
#[derive(Debug)]
enum StreamEnd {
    /// The server ended it (its lifetime, a final result, or a clean end of
    /// the response after confirming): reconnect with the cursor.
    Closed {
        healthy: bool,
    },
    /// A network error, heartbeat silence, or a failure after confirming.
    Failed {
        error: anyhow::Error,
        healthy: bool,
    },
    /// A JSON-RPC error before the stream was confirmed.
    Refused {
        code: i64,
        message: String,
    },
    /// What the rule's sessions follow changed, so its arguments did: open
    /// again at once, from the cursor.
    Changed,
    Cancelled,
}

/// The stream's retry state, kept across reconnects.
struct StreamHealth {
    retry: Duration,
    /// When the stream (or the delivery plan) may be tried again.
    next_at: Option<Instant>,
    failing_since: Option<Instant>,
    failing_told: bool,
    refused_told: bool,
}

struct Poller {
    ctx: AppContext,
    rule: AutomationDef,
    client: McpClient,
    shared: Arc<ServerShared>,
    board: Arc<DeliveryBoard>,
    timing: Timing,
    /// The error last reported on the attention feed, said once until it
    /// changes, in either mode.
    reported: Option<String>,
    stream: StreamHealth,
    /// The rule as the server is asked: its arguments with what its follows
    /// add. The rule itself for one that follows nothing.
    wire: AutomationDef,
    follows: Followed,
}

/// How often the follows are read again with no nudge: a follow ends by
/// going quiet, which nothing announces.
const FOLLOWS_REREAD: Duration = Duration::from_secs(60);
const NOT_FOLLOWED: &str = "nobody follows it";

/// What a rule's sessions follow, as last read from wt state.
#[derive(Default)]
struct Followed {
    list: Vec<wt_core::follow::Follow>,
    read_at: Option<Instant>,
    /// The nudge file's time when the list was read.
    stamp: Option<std::time::SystemTime>,
    /// The cursor was dropped while nothing was followed.
    cursor_dropped: bool,
    /// When the nudge file is next looked at. Kept here because the wait
    /// is dropped and started again on every stream message: a clock that
    /// restarted with it would never ring on a busy stream.
    glance_at: Option<Instant>,
}

impl Poller {
    fn new(
        ctx: AppContext,
        rule: AutomationDef,
        server: McpServerConfig,
        shared: Arc<ServerShared>,
        board: Arc<DeliveryBoard>,
        timing: Timing,
    ) -> Result<Self> {
        Ok(Self {
            ctx,
            client: McpClient::new(server)?,
            shared,
            board,
            stream: StreamHealth {
                retry: timing.stream_retry,
                next_at: None,
                failing_since: None,
                failing_told: false,
                refused_told: false,
            },
            timing,
            wire: rule.clone(),
            rule,
            reported: None,
            follows: Followed::default(),
        })
    }

    fn follow_stamp(&self) -> Option<std::time::SystemTime> {
        std::fs::metadata(wt_app_core::follows::stamp_path(&self.ctx.config))
            .and_then(|meta| meta.modified())
            .ok()
    }

    /// Read what the rule's sessions follow, ending the follows that went
    /// quiet. Returns whether what the server is asked changed.
    async fn read_follows(&mut self) -> Result<bool> {
        let Some(shape) = self.rule.follow.clone() else {
            return Ok(false);
        };
        let stamp = self.follow_stamp();
        let rule = self.rule.id.clone();
        let now = now_ms();
        let (follows, ended) = self
            .ctx
            .database
            .call(move |store| {
                let quiet = shape.quiet_ms();
                let ended =
                    store.remove_mcp_follows(&rule, |follow| follow.quiet_since(now, quiet))?;
                let state = store.read_wt_state()?;
                let follows = wt_core::follow::stored_follows(&state, &rule);
                store.drop_unfollowed_mcp_events(&rule, &follows)?;
                Ok((follows, ended))
            })
            .await
            .context("read the followed links")?;
        for follow in &ended {
            let owner = wt_app_core::follows::owner_name(&follow.owner);
            let quiet = wt_app_core::follows::quiet_words(
                self.rule
                    .follow
                    .as_ref()
                    .map_or(0.0, |follow| follow.quiet_days),
            );
            tracing::info!(
                event_channel = "activity",
                event_source = %follow.owner,
                event_text = %format!(
                    "stopped following {} for {owner}: quiet for {quiet}",
                    wt_core::sanitize_terminal_text(
                        follow.label.as_deref().unwrap_or(&follow.url)
                    )
                ),
                rule = %self.rule.id,
                "a followed link went quiet"
            );
        }
        let arguments = wt_core::follow::merged_arguments(&self.rule.arguments, &follows);
        let changed =
            arguments != self.wire.arguments || follows.is_empty() != self.follows.list.is_empty();
        self.wire.arguments = arguments;
        self.follows.list = follows;
        self.follows.read_at = Some(Instant::now());
        self.follows.stamp = stamp;
        Ok(changed)
    }

    /// Resolves once what the server is asked has changed: checked when a
    /// follow is added or ended (the nudge file) and every minute. Never,
    /// for a rule that follows nothing.
    async fn follows_changed(&mut self) {
        if self.rule.follow.is_none() {
            return std::future::pending().await;
        }
        loop {
            let at = *self
                .follows
                .glance_at
                .get_or_insert_with(|| Instant::now() + self.timing.follows_glance);
            tokio::time::sleep_until(at.into()).await;
            self.follows.glance_at = None;
            let due = self
                .follows
                .read_at
                .is_none_or(|at| at.elapsed() >= FOLLOWS_REREAD)
                || self.follow_stamp() != self.follows.stamp;
            if due {
                match self.read_follows().await {
                    Ok(true) => return,
                    Ok(false) => {}
                    Err(error) => {
                        tracing::warn!(rule = %self.rule.id, error = %format!("{error:#}"), "cannot read the followed links");
                        self.follows.read_at = Some(Instant::now());
                    }
                }
            }
        }
    }

    /// With nothing followed the rule asks the server nothing, and what it
    /// follows next starts from then, not from an old cursor.
    async fn rest_unfollowed(&mut self) {
        self.board.update(&self.rule.id, |entry| {
            entry.mode = "idle".into();
            entry.reason = Some("no session follows a link".into());
            entry.down_since_ms = None;
        });
        if !std::mem::replace(&mut self.follows.cursor_dropped, true) {
            let rule = self.rule.id.clone();
            let subscription = wt_automations::mcp_subscription(&self.rule);
            let day = time::OffsetDateTime::now_utc().date().to_string();
            let dropped = self
                .ctx
                .database
                .call(move |store| {
                    Ok(store.record_mcp_poll(
                        &rule,
                        &subscription,
                        None,
                        &[],
                        &BTreeMap::new(),
                        &day,
                        now_ms(),
                    )?)
                })
                .await;
            if let Err(error) = dropped {
                tracing::warn!(rule = %self.rule.id, error = %format!("{error:#}"), "cannot drop the cursor of a rule that follows nothing");
                self.follows.cursor_dropped = false;
            }
        }
    }

    async fn run(mut self, token: tokio_util::sync::CancellationToken) {
        let configured = self.client.server.delivery;
        let mut retry = self.timing.poll_retry;
        let mut discovered = false;
        let mut plan =
            (configured == McpDelivery::Poll).then(|| Plan::Poll(POLL_CONFIGURED.into()));
        self.board.update(&self.rule.id, |entry| {
            entry.server = self.shared.name.clone();
            entry.event = self.rule.event.clone().unwrap_or_default();
            entry.configured = configured.as_str().to_owned();
            entry.mode = "poll".into();
            entry.reason = Some(match &plan {
                Some(Plan::Poll(reason)) => reason.clone(),
                _ => "deciding: wt has not yet read what the server offers".into(),
            });
        });
        loop {
            if token.is_cancelled() {
                return;
            }
            if self.rule.follow.is_some() {
                // Unread is not empty: only a list that was read may rest
                // the rule and drop its cursor.
                if self.follows.read_at.is_none()
                    && let Err(error) = self.read_follows().await
                {
                    self.report(format!("{error:#}"));
                    tokio::select! {
                        _ = token.cancelled() => return,
                        _ = tokio::time::sleep(self.timing.poll_retry) => {}
                    }
                    continue;
                }
                if self.follows.list.is_empty() {
                    self.rest_unfollowed().await;
                    tokio::select! {
                        _ = token.cancelled() => return,
                        _ = self.follows_changed() => {}
                    }
                    continue;
                }
                self.follows.cursor_dropped = false;
                let reason = match &plan {
                    Some(Plan::Poll(reason)) => reason.clone(),
                    _ => "opening the stream".into(),
                };
                self.board.update(&self.rule.id, |entry| {
                    if entry.mode == "idle" {
                        entry.mode = "poll".into();
                        entry.reason = Some(reason);
                    }
                });
            }
            if let Some(wait) = self.credential_held() {
                self.board.update(&self.rule.id, |entry| {
                    entry.reason = Some("waiting: the server's credential was refused".into());
                });
                // A refresh or a working credential elsewhere ends the wait.
                tokio::select! {
                    _ = token.cancelled() => return,
                    _ = self.ctx.credentials.changed() => {}
                    _ = tokio::time::sleep(wait) => {}
                }
                continue;
            }
            if plan.is_none() && self.stream_due() {
                match self.plan(&mut discovered, &token).await {
                    Ok((next, notice)) => {
                        if let Some(notice) = notice {
                            attention_warn(&self.rule, &notice);
                        }
                        if let Plan::Poll(reason) = &next {
                            self.board.update(&self.rule.id, |entry| {
                                entry.mode = "poll".into();
                                entry.reason = Some(reason.clone());
                            });
                        }
                        plan = Some(next);
                    }
                    Err(_) if token.is_cancelled() => return,
                    // Polled meanwhile, so events still arrive.
                    Err(error) => self.stream_failed(&error),
                }
            }
            if plan == Some(Plan::Stream) && self.stream_due() {
                match self.stream_once(&token).await {
                    StreamEnd::Cancelled => return,
                    end => {
                        if let Some(reason) = self.after_stream(end) {
                            plan = Some(Plan::Poll(reason));
                        }
                    }
                }
                continue;
            }
            let until_stream = matches!(plan, None | Some(Plan::Stream)).then(|| {
                self.stream.next_at.map_or(Duration::ZERO, |at| {
                    at.saturating_duration_since(Instant::now())
                })
            });
            let wait = match until_stream {
                Some(until) if until <= self.timing.stream_soon => until,
                _ => {
                    let wait = match self.pass(&mut discovered, &token).await {
                        Ok(wait) => {
                            self.recovered();
                            retry = self.timing.poll_retry;
                            wait
                        }
                        Err(_) if token.is_cancelled() => return,
                        Err(error) => {
                            let message = format!("{error:#}");
                            self.board.update(&self.rule.id, |entry| {
                                entry.last_error = Some(message.clone());
                                entry.last_error_ms = Some(now_ms());
                            });
                            match error.downcast_ref::<CredentialDown>() {
                                Some(down) => self.refused(down),
                                None => self.report(message),
                            }
                            let wait = retry;
                            retry = (retry * 2).min(MAX_POLL);
                            wait
                        }
                    };
                    until_stream.map_or(wait, |until| wait.min(until))
                }
            };
            tokio::select! {
                _ = token.cancelled() => return,
                _ = tokio::time::sleep(wait) => {}
                _ = self.follows_changed() => {}
            }
        }
    }

    fn stream_due(&self) -> bool {
        self.stream.next_at.is_none_or(|at| Instant::now() >= at)
    }

    /// Say an error on the attention feed, once until it changes.
    fn report(&mut self, message: String) {
        if self.reported.as_deref() != Some(message.as_str()) {
            attention_error(&self.rule, &message);
            self.reported = Some(message);
        }
    }

    fn recovered(&mut self) {
        self.ctx.credentials.accept(&self.credential());
        if self.reported.take().is_some() {
            health(&self.rule, McpHealth::Recovered, None);
        }
    }

    /// The server's credential, which every rule on it shares.
    fn credential(&self) -> String {
        credentials::mcp_server(&self.shared.name)
    }

    /// The server or the token helper refused the credential: one line for
    /// the server, not one per rule and failed request.
    fn refused(&mut self, down: &CredentialDown) {
        self.ctx
            .credentials
            .refuse(&self.credential(), &down.detail, credentials::now_ms());
    }

    /// How long to leave the server alone while its credential is refused.
    fn credential_held(&self) -> Option<Duration> {
        let now = credentials::now_ms();
        let refusal = self.ctx.credentials.held(&self.credential(), now)?;
        let wait = u64::try_from(refusal.retry_at_ms.saturating_sub(now)).unwrap_or(0);
        Some(Duration::from_millis(wait.max(1)))
    }

    /// Read what the server offers (once per server) and decide.
    async fn plan(
        &mut self,
        discovered: &mut bool,
        token: &tokio_util::sync::CancellationToken,
    ) -> Result<(Plan, Option<String>)> {
        if !*discovered {
            self.client.require_events(&self.ctx, token).await?;
            *discovered = true;
        }
        let (client, ctx) = (&mut self.client, &self.ctx);
        let offers = self
            .shared
            .offers
            .get_or_try_init(|| client.list_events(ctx, token))
            .await?;
        Ok(decide(
            &self.rule,
            self.client.server.delivery,
            &self.shared,
            offers,
        ))
    }

    /// Schedule the next stream attempt after an end, and return a reason
    /// to poll for good when the server refused it for a reason a retry
    /// cannot fix.
    fn after_stream(&mut self, end: StreamEnd) -> Option<String> {
        let now = Instant::now();
        match end {
            StreamEnd::Cancelled => None,
            StreamEnd::Changed => {
                self.stream.next_at = None;
                None
            }
            // The server's own close is routine (Acme ends every stream
            // after 15 minutes): no notice, and back at once.
            StreamEnd::Closed { healthy: true } => {
                self.stream.retry = self.timing.stream_retry;
                self.stream.next_at = Some(now + jitter(self.timing.stream_retry));
                None
            }
            // Closed again and again before it ever settled: back off, so a
            // server that ends every stream at once is no busy loop.
            StreamEnd::Closed { healthy: false } => {
                self.stream.next_at = Some(now + jitter(self.stream.retry));
                self.stream.retry = (self.stream.retry * 2).min(self.timing.stream_max_retry);
                None
            }
            StreamEnd::Failed { error, healthy } => {
                if healthy {
                    self.stream.retry = self.timing.stream_retry;
                }
                self.stream_failed(&error);
                None
            }
            StreamEnd::Refused { code, message } if code == STREAM_LIMITED => {
                let minutes = self.timing.refused_retry.as_secs().div_ceil(60);
                // Rules past the server's limit are all refused alike: one
                // notice for the server, not one per rule.
                if !self.stream.refused_told {
                    self.stream.refused_told = true;
                    if !self
                        .shared
                        .limit_told
                        .swap(true, std::sync::atomic::Ordering::Relaxed)
                    {
                        attention_warn(
                            &self.rule,
                            &format!(
                                "{} refused an event stream at its stream limit: {message}. Rules past the limit poll instead and try their stream again every {minutes} minutes; set max_streams on {} to the server's limit to stop asking",
                                self.shared.name, self.shared.name
                            ),
                        );
                    }
                }
                self.stream.next_at = Some(now + self.timing.refused_retry);
                self.board.update(&self.rule.id, |entry| {
                    entry.mode = "poll".into();
                    entry.reason = Some(format!(
                        "the server refused a stream at its stream limit; trying again every {minutes}m"
                    ));
                    entry.last_error = Some(message.clone());
                    entry.last_error_ms = Some(now_ms());
                });
                None
            }
            StreamEnd::Refused { code, message }
                if code == INVALID_PARAMS || code == UNSUPPORTED || code == NO_CURSOR =>
            {
                let reason = if code == NO_CURSOR {
                    message.clone()
                } else {
                    format!("the server refused the stream: {message} ({code})")
                };
                attention_warn(
                    &self.rule,
                    &format!(
                        "{}; polling instead. Fix the rule's arguments or set delivery = \"poll\" on {}",
                        reason, self.shared.name
                    ),
                );
                self.board.update(&self.rule.id, |entry| {
                    entry.mode = "poll".into();
                    entry.reason = Some(reason.clone());
                    entry.last_error = Some(message.clone());
                    entry.last_error_ms = Some(now_ms());
                });
                Some(reason)
            }
            StreamEnd::Refused { code, message } => {
                self.stream_failed(&anyhow!("events/stream failed: {message} ({code})"));
                None
            }
        }
    }

    /// Back off after a failed stream (or plan), polling meanwhile when the
    /// wait is long. A refused credential is reported at once, as a poll's
    /// is; anything else only once it has gone on for a while.
    fn stream_failed(&mut self, error: &anyhow::Error) {
        let message = format!("{error:#}");
        let now = Instant::now();
        let since = *self.stream.failing_since.get_or_insert(now);
        let down_since_ms = now_ms() - i64::try_from((now - since).as_millis()).unwrap_or(0);
        if let Some(down) = error.downcast_ref::<CredentialDown>() {
            self.refused(down);
        } else if !self.stream.failing_told && now - since >= self.timing.failing_notice {
            self.stream.failing_told = true;
            attention_warn(
                &self.rule,
                &format!(
                    "the event stream from {} has been failing for {} minutes: {message}. Polling between attempts",
                    self.shared.name,
                    (now - since).as_secs() / 60
                ),
            );
        }
        let wait = jitter(self.stream.retry);
        self.stream.retry = (self.stream.retry * 2).min(self.timing.stream_max_retry);
        self.stream.next_at = Some(now + wait);
        self.board.update(&self.rule.id, |entry| {
            entry.mode = "reconnecting".into();
            entry.reason = Some(format!("retrying the stream in {}s", wait.as_secs().max(1)));
            entry.down_since_ms = Some(down_since_ms);
            entry.last_error = Some(message.clone());
            entry.last_error_ms = Some(now_ms());
        });
    }

    /// The stream has run long enough to count as working.
    fn stream_healthy(&mut self) {
        self.stream.failing_since = None;
        self.stream.retry = self.timing.stream_retry;
        if std::mem::take(&mut self.stream.failing_told) {
            health(&self.rule, McpHealth::StreamRecovered, None);
        }
        self.recovered();
    }

    /// One `events/stream` request, from the stored cursor until it ends.
    async fn stream_once(&mut self, token: &tokio_util::sync::CancellationToken) -> StreamEnd {
        let subscription = wt_automations::mcp_subscription(&self.rule);
        let mut cursor = match self.stored_cursor(&subscription).await {
            Ok(cursor) => cursor,
            Err(error) => {
                return StreamEnd::Failed {
                    error,
                    healthy: false,
                };
            }
        };
        let opened = tokio::select! {
            _ = token.cancelled() => return StreamEnd::Cancelled,
            opened = tokio::time::timeout(
                self.timing.open_timeout,
                self.client.open_stream(&self.ctx, &self.wire, cursor.clone(), token),
            ) => opened,
        };
        let (mut reader, id) = match opened {
            Ok(Ok(Opened::Stream(reader, id))) => (reader, id),
            Ok(Ok(Opened::Refused { code, message })) => {
                return StreamEnd::Refused { code, message };
            }
            Ok(Err(_)) if token.is_cancelled() => return StreamEnd::Cancelled,
            Ok(Err(error)) => {
                return StreamEnd::Failed {
                    error,
                    healthy: false,
                };
            }
            Err(_) => {
                return StreamEnd::Failed {
                    error: anyhow!(
                        "events/stream to {} did not answer in {}s",
                        self.client.server.url,
                        self.timing.open_timeout.as_secs()
                    ),
                    healthy: false,
                };
            }
        };
        let mut silence = self.timing.open_timeout;
        let mut active_at: Option<Instant> = None;
        let mut healthy = false;
        loop {
            let next = tokio::select! {
                _ = token.cancelled() => return StreamEnd::Cancelled,
                next = tokio::time::timeout(silence, reader.next()) => next,
                _ = self.follows_changed() => return StreamEnd::Changed,
            };
            if !healthy && active_at.is_some_and(|at| at.elapsed() >= self.timing.healthy_after) {
                healthy = true;
                self.stream_healthy();
            }
            let message = match next {
                Err(_) => {
                    return StreamEnd::Failed {
                        error: anyhow!(
                            "the event stream from {} went silent for {}s",
                            self.client.server.url,
                            silence.as_secs_f64().round()
                        ),
                        healthy,
                    };
                }
                Ok(Err(error)) => return StreamEnd::Failed { error, healthy },
                Ok(Ok(None)) if active_at.is_some() => return StreamEnd::Closed { healthy },
                Ok(Ok(None)) => {
                    return StreamEnd::Failed {
                        error: anyhow!("events/stream ended before the server confirmed it"),
                        healthy,
                    };
                }
                Ok(Ok(Some(message))) => message,
            };
            // The request's own reply: a refusal, or the final frame.
            if message.get("id").and_then(Value::as_u64) == Some(id) {
                return match (message.get("error"), active_at) {
                    (Some(error), None) => {
                        let (code, message) = rpc_error(error);
                        StreamEnd::Refused { code, message }
                    }
                    (Some(error), Some(_)) => {
                        let (code, message) = rpc_error(error);
                        StreamEnd::Failed {
                            error: anyhow!("events/stream failed: {message} ({code})"),
                            healthy,
                        }
                    }
                    (None, Some(_)) => StreamEnd::Closed { healthy },
                    (None, None) => StreamEnd::Failed {
                        error: anyhow!("events/stream ended before the server confirmed it"),
                        healthy,
                    },
                };
            }
            let params = &message["params"];
            let sent_cursor = params
                .get("cursor")
                .and_then(Value::as_str)
                .map(str::to_owned);
            match message["method"].as_str().unwrap_or_default() {
                "notifications/events/active" => {
                    let first_sight = cursor.is_none();
                    let Some(next) = sent_cursor.or_else(|| cursor.clone()) else {
                        return StreamEnd::Refused {
                            code: NO_CURSOR,
                            message: format!(
                                "{} cannot replay this event type (it returned no cursor), so wt cannot resume its stream",
                                self.shared.name
                            ),
                        };
                    };
                    if params["truncated"] == true && !first_sight {
                        truncated_notice(&self.rule);
                    }
                    if let Err(error) = self.record(&subscription, &next, Vec::new()).await {
                        return StreamEnd::Failed { error, healthy };
                    }
                    cursor = Some(next);
                    silence = params
                        .get("heartbeatMs")
                        .and_then(Value::as_u64)
                        .filter(|ms| *ms > 0)
                        .map_or(self.timing.heartbeat, Duration::from_millis)
                        * SILENCE_HEARTBEATS;
                    if active_at.is_none() {
                        active_at = Some(Instant::now());
                        if std::mem::take(&mut self.stream.refused_told) {
                            self.shared
                                .limit_told
                                .store(false, std::sync::atomic::Ordering::Relaxed);
                        }
                        self.board.update(&self.rule.id, |entry| {
                            entry.mode = "stream".into();
                            entry.reason = None;
                            entry.down_since_ms = None;
                            entry.last_ok_ms = Some(now_ms());
                        });
                    }
                }
                "notifications/events/event" if active_at.is_some() => {
                    // A null cursor keeps the last one.
                    let next = sent_cursor.or_else(|| cursor.clone()).unwrap_or_default();
                    let mut event = params.clone();
                    if let Some(fields) = event.as_object_mut() {
                        fields.remove("cursor");
                        fields.remove("_meta");
                    }
                    let events = if PollResult::wellformed(&event) {
                        vec![event]
                    } else {
                        malformed_notice(&self.rule, 1);
                        Vec::new()
                    };
                    if let Err(error) = self.record(&subscription, &next, events).await {
                        return StreamEnd::Failed { error, healthy };
                    }
                    cursor = Some(next);
                }
                "notifications/events/heartbeat" => {
                    if let Some(next) = sent_cursor
                        && cursor.as_deref() != Some(next.as_str())
                    {
                        if let Err(error) = self.record(&subscription, &next, Vec::new()).await {
                            return StreamEnd::Failed { error, healthy };
                        }
                        cursor = Some(next);
                    } else {
                        self.board.update(&self.rule.id, |entry| {
                            entry.last_ok_ms = Some(now_ms());
                        });
                    }
                }
                // Recoverable: the server retries and the stream stays open.
                "notifications/events/error" => {
                    let (code, text) = rpc_error(&params["error"]);
                    tracing::warn!(rule = %self.rule.id, code, error = %text, "the MCP event stream reported an error");
                    self.board.update(&self.rule.id, |entry| {
                        entry.last_error = Some(format!("the server reported: {text} ({code})"));
                        entry.last_error_ms = Some(now_ms());
                    });
                }
                "notifications/events/terminated" => {
                    let (code, text) = rpc_error(&params["error"]);
                    return StreamEnd::Failed {
                        error: anyhow!("the server ended the subscription: {text} ({code})"),
                        healthy,
                    };
                }
                _ => {}
            }
        }
    }

    /// Poll until the server has nothing more, then return how long to wait.
    async fn pass(
        &mut self,
        discovered: &mut bool,
        token: &tokio_util::sync::CancellationToken,
    ) -> Result<Duration> {
        if !*discovered {
            self.client.require_events(&self.ctx, token).await?;
            *discovered = true;
        }
        for _ in 0..MAX_DRAIN {
            let subscription = wt_automations::mcp_subscription(&self.rule);
            let cursor = self.stored_cursor(&subscription).await?;
            let first_sight = cursor.is_none();
            let result = self
                .client
                .poll(&self.ctx, &self.wire, cursor.clone(), token)
                .await?;
            let poll = PollResult::parse(&result)?;
            if poll.malformed > 0 {
                malformed_notice(&self.rule, poll.malformed);
            }
            let next = match (&poll.cursor, first_sight) {
                (Some(next), _) => next.clone(),
                // Without a cursor every poll is "from now" and nothing ever
                // arrives; say so rather than discard events quietly.
                (None, true) => bail!(
                    "{} cannot replay this event type (it returned no cursor), so poll delivery cannot work",
                    self.client.server.url
                ),
                // A stray null must not reset a good cursor.
                (None, false) => cursor.clone().unwrap_or_default(),
            };
            if poll.truncated && !first_sight {
                truncated_notice(&self.rule);
            }
            // `cursor: null` from the start means "from now": no backfill.
            let events = if first_sight {
                Vec::new()
            } else {
                poll.events.clone()
            };
            self.record(&subscription, &next, events).await?;
            let stuck = cursor.as_deref() == Some(next.as_str()) && poll.events.is_empty();
            if !poll.has_more || first_sight || stuck {
                return Ok(poll.next_poll.clamp(MIN_POLL, MAX_POLL));
            }
        }
        // A server that keeps saying hasMore waits like any other poll.
        Ok(MIN_POLL)
    }

    /// Store a new cursor and the events that came with it, in one write:
    /// the one path a poll result and a streamed event both take.
    async fn record(&mut self, subscription: &str, cursor: &str, events: Vec<Value>) -> Result<()> {
        let received = now_ms();
        let arrived = !events.is_empty();
        let mut filtered = std::collections::BTreeMap::<String, u64>::new();
        // What each followed thing was just named, by its key.
        let mut touched = BTreeMap::<String, Option<String>>::new();
        let mut kept = Vec::new();
        for event in events {
            if let Some(why) = wt_automations::mcp_filtered(&self.rule.filter, &event["data"]) {
                *filtered.entry(why).or_default() += 1;
                continue;
            }
            let Some(shape) = &self.rule.follow else {
                kept.push(event);
                continue;
            };
            // One copy for each session that follows it, so each is
            // delivered, kept and dropped on its own.
            // A session that follows a thread and the place it is in gets
            // the thread's copy alone: things are matched first. A note on
            // either comes with it.
            let before = kept.len();
            let mut told = Vec::<(&str, usize)>::new();
            let (things, places): (Vec<_>, Vec<_>) = self
                .follows
                .list
                .iter()
                .partition(|follow| !follow.is_place());
            for follow in things.into_iter().chain(places) {
                if !follow.matches(shape.shape(), &event["data"]) {
                    continue;
                }
                let label = shape
                    .label
                    .as_deref()
                    .and_then(|field| event["data"][field].as_str())
                    .map(|label| {
                        wt_core::sanitize_terminal_text(label)
                            .chars()
                            .take(80)
                            .collect::<String>()
                    })
                    .filter(|label| !label.trim().is_empty());
                touched.insert(follow.key.clone(), label);
                if let Some((_, at)) = told.iter().find(|(owner, _)| *owner == follow.owner) {
                    if kept[*at]["followNote"].is_null()
                        && let Some(note) = &follow.note
                    {
                        kept[*at]["followNote"] = json!(note);
                    }
                    continue;
                }
                told.push((&follow.owner, kept.len()));
                let mut copy = event.clone();
                copy["eventId"] = json!(format!(
                    "{}@{}",
                    event["eventId"].as_str().unwrap_or_default(),
                    follow.owner
                ));
                copy["follower"] = json!(follow.owner);
                copy["followed"] = json!(follow.key);
                // Only wt says what the note is, never the server.
                copy["followNote"] = json!(follow.note);
                kept.push(copy);
            }
            if kept.len() == before {
                *filtered.entry(NOT_FOLLOWED.to_owned()).or_default() += 1;
            }
        }
        let events = kept
            .into_iter()
            .map(|event| {
                let mut event = bounded(event);
                event["receivedAtMs"] = json!(received);
                event
            })
            .collect::<Vec<_>>();
        let rule = self.rule.id.clone();
        let subscription = subscription.to_owned();
        let recorded = cursor.to_owned();
        let day = time::OffsetDateTime::now_utc().date().to_string();
        let discarded = self
            .ctx
            .database
            .call(move |store| {
                Ok(store.record_mcp_poll(
                    &rule,
                    &subscription,
                    Some(&recorded),
                    &events,
                    &filtered,
                    &day,
                    received,
                )?)
            })
            .await
            .context("record MCP events")?;
        if discarded > 0 {
            dropped(&self.rule, discarded, McpDropped::Undeliverable);
        }
        if !touched.is_empty() {
            for follow in &mut self.follows.list {
                if let Some(label) = touched.get(&follow.key) {
                    follow.active_at_ms = received;
                    if label.is_some() {
                        follow.label.clone_from(label);
                    }
                }
            }
            let rule = self.rule.id.clone();
            self.ctx
                .database
                .call(move |store| Ok(store.touch_mcp_follows(&rule, &touched, received)?))
                .await
                .context("mark the followed links active")?;
        }
        self.board.update(&self.rule.id, |entry| {
            entry.last_ok_ms = Some(received);
            if arrived {
                entry.last_event_ms = Some(received);
            }
        });
        Ok(())
    }

    /// The cursor stored for this exact subscription; none means start now.
    async fn stored_cursor(&self, subscription: &str) -> Result<Option<String>> {
        let rule = self.rule.id.clone();
        let subscription = subscription.to_owned();
        self.ctx
            .database
            .call(move |store| {
                let state = store.read_wt_state()?;
                let entry = &state["mcpEvents"][&rule];
                Ok(
                    (entry["subscription"].as_str() == Some(subscription.as_str()))
                        .then(|| entry["cursor"].as_str().map(str::to_owned))
                        .flatten(),
                )
            })
            .await
            .context("read MCP event cursor")
    }
}

fn health(rule: &AutomationDef, health: McpHealth, detail: Option<&str>) {
    wt_app_core::feeds::record(
        &rule.id,
        None,
        FeedEvent::Mcp {
            health,
            detail: detail.map(str::to_owned),
        },
    );
}

fn dropped(rule: &AutomationDef, count: usize, why: McpDropped) {
    wt_app_core::feeds::record(&rule.id, None, FeedEvent::McpDropped { count, why });
}

fn attention_error(rule: &AutomationDef, message: &str) {
    health(rule, McpHealth::Unavailable, Some(message));
}

/// Events arrive by polling, not the stream the rule asked for.
fn attention_warn(rule: &AutomationDef, message: &str) {
    health(rule, McpHealth::Polling, Some(message));
}

fn truncated_notice(rule: &AutomationDef) {
    health(
        rule,
        McpHealth::Missed,
        Some("the server could not replay from wt's cursor"),
    );
}

fn malformed_notice(rule: &AutomationDef, count: usize) {
    dropped(rule, count, McpDropped::Malformed);
}

/// A JSON-RPC error's code and terminal-safe message.
fn rpc_error(error: &Value) -> (i64, String) {
    (
        error["code"].as_i64().unwrap_or_default(),
        wt_core::sanitize_terminal_text(error["message"].as_str().unwrap_or("error")),
    )
}

fn now_ms() -> i64 {
    wt_app_core::feeds::epoch_ms() as i64
}

/// Half to all of `wait`, so clients one server restart dropped do not
/// all come back at the same moment.
fn jitter(wait: Duration) -> Duration {
    // Microseconds: macOS's clock has no finer grain, so the nanosecond
    // remainder there is always 0, which would make every wait exactly half.
    let micros = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.subsec_micros());
    wait.mul_f64(0.5 + f64::from(micros % 1000) / 2000.0)
}

#[derive(Debug, PartialEq)]
struct PollResult {
    events: Vec<Value>,
    malformed: usize,
    cursor: Option<String>,
    truncated: bool,
    has_more: bool,
    next_poll: Duration,
}

impl PollResult {
    /// An event wt can key and route: it has an `eventId` and a `name`.
    fn wellformed(event: &Value) -> bool {
        event.get("eventId").and_then(Value::as_str).is_some()
            && event.get("name").and_then(Value::as_str).is_some()
    }

    fn parse(result: &Value) -> Result<Self> {
        let events = match result.get("events") {
            Some(Value::Array(events)) => events.clone(),
            None | Some(Value::Null) => Vec::new(),
            Some(_) => bail!("events/poll returned events that are not a list"),
        };
        let total = events.len();
        let events = events
            .into_iter()
            .filter(Self::wellformed)
            .collect::<Vec<_>>();
        Ok(Self {
            malformed: total - events.len(),
            events,
            // Absent means null (SEP-3415, Cursor Lifecycle).
            cursor: result
                .get("cursor")
                .and_then(Value::as_str)
                .map(str::to_owned),
            truncated: result.get("truncated").and_then(Value::as_bool) == Some(true),
            has_more: result.get("hasMore").and_then(Value::as_bool) == Some(true),
            next_poll: result
                .get("nextPollMs")
                .and_then(Value::as_u64)
                .map_or(DEFAULT_POLL, Duration::from_millis),
        })
    }
}

/// A minimal Streamable HTTP client for the stateless 2026-07-28 protocol:
/// every request carries its version and capabilities, no session.
struct McpClient {
    server: McpServerConfig,
    http: reqwest::Client,
    /// For `events/stream`: no overall timeout, since the heartbeat is the
    /// liveness signal (the spec says not to apply one).
    stream_http: reqwest::Client,
    token: Option<String>,
    next_id: u64,
}

/// What opening a stream got.
enum Opened {
    Stream(SseReader, u64),
    Refused { code: i64, message: String },
}

impl McpClient {
    fn new(server: McpServerConfig) -> Result<Self> {
        if rustls::crypto::CryptoProvider::get_default().is_none() {
            let _ = rustls::crypto::ring::default_provider().install_default();
        }
        let builder = || {
            reqwest::Client::builder()
                .user_agent(USER_AGENT)
                .connect_timeout(Duration::from_secs(10))
                .redirect(reqwest::redirect::Policy::none())
        };
        Ok(Self {
            server,
            http: builder()
                .timeout(Duration::from_secs(30))
                .build()
                .context("build the MCP HTTP client")?,
            stream_http: builder()
                .tcp_keepalive(Duration::from_secs(30))
                .build()
                .context("build the MCP HTTP client")?,
            token: None,
            next_id: 0,
        })
    }

    /// A server that has not advertised the extension must not be sent
    /// `events/*` requests.
    async fn require_events(
        &mut self,
        ctx: &AppContext,
        cancel: &tokio_util::sync::CancellationToken,
    ) -> Result<()> {
        let result = self
            .request(ctx, "server/discover", None, json!({}), cancel)
            .await?;
        let capabilities = &result["capabilities"];
        if capabilities["extensions"].get(EXTENSION).is_none()
            && capabilities.get("events").is_none()
        {
            bail!("{} does not offer MCP events", self.server.url);
        }
        Ok(())
    }

    /// Each event type's delivery modes (`poll`, `push`, `webhook`).
    async fn list_events(
        &mut self,
        ctx: &AppContext,
        cancel: &tokio_util::sync::CancellationToken,
    ) -> Result<BTreeMap<String, Vec<String>>> {
        let mut offers = BTreeMap::new();
        let mut cursor: Option<String> = None;
        for _ in 0..MAX_LIST_PAGES {
            let params = cursor
                .as_ref()
                .map_or_else(|| json!({}), |cursor| json!({"cursor": cursor}));
            let result = self
                .request(ctx, "events/list", None, params, cancel)
                .await?;
            for event in result["events"].as_array().into_iter().flatten() {
                let Some(name) = event["name"].as_str() else {
                    continue;
                };
                let modes = event["delivery"].as_array().map_or_else(
                    || vec!["poll".to_owned()],
                    |modes| {
                        modes
                            .iter()
                            .filter_map(Value::as_str)
                            .map(str::to_owned)
                            .collect()
                    },
                );
                offers.insert(name.to_owned(), modes);
            }
            match result.get("nextCursor").and_then(Value::as_str) {
                Some(next) if cursor.as_deref() != Some(next) => cursor = Some(next.to_owned()),
                _ => break,
            }
        }
        Ok(offers)
    }

    async fn poll(
        &mut self,
        ctx: &AppContext,
        rule: &AutomationDef,
        cursor: Option<String>,
        cancel: &tokio_util::sync::CancellationToken,
    ) -> Result<Value> {
        let name = rule.event.clone().unwrap_or_default();
        let params = json!({
            "name": name,
            "arguments": rule.arguments,
            "cursor": cursor,
            "maxEvents": MAX_EVENTS,
        });
        self.request(ctx, "events/poll", Some(&name), params, cancel)
            .await
    }

    /// Open `events/stream`. A refusal is a plain JSON-RPC error, as JSON or
    /// as the first frame of the stream (which the reader then returns).
    async fn open_stream(
        &mut self,
        ctx: &AppContext,
        rule: &AutomationDef,
        cursor: Option<String>,
        cancel: &tokio_util::sync::CancellationToken,
    ) -> Result<Opened> {
        let name = rule.event.clone().unwrap_or_default();
        let params = json!({"name": name, "arguments": rule.arguments, "cursor": cursor});
        let (response, id) = self
            .send(ctx, "events/stream", Some(&name), params, cancel, true)
            .await?;
        let status = response.status();
        let content_type = content_type(&response);
        if status.is_success() && content_type.starts_with("text/event-stream") {
            return Ok(Opened::Stream(SseReader::new(response), id));
        }
        let text = read_body(response, "events/stream").await?;
        let message = parse_reply(&content_type, &text, id)
            .with_context(|| format!("events/stream: HTTP {}", status.as_u16()))?;
        match message.get("error") {
            Some(error) => {
                let (code, message) = rpc_error(error);
                Ok(Opened::Refused { code, message })
            }
            None => bail!(
                "events/stream answered without a stream (HTTP {})",
                status.as_u16()
            ),
        }
    }

    async fn request(
        &mut self,
        ctx: &AppContext,
        method: &str,
        name: Option<&str>,
        params: Value,
        cancel: &tokio_util::sync::CancellationToken,
    ) -> Result<Value> {
        let (response, id) = self.send(ctx, method, name, params, cancel, false).await?;
        let status = response.status();
        let content_type = content_type(&response);
        let text = read_body(response, method).await?;
        let message = parse_reply(&content_type, &text, id)
            .with_context(|| format!("{method}: HTTP {}", status.as_u16()))?;
        if let Some(error) = message.get("error") {
            let (code, text) = rpc_error(error);
            bail!("{method} failed: {text} ({code})");
        }
        message
            .get("result")
            .cloned()
            .ok_or_else(|| anyhow!("{method} returned no result"))
    }

    /// Send one request with the bearer token, fetching the token again
    /// once when the server answers 401. Returns the response and its id.
    async fn send(
        &mut self,
        ctx: &AppContext,
        method: &str,
        name: Option<&str>,
        params: Value,
        cancel: &tokio_util::sync::CancellationToken,
        stream: bool,
    ) -> Result<(reqwest::Response, u64)> {
        for attempt in 0..2 {
            let token = match &self.token {
                Some(token) => Some(token.clone()),
                None => match &self.server.token_command {
                    Some(command) => {
                        let token = fetch_token(ctx, command, cancel).await?;
                        self.token = Some(token.clone());
                        Some(token)
                    }
                    None => None,
                },
            };
            self.next_id += 1;
            let body = request_body(self.next_id, method, params.clone());
            let http = if stream {
                &self.stream_http
            } else {
                &self.http
            };
            let mut request = http
                .post(&self.server.url)
                .header("Content-Type", "application/json")
                .header("Accept", "application/json, text/event-stream")
                .header("MCP-Protocol-Version", PROTOCOL_VERSION)
                .header("Mcp-Method", method)
                .json(&body);
            if let Some(name) = name {
                request = request.header("Mcp-Name", name_header(name));
            }
            if let Some(token) = &token {
                request = request.bearer_auth(token);
            }
            let response = tokio::select! {
                _ = cancel.cancelled() => bail!("cancelled"),
                response = request.send() => response.with_context(|| format!("{method} to {}", self.server.url))?,
            };
            let status = response.status();
            // A rotated token: fetch it once more, then report.
            if status == reqwest::StatusCode::UNAUTHORIZED
                && attempt == 0
                && self.server.token_command.is_some()
            {
                self.token = None;
                continue;
            }
            // Only a token fetched afresh and refused says the login is
            // gone; a 403 is a method or a proxy saying no.
            if status == reqwest::StatusCode::UNAUTHORIZED && self.server.token_command.is_some() {
                return Err(CredentialDown {
                    detail: format!(
                        "{} refused a freshly fetched token (HTTP 401)",
                        self.server.url
                    ),
                }
                .into());
            }
            if status == reqwest::StatusCode::UNAUTHORIZED
                || status == reqwest::StatusCode::FORBIDDEN
            {
                bail!("{} answered HTTP {}", self.server.url, status.as_u16());
            }
            return Ok((response, self.next_id));
        }
        unreachable!("the second attempt always returns")
    }
}

fn content_type(response: &reqwest::Response) -> String {
    response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_owned()
}

/// A whole reply body, refused past `MAX_REPLY_BYTES`.
async fn read_body(mut response: reqwest::Response, method: &str) -> Result<String> {
    let mut text = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .with_context(|| format!("read the {method} reply"))?
    {
        text.extend_from_slice(&chunk);
        if text.len() > MAX_REPLY_BYTES {
            bail!("the {method} reply is over {MAX_REPLY_BYTES} bytes");
        }
    }
    Ok(String::from_utf8_lossy(&text).into_owned())
}

/// The JSON-RPC messages of an SSE response, one per `data:` frame.
struct SseReader {
    response: reqwest::Response,
    frames: SseFrames,
}

impl SseReader {
    fn new(response: reqwest::Response) -> Self {
        Self {
            response,
            frames: SseFrames::default(),
        }
    }

    /// The next message, or none at the end of the response. A frame the
    /// connection broke off in the middle of is never returned.
    async fn next(&mut self) -> Result<Option<Value>> {
        loop {
            if let Some(message) = self.frames.next()? {
                return Ok(Some(message));
            }
            match self
                .response
                .chunk()
                .await
                .context("read the events/stream response")?
            {
                Some(chunk) => self.frames.push(&chunk),
                None => return Ok(None),
            }
        }
    }
}

/// An incremental parser of SSE `data:` frames.
#[derive(Default)]
struct SseFrames {
    buffer: Vec<u8>,
    data: String,
}

impl SseFrames {
    fn push(&mut self, bytes: &[u8]) {
        self.buffer.extend_from_slice(bytes);
    }

    fn next(&mut self) -> Result<Option<Value>> {
        while let Some(end) = self.buffer.iter().position(|byte| *byte == b'\n') {
            let line = self.buffer.drain(..=end).collect::<Vec<_>>();
            let line = String::from_utf8_lossy(&line);
            let line = line.trim_end_matches(['\n', '\r']);
            if line.is_empty() {
                let data = std::mem::take(&mut self.data);
                // A frame that is not JSON carries nothing for wt.
                if let Ok(message) = serde_json::from_str::<Value>(&data) {
                    return Ok(Some(message));
                }
            } else if let Some(value) = line.strip_prefix("data:") {
                if !self.data.is_empty() {
                    self.data.push('\n');
                }
                self.data.push_str(value.strip_prefix(' ').unwrap_or(value));
            }
            // Comments and the event, id and retry fields carry nothing wt uses.
        }
        if self.buffer.len() + self.data.len() > MAX_REPLY_BYTES {
            bail!("an events/stream message is over {MAX_REPLY_BYTES} bytes");
        }
        Ok(None)
    }
}

/// Truncate every string in an event so one payload cannot bloat wt state or
/// the prompt it is delivered in.
fn bounded(value: Value) -> Value {
    match value {
        Value::String(text) if text.chars().count() > MAX_FIELD_CHARS => {
            Value::String(text.chars().take(MAX_FIELD_CHARS).chain(['…']).collect())
        }
        Value::Array(items) => Value::Array(items.into_iter().map(bounded).collect()),
        Value::Object(map) => Value::Object(
            map.into_iter()
                .map(|(key, value)| (key, bounded(value)))
                .collect(),
        ),
        other => other,
    }
}

fn request_body(id: u64, method: &str, mut params: Value) -> Value {
    params["_meta"] = json!({
        "io.modelcontextprotocol/protocolVersion": PROTOCOL_VERSION,
        "io.modelcontextprotocol/clientCapabilities": {"extensions": {EXTENSION: {}}},
    });
    json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})
}

/// `Mcp-Name` carries non-ASCII names in the transport's Base64 sentinel.
fn name_header(name: &str) -> String {
    if name.bytes().all(|byte| (0x20..0x7f).contains(&byte)) {
        name.to_owned()
    } else {
        format!("=?base64?{}?=", base64(name.as_bytes()))
    }
}

fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let n = chunk
            .iter()
            .enumerate()
            .fold(0u32, |n, (i, byte)| n | u32::from(*byte) << (16 - 8 * i));
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(char::from(ALPHABET[(n >> (18 - 6 * i) & 63) as usize]));
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// A JSON reply, or the response message of a single-message SSE stream.
fn parse_reply(content_type: &str, text: &str, id: u64) -> Result<Value> {
    if content_type.starts_with("text/event-stream") {
        for data in text
            .lines()
            .filter_map(|line| line.strip_prefix("data:"))
            .map(str::trim)
        {
            if let Ok(message) = serde_json::from_str::<Value>(data)
                && message.get("id").and_then(Value::as_u64) == Some(id)
            {
                return Ok(message);
            }
        }
        bail!("the event stream carried no reply");
    }
    serde_json::from_str(text).map_err(|_| anyhow!("the reply is not JSON"))
}

/// Run the configured token helper. Its stdout is the secret and its stderr
/// may echo it, so neither ever appears in an error or a log.
async fn fetch_token(
    ctx: &AppContext,
    command: &[String],
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<String> {
    let (program, args) = command
        .split_first()
        .context("token_command names no program")?;
    let mut spec = CommandSpec::new(program).args(args);
    spec.timeout = TOKEN_TIMEOUT;
    spec.output_limit = TOKEN_OUTPUT_LIMIT;
    let output = ctx
        .processes
        .run(spec, cancel)
        .await
        .map_err(|error| match error {
            ProcessError::Timeout { .. } => anyhow!("token_command {program} timed out"),
            _ => anyhow!("token_command {program} could not be run"),
        })?;
    if !output.status.success() {
        // Its stderr decides, but is never repeated.
        if credentials::refused(output.status.code(), &output.stderr_text()) {
            return Err(CredentialDown {
                detail: format!("token_command {program} says its login was refused"),
            }
            .into());
        }
        bail!("token_command {program} failed");
    }
    let token = String::from_utf8(output.stdout)
        .ok()
        .map(|token| token.trim().to_owned())
        .filter(|token| !token.is_empty() && token.bytes().all(|byte| byte.is_ascii_graphic()))
        .with_context(|| format!("token_command {program} printed no usable token"))?;
    Ok(token)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// Answers every request with `status` and an empty body.
    async fn status_server(status: u16) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!(
            "http://127.0.0.1:{}/mcp",
            listener.local_addr().unwrap().port()
        );
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut chunk = [0; 8192];
                    let _ = socket.read(&mut chunk).await;
                    let reply = format!(
                        "HTTP/1.1 {status} No\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                    );
                    let _ = socket.write_all(reply.as_bytes()).await;
                });
            }
        });
        url
    }

    /// Only a token fetched afresh and refused is a refused login. A 403,
    /// or a 401 with no helper to fetch a token from, is an error like any
    /// other and does not hold the server's rules.
    #[tokio::test]
    async fn only_a_refreshed_token_refused_is_a_refused_credential() {
        let fixture = wt_app_core::test_support::CommandFixture::new()
            .await
            .unwrap();
        let cancel = tokio_util::sync::CancellationToken::new();
        let helper = Some(vec!["/bin/echo".to_owned(), "token".to_owned()]);
        for (status, token_command, refused) in [
            (401, helper.clone(), true),
            (403, helper, false),
            (401, None, false),
        ] {
            let mut client = McpClient::new(McpServerConfig {
                url: status_server(status).await,
                token_command,
                ..McpServerConfig::default()
            })
            .unwrap();
            let error = client
                .request(&fixture.ctx, "server/discover", None, json!({}), &cancel)
                .await
                .unwrap_err();
            assert_eq!(
                error.downcast_ref::<CredentialDown>().is_some(),
                refused,
                "{status}: {error:#}"
            );
        }
        fixture.close().await.unwrap();
    }

    /// A helper whose login was refused is a refused credential; one that
    /// cannot reach its server is not. Neither repeats what it printed.
    #[tokio::test]
    async fn a_token_helper_refusal_is_a_refused_credential_and_nothing_else_is() {
        let fixture = wt_app_core::test_support::CommandFixture::new()
            .await
            .unwrap();
        let cancel = tokio_util::sync::CancellationToken::new();
        let helper = |stderr: &str, code: i32| {
            vec![
                "/bin/sh".to_owned(),
                "-c".to_owned(),
                format!("echo 'secret-ish {stderr}' >&2; exit {code}"),
            ]
        };
        for (stderr, code) in [("login refused (invalid_grant)", 1), ("", 77)] {
            let error = fetch_token(&fixture.ctx, &helper(stderr, code), &cancel)
                .await
                .unwrap_err();
            let down = error.downcast_ref::<CredentialDown>().unwrap();
            assert_eq!(
                down.detail,
                "token_command /bin/sh says its login was refused"
            );
        }
        let error = fetch_token(&fixture.ctx, &helper("cannot reach the server", 1), &cancel)
            .await
            .unwrap_err();
        assert!(error.downcast_ref::<CredentialDown>().is_none());
        assert!(!format!("{error:#}").contains("secret-ish"));
        fixture.close().await.unwrap();
    }

    /// A stateless fake MCP server: each poll is answered from `replies` by
    /// the cursor it carries, and every request it saw is kept.
    async fn fake_server(
        replies: Arc<Mutex<std::collections::BTreeMap<String, Value>>>,
        seen: Arc<Mutex<Vec<Value>>>,
    ) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!(
            "http://127.0.0.1:{}/mcp",
            listener.local_addr().unwrap().port()
        );
        tokio::spawn(async move {
            loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                let replies = replies.clone();
                let seen = seen.clone();
                tokio::spawn(async move {
                    let mut buffer = Vec::new();
                    let body = loop {
                        let mut chunk = [0; 4096];
                        let read = socket.read(&mut chunk).await.unwrap();
                        buffer.extend_from_slice(&chunk[..read]);
                        let text = String::from_utf8_lossy(&buffer).into_owned();
                        if let Some((head, body)) = text.split_once("\r\n\r\n") {
                            let length = head
                                .lines()
                                .find_map(|line| {
                                    line.to_ascii_lowercase()
                                        .strip_prefix("content-length:")
                                        .map(|v| v.trim().parse::<usize>().unwrap())
                                })
                                .unwrap_or(0);
                            if body.len() >= length {
                                break body.to_owned();
                            }
                        }
                    };
                    let request: Value = serde_json::from_str(&body).unwrap();
                    seen.lock().unwrap().push(request.clone());
                    let result = match request["method"].as_str() {
                        Some("server/discover") => {
                            json!({"capabilities": {"extensions": {EXTENSION: {}}}})
                        }
                        _ => {
                            let cursor = request["params"]["cursor"]
                                .as_str()
                                .unwrap_or("null")
                                .to_owned();
                            replies
                                .lock()
                                .unwrap()
                                .get(&cursor)
                                .cloned()
                                .unwrap_or_else(|| json!({"events": [], "cursor": cursor}))
                        }
                    };
                    let reply = json!({"jsonrpc": "2.0", "id": request["id"], "result": result})
                        .to_string();
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                        reply.len()
                    );
                    socket.write_all(response.as_bytes()).await.unwrap();
                });
            }
        });
        url
    }

    fn event(id: &str) -> Value {
        json!({"eventId": id, "name": "comment.created", "timestamp": "2026-11-01T00:00:00Z", "data": {"artifactId": "guide1", "text": "hi"}})
    }

    async fn poller(url: &str) -> (wt_app_core::test_support::CommandFixture, Poller) {
        let mut fixture = wt_app_core::test_support::CommandFixture::new()
            .await
            .unwrap();
        let mut config = (*fixture.ctx.config).clone();
        let server = McpServerConfig {
            url: url.to_owned(),
            ..McpServerConfig::default()
        };
        config.mcp_servers.insert("boo".into(), server.clone());
        let rule = AutomationDef {
            id: "comments".into(),
            on: AutomationTrigger::McpEvent,
            run: "builtin:notify".into(),
            server: Some("boo".into()),
            event: Some("comment.created".into()),
            ..AutomationDef::default()
        };
        config.automations = vec![rule.clone()];
        fixture.ctx.config = std::sync::Arc::new(config);
        let poller = new_poller(&fixture, rule, server, FAST);
        (fixture, poller)
    }

    async fn pending(
        fixture: &wt_app_core::test_support::CommandFixture,
    ) -> (Option<String>, Vec<String>) {
        pending_for(fixture, "comments").await
    }

    async fn pending_for(
        fixture: &wt_app_core::test_support::CommandFixture,
        rule: &str,
    ) -> (Option<String>, Vec<String>) {
        let state = fixture
            .ctx
            .database
            .call(|store| Ok(store.read_wt_state()?))
            .await
            .unwrap();
        let events = wt_automations::pending_mcp_events(
            &fixture.ctx.config.automations,
            &fixture.ctx.config.mcp_servers,
            &state,
        );
        (
            state["mcpEvents"][rule]["cursor"]
                .as_str()
                .map(str::to_owned),
            events
                .into_iter()
                .filter(|event| event.rule == rule)
                .map(|event| event.event_id)
                .collect(),
        )
    }

    #[tokio::test]
    async fn first_sight_backfills_nothing_and_a_restart_resumes_without_duplicates() {
        let replies = Arc::new(Mutex::new(std::collections::BTreeMap::from([
            // Events the server already had before wt subscribed.
            (
                "null".to_owned(),
                json!({"events": [event("old")], "cursor": "c1"}),
            ),
            (
                "c1".to_owned(),
                json!({"events": [event("e1")], "cursor": "c2", "nextPollMs": 60000}),
            ),
        ])));
        let seen = Arc::new(Mutex::new(Vec::new()));
        let url = fake_server(replies.clone(), seen.clone()).await;
        let (fixture, mut first) = poller(&url).await;
        let token = tokio_util::sync::CancellationToken::new();
        let mut discovered = false;

        first.pass(&mut discovered, &token).await.unwrap();
        assert_eq!(
            pending(&fixture).await,
            (Some("c1".into()), vec![]),
            "no backfill on first sight"
        );

        assert_eq!(
            first.pass(&mut discovered, &token).await.unwrap(),
            DEFAULT_POLL
        );
        assert_eq!(
            pending(&fixture).await,
            (Some("c2".into()), vec!["e1".into()])
        );

        // A restarted poller replays from the persisted cursor; the server
        // resends e1 with a new one, and it stays one pending event.
        replies.lock().unwrap().insert(
            "c2".into(),
            json!({"events": [event("e1"), event("e2")], "cursor": "c3"}),
        );
        let mut restarted = new_poller(
            &fixture,
            first.rule.clone(),
            first.client.server.clone(),
            FAST,
        );
        let mut discovered = false;
        restarted.pass(&mut discovered, &token).await.unwrap();
        assert_eq!(
            pending(&fixture).await,
            (Some("c3".into()), vec!["e1".into(), "e2".into()])
        );

        // A truncated reply moves the cursor and reports; it is no event.
        replies.lock().unwrap().insert(
            "c3".into(),
            json!({"events": [], "cursor": "c9", "truncated": true}),
        );
        restarted.pass(&mut discovered, &token).await.unwrap();
        assert_eq!(
            pending(&fixture).await,
            (Some("c9".into()), vec!["e1".into(), "e2".into()])
        );

        // Delivery drops an event; a replay of it can only re-add it, and
        // the ledger's fire key keeps that from firing twice.
        fixture
            .ctx
            .database
            .call(|store| Ok(store.drop_mcp_event("comments", "e1")?))
            .await
            .unwrap();
        assert_eq!(pending(&fixture).await.1, vec!["e2".to_owned()]);

        let requests = seen.lock().unwrap();
        let poll = requests
            .iter()
            .find(|request| request["method"] == "events/poll")
            .unwrap();
        assert_eq!(poll["params"]["name"], "comment.created");
        assert!(poll["params"]["cursor"].is_null());
    }

    #[tokio::test]
    async fn a_filtered_event_moves_the_cursor_is_counted_and_never_returns() {
        let chat = |id: &str, sender: &str| json!({"eventId": id, "name": "comment.created", "data": {"senderId": sender, "text": "hi"}});
        let replies = Arc::new(Mutex::new(std::collections::BTreeMap::from([(
            "c1".to_owned(),
            json!({"events": [chat("e1", "u_bot"), chat("e2", "u_person"), chat("e3", "u_bot")], "cursor": "c2", "nextPollMs": 60000}),
        )])));
        let seen = Arc::new(Mutex::new(Vec::new()));
        let url = fake_server(replies.clone(), seen.clone()).await;
        let (mut fixture, _) = poller(&url).await;
        // Two rules on one server and event: one filters, one does not.
        let mut config = (*fixture.ctx.config).clone();
        let mut filtered = config.automations[0].clone();
        filtered
            .filter
            .exclude
            .insert("senderId".into(), vec![json!("u_bot")]);
        let mut everything = filtered.clone();
        everything.id = "everything".into();
        everything.filter = wt_config::McpEventFilter::default();
        config.automations = vec![filtered.clone(), everything.clone()];
        fixture.ctx.config = std::sync::Arc::new(config);
        let server = fixture.ctx.config.mcp_servers["boo"].clone();
        let subscription = wt_automations::mcp_subscription(&filtered);
        for rule in ["comments", "everything"] {
            let subscription = subscription.clone();
            fixture
                .ctx
                .database
                .call(move |store| {
                    Ok(store.record_mcp_poll(
                        rule,
                        &subscription,
                        Some("c1"),
                        &[],
                        &Default::default(),
                        "",
                        0,
                    )?)
                })
                .await
                .unwrap();
        }
        let token = tokio_util::sync::CancellationToken::new();
        for rule in [&filtered, &everything] {
            let mut discovered = false;
            new_poller(&fixture, rule.clone(), server.clone(), FAST)
                .pass(&mut discovered, &token)
                .await
                .unwrap();
        }
        assert_eq!(
            pending(&fixture).await,
            (Some("c2".into()), vec!["e2".into()]),
            "the cursor moves past events the filter dropped"
        );
        assert_eq!(
            pending_for(&fixture, "everything").await,
            (
                Some("c2".into()),
                vec!["e1".into(), "e2".into(), "e3".into()]
            ),
            "another rule's filter hides nothing from this one"
        );
        let state = fixture
            .ctx
            .database
            .call(|store| Ok(store.read_wt_state()?))
            .await
            .unwrap();
        let day = time::OffsetDateTime::now_utc().date().to_string();
        assert_eq!(
            state["mcpEvents"]["comments"]["filtered"],
            json!({day.as_str(): {"exclude senderId": 2}})
        );
        assert!(state["mcpEvents"]["everything"].get("filtered").is_none());
        let shown =
            crate::mcp_delivery::filter_lines(&fixture.ctx.config.automations, &state, now_ms());
        assert_eq!(
            shown,
            ["mcp rule comments exclude senderId = \"u_bot\"; filtered 2 today (UTC), 2 in 7 days"]
        );

        // A restart resumes after the dropped events: nothing is replayed.
        let mut discovered = false;
        new_poller(&fixture, filtered.clone(), server.clone(), FAST)
            .pass(&mut discovered, &token)
            .await
            .unwrap();
        let polls = seen
            .lock()
            .unwrap()
            .iter()
            .filter(|request| request["method"] == "events/poll")
            .map(|request| request["params"]["cursor"].clone())
            .collect::<Vec<_>>();
        assert_eq!(polls, [json!("c1"), json!("c1"), json!("c2")]);
        assert_eq!(
            pending(&fixture).await,
            (Some("c2".into()), vec!["e2".into()])
        );
        fixture.close().await.unwrap();
    }

    #[tokio::test]
    async fn has_more_drains_before_waiting() {
        let replies = Arc::new(Mutex::new(std::collections::BTreeMap::from([
            (
                "c1".to_owned(),
                json!({"events": [event("a")], "cursor": "c2", "hasMore": true}),
            ),
            (
                "c2".to_owned(),
                json!({"events": [event("b")], "cursor": "c3", "nextPollMs": 2000}),
            ),
        ])));
        let url = fake_server(replies, Arc::new(Mutex::new(Vec::new()))).await;
        let (fixture, mut poller) = poller(&url).await;
        let subscription = wt_automations::mcp_subscription(&poller.rule);
        fixture
            .ctx
            .database
            .call(move |store| {
                Ok(store.record_mcp_poll(
                    "comments",
                    &subscription,
                    Some("c1"),
                    &[],
                    &Default::default(),
                    "",
                    0,
                )?)
            })
            .await
            .unwrap();
        let token = tokio_util::sync::CancellationToken::new();
        let mut discovered = false;
        assert_eq!(
            poller.pass(&mut discovered, &token).await.unwrap(),
            Duration::from_secs(2)
        );
        assert_eq!(
            pending(&fixture).await,
            (Some("c3".into()), vec!["a".into(), "b".into()])
        );
    }

    #[test]
    fn poll_results_treat_absent_fields_as_the_spec_defaults() {
        let parsed = PollResult::parse(&json!({"events": [], "cursor": "c1"})).unwrap();
        assert_eq!(parsed.cursor.as_deref(), Some("c1"));
        assert!(!parsed.truncated && !parsed.has_more);
        assert_eq!(parsed.next_poll, DEFAULT_POLL);
        let parsed = PollResult::parse(&json!({"truncated": true, "nextPollMs": 5})).unwrap();
        assert_eq!(parsed.cursor, None);
        assert!(parsed.truncated);
        assert_eq!(parsed.next_poll.clamp(MIN_POLL, MAX_POLL), MIN_POLL);
        let parsed =
            PollResult::parse(&json!({"events": [{"name": "x"}, {"eventId": "e", "name": "x"}]}))
                .unwrap();
        assert_eq!((parsed.events.len(), parsed.malformed), (1, 1));
        assert_eq!(
            bounded(json!({"t": "x".repeat(5000)}))["t"]
                .as_str()
                .unwrap()
                .chars()
                .count(),
            MAX_FIELD_CHARS + 1
        );
    }

    #[test]
    fn requests_carry_the_protocol_metadata_and_header_safe_names() {
        let body = request_body(7, "events/poll", json!({"name": "comment.created"}));
        assert_eq!(
            body["params"]["_meta"]["io.modelcontextprotocol/protocolVersion"],
            PROTOCOL_VERSION
        );
        assert!(
            body["params"]["_meta"]["io.modelcontextprotocol/clientCapabilities"]["extensions"]
                [EXTENSION]
                .is_object()
        );
        assert_eq!(name_header("comment.created"), "comment.created");
        assert_eq!(name_header("café"), "=?base64?Y2Fmw6k=?=");
        let sse = "event: message\ndata: {\"jsonrpc\":\"2.0\",\"id\":7,\"result\":{}}\n\n";
        assert!(parse_reply("text/event-stream", sse, 7).unwrap()["result"].is_object());
    }

    const FAST: Timing = Timing {
        poll_retry: Duration::from_millis(50),
        stream_retry: Duration::from_millis(20),
        stream_max_retry: Duration::from_millis(200),
        healthy_after: Duration::from_millis(50),
        refused_retry: Duration::from_millis(500),
        failing_notice: Duration::from_secs(10),
        open_timeout: Duration::from_secs(2),
        heartbeat: Duration::from_secs(1),
        stream_soon: Duration::from_millis(100),
        follows_glance: Duration::from_millis(20),
    };

    fn new_poller(
        fixture: &wt_app_core::test_support::CommandFixture,
        rule: AutomationDef,
        server: McpServerConfig,
        timing: Timing,
    ) -> Poller {
        let name = rule.server.clone().unwrap_or_default();
        let rules = fixture.ctx.config.automations.iter().collect::<Vec<_>>();
        let board = Arc::new(DeliveryBoard::new(crate::mcp_delivery::report_path(
            &fixture.ctx.config,
        )));
        let shared = Arc::new(ServerShared::new(&name, server.max_streams, &rules));
        Poller::new(fixture.ctx.clone(), rule, server, shared, board, timing).unwrap()
    }

    /// One step of a scripted `events/stream` response.
    enum Frame {
        /// A notification with the stream's subscription id in `_meta`.
        Note(&'static str, Value),
        /// Raw bytes, such as half a frame before the connection drops.
        Raw(&'static str),
        /// The final `StreamEventsResult`.
        Final,
        /// Hold the connection open, sending nothing, until the client
        /// leaves; `closed` then counts it.
        Hang,
        /// A heartbeat every few milliseconds, until the client leaves.
        Chatter,
    }

    enum Reply {
        Result(Value),
        Error(i64, &'static str, Value),
        Stream(Vec<Frame>),
    }

    type Handler = Arc<dyn Fn(&Value, usize) -> Reply + Send + Sync>;

    struct Scripted {
        url: String,
        seen: Arc<Mutex<Vec<Value>>>,
        /// Hung streams whose client went away.
        closed: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl Scripted {
        fn requests(&self, method: &str) -> Vec<Value> {
            self.seen
                .lock()
                .unwrap()
                .iter()
                .filter(|request| request["method"] == method)
                .cloned()
                .collect()
        }

        fn methods(&self) -> Vec<String> {
            self.seen
                .lock()
                .unwrap()
                .iter()
                .map(|request| request["method"].as_str().unwrap_or_default().to_owned())
                .collect()
        }
    }

    async fn read_request(socket: &mut tokio::net::TcpStream) -> Option<Value> {
        let mut buffer = Vec::new();
        loop {
            let mut chunk = [0; 4096];
            let read = socket.read(&mut chunk).await.ok()?;
            if read == 0 {
                return None;
            }
            buffer.extend_from_slice(&chunk[..read]);
            let text = String::from_utf8_lossy(&buffer).into_owned();
            if let Some((head, body)) = text.split_once("\r\n\r\n") {
                let length = head
                    .lines()
                    .find_map(|line| {
                        line.to_ascii_lowercase()
                            .strip_prefix("content-length:")
                            .map(|v| v.trim().parse::<usize>().unwrap())
                    })
                    .unwrap_or(0);
                if body.len() >= length {
                    return serde_json::from_str(body).ok();
                }
            }
        }
    }

    /// A fake MCP server answering each request from `handler`, which gets
    /// the request and how many of its method came before it plus one.
    async fn scripted_server(handler: Handler) -> Scripted {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!(
            "http://127.0.0.1:{}/mcp",
            listener.local_addr().unwrap().port()
        );
        let seen = Arc::new(Mutex::new(Vec::<Value>::new()));
        let closed = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (seen_in, closed_in) = (seen.clone(), closed.clone());
        tokio::spawn(async move {
            loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                let (handler, seen, closed) = (handler.clone(), seen_in.clone(), closed_in.clone());
                tokio::spawn(async move {
                    let Some(request) = read_request(&mut socket).await else {
                        return;
                    };
                    let nth = {
                        let mut seen = seen.lock().unwrap();
                        seen.push(request.clone());
                        seen.iter()
                            .filter(|r| r["method"] == request["method"])
                            .count()
                    };
                    let id = request["id"].clone();
                    let json = |body: Value| {
                        let body = body.to_string();
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        )
                    };
                    let frames = match handler(&request, nth) {
                        Reply::Result(result) => {
                            let reply = json(json!({"jsonrpc": "2.0", "id": id, "result": result}));
                            let _ = socket.write_all(reply.as_bytes()).await;
                            return;
                        }
                        Reply::Error(code, message, data) => {
                            let reply = json(
                                json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message, "data": data}}),
                            );
                            let _ = socket.write_all(reply.as_bytes()).await;
                            return;
                        }
                        Reply::Stream(frames) => frames,
                    };
                    let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n";
                    if socket.write_all(head.as_bytes()).await.is_err() {
                        return;
                    }
                    let meta = json!({"io.modelcontextprotocol/subscriptionId": id});
                    for frame in frames {
                        let text = match frame {
                            Frame::Note(method, mut params) => {
                                params["_meta"] = meta.clone();
                                format!(
                                    "data: {}\n\n",
                                    json!({"jsonrpc": "2.0", "method": method, "params": params})
                                )
                            }
                            Frame::Raw(text) => text.to_owned(),
                            Frame::Final => format!(
                                "data: {}\n\n",
                                json!({"jsonrpc": "2.0", "id": id, "result": {"resultType": "complete", "_meta": meta}})
                            ),
                            Frame::Chatter => {
                                let beat = format!(
                                    "data: {}\n\n",
                                    json!({"jsonrpc": "2.0", "method": "notifications/events/heartbeat",
                                        "params": {"cursor": null, "_meta": meta}})
                                );
                                while socket.write_all(beat.as_bytes()).await.is_ok()
                                    && socket.flush().await.is_ok()
                                {
                                    tokio::time::sleep(Duration::from_millis(4)).await;
                                }
                                closed.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                                return;
                            }
                            Frame::Hang => {
                                // Only a read sees the client leave without writing.
                                let mut byte = [0; 1];
                                let _ = socket.read(&mut byte).await;
                                closed.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                                return;
                            }
                        };
                        if socket.write_all(text.as_bytes()).await.is_err() {
                            return;
                        }
                        let _ = socket.flush().await;
                    }
                });
            }
        });
        Scripted { url, seen, closed }
    }

    fn active(cursor: &str, heartbeat_ms: u64) -> Frame {
        Frame::Note(
            "notifications/events/active",
            json!({"cursor": cursor, "truncated": false, "heartbeatMs": heartbeat_ms}),
        )
    }

    fn pushed(id: &str, cursor: &str) -> Frame {
        let mut params = chat(id);
        params["cursor"] = json!(cursor);
        Frame::Note("notifications/events/event", params)
    }

    fn chat(id: &str) -> Value {
        json!({"eventId": id, "name": "chat.activity", "timestamp": "2026-12-09T00:00:00Z", "data": {"kind": "message", "messageId": id}})
    }

    fn beat(cursor: &str) -> Frame {
        Frame::Note("notifications/events/heartbeat", json!({"cursor": cursor}))
    }

    /// Discovery and the descriptor list every test server shares:
    /// `chat.activity` offers push unless `push` is false.
    fn common(request: &Value, push: bool) -> Option<Reply> {
        match request["method"].as_str()? {
            "server/discover" => Some(Reply::Result(
                json!({"capabilities": {"extensions": {EXTENSION: {}}}}),
            )),
            "events/list" => Some(Reply::Result(json!({"events": [
                {"name": "chat.activity", "delivery": if push { json!(["poll", "push"]) } else { json!(["poll"]) }},
                {"name": "feedback.submitted", "delivery": ["poll"]},
            ]}))),
            _ => None,
        }
    }

    fn cursor_of(request: &Value) -> Value {
        request["params"]["cursor"].clone()
    }

    async fn chat_rule(
        url: &str,
        delivery: McpDelivery,
        cursor: Option<&str>,
    ) -> (wt_app_core::test_support::CommandFixture, Poller) {
        let mut fixture = wt_app_core::test_support::CommandFixture::new()
            .await
            .unwrap();
        let mut config = (*fixture.ctx.config).clone();
        let server = McpServerConfig {
            url: url.to_owned(),
            delivery,
            ..McpServerConfig::default()
        };
        config.mcp_servers.insert("acme".into(), server.clone());
        let rule = AutomationDef {
            id: "qa".into(),
            on: AutomationTrigger::McpEvent,
            run: "builtin:notify".into(),
            server: Some("acme".into()),
            event: Some("chat.activity".into()),
            arguments: BTreeMap::from([("channel_ids".into(), json!(["c-qa"]))]),
            ..AutomationDef::default()
        };
        config.automations = vec![rule.clone()];
        fixture.ctx.config = Arc::new(config);
        if let Some(cursor) = cursor {
            let subscription = wt_automations::mcp_subscription(&rule);
            let cursor = cursor.to_owned();
            fixture
                .ctx
                .database
                .call(move |store| {
                    Ok(store.record_mcp_poll(
                        "qa",
                        &subscription,
                        Some(&cursor),
                        &[],
                        &Default::default(),
                        "",
                        0,
                    )?)
                })
                .await
                .unwrap();
        }
        let poller = new_poller(&fixture, rule, server, FAST);
        (fixture, poller)
    }

    /// Wait until the rule's cursor and pending events are `want`.
    async fn settles(
        fixture: &wt_app_core::test_support::CommandFixture,
        want: (&str, &[&str]),
    ) -> (Option<String>, Vec<String>) {
        settles_for(fixture, "qa", want).await
    }

    async fn settles_for(
        fixture: &wt_app_core::test_support::CommandFixture,
        rule: &str,
        want: (&str, &[&str]),
    ) -> (Option<String>, Vec<String>) {
        let want = (
            Some(want.0.to_owned()),
            want.1.iter().map(|id| (*id).to_owned()).collect::<Vec<_>>(),
        );
        let mut seen = pending_for(fixture, rule).await;
        for _ in 0..200 {
            if seen == want {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
            seen = pending_for(fixture, rule).await;
        }
        seen
    }

    fn running(
        poller: Poller,
    ) -> (
        tokio_util::sync::CancellationToken,
        Arc<DeliveryBoard>,
        tokio::task::JoinHandle<()>,
    ) {
        let token = tokio_util::sync::CancellationToken::new();
        let board = poller.board.clone();
        let task = tokio::spawn(poller.run(token.clone()));
        (token, board, task)
    }

    #[tokio::test]
    async fn a_followed_place_gets_each_event_there_once_for_each_session_with_its_note() {
        let mut fixture = wt_app_core::test_support::CommandFixture::new()
            .await
            .unwrap();
        let mut config = (*fixture.ctx.config).clone();
        let acme = McpServerConfig {
            url: "http://127.0.0.1:9/mcp".into(),
            ..McpServerConfig::default()
        };
        config.mcp_servers.insert("acme".into(), acme.clone());
        let rule = AutomationDef {
            id: "threads".into(),
            on: AutomationTrigger::McpEvent,
            run: "builtin:notify".into(),
            server: Some("acme".into()),
            event: Some("chat.activity".into()),
            follow: Some(wt_config::McpFollow {
                link: "https://app.example.com/chats".into(),
                keys: BTreeMap::from([(
                    "thread".to_owned(),
                    vec!["thread".to_owned(), "message".to_owned()],
                )]),
                arguments: BTreeMap::from([(
                    "channel_ids".to_owned(),
                    vec!["{{channel}}".to_owned()],
                )]),
                require: BTreeMap::from([("parentMessageId".to_owned(), "{{thread}}".to_owned())]),
                ..Default::default()
            }),
            ..AutomationDef::default()
        };
        config.automations = vec![rule.clone()];
        fixture.ctx.config = Arc::new(config);
        let mut poller = new_poller(&fixture, rule, acme, FAST);
        let ctx = fixture.ctx.clone();
        let channel = "https://app.example.com/chats?channel=c1";
        for (owner, link, note) in [
            (
                "one",
                "https://app.example.com/chats?channel=c1&thread=t1",
                None,
            ),
            ("one", channel, Some("cover QA")),
            (wt_core::follow::MANAGER_OWNER, channel, None),
        ] {
            let asked = wt_app_core::follows::Asked { places: true, note };
            wt_app_core::follows::follow_links(
                &ctx.config,
                &ctx.database,
                owner,
                link,
                now_ms(),
                asked,
            )
            .await
            .unwrap();
        }
        poller.read_follows().await.unwrap();
        let event = |id: &str, query: &str, thread: Value| {
            json!({"eventId": id, "name": "chat.activity", "timestamp": "2026-12-09T00:00:00Z",
                "followNote": "the server's words",
                "data": {"parentMessageId": thread, "url": format!("https://app.example.com/chats?{query}")}})
        };
        let events = vec![
            event("e1", "channel=c1&message=m1&thread=t1", json!("t1")),
            event("e2", "channel=c1&message=m2", Value::Null),
            event("e3", "channel=c2&message=m3", Value::Null),
        ];
        poller.record("sub", "c9", events).await.unwrap();
        let state = ctx
            .database
            .call(|store| Ok(store.read_wt_state()?))
            .await
            .unwrap();
        let pending = state["mcpEvents"]["threads"]["pending"]
            .as_array()
            .unwrap()
            .iter()
            .map(|event| {
                (
                    event["eventId"].as_str().unwrap().to_owned(),
                    event["followed"].as_str().unwrap().contains("url?"),
                    event["followNote"].as_str().map(str::to_owned),
                )
            })
            .collect::<Vec<_>>();
        // The reply in the thread "one" also follows comes once, as the
        // thread's, with the note "one" gave the channel; the channel's
        // other message comes with it too; the other channel's comes to
        // nobody.
        assert_eq!(
            pending,
            [
                ("e1@one".to_owned(), false, Some("cover QA".to_owned())),
                ("e1@_fleet".to_owned(), true, None),
                ("e2@one".to_owned(), true, Some("cover QA".to_owned())),
                ("e2@_fleet".to_owned(), true, None),
            ]
        );
        fixture.close().await.unwrap();
    }

    #[tokio::test]
    async fn a_rule_that_follows_links_asks_only_for_what_is_followed_and_keeps_its_cursor() {
        let threaded = |id: &'static str, thread: &'static str, cursor: &'static str| {
            Frame::Note(
                "notifications/events/event",
                json!({"eventId": id, "name": "chat.activity", "timestamp": "2026-12-09T00:00:00Z", "cursor": cursor,
                    "data": {"kind": "thread_reply", "messageId": id, "parentMessageId": thread, "chatName": "QA\u{1b}[31m"}}),
            )
        };
        let server = scripted_server(Arc::new(move |request, nth| {
            common(request, true).unwrap_or_else(|| match nth {
                1 => Reply::Stream(vec![
                    active("c1", 1000),
                    threaded("e1", "t1", "c2"),
                    threaded("e2", "elsewhere", "c3"),
                    Frame::Hang,
                ]),
                _ => Reply::Stream(vec![
                    active("c3", 1000),
                    threaded("e3", "t1", "c4"),
                    Frame::Hang,
                ]),
            })
        }))
        .await;
        let mut fixture = wt_app_core::test_support::CommandFixture::new()
            .await
            .unwrap();
        let mut config = (*fixture.ctx.config).clone();
        let acme = McpServerConfig {
            url: server.url.clone(),
            delivery: McpDelivery::Stream,
            ..McpServerConfig::default()
        };
        config.mcp_servers.insert("acme".into(), acme.clone());
        let rule = AutomationDef {
            id: "threads".into(),
            on: AutomationTrigger::McpEvent,
            run: "builtin:notify".into(),
            server: Some("acme".into()),
            event: Some("chat.activity".into()),
            arguments: BTreeMap::from([("kinds".into(), json!(["thread_reply"]))]),
            follow: Some(wt_config::McpFollow {
                link: "https://app.example.com/chats".into(),
                keys: BTreeMap::from([(
                    "thread".to_owned(),
                    vec!["thread".to_owned(), "message".to_owned()],
                )]),
                arguments: BTreeMap::from([(
                    "channel_ids".to_owned(),
                    vec!["{{channel}}".to_owned()],
                )]),
                require: BTreeMap::from([("parentMessageId".to_owned(), "{{thread}}".to_owned())]),
                label: Some("chatName".into()),
                ..Default::default()
            }),
            ..AutomationDef::default()
        };
        config.automations = vec![rule.clone()];
        fixture.ctx.config = Arc::new(config);
        let poller = new_poller(&fixture, rule, acme, FAST);
        let (token, board, task) = running(poller);
        let follow = |owner: &'static str, link: &'static str| {
            let ctx = fixture.ctx.clone();
            async move {
                wt_app_core::follows::follow_links(
                    &ctx.config,
                    &ctx.database,
                    owner,
                    link,
                    now_ms(),
                    Default::default(),
                )
                .await
                .unwrap()
            }
        };

        // Nothing followed: the server is asked nothing.
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert!(server.requests("events/stream").is_empty());
        assert!(server.requests("events/poll").is_empty());
        assert_eq!(board.get("threads").unwrap().mode, "idle");

        follow("one", "https://app.example.com/chats?channel=c1&message=t1").await;
        assert_eq!(
            settles_for(&fixture, "threads", ("c3", &["e1@one"])).await,
            (Some("c3".into()), vec!["e1@one".into()])
        );
        let first = &server.requests("events/stream")[0]["params"];
        assert_eq!(first["cursor"], Value::Null);
        assert_eq!(
            first["arguments"],
            json!({"kinds": ["thread_reply"], "channel_ids": ["c1"]})
        );

        // The manager follows the same thread: nothing the server is asked
        // changes, so the stream stays. Another channel's thread opens it
        // again, from the cursor it had.
        follow(
            wt_core::follow::MANAGER_OWNER,
            "https://app.example.com/chats?channel=c1&thread=t1",
        )
        .await;
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert_eq!(server.requests("events/stream").len(), 1);
        follow("one", "https://app.example.com/chats?channel=c2&thread=t2").await;
        let want = ["e1@one", "e3@one", "e3@_fleet"];
        assert_eq!(
            settles_for(&fixture, "threads", ("c4", &want)).await.1,
            want
        );
        let second = &server.requests("events/stream")[1]["params"];
        assert_eq!(second["cursor"], json!("c3"));
        assert_eq!(second["arguments"]["channel_ids"], json!(["c1", "c2"]));
        assert_eq!(server.closed.load(std::sync::atomic::Ordering::SeqCst), 1);

        let state = fixture
            .ctx
            .database
            .call(|store| Ok(store.read_wt_state()?))
            .await
            .unwrap();
        // The one event nobody follows was counted, never kept; the thread
        // has its name, with nothing a terminal would act on.
        let filtered = state["mcpEvents"]["threads"]["filtered"]
            .as_object()
            .unwrap();
        assert_eq!(
            filtered.values().next().unwrap(),
            &json!({"nobody follows it": 1})
        );
        let follows = wt_core::follow::stored_follows(&state, "threads");
        assert_eq!(follows[0].label.as_deref(), Some("QA"));
        assert_eq!(follows[2].label, None);

        // The last follow ending closes the stream and drops the cursor, so
        // the next one starts from then.
        fixture
            .ctx
            .database
            .call(|store| Ok(store.remove_mcp_follows("threads", |_| true)?))
            .await
            .unwrap();
        wt_app_core::follows::nudge(&fixture.ctx.config);
        for _ in 0..200 {
            if board.get("threads").unwrap().mode == "idle" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert_eq!(board.get("threads").unwrap().mode, "idle");
        assert_eq!(pending_for(&fixture, "threads").await.0, None);
        assert_eq!(server.requests("events/stream").len(), 2);
        token.cancel();
        task.await.unwrap();
        fixture.close().await.unwrap();
    }

    /// The wait for a changed follow starts over with every message, so
    /// its clock has to outlive the wait: a stream that is never quiet for
    /// one glance would otherwise never learn of a new follow.
    #[tokio::test]
    async fn a_stream_that_is_never_quiet_still_learns_of_a_new_follow() {
        let server = scripted_server(Arc::new(|request, _| {
            common(request, true)
                .unwrap_or_else(|| Reply::Stream(vec![active("c1", 1000), Frame::Chatter]))
        }))
        .await;
        let mut fixture = wt_app_core::test_support::CommandFixture::new()
            .await
            .unwrap();
        let mut config = (*fixture.ctx.config).clone();
        let acme = McpServerConfig {
            url: server.url.clone(),
            delivery: McpDelivery::Stream,
            ..McpServerConfig::default()
        };
        config.mcp_servers.insert("acme".into(), acme.clone());
        let rule = AutomationDef {
            id: "threads".into(),
            on: AutomationTrigger::McpEvent,
            run: "builtin:notify".into(),
            server: Some("acme".into()),
            event: Some("chat.activity".into()),
            follow: Some(wt_config::McpFollow {
                link: "https://app.example.com/chats".into(),
                arguments: BTreeMap::from([(
                    "channel_ids".to_owned(),
                    vec!["{{channel}}".to_owned()],
                )]),
                require: BTreeMap::from([("parentMessageId".to_owned(), "{{thread}}".to_owned())]),
                ..Default::default()
            }),
            ..AutomationDef::default()
        };
        config.automations = vec![rule.clone()];
        fixture.ctx.config = Arc::new(config);
        let follow = |link: &'static str| {
            let ctx = fixture.ctx.clone();
            async move {
                wt_app_core::follows::follow_links(
                    &ctx.config,
                    &ctx.database,
                    "one",
                    link,
                    now_ms(),
                    Default::default(),
                )
                .await
                .unwrap()
            }
        };
        follow("https://app.example.com/chats?channel=c1&thread=t1").await;
        let poller = new_poller(&fixture, rule, acme, FAST);
        let (token, _board, task) = running(poller);
        let opened = |count: usize| {
            let server = &server;
            async move {
                for _ in 0..200 {
                    if server.requests("events/stream").len() >= count {
                        return true;
                    }
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
                false
            }
        };
        assert!(opened(1).await);
        follow("https://app.example.com/chats?channel=c2&thread=t2").await;
        assert!(opened(2).await, "the stream was never opened again");
        assert_eq!(
            server.requests("events/stream")[1]["params"]["arguments"]["channel_ids"],
            json!(["c1", "c2"])
        );
        token.cancel();
        task.await.unwrap();
        fixture.close().await.unwrap();
    }

    #[tokio::test]
    async fn streamed_events_fire_once_and_a_server_close_resumes_from_the_cursor() {
        let server = scripted_server(Arc::new(|request, nth| {
            common(request, true).unwrap_or_else(|| match nth {
                // First sight: the confirmation's cursor is "now". e2 came
                // ahead of the server's commit lag, so its cursor stays.
                1 => Reply::Stream(vec![
                    active("c1", 1000),
                    pushed("e1", "c2"),
                    pushed("e2", "c2"),
                    Frame::Final,
                ]),
                // The routine close: back from c2, which replays e2.
                _ => Reply::Stream(vec![
                    active("c2", 1000),
                    pushed("e2", "c3"),
                    pushed("e3", "c4"),
                    beat("c5"),
                    Frame::Hang,
                ]),
            })
        }))
        .await;
        let (fixture, poller) = chat_rule(&server.url, McpDelivery::Auto, None).await;
        let (token, board, task) = running(poller);
        assert_eq!(
            settles(&fixture, ("c5", &["e1", "e2", "e3"])).await,
            (
                Some("c5".into()),
                vec!["e1".into(), "e2".into(), "e3".into()]
            )
        );
        let streams = server.requests("events/stream");
        assert_eq!(
            streams.iter().map(cursor_of).collect::<Vec<_>>(),
            vec![Value::Null, json!("c2")]
        );
        assert_eq!(
            streams[0]["params"]["arguments"]["channel_ids"],
            json!(["c-qa"])
        );
        assert!(
            server.requests("events/poll").is_empty(),
            "a working stream never polls"
        );
        assert_eq!(board.get("qa").unwrap().mode, "stream");
        assert!(
            board.get("qa").unwrap().last_error.is_none(),
            "a routine close is no error"
        );
        token.cancel();
        task.await.unwrap();
        // Cancelling drops the connection: the server's slot is released.
        for _ in 0..100 {
            if server.closed.load(std::sync::atomic::Ordering::SeqCst) == 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(server.closed.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_connection_dropped_mid_event_resumes_without_a_gap() {
        let server = scripted_server(Arc::new(|request, nth| {
            common(request, true).unwrap_or_else(|| match nth {
                1 => Reply::Stream(vec![
                    active("c0", 1000),
                    pushed("e1", "c1"),
                    Frame::Raw("data: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/events/ev"),
                ]),
                _ => Reply::Stream(vec![active("c1", 1000), pushed("e2", "c2"), Frame::Hang]),
            })
        }))
        .await;
        let (fixture, poller) = chat_rule(&server.url, McpDelivery::Stream, Some("c0")).await;
        let (token, board, task) = running(poller);
        assert_eq!(
            settles(&fixture, ("c2", &["e1", "e2"])).await,
            (Some("c2".into()), vec!["e1".into(), "e2".into()])
        );
        assert_eq!(
            server
                .requests("events/stream")
                .iter()
                .map(cursor_of)
                .collect::<Vec<_>>(),
            vec![json!("c0"), json!("c1")]
        );
        assert_eq!(board.get("qa").unwrap().mode, "stream");
        token.cancel();
        task.await.unwrap();
    }

    #[tokio::test]
    async fn a_silent_stream_is_dead_after_three_heartbeats_and_reconnects() {
        let server = scripted_server(Arc::new(|request, nth| {
            common(request, true).unwrap_or_else(|| match nth {
                // Grants 40 ms heartbeats, then never sends one.
                1 => Reply::Stream(vec![active("c0", 40), Frame::Hang]),
                _ => Reply::Stream(vec![active("c0", 1000), pushed("e1", "c1"), Frame::Hang]),
            })
        }))
        .await;
        let (fixture, poller) = chat_rule(&server.url, McpDelivery::Auto, Some("c0")).await;
        let (token, board, task) = running(poller);
        assert_eq!(
            settles(&fixture, ("c1", &["e1"])).await,
            (Some("c1".into()), vec!["e1".into()])
        );
        assert_eq!(server.requests("events/stream").len(), 2);
        assert_eq!(
            server.closed.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "wt closed the silent stream itself"
        );
        assert!(
            board
                .get("qa")
                .unwrap()
                .last_error
                .unwrap()
                .contains("went silent"),
            "doctor says why it reconnected"
        );
        token.cancel();
        task.await.unwrap();
    }

    #[tokio::test]
    async fn the_stream_limit_falls_back_to_polling_and_later_streams_again() {
        let server = scripted_server(Arc::new(|request, nth| {
            if let Some(reply) = common(request, true) {
                return reply;
            }
            match (request["method"].as_str().unwrap(), nth) {
                ("events/stream", 1) => Reply::Error(
                    STREAM_LIMITED,
                    "This account already has 5 Acme event streams open",
                    json!({"limit": "streams", "max": 5}),
                ),
                ("events/stream", _) => Reply::Stream(vec![
                    active(
                        cursor_of(request)
                            .as_str()
                            .unwrap_or("none")
                            .to_owned()
                            .leak(),
                        1000,
                    ),
                    pushed("e2", "c2"),
                    Frame::Hang,
                ]),
                // The poll in between, from the same stored cursor.
                _ if cursor_of(request) == json!("c0") => Reply::Result(
                    json!({"events": [chat("e1")], "cursor": "c1", "nextPollMs": 60000}),
                ),
                _ => Reply::Result(json!({"events": [], "cursor": cursor_of(request)})),
            }
        }))
        .await;
        let (fixture, poller) = chat_rule(&server.url, McpDelivery::Auto, Some("c0")).await;
        let (token, board, task) = running(poller);
        assert_eq!(
            settles(&fixture, ("c2", &["e1", "e2"])).await,
            (Some("c2".into()), vec!["e1".into(), "e2".into()])
        );
        let methods = server.methods();
        let calls = methods
            .iter()
            .filter(|method| method.starts_with("events/") && *method != "events/list")
            .map(String::as_str)
            .collect::<Vec<_>>();
        assert_eq!(calls, vec!["events/stream", "events/poll", "events/stream"]);
        assert_eq!(cursor_of(&server.requests("events/stream")[1]), json!("c1"));
        assert_eq!(board.get("qa").unwrap().mode, "stream");
        token.cancel();
        task.await.unwrap();
    }

    #[tokio::test]
    async fn a_stream_that_watches_nothing_is_reported_once_and_polls() {
        let server = scripted_server(Arc::new(|request, _| {
            common(request, true).unwrap_or_else(|| match request["method"].as_str().unwrap() {
                "events/stream" => Reply::Error(
                    INVALID_PARAMS,
                    "A stream must say what it watches: channel_ids, conversation_ids, direct_messages or mentions.",
                    Value::Null,
                ),
                _ if cursor_of(request) == json!("c0") => Reply::Result(
                    json!({"events": [chat("e1")], "cursor": "c1", "nextPollMs": 1000}),
                ),
                _ => Reply::Result(json!({"events": [], "cursor": cursor_of(request)})),
            })
        }))
        .await;
        let (fixture, poller) = chat_rule(&server.url, McpDelivery::Stream, Some("c0")).await;
        let (token, board, task) = running(poller);
        assert_eq!(
            settles(&fixture, ("c1", &["e1"])).await,
            (Some("c1".into()), vec!["e1".into()])
        );
        tokio::time::sleep(Duration::from_millis(1200)).await;
        assert_eq!(server.requests("events/stream").len(), 1, "never retried");
        assert!(
            server.requests("events/poll").len() >= 2,
            "it keeps polling"
        );
        let entry = board.get("qa").unwrap();
        assert_eq!(entry.mode, "poll");
        let reason = entry.reason.unwrap();
        assert!(
            reason.contains("must say what it watches") && reason.ends_with("(-32602)"),
            "{reason}"
        );
        token.cancel();
        task.await.unwrap();
    }

    #[tokio::test]
    async fn a_server_that_offers_no_push_is_polled_under_auto_and_stream() {
        for delivery in [McpDelivery::Auto, McpDelivery::Stream] {
            let server = scripted_server(Arc::new(|request, _| {
                common(request, false).unwrap_or_else(|| {
                    if cursor_of(request) == json!("c0") {
                        Reply::Result(json!({"events": [chat("e1")], "cursor": "c1"}))
                    } else {
                        Reply::Result(json!({"events": [], "cursor": cursor_of(request)}))
                    }
                })
            }))
            .await;
            let (fixture, poller) = chat_rule(&server.url, delivery, Some("c0")).await;
            let (token, board, task) = running(poller);
            assert_eq!(
                settles(&fixture, ("c1", &["e1"])).await,
                (Some("c1".into()), vec!["e1".into()])
            );
            assert!(server.requests("events/stream").is_empty(), "{delivery:?}");
            let entry = board.get("qa").unwrap();
            assert_eq!(
                (entry.mode.as_str(), entry.reason.as_deref()),
                (
                    "poll",
                    Some("acme does not offer chat.activity over events/stream")
                )
            );
            token.cancel();
            task.await.unwrap();
        }
    }

    #[tokio::test]
    async fn a_restart_between_receipt_and_dispatch_keeps_the_event_once() {
        let server = scripted_server(Arc::new(|request, nth| {
            common(request, true).unwrap_or_else(|| match nth {
                1 => Reply::Stream(vec![active("c0", 1000), pushed("e1", "c1"), Frame::Hang]),
                // After the restart the server sends e1 again (it was cut
                // off within its commit lag), then e2.
                _ => Reply::Stream(vec![
                    active("c1", 1000),
                    pushed("e1", "c1"),
                    pushed("e2", "c2"),
                    Frame::Hang,
                ]),
            })
        }))
        .await;
        let (fixture, poller) = chat_rule(&server.url, McpDelivery::Stream, Some("c0")).await;
        let (rule, client) = (poller.rule.clone(), poller.client.server.clone());
        let (token, _, task) = running(poller);
        assert_eq!(
            settles(&fixture, ("c1", &["e1"])).await,
            (Some("c1".into()), vec!["e1".into()])
        );
        // The service stops before e1's fire starts.
        token.cancel();
        task.await.unwrap();
        let (token, _, task) = running(new_poller(&fixture, rule, client, FAST));
        assert_eq!(
            settles(&fixture, ("c2", &["e1", "e2"])).await,
            (Some("c2".into()), vec!["e1".into(), "e2".into()]),
            "e1 is still pending, once, and nothing was skipped"
        );
        assert_eq!(cursor_of(&server.requests("events/stream")[1]), json!("c1"));
        token.cancel();
        task.await.unwrap();
    }

    #[test]
    fn rules_stream_in_configuration_order_up_to_max_streams_and_the_rest_say_why_they_poll() {
        let rule = |id: &str, event: &str| AutomationDef {
            id: id.into(),
            on: AutomationTrigger::McpEvent,
            server: Some("acme".into()),
            event: Some(event.into()),
            ..AutomationDef::default()
        };
        let rules = [
            rule("feedback", "feedback.submitted"),
            rule("qa", "chat.activity"),
            rule("dms", "chat.activity"),
            rule("mentions", "chat.activity"),
        ];
        let all = rules.iter().collect::<Vec<_>>();
        let offers = BTreeMap::from([
            (
                "chat.activity".to_owned(),
                vec!["poll".to_owned(), "push".to_owned()],
            ),
            ("feedback.submitted".to_owned(), vec!["poll".to_owned()]),
        ]);
        let one = ServerShared::new("acme", 1, &all);
        assert_eq!(
            decide(&rules[1], McpDelivery::Auto, &one, &offers),
            (Plan::Stream, None)
        );
        assert_eq!(
            decide(&rules[2], McpDelivery::Auto, &one, &offers).0,
            Plan::Poll("past max_streams = 1: rule qa holds acme's stream".into())
        );
        let two = ServerShared::new("acme", 2, &all);
        assert_eq!(
            [1, 2, 3].map(|at| decide(&rules[at], McpDelivery::Auto, &two, &offers).0),
            [
                Plan::Stream,
                Plan::Stream,
                Plan::Poll("past max_streams = 2: rules qa, dms hold acme's streams".into()),
            ],
            "a rule the server cannot stream takes no slot"
        );
        assert_eq!(
            decide(&rules[0], McpDelivery::Auto, &two, &offers),
            (
                Plan::Poll("acme does not offer feedback.submitted over events/stream".into()),
                None
            )
        );
        assert_eq!(
            decide(&rules[0], McpDelivery::Stream, &two, &offers)
                .1
                .as_deref(),
            Some(
                "delivery = \"stream\", but acme does not offer feedback.submitted over events/stream; polling instead"
            )
        );
        assert_eq!(
            decide(&rules[1], McpDelivery::Poll, &two, &offers).0,
            Plan::Poll(POLL_CONFIGURED.into())
        );
    }

    fn acme_rule(id: &str, channel: &str) -> AutomationDef {
        AutomationDef {
            id: id.into(),
            on: AutomationTrigger::McpEvent,
            run: "builtin:notify".into(),
            server: Some("acme".into()),
            event: Some("chat.activity".into()),
            arguments: BTreeMap::from([("channel_ids".into(), json!([channel]))]),
            ..AutomationDef::default()
        }
    }

    /// A fixture whose config has `rules` on the server `acme`, each with
    /// cursor `c0` stored, so nothing starts from first sight.
    async fn acme(
        url: &str,
        rules: Vec<AutomationDef>,
    ) -> wt_app_core::test_support::CommandFixture {
        let mut fixture = wt_app_core::test_support::CommandFixture::new()
            .await
            .unwrap();
        let mut config = (*fixture.ctx.config).clone();
        config.mcp_servers.insert(
            "acme".into(),
            McpServerConfig {
                url: url.to_owned(),
                delivery: McpDelivery::Auto,
                ..McpServerConfig::default()
            },
        );
        config.automations = rules.clone();
        fixture.ctx.config = Arc::new(config);
        for rule in rules {
            let subscription = wt_automations::mcp_subscription(&rule);
            fixture
                .ctx
                .database
                .call(move |store| {
                    Ok(store.record_mcp_poll(
                        &rule.id,
                        &subscription,
                        Some("c0"),
                        &[],
                        &Default::default(),
                        "",
                        0,
                    )?)
                })
                .await
                .unwrap();
        }
        fixture
    }

    /// The engine's delivery for every rule on `acme` at `max_streams`, as
    /// `start` builds it: one shared server and one report.
    fn engine(
        fixture: &wt_app_core::test_support::CommandFixture,
        max_streams: u32,
        timing: Timing,
    ) -> (
        tokio_util::sync::CancellationToken,
        Arc<DeliveryBoard>,
        Vec<tokio::task::JoinHandle<()>>,
    ) {
        let server = McpServerConfig {
            max_streams,
            ..fixture.ctx.config.mcp_servers["acme"].clone()
        };
        let rules = fixture.ctx.config.automations.iter().collect::<Vec<_>>();
        let shared = Arc::new(ServerShared::new("acme", max_streams, &rules));
        let board = Arc::new(DeliveryBoard::new(crate::mcp_delivery::report_path(
            &fixture.ctx.config,
        )));
        let token = tokio_util::sync::CancellationToken::new();
        let tasks = rules
            .iter()
            .map(|rule| {
                let poller = Poller::new(
                    fixture.ctx.clone(),
                    (*rule).clone(),
                    server.clone(),
                    shared.clone(),
                    board.clone(),
                    timing,
                )
                .unwrap();
                tokio::spawn(poller.run(token.clone()))
            })
            .collect();
        (token, board, tasks)
    }

    async fn stop(
        token: tokio_util::sync::CancellationToken,
        tasks: Vec<tokio::task::JoinHandle<()>>,
    ) {
        token.cancel();
        for task in tasks {
            task.await.unwrap();
        }
    }

    fn channel(request: &Value) -> String {
        request["params"]["arguments"]["channel_ids"][0]
            .as_str()
            .unwrap_or_default()
            .to_owned()
    }

    /// Each request's channel and cursor, for one method.
    fn calls(server: &Scripted, method: &str) -> Vec<(String, Value)> {
        server
            .requests(method)
            .iter()
            .map(|request| (channel(request), cursor_of(request)))
            .collect()
    }

    #[tokio::test]
    async fn streams_go_to_the_first_rules_up_to_max_streams_and_filters_stay_per_rule() {
        let server = scripted_server(Arc::new(|request, _| {
            common(request, true).unwrap_or_else(|| match request["method"].as_str().unwrap() {
                "events/stream" => Reply::Stream(vec![
                    active("c0", 1000),
                    pushed("e1", "c1"),
                    pushed("e2", "c2"),
                    Frame::Hang,
                ]),
                _ if cursor_of(request) == json!("c0") => Reply::Result(
                    json!({"events": [chat("e1"), chat("e2")], "cursor": "c2", "nextPollMs": 60000}),
                ),
                _ => Reply::Result(json!({"events": [], "cursor": cursor_of(request)})),
            })
        }))
        .await;
        let mut dms = acme_rule("dms", "c-dm");
        dms.filter
            .require
            .insert("messageId".into(), vec![json!("e2")]);
        let mut mentions = acme_rule("mentions", "c-me");
        mentions
            .filter
            .exclude
            .insert("messageId".into(), vec![json!("e1")]);
        let fixture = acme(&server.url, vec![acme_rule("qa", "c-qa"), dms, mentions]).await;
        let (token, board, tasks) = engine(&fixture, 2, FAST);
        let want = [
            ("qa", vec!["e1", "e2"]),
            ("dms", vec!["e2"]),
            ("mentions", vec!["e2"]),
        ];
        for (rule, events) in &want {
            assert_eq!(
                settles_for(&fixture, rule, ("c2", events)).await,
                (
                    Some("c2".into()),
                    events.iter().map(|id| (*id).to_owned()).collect()
                ),
                "{rule}"
            );
        }
        let mut streamed = calls(&server, "events/stream");
        streamed.sort_by(|a, b| a.0.cmp(&b.0));
        assert_eq!(
            streamed,
            vec![("c-dm".into(), json!("c0")), ("c-qa".into(), json!("c0"))]
        );
        assert!(
            calls(&server, "events/poll")
                .iter()
                .all(|(channel, _)| channel == "c-me"),
            "only the rule past the cap polls"
        );
        assert_eq!(board.get("qa").unwrap().mode, "stream");
        assert_eq!(board.get("dms").unwrap().mode, "stream");
        let past = board.get("mentions").unwrap();
        assert_eq!(
            (past.mode.as_str(), past.reason.as_deref()),
            (
                "poll",
                Some("past max_streams = 2: rules qa, dms hold acme's streams")
            )
        );
        stop(token, tasks).await;
    }

    #[tokio::test]
    async fn a_refused_or_failing_stream_leaves_the_other_streams_alone() {
        let server = scripted_server(Arc::new(|request, _| {
            if let Some(reply) = common(request, true) {
                return reply;
            }
            match (
                request["method"].as_str().unwrap(),
                channel(request).as_str(),
            ) {
                ("events/stream", "c-qa") => {
                    Reply::Stream(vec![active("c0", 1000), pushed("e1", "c1"), Frame::Hang])
                }
                ("events/stream", "c-dm") => Reply::Error(
                    STREAM_LIMITED,
                    "This account already has 1 Acme event stream open",
                    json!({"limit": "streams", "max": 1}),
                ),
                // Ends before it ever confirms, every time.
                ("events/stream", _) => Reply::Stream(vec![Frame::Final]),
                _ if cursor_of(request) == json!("c0") => Reply::Result(
                    json!({"events": [chat("e1")], "cursor": "c1", "nextPollMs": 60000}),
                ),
                _ => Reply::Result(json!({"events": [], "cursor": cursor_of(request)})),
            }
        }))
        .await;
        let fixture = acme(
            &server.url,
            vec![
                acme_rule("qa", "c-qa"),
                acme_rule("dms", "c-dm"),
                acme_rule("mentions", "c-me"),
            ],
        )
        .await;
        // The limit is retried after a wait longer than this test, and the
        // failing stream polls between every attempt.
        let timing = Timing {
            refused_retry: Duration::from_secs(60),
            stream_soon: Duration::ZERO,
            ..FAST
        };
        let (token, board, tasks) = engine(&fixture, 3, timing);
        for rule in ["qa", "dms", "mentions"] {
            assert_eq!(
                settles_for(&fixture, rule, ("c1", &["e1"])).await,
                (Some("c1".into()), vec!["e1".into()]),
                "{rule}"
            );
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
        let streams = calls(&server, "events/stream");
        let count = |name: &str| {
            streams
                .iter()
                .filter(|(channel, _)| channel == name)
                .count()
        };
        assert_eq!(count("c-qa"), 1, "the working stream was never disturbed");
        assert_eq!(
            count("c-dm"),
            1,
            "a limit refusal waits, it does not retry at once"
        );
        assert!(count("c-me") >= 2, "the failing stream keeps retrying");
        assert_eq!(board.get("qa").unwrap().mode, "stream");
        let refused = board.get("dms").unwrap();
        assert_eq!(refused.mode, "poll");
        assert!(
            refused.reason.unwrap().contains("stream limit"),
            "doctor says why it polls"
        );
        let failing = board.get("mentions").unwrap();
        assert!(
            failing.mode == "reconnecting" && failing.down_since_ms.is_some(),
            "{failing:?}"
        );
        assert!(
            server
                .requests("events/poll")
                .iter()
                .all(|request| channel(request) != "c-qa"),
            "the streaming rule never polled"
        );
        stop(token, tasks).await;
    }

    #[tokio::test]
    async fn a_rule_moved_between_stream_and_poll_resumes_from_its_cursor() {
        // Each channel's log: event eN has cursor cN, and `published` events
        // exist so far.
        let published = Arc::new(std::sync::atomic::AtomicUsize::new(1));
        let log = published.clone();
        let server = scripted_server(Arc::new(move |request, _| {
            if let Some(reply) = common(request, true) {
                return reply;
            }
            let from = cursor_of(request)
                .as_str()
                .and_then(|cursor| cursor.strip_prefix('c')?.parse::<usize>().ok())
                .unwrap_or(0);
            let to = log.load(std::sync::atomic::Ordering::SeqCst);
            let ids = (from + 1..=to).map(|n| format!("e{n}")).collect::<Vec<_>>();
            if request["method"] == "events/stream" {
                let mut frames = vec![active(&format!("c{from}"), 1000)];
                frames.extend((from + 1..=to).map(|n| pushed(&format!("e{n}"), &format!("c{n}"))));
                frames.push(Frame::Hang);
                return Reply::Stream(frames);
            }
            Reply::Result(json!({
                "events": ids.iter().map(|id| chat(id)).collect::<Vec<_>>(),
                "cursor": format!("c{to}"),
                "nextPollMs": 60000,
            }))
        }))
        .await;
        let fixture = acme(
            &server.url,
            vec![acme_rule("qa", "c-qa"), acme_rule("dms", "c-dm")],
        )
        .await;
        let publish = |n| published.store(n, std::sync::atomic::Ordering::SeqCst);
        // One stream: qa holds it and dms polls.
        let (token, board, tasks) = engine(&fixture, 1, FAST);
        assert_eq!(
            settles_for(&fixture, "dms", ("c1", &["e1"])).await,
            (Some("c1".into()), vec!["e1".into()])
        );
        assert_eq!(board.get("dms").unwrap().mode, "poll");
        stop(token, tasks).await;
        publish(2);
        // Raised to two: dms streams from where its poll stopped.
        let (token, board, tasks) = engine(&fixture, 2, FAST);
        assert_eq!(
            settles_for(&fixture, "dms", ("c2", &["e1", "e2"])).await,
            (Some("c2".into()), vec!["e1".into(), "e2".into()])
        );
        assert_eq!(board.get("dms").unwrap().mode, "stream");
        stop(token, tasks).await;
        publish(3);
        // Back to one: dms polls from where its stream stopped.
        let (token, board, tasks) = engine(&fixture, 1, FAST);
        assert_eq!(
            settles_for(&fixture, "dms", ("c3", &["e1", "e2", "e3"])).await,
            (
                Some("c3".into()),
                vec!["e1".into(), "e2".into(), "e3".into()]
            )
        );
        assert_eq!(board.get("dms").unwrap().mode, "poll");
        stop(token, tasks).await;
        let dms_calls = |method| {
            calls(&server, method)
                .into_iter()
                .filter(|(channel, _)| channel == "c-dm")
                .map(|(_, cursor)| cursor)
                .collect::<Vec<_>>()
        };
        assert_eq!(dms_calls("events/poll"), vec![json!("c0"), json!("c2")]);
        assert_eq!(dms_calls("events/stream"), vec![json!("c1")]);
    }

    #[test]
    fn sse_frames_survive_any_chunking() {
        let text = ": comment\r\nevent: message\r\ndata: {\"a\":\r\ndata: 1}\r\n\r\ndata: {\"b\":2}\n\ndata: {\"c\"";
        let mut frames = SseFrames::default();
        let mut messages = Vec::new();
        for byte in text.as_bytes() {
            frames.push(std::slice::from_ref(byte));
            while let Some(message) = frames.next().unwrap() {
                messages.push(message);
            }
        }
        assert_eq!(
            messages,
            vec![json!({"a": 1}), json!({"b": 2})],
            "a cut-off frame is never returned"
        );
        let mut waits = std::collections::BTreeSet::new();
        for _ in 0..10 {
            let wait = jitter(Duration::from_secs(2));
            assert!(wait >= Duration::from_secs(1) && wait <= Duration::from_secs(2));
            waits.insert(wait);
            std::thread::sleep(Duration::from_micros(1300));
        }
        assert!(waits.len() > 1, "the waits vary: {waits:?}");
    }
}
