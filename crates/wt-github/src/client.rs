use std::{
    collections::{HashMap, HashSet},
    ffi::OsString,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use futures_util::{StreamExt, TryStreamExt, stream};
use serde_json::Value;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use tokio::sync::Mutex as AsyncMutex;
use tokio::time::{sleep, timeout};
use tokio_util::sync::CancellationToken;
use wt_config::{Config, ReviewBotMode};
use wt_platform::process::{CommandSpec, ProcessOutput, ProcessRunner};

use crate::{
    checks::{
        CHUNK_SIZE, checks_still_pending, chunk_branches, is_rate_limit, missing_workflow_scope,
        not_yet_enqueueable, output_failure, rollup_pr_checks, wildcard_eq,
    },
    mutations::{AsyncMergeEndpoint, AsyncMergeOutcome},
    transport::{self, ApiReply, Call, Endpoint, HttpFailure, TokenKey, TokenRead},
    types::*,
};

const GH_TIMEOUT: Duration = Duration::from_secs(45);
const MAX_ATTEMPTS: usize = 3;
/// Requests one read runs at a time through gh: each is a subprocess.
const MAX_CHUNK_CONCURRENCY: usize = 4;
/// Requests one read runs at a time over HTTPS. A query's cost does not
/// depend on what runs beside it, so a fleet of a few dozen branches is one
/// round trip; GitHub's secondary limits count concurrent requests, so a
/// large fleet still goes in waves.
const HTTP_CONCURRENCY: usize = 8;
const WORKFLOW_SCOPE_REMEDY: &str = "This is the LOCAL gh token, not the PR: run `gh auth refresh -h github.com -s workflow` (then `gh auth status` to confirm), and try again. Retrying as-is never clears it.";
const PICKER_CACHE_TTL: Duration = Duration::from_secs(24 * 60 * 60);
/// How long a resolved repository answers for its checkout. Callers build a
/// client per read, so without this every board or event refresh would spend
/// a `gh repo view` request before the read itself.
const REPOSITORY_CACHE_TTL: Duration = Duration::from_secs(5 * 60);

type RepositoryKey = (OsString, PathBuf);
/// A checkout's repository and the host of its web URL, when gh named one.
type ResolvedRepository = (RepoSlug, Option<String>, Instant);

fn repository_cache() -> &'static Mutex<HashMap<RepositoryKey, ResolvedRepository>> {
    static CACHE: std::sync::OnceLock<Mutex<HashMap<RepositoryKey, ResolvedRepository>>> =
        std::sync::OnceLock::new();
    CACHE.get_or_init(Default::default)
}

/// How a client's reads reach the API. Writes always run gh.
#[derive(Clone, Debug)]
enum ReadTransport {
    /// Over HTTPS with gh's token for the repository's host, and through gh
    /// itself when it gives no token or names no host.
    Auto,
    /// Through the gh program alone.
    Gh,
    /// Over HTTPS to an API served at this base URL.
    #[cfg(test)]
    Api(String),
}
type PickerCache<T> = Arc<AsyncMutex<Option<(tokio::time::Instant, T)>>>;

#[derive(Clone, Debug)]
pub struct GithubOptions {
    pub base_branch: String,
    pub reviewers_enabled: bool,
    pub ignored_checks: Vec<String>,
    pub review_bot_name: String,
    pub review_bot_login: String,
    pub review_bot_contexts: Vec<String>,
    pub review_bot_mode: ReviewBotMode,
    pub review_bot_summary_markers: Vec<String>,
    pub review_bot_pending_marker: Option<String>,
    pub review_bot_gate: bool,
    pub ignored_review_repositories: Vec<String>,
    pub repo_has_ci: bool,
}

impl GithubOptions {
    pub fn from_config(config: &Config, repo_has_ci: bool) -> Self {
        Self {
            base_branch: config.branch.base.clone(),
            reviewers_enabled: config.github.reviewers,
            ignored_checks: config.github.ignored_checks.clone(),
            review_bot_name: config.review_bot.name.clone(),
            review_bot_login: config.review_bot.login.clone(),
            review_bot_contexts: config.review_bot.check_contexts.clone(),
            review_bot_mode: config.review_bot.unresolved_via,
            review_bot_summary_markers: config.review_bot.summary_marker.clone(),
            review_bot_pending_marker: config.review_bot.pending_marker.clone(),
            review_bot_gate: config.review_bot.gate,
            ignored_review_repositories: config.github.ignored_review_repositories.clone(),
            repo_has_ci,
        }
    }
}

#[derive(Clone)]
pub struct GithubClient {
    processes: ProcessRunner,
    cwd: PathBuf,
    options: GithubOptions,
    repo: Option<RepoSlug>,
    gh_program: OsString,
    reads: ReadTransport,
    /// Turns for this client's GraphQL reads through gh.
    gh_reads: Arc<tokio::sync::Semaphore>,
    merge_requests: Arc<Mutex<HashSet<u64>>>,
    viewer_login_cache: PickerCache<String>,
    contributors_cache: PickerCache<Vec<Contributor>>,
    /// The role its fetches are logged under, when not this process's.
    role: Option<&'static str>,
}

impl GithubClient {
    pub fn new(processes: ProcessRunner, cwd: PathBuf, options: GithubOptions) -> Self {
        Self {
            processes,
            cwd,
            options,
            repo: None,
            gh_program: "gh".into(),
            reads: ReadTransport::Auto,
            gh_reads: Arc::new(tokio::sync::Semaphore::new(MAX_CHUNK_CONCURRENCY)),
            merge_requests: Arc::new(Mutex::new(HashSet::new())),
            viewer_login_cache: Arc::new(AsyncMutex::new(None)),
            contributors_cache: Arc::new(AsyncMutex::new(None)),
            role: None,
        }
    }

    /// Log this client's fetches under `role` (one of [`ROLES`]) instead
    /// of this process's subcommand: the GitHub events listener reads as
    /// `events` whichever process hosts it, so budget use stays countable.
    pub fn with_role(mut self, role: &'static str) -> Self {
        self.role = Some(role);
        self
    }

    pub fn with_repository(mut self, repo: RepoSlug) -> Self {
        self.repo = Some(repo);
        self
    }

    /// Set an explicit executable, primarily for isolated transport fixtures.
    /// Every request then runs it, reads included, unless
    /// [`with_api_base`](Self::with_api_base) names an API to read from.
    pub fn with_gh_program(mut self, program: impl Into<OsString>) -> Self {
        self.gh_program = program.into();
        if matches!(self.reads, ReadTransport::Auto) {
            self.reads = ReadTransport::Gh;
        }
        self
    }

    /// Read over HTTPS from an API served at `base` instead of the one gh
    /// names for the repository, for isolated transport fixtures. The token
    /// still comes from the gh program. Test-only: it sends gh's token to
    /// whatever `base` names.
    #[cfg(test)]
    pub(crate) fn with_api_base(mut self, base: impl Into<String>) -> Self {
        self.reads = ReadTransport::Api(base.into());
        self
    }

    pub fn cwd(&self) -> &std::path::Path {
        &self.cwd
    }

    /// Forget picker-only identity and contributor data after an explicit
    /// user refresh. Cached GitHub query data is owned by the source layer.
    pub async fn invalidate_picker_cache(&self) {
        *self.viewer_login_cache.lock().await = None;
        *self.contributors_cache.lock().await = None;
    }

    async fn run(
        &self,
        args: impl IntoIterator<Item = impl Into<std::ffi::OsString>>,
        cancellation: &CancellationToken,
    ) -> Result<ProcessOutput, GithubError> {
        let mut spec = CommandSpec::new(self.gh_program.clone())
            .args(args)
            .cwd(self.cwd.clone());
        spec.timeout = GH_TIMEOUT;
        self.processes
            .run(spec, cancellation)
            .await
            .map_err(|e| match e {
                wt_platform::process::ProcessError::Io { source, .. }
                    if source.kind() == std::io::ErrorKind::NotFound =>
                {
                    GithubError::MissingCli
                }
                wt_platform::process::ProcessError::Timeout { .. } => GithubError::Transient {
                    message: e.to_string(),
                },
                wt_platform::process::ProcessError::Cancelled { .. } => GithubError::Transient {
                    message: "GitHub request cancelled".into(),
                },
                _ => GithubError::Command(e.to_string()),
            })
    }

    pub async fn repository(
        &self,
        cancellation: &CancellationToken,
    ) -> Result<RepoSlug, GithubError> {
        if let Some(repo) = &self.repo {
            return Ok(repo.clone());
        }
        Ok(self.resolve_repository(cancellation).await?.0)
    }

    /// The checkout's repository and the host gh reaches it at, from one
    /// `gh repo view` per [`REPOSITORY_CACHE_TTL`].
    async fn resolve_repository(
        &self,
        cancellation: &CancellationToken,
    ) -> Result<(RepoSlug, Option<String>), GithubError> {
        let key = (self.gh_program.clone(), self.cwd.clone());
        if let Ok(cache) = repository_cache().lock()
            && let Some((repo, host, at)) = cache.get(&key)
            && at.elapsed() < REPOSITORY_CACHE_TTL
        {
            return Ok((repo.clone(), host.clone()));
        }
        let out = self
            .run(
                ["repo", "view", "--json", "nameWithOwner,url"],
                cancellation,
            )
            .await?;
        if !out.status.success() {
            // A rate limit or outage is not a repository problem; keep its
            // class so callers back off instead of reporting a bad remote.
            return Err(match classify_output(&out) {
                GithubError::Command(message) => GithubError::Repository(message),
                other => other,
            });
        }
        let data: Value = serde_json::from_slice(&out.stdout).map_err(|e| {
            GithubError::Protocol(format!("unparseable gh repo view response: {e}"))
        })?;
        let slug = data
            .get("nameWithOwner")
            .and_then(Value::as_str)
            .ok_or_else(|| GithubError::Protocol("gh repo view omitted nameWithOwner".into()))?;
        let repo = RepoSlug::parse(slug)
            .ok_or_else(|| GithubError::Protocol(format!("invalid repository name {slug:?}")))?;
        let host = data
            .get("url")
            .and_then(Value::as_str)
            .and_then(transport::url_host);
        if let Ok(mut cache) = repository_cache().lock() {
            cache.insert(key, (repo.clone(), host.clone(), Instant::now()));
        }
        Ok((repo, host))
    }

    /// The API this client reads from over HTTPS and the token to send,
    /// when it has both. Without either, reads run gh.
    async fn http(&self, cancellation: &CancellationToken) -> Option<(Endpoint, String)> {
        let endpoint = match &self.reads {
            ReadTransport::Gh => return None,
            #[cfg(test)]
            ReadTransport::Api(base) => Endpoint::at(base)?,
            // The host of the repository gh resolved for this checkout, so
            // GH_HOST and enterprise remotes are read as gh reads them.
            ReadTransport::Auto => {
                Endpoint::for_host(&self.resolve_repository(cancellation).await.ok()?.1?)?
            }
        };
        if !transport::usable(&endpoint.host) {
            return None;
        }
        let token = transport::token(&self.token_key(&endpoint), None, cancellation, || {
            self.read_token(&endpoint.host, cancellation)
        })
        .await?;
        Some((endpoint, token))
    }

    fn token_key(&self, endpoint: &Endpoint) -> TokenKey {
        (self.gh_program.clone(), endpoint.host.clone())
    }

    /// Ask gh for its token for `host`: the one its own requests would send,
    /// from the environment, the keyring or its configuration.
    async fn read_token(&self, host: &str, cancellation: &CancellationToken) -> TokenRead {
        match self
            .run(["auth", "token", "--hostname", host], cancellation)
            .await
        {
            Ok(out) if out.status.success() => transport::plausible_token(&out.stdout_text())
                .map_or(TokenRead::Absent, TokenRead::Found),
            Ok(_) | Err(GithubError::MissingCli) => TokenRead::Absent,
            Err(_) => TokenRead::Unknown,
        }
    }

    /// `call` over HTTPS. `None` when this client has no API host or token
    /// to use, or the host has never answered and cannot be connected to:
    /// the caller runs gh instead.
    async fn over_http(
        &self,
        call: &Call<'_>,
        cancellation: &CancellationToken,
    ) -> Option<Result<ApiReply, GithubError>> {
        let (endpoint, mut token) = self.http(cancellation).await?;
        let mut asked_again = false;
        loop {
            let reply = match transport::send(&endpoint, &token, call, cancellation).await {
                Ok(reply) => reply,
                Err(HttpFailure::Cancelled) => {
                    return Some(Err(GithubError::Transient {
                        message: "GitHub request cancelled".into(),
                    }));
                }
                Err(HttpFailure::Unreachable(message)) => {
                    tracing::info!(
                        host = %endpoint.host,
                        error = %message,
                        "GitHub API unreachable over HTTPS; reading through gh"
                    );
                    return None;
                }
                Err(HttpFailure::Failed(message)) => {
                    return Some(Err(GithubError::Transient { message }));
                }
            };
            // The remembered token may have been refreshed or replaced
            // since gh gave it: ask gh once, and resend only a different one.
            if reply.status == 401 && !asked_again {
                asked_again = true;
                let fresh = transport::token(
                    &self.token_key(&endpoint),
                    Some(&token),
                    cancellation,
                    || self.read_token(&endpoint.host, cancellation),
                )
                .await;
                if let Some(fresh) = fresh.filter(|fresh| *fresh != token) {
                    token = fresh;
                    continue;
                }
            }
            let reset = header_reset_ms(&reply.headers, epoch_ms());
            return Some(Ok(
                reply.into_reply(matches!(call, Call::Graphql { .. }), reset)
            ));
        }
    }

    /// One GraphQL request, over HTTPS when this client can and through gh
    /// otherwise. Variables are strings or lists of strings. `include` asks
    /// gh for the response headers too: a rate-limited reply names its reset
    /// only there.
    async fn graphql(
        &self,
        query: &str,
        variables: &[(String, Value)],
        include: bool,
        cancellation: &CancellationToken,
    ) -> Result<ApiReply, GithubError> {
        if let Some(reply) = self
            .over_http(&Call::Graphql { query, variables }, cancellation)
            .await
        {
            return reply;
        }
        // A read sized for HTTPS that lands here (the API became unreachable
        // under it) still runs only so many subprocesses at once.
        let _turn = tokio::select! {
            biased;
            _ = cancellation.cancelled() => {
                return Err(GithubError::Transient {
                    message: "GitHub request cancelled".into(),
                });
            }
            turn = self.gh_reads.acquire() => turn,
        };
        let mut args = vec!["api".to_owned(), "graphql".to_owned()];
        if include {
            args.push("--include".to_owned());
        }
        args.extend(["-f".to_owned(), format!("query={query}")]);
        let text = |value: &Value| match value {
            Value::String(text) => text.clone(),
            other => other.to_string(),
        };
        for (key, value) in variables {
            // All variables in these queries are GraphQL strings. `-F`
            // asks gh to coerce values such as `false` and `2026` to
            // JSON booleans/numbers, which GraphQL then rejects.
            match value {
                Value::Array(items) => {
                    for item in items {
                        args.extend(["-f".to_owned(), format!("{key}[]={}", text(item))]);
                    }
                }
                single => args.extend(["-f".to_owned(), format!("{key}={}", text(single))]),
            }
        }
        Ok(gh_reply(self.run(args, cancellation).await?))
    }

    /// One REST read of `path`, relative to the API root.
    async fn rest_get(
        &self,
        path: &str,
        cancellation: &CancellationToken,
    ) -> Result<ApiReply, GithubError> {
        if let Some(reply) = self.over_http(&Call::Get(path), cancellation).await {
            return reply;
        }
        Ok(gh_reply(self.run(["api", path], cancellation).await?))
    }

    /// The authenticated user, with the bare login as the reply's body.
    async fn login_reply(&self, cancellation: &CancellationToken) -> Result<ApiReply, GithubError> {
        if let Some(reply) = self.over_http(&Call::Get("user"), cancellation).await {
            let mut reply = reply?;
            if reply.ok {
                reply.body = serde_json::from_slice::<Value>(&reply.body)
                    .ok()
                    .and_then(|user| Some(user.get("login")?.as_str()?.to_owned()))
                    .unwrap_or_default()
                    .into_bytes();
            }
            return Ok(reply);
        }
        Ok(gh_reply(
            self.run(["api", "user", "--jq", ".login"], cancellation)
                .await?,
        ))
    }

    pub async fn authenticated_login(
        &self,
        cancellation: &CancellationToken,
    ) -> Result<Option<String>, GithubError> {
        let out = self.login_reply(cancellation).await?;
        if !out.ok {
            return Ok(None);
        }
        let login = String::from_utf8_lossy(&out.body).trim().to_owned();
        Ok((!login.is_empty()).then_some(login))
    }

    /// The GraphQL budget windows GitHub counts this token against right
    /// now, soonest reset first, from `probes` queries for `rateLimit`
    /// alone, which cost no points. GitHub answers each from one window, so
    /// a few probes may still miss one. For diagnostics: reads report their
    /// own budget.
    pub async fn budget_windows(
        &self,
        probes: usize,
        cancellation: &CancellationToken,
    ) -> Result<Vec<RateLimit>, GithubError> {
        Self::budget_windows_of(self.budget_replies(probes, cancellation).await)
    }

    /// Each window the probes' replies name once, at its lowest figure. A
    /// lost probe is skipped while another answered.
    fn budget_windows_of(
        replies: Vec<Result<Option<RateLimit>, GithubError>>,
    ) -> Result<Vec<RateLimit>, GithubError> {
        let mut windows = std::collections::BTreeMap::new();
        let mut failure = None;
        for reply in replies {
            match reply {
                Ok(Some(rate)) => {
                    let seen = windows.entry(rate.reset_at_ms).or_insert(rate);
                    seen.remaining = seen.remaining.min(rate.remaining);
                }
                Ok(None) => {}
                Err(error) => failure = Some(error),
            }
        }
        match failure {
            Some(error) if windows.is_empty() => Err(error),
            _ => Ok(windows
                .into_values()
                .map(|rate| RateLimit { cost: 0, ..rate })
                .collect()),
        }
    }

    /// Each probe's own answer, so a test can tell a lost probe from a
    /// window GitHub did not answer from.
    async fn budget_replies(
        &self,
        probes: usize,
        cancellation: &CancellationToken,
    ) -> Vec<Result<Option<RateLimit>, GithubError>> {
        let query = format!("{{ {RATE_LIMIT_FIELD} }}");
        stream::iter((0..probes).map(|_| async {
            let out = self.graphql(&query, &[], false, cancellation).await?;
            if !out.ok {
                return Err(out.failure());
            }
            let reply: Value = serde_json::from_slice(&out.body)
                .map_err(|e| GithubError::Protocol(format!("invalid rateLimit JSON: {e}")))?;
            Ok(parse_rate_limit(&reply))
        }))
        .buffer_unordered(MAX_CHUNK_CONCURRENCY)
        .collect()
        .await
    }

    pub async fn fetch_worktrees(
        &self,
        branches: &[String],
        cancellation: &CancellationToken,
    ) -> Result<GithubData, GithubError> {
        if branches.is_empty() {
            return Ok(GithubData::default());
        }
        let observed_at_ms = epoch_ms();
        let repo = self.repository(cancellation).await?;
        let groups = chunk_branches(branches, CHUNK_SIZE);
        let requests = groups.len();
        let started = Instant::now();
        let over_http = self.http(cancellation).await.is_some();
        let width = if over_http {
            HTTP_CONCURRENCY
        } else {
            MAX_CHUNK_CONCURRENCY
        };
        let client = self.clone();
        let cancel = cancellation.clone();
        let fetch = async {
            let mut chunks = stream::iter(groups.into_iter().enumerate().map(|(i, group)| {
                let client = client.clone();
                let cancel = cancel.clone();
                let repo = repo.clone();
                async move { client.fetch_chunk(&repo, &group, i == 0, &cancel).await }
            }))
            .buffer_unordered(width)
            .try_collect::<Vec<_>>()
            .await?;
            let mut data = GithubData::default();
            let mut unread = Vec::new();
            for mut chunk in chunks.drain(..) {
                data.prs.append(&mut chunk.data.prs);
                data.merge_queue.append(&mut chunk.data.merge_queue);
                data.merge_queue_complete |= chunk.data.merge_queue_complete;
                spend(&mut data.rate_limit, chunk.data.rate_limit);
                unread.append(&mut chunk.unread);
            }
            // The batched query reads one page of threads and leaves their
            // authors out (they were most of its cost). A failed author
            // read fails the whole read like a chunk's.
            if !unread.is_empty() {
                let spent = self
                    .read_thread_details(&mut unread, width, &cancel)
                    .await?;
                spend(&mut data.rate_limit, spent);
                for node in &unread {
                    let pr = parse_pr(node, &self.options).ok_or_else(|| {
                        GithubError::Protocol("invalid GitHub PR payload after author read".into())
                    })?;
                    data.prs.insert(pr.head_ref_name.clone(), pr);
                }
            }
            data.covered_branches = branches.iter().cloned().collect();
            data.observed_at_ms = Some(observed_at_ms);
            Ok::<GithubData, GithubError>(data)
        };
        let data = timeout(Duration::from_secs(100), fetch)
            .await
            .map_err(|_| GithubError::Transient {
                message: "github fetch retry budget exhausted".into(),
            })??;
        // One line per fetch, so GitHub budget use can be counted from the log.
        tracing::info!(
            branches = branches.len(),
            requests,
            cost = data.rate_limit.map(|rate| rate.cost),
            remaining = data.rate_limit.map(|rate| rate.remaining),
            limit = data.rate_limit.map(|rate| rate.limit),
            elapsed_ms = started.elapsed().as_millis() as u64,
            role = self.role.unwrap_or_else(process_role),
            pid = std::process::id(),
            transport = if over_http { "https" } else { "gh" },
            "GitHub fetch"
        );
        Ok(data)
    }

    /// The follow-up reads of the pull requests in `nodes`: the authors of
    /// the unresolved threads the batched query listed and the thread pages
    /// past the first, at once, and then the authors of whatever unresolved
    /// threads those pages brought.
    async fn read_thread_details(
        &self,
        nodes: &mut [Value],
        width: usize,
        cancellation: &CancellationToken,
    ) -> Result<Option<RateLimit>, GithubError> {
        let listed: Vec<String> = nodes.iter().flat_map(unread_thread_ids).collect();
        let ((authors, mut spent), paged) = futures_util::future::try_join(
            self.read_thread_authors(&listed, width, cancellation),
            self.read_more_threads(nodes, width, cancellation),
        )
        .await?;
        spend(&mut spent, paged);
        for node in nodes.iter_mut() {
            set_thread_authors(node, &authors);
        }
        let paged: Vec<String> = nodes.iter().flat_map(unread_thread_ids).collect();
        if !paged.is_empty() {
            let (authors, rate) = self
                .read_thread_authors(&paged, width, cancellation)
                .await?;
            spend(&mut spent, rate);
            for node in nodes.iter_mut() {
                set_thread_authors(node, &authors);
            }
        }
        Ok(spent)
    }

    /// Read the review threads past the first page of each open pull
    /// request in `nodes` that has more, up to [`THREADS_PER_PR_MAX`]
    /// threads each. Only a rate limit or a cancellation fails the read.
    /// After any other failure a pull request keeps the threads read so far
    /// and still says more follow, so its counts are lower bounds: the page
    /// is a refinement, and the batched answer stands without it.
    async fn read_more_threads(
        &self,
        nodes: &mut [Value],
        width: usize,
        cancellation: &CancellationToken,
    ) -> Result<Option<RateLimit>, GithubError> {
        let mut spent = None;
        // Each round reads one page per pull request; the cap bounds them.
        for _ in 0..=THREADS_PER_PR_MAX / THREAD_PAGE {
            let pending: Vec<(usize, (String, String, usize))> = nodes
                .iter()
                .enumerate()
                .filter(|(_, node)| str_at(node, "/state") == Some("OPEN"))
                .filter_map(|(index, node)| {
                    let (id, cursor, first) = next_thread_page(node)?;
                    Some((index, (id.to_owned(), cursor.to_owned(), first)))
                })
                .collect();
            if pending.is_empty() {
                break;
            }
            // Owned groups: futures over borrowed chunks cannot be boxed as
            // `Send` by the callers that hold this read in a trait object.
            let groups: Vec<Vec<_>> = pending.chunks(THREAD_PAGE_PRS).map(<[_]>::to_vec).collect();
            let reads: Vec<_> = stream::iter(groups.into_iter().map(|group| async move {
                let asked: Vec<_> = group.iter().map(|(_, page)| page.clone()).collect();
                let query = more_threads_query(&asked);
                let read = self
                    .graphql_read(&query, &[], cancellation, Reply::Clean, |bytes, _| {
                        parse_more_threads(bytes, asked.len())
                    })
                    .await;
                (group, read)
            }))
            .buffer_unordered(width)
            .collect()
            .await;
            let mut stopped = false;
            for (group, read) in reads {
                match read {
                    Ok((pages, rate)) => {
                        spend(&mut spent, rate);
                        for ((index, _), page) in group.iter().zip(pages) {
                            append_threads(&mut nodes[*index], page);
                        }
                    }
                    Err(error)
                        if matches!(error, GithubError::RateLimit { .. })
                            || cancellation.is_cancelled() =>
                    {
                        return Err(error);
                    }
                    Err(error) => {
                        tracing::warn!(
                            %error,
                            pull_requests = group.len(),
                            "cannot read more review threads; thread counts are lower bounds"
                        );
                        stopped = true;
                    }
                }
            }
            if stopped {
                break;
            }
        }
        Ok(spent)
    }

    /// The first comment's author of each thread in `ids`, by thread ID, in
    /// one request per [`THREAD_AUTHOR_PAGE`] threads.
    async fn read_thread_authors(
        &self,
        ids: &[String],
        width: usize,
        cancellation: &CancellationToken,
    ) -> Result<(HashMap<String, Value>, Option<RateLimit>), GithubError> {
        // Owned pages, for the reason `read_more_threads` owns its groups.
        let pages: Vec<Vec<String>> = ids
            .chunks(THREAD_AUTHOR_PAGE)
            .map(<[String]>::to_vec)
            .collect();
        let pages: Vec<_> = stream::iter(pages.into_iter().map(|page| async move {
            let query = thread_authors_query(&page);
            self.graphql_read(
                &query,
                &[],
                cancellation,
                Reply::WithErrors,
                |bytes, last| parse_thread_authors(bytes, &page, last),
            )
            .await
        }))
        .buffer_unordered(width)
        .try_collect()
        .await?;
        let mut authors = HashMap::new();
        let mut spent = None;
        for (found, rate) in pages {
            authors.extend(found);
            spend(&mut spent, rate);
        }
        Ok((authors, spent))
    }

    async fn fetch_chunk(
        &self,
        repo: &RepoSlug,
        branches: &[String],
        with_queue: bool,
        cancellation: &CancellationToken,
    ) -> Result<ChunkRead, GithubError> {
        let (query, vars) = build_query(
            branches,
            with_queue,
            &repo.owner,
            &repo.name,
            &self.options.base_branch,
            if self.options.review_bot_mode == ReviewBotMode::Checklist {
                30
            } else {
                10
            },
        );
        let vars: Vec<(String, Value)> = vars
            .into_iter()
            .map(|(key, value)| (key, Value::String(value)))
            .collect();
        self.graphql_read(&query, &vars, cancellation, Reply::Clean, |bytes, _| {
            parse_chunk(bytes, branches, with_queue, &self.options)
        })
        .await
    }

    /// One GraphQL read with string variables, retried at this boundary
    /// while its failure is a transport-level transient. `parse` is told
    /// whether this is the last attempt, so it can settle for what a retry
    /// did not improve.
    async fn graphql_read<T>(
        &self,
        query: &str,
        vars: &[(String, Value)],
        cancellation: &CancellationToken,
        reply: Reply,
        parse: impl Fn(&[u8], bool) -> Result<T, GithubError>,
    ) -> Result<T, GithubError> {
        for attempt in 0..MAX_ATTEMPTS {
            let error = match self.graphql(query, vars, true, cancellation).await {
                Ok(out) => {
                    let last = attempt + 1 >= MAX_ATTEMPTS;
                    let error = if out.ok {
                        match parse(&out.body, last) {
                            Ok(read) => return Ok(read),
                            Err(error) => error,
                        }
                    } else {
                        // A reply that carries errors is not `ok`, and its
                        // body is still the reply.
                        match (reply, out.failure()) {
                            // The failure says nothing more than "the reply
                            // had errors": the parser's reading stands.
                            (Reply::WithErrors, GithubError::Command(message)) => {
                                match parse(&out.body, last) {
                                    Ok(read) => return Ok(read),
                                    Err(error) if error.retryable() => error,
                                    Err(_) => GithubError::Command(message),
                                }
                            }
                            (_, failed) => failed,
                        }
                    };
                    with_reset(error, out.reset_at_ms)
                }
                Err(error) => error,
            };
            // Only transport-level transients retry, and only at this chunk
            // boundary. A cancelled read is reported, never retried.
            if !error.retryable() || attempt + 1 >= MAX_ATTEMPTS || cancellation.is_cancelled() {
                return Err(error);
            }
            tokio::select! {
                _ = cancellation.cancelled() => return Err(error),
                _ = sleep(Duration::from_millis(400 << attempt)) => {}
            }
        }
        Err(GithubError::Transient {
            message: "GitHub fetch retry budget exhausted".into(),
        })
    }

    pub async fn fetch_review_requests(
        &self,
        cancellation: &CancellationToken,
    ) -> Result<Vec<ReviewRequestPr>, GithubError> {
        let query = review_requests_query();
        let out = self.graphql(query, &[], false, cancellation).await?;
        if !out.ok {
            return Err(out.failure());
        }
        let body: Value = serde_json::from_slice(&out.body)
            .map_err(|e| GithubError::Protocol(format!("invalid review-request JSON: {e}")))?;
        if body
            .get("errors")
            .is_some_and(|e| !e.is_null() && e.as_array().is_some_and(|a| !a.is_empty()))
        {
            return Err(GithubError::Protocol(
                "GitHub returned partial review-request GraphQL errors".into(),
            ));
        }
        let nodes = body
            .pointer("/data/search/nodes")
            .and_then(Value::as_array)
            .ok_or_else(|| {
                GithubError::Protocol("GitHub omitted review request search results".into())
            })?;
        Ok(nodes
            .iter()
            .filter_map(|node| parse_review_request(node, &self.options))
            .collect())
    }

    pub async fn view_pr(
        &self,
        branch: &str,
        cancellation: &CancellationToken,
    ) -> Result<Option<LivePrInfo>, GithubError> {
        if branch.is_empty() {
            return Ok(None);
        }
        let out = self
            .run(
                [
                    "pr",
                    "view",
                    branch,
                    "--json",
                    "number,baseRefName,state,isDraft,title,id,headRefOid",
                ],
                cancellation,
            )
            .await?;
        if !out.status.success() {
            // Only gh's explicit answers prove absence. Authentication,
            // network and rate-limit failures are unknown, not "no PR".
            return if proves_no_pull_request(&out) {
                Ok(None)
            } else {
                Err(classify_output(&out))
            };
        }
        parse_live_pr(&out.stdout).map(Some)
    }

    /// Which of the pull requests `ids` (node IDs) sit in the merge queue.
    /// One read for all of them; an answer that leaves any out is an error,
    /// never "not queued".
    pub async fn queued_pull_requests(
        &self,
        ids: &[String],
        cancellation: &CancellationToken,
    ) -> Result<std::collections::BTreeSet<String>, GithubError> {
        if ids.is_empty() {
            return Ok(Default::default());
        }
        let query = "query($ids: [ID!]!) { nodes(ids:$ids) { ... on PullRequest { id mergeQueueEntry { id } } } }";
        let variables = [(
            "ids".to_owned(),
            Value::Array(ids.iter().cloned().map(Value::String).collect()),
        )];
        let out = self.graphql(query, &variables, false, cancellation).await?;
        if !out.ok {
            return Err(out.failure());
        }
        parse_queued_pull_requests(&out.body, ids)
    }

    /// How each named pull request ended, in one request. A number the
    /// repository does not have is left out; any other failure fails the
    /// whole read, so a missing entry never stands for "not merged".
    pub async fn fetch_pull_request_outcomes(
        &self,
        numbers: &[u64],
        cancellation: &CancellationToken,
    ) -> Result<std::collections::BTreeMap<u64, PrOutcome>, GithubError> {
        if numbers.is_empty() {
            return Ok(Default::default());
        }
        let repo = self.repository(cancellation).await?;
        let variables = [
            ("owner".to_owned(), Value::String(repo.owner)),
            ("name".to_owned(), Value::String(repo.name)),
        ];
        let out = self
            .graphql(&pr_outcomes_query(numbers), &variables, true, cancellation)
            .await?;
        // A reply that carries errors is not `ok` and is still the reply:
        // an unknown number must not fail the other PRs.
        match parse_pr_outcomes(&out.body, numbers) {
            Ok(outcomes) => Ok(outcomes),
            Err(_) if !out.ok => Err(with_reset(out.failure(), out.reset_at_ms)),
            Err(error) => Err(with_reset(error, out.reset_at_ms)),
        }
    }

    /// Numbers of the open PRs whose BASE is `branch`. Deleting a branch by
    /// push or API makes GitHub close these (`base_ref_deleted`) rather than
    /// retarget them, and such a PR cannot be reopened. A failed request is
    /// an error, never an empty list.
    pub async fn open_pull_requests_based_on(
        &self,
        branch: &str,
        cancellation: &CancellationToken,
    ) -> Result<Vec<BasedPullRequest>, GithubError> {
        let out = self
            .run(
                [
                    "pr",
                    "list",
                    "--state",
                    "open",
                    "--base",
                    branch,
                    "--limit",
                    "100",
                    "--json",
                    "number,headRefName,mergeable",
                ],
                cancellation,
            )
            .await?;
        if !out.status.success() {
            return Err(classify_output(&out));
        }
        serde_json::from_slice(&out.stdout)
            .map_err(|e| GithubError::Protocol(format!("unparseable gh pr list response: {e}")))
    }

    pub async fn edit_reviewers(
        &self,
        number: u64,
        add: &[String],
        remove: &[String],
        cancellation: &CancellationToken,
    ) -> GhActionResult {
        if add.is_empty() && remove.is_empty() {
            return GhActionResult::success();
        }
        let mut args = vec!["pr".into(), "edit".into(), number.to_string()];
        for login in add {
            args.extend(["--add-reviewer".into(), login.clone()]);
        }
        for login in remove {
            args.extend(["--remove-reviewer".into(), login.clone()]);
        }
        self.write(args, cancellation).await
    }

    pub async fn retarget_pr_base(
        &self,
        number: u64,
        base: &str,
        cancellation: &CancellationToken,
    ) -> GhActionResult {
        self.write(
            [
                "pr".into(),
                "edit".into(),
                number.to_string(),
                "--base".into(),
                base.into(),
            ],
            cancellation,
        )
        .await
    }
    pub async fn mark_pull_request_ready(
        &self,
        number: u64,
        cancellation: &CancellationToken,
    ) -> GhActionResult {
        self.write(
            ["pr".into(), "ready".into(), number.to_string()],
            cancellation,
        )
        .await
    }
    pub async fn close_issue(
        &self,
        number: u64,
        cancellation: &CancellationToken,
    ) -> GhActionResult {
        self.write(
            [
                "issue".into(),
                "close".into(),
                number.to_string(),
                "--reason".into(),
                "completed".into(),
            ],
            cancellation,
        )
        .await
    }
    pub async fn delete_remote_branch(
        &self,
        branch: &str,
        cancellation: &CancellationToken,
    ) -> GhActionResult {
        if branch.is_empty() {
            return GhActionResult::error("missing branch");
        }
        if branch == self.options.base_branch {
            return GhActionResult::error(format!("refusing to delete the trunk branch {branch}"));
        }
        let repo = match self.repository(cancellation).await {
            Ok(repo) => repo,
            Err(e) => return GhActionResult::error(e.to_string()),
        };
        self.write(
            [
                "api".into(),
                "--method".into(),
                "DELETE".into(),
                format!(
                    "repos/{}/git/refs/heads/{}",
                    repo.as_str(),
                    encode_ref_path(branch)
                ),
            ],
            cancellation,
        )
        .await
    }

    /// Delete `branch` on GitHub only while its tip is `expected`. The REST
    /// API has no conditional ref delete, so this reads the ref first; the
    /// remaining window is the gap between two API calls. Prefer a leased
    /// `git push` and use this when git cannot reach the remote itself.
    pub async fn delete_remote_branch_at(
        &self,
        branch: &str,
        expected: &str,
        cancellation: &CancellationToken,
    ) -> GhActionResult {
        if branch.is_empty() || expected.is_empty() {
            return GhActionResult::error("missing branch or expected head");
        }
        let repo = match self.repository(cancellation).await {
            Ok(repo) => repo,
            Err(e) => return GhActionResult::error(e.to_string()),
        };
        let read = self
            .run(
                [
                    "api".to_owned(),
                    format!(
                        "repos/{}/git/ref/heads/{}",
                        repo.as_str(),
                        encode_ref_path(branch)
                    ),
                    "--jq".to_owned(),
                    ".object.sha".to_owned(),
                ],
                cancellation,
            )
            .await;
        let tip = match read {
            Ok(out) if out.status.success() => out.stdout_text().trim().to_owned(),
            Ok(out) => return GhActionResult::error(output_failure(&out).0),
            Err(e) => return GhActionResult::error(e.to_string()),
        };
        if tip != expected {
            return GhActionResult::error(format!(
                "remote tip is {} but the merged head is {expected}",
                if tip.is_empty() { "unknown" } else { &tip }
            ));
        }
        self.delete_remote_branch(branch, cancellation).await
    }

    async fn write(
        &self,
        args: impl IntoIterator<Item = impl Into<std::ffi::OsString>>,
        cancellation: &CancellationToken,
    ) -> GhActionResult {
        match self.run(args, cancellation).await {
            Ok(out) if out.status.success() => GhActionResult::success(),
            Ok(out) => {
                let (raw, _) = output_failure(&out);
                let error = if missing_workflow_scope(&raw) {
                    format!("{raw} {WORKFLOW_SCOPE_REMEDY}")
                } else {
                    raw
                };
                GhActionResult::error(error)
            }
            // A timeout or interruption after `gh` started may have sent
            // the request; a missing CLI or spawn failure did not.
            Err(error @ GithubError::Transient { .. }) => {
                GhActionResult::unknown(error.to_string())
            }
            Err(error) => GhActionResult::error(error.to_string()),
        }
    }

    pub async fn enable_auto_merge(
        &self,
        target: &PrMergeTarget,
        cancellation: &CancellationToken,
    ) -> GhActionResult {
        let stack = match self.stack_check(target, cancellation).await {
            Ok(stack) => stack,
            Err(refusal) => return refusal,
        };
        let mut result = self.arm_auto_merge(target, cancellation).await;
        if let (Some(stack), Some(error)) = (stack, result.error.as_mut())
            && error.contains("stacked pull request")
        {
            error.push_str(&format!(
                "\n  #{} is in GitHub stack #{} on {}{}. GitHub cannot arm merge-when-ready on a stacked PR, and merging it any other way (the merge API, the PR page) lands it together with every PR below it. Dissolve the stack on GitHub and run wt merge again.",
                target.number,
                stack.number,
                stack.base,
                stack.below_text(),
            ));
        }
        result
    }

    /// Reads the PR's GitHub stack and refuses one that would carry PRs onto
    /// the wrong trunk. Unknown stack state refuses too: a merge onto the
    /// wrong trunk cannot be taken back.
    async fn stack_check(
        &self,
        target: &PrMergeTarget,
        cancellation: &CancellationToken,
    ) -> Result<Option<PrStack>, GhActionResult> {
        let refuse = |(why, retryable): (String, bool)| {
            GhActionResult::failed(
                format!(
                    "cannot tell whether #{} is in a GitHub stack ({why}); refusing to arm merge-when-ready",
                    target.number
                ),
                retryable,
            )
        };
        let repo = self
            .repository(cancellation)
            .await
            .map_err(|error| refuse((error.to_string(), error.retryable())))?;
        let read = |path: String| async move {
            let out = self
                .run(
                    [
                        "api".to_owned(),
                        "-H".to_owned(),
                        "X-GitHub-Api-Version: 2026-03-10".to_owned(),
                        path,
                    ],
                    cancellation,
                )
                .await
                .map_err(|error| (error.to_string(), error.retryable()))?;
            if !out.status.success() {
                return Err(output_failure(&out));
            }
            serde_json::from_slice::<serde_json::Value>(&out.stdout)
                .map_err(|error| (error.to_string(), false))
        };
        let pr = read(format!("repos/{}/pulls/{}", repo.as_str(), target.number))
            .await
            .map_err(refuse)?;
        let Some(stack) = pr.get("stack").filter(|stack| !stack.is_null()) else {
            return Ok(None);
        };
        let (Some(number), Some(base)) = (
            stack["number"].as_u64(),
            stack["base"]["ref"].as_str().map(str::to_owned),
        ) else {
            return Err(refuse(("the stack has no number or base".into(), false)));
        };
        let detail = read(format!("repos/{}/stacks/{number}", repo.as_str()))
            .await
            .map_err(refuse)?;
        let Some(members) = detail["pull_requests"].as_array() else {
            return Err(refuse(("the stack lists no pull requests".into(), false)));
        };
        // Members are listed bottom first; everything below this PR merges
        // with it.
        let below = members
            .iter()
            .map(|member| StackMember {
                number: member["number"].as_u64().unwrap_or_default(),
                head: member["head"]["ref"].as_str().unwrap_or("?").to_owned(),
                base: member["base"]["ref"].as_str().unwrap_or("?").to_owned(),
            })
            .take_while(|member| member.number != target.number)
            .collect::<Vec<_>>();
        let stack = PrStack {
            number,
            base,
            below,
        };
        let landing = &target.landing;
        // A trunk branch as a member's head is a release PR: merging under it
        // moves that whole trunk, whatever the stack's base.
        let release = stack
            .below
            .iter()
            .find(|member| landing.trunks.contains(&member.head));
        if landing.accepts_stack_base(&stack.base) && release.is_none() {
            return Ok(Some(stack));
        }
        let why = match release {
            Some(member) => format!(
                "#{} ({} → {}) is below it in the stack",
                member.number, member.head, member.base
            ),
            None => format!(
                "the stack is based on {}, but this worktree lands on {}",
                stack.base, landing.lands_on
            ),
        };
        Err(GhActionResult::error(format!(
            "refusing to arm #{}: it is in GitHub stack #{} on {}{}, and {why}. Merging any PR in a GitHub stack merges every PR below it onto {} at once.\n  Fix the stack on GitHub first: take out the PRs that must not land with it, or dissolve the stack. Then run wt merge again. Until then, do not merge it through the merge API or the PR page.",
            target.number,
            stack.number,
            stack.base,
            stack.below_text(),
            stack.base,
        )))
    }

    async fn arm_auto_merge(
        &self,
        target: &PrMergeTarget,
        cancellation: &CancellationToken,
    ) -> GhActionResult {
        let _guard = match MergeGuard::acquire(self.merge_requests.clone(), target.number) {
            Ok(g) => g,
            Err(message) => return GhActionResult::error(message),
        };
        if target.id.is_empty() {
            return GhActionResult::error("missing PR node id");
        }
        // Probe the PR's actual base queue and always use explicit queue mode.
        let queue_query = "query($owner: String!, $name: String!, $branch: String!) { repository(owner:$owner,name:$name) { mergeQueue(branch:$branch) { id } } }";
        let repo = match self.repository(cancellation).await {
            Ok(repo) => repo,
            Err(e) => return GhActionResult::error(e.to_string()),
        };
        let probe = self
            .run(
                [
                    "api",
                    "graphql",
                    "-f",
                    &format!("query={queue_query}"),
                    "-f",
                    &format!("owner={}", repo.owner),
                    "-f",
                    &format!("name={}", repo.name),
                    "-f",
                    &format!("branch={}", target.base_ref_name),
                ],
                cancellation,
            )
            .await;
        let probe = match probe {
            Ok(out) if out.status.success() => parse_merge_queue_probe(&out.stdout),
            Ok(out) => Err(output_failure(&out).0),
            Err(error) => Err(error.to_string()),
        };
        let queue_id = match probe {
            Ok(queue_id) => queue_id,
            Err(error) => {
                return GhActionResult::error(format!(
                    "cannot determine whether base branch {:?} has a merge queue: {error}; refusing to arm classic auto-merge",
                    target.base_ref_name
                ));
            }
        };
        if queue_id.is_some() {
            if target.head_ref_oid.is_empty() {
                return GhActionResult::error("missing PR head SHA; refresh GitHub and retry");
            }
            let endpoint = format!(
                "repos/{}/pulls/{}/merge-async",
                repo.as_str(),
                target.number
            );
            let out = self
                .run(
                    [
                        "api".into(),
                        "--include".into(),
                        "--method".into(),
                        "PUT".into(),
                        endpoint.clone(),
                        "-H".into(),
                        "Accept: application/vnd.github+json".into(),
                        "-H".into(),
                        "X-GitHub-Api-Version: 2026-03-10".into(),
                        "-f".into(),
                        format!("sha={}", target.head_ref_oid),
                        "-f".into(),
                        "merge_action=merge_queue".into(),
                        "-F".into(),
                        "bypass_rules=false".into(),
                    ],
                    cancellation,
                )
                .await;
            match out {
                Ok(out) => {
                    let response = out.stdout_text();
                    match crate::mutations::parse_async_merge_response(
                        &response,
                        &target.head_ref_oid,
                        AsyncMergeEndpoint::Submission,
                    ) {
                        Ok(AsyncMergeOutcome::Succeeded) if out.status.success() => {
                            return GhActionResult::queued();
                        }
                        Ok(AsyncMergeOutcome::Succeeded) => {
                            return GhActionResult::unknown(format!(
                                "async merge response for PR #{} was successful but gh exited unsuccessfully; inspect GitHub before retrying",
                                target.number
                            ));
                        }
                        Ok(AsyncMergeOutcome::Pending { uuid }) => {
                            for _ in 0..60 {
                                tokio::select! { _=cancellation.cancelled()=>return GhActionResult::unknown(format!("PR #{} async merge outcome remains unknown; inspect GitHub before retrying",target.number)), _=sleep(Duration::from_secs(1))=>{} }
                                let polled = self
                                    .run(
                                        [
                                            "api".into(),
                                            "--include".into(),
                                            "--method".into(),
                                            "GET".into(),
                                            format!("{endpoint}/{uuid}"),
                                            "-H".into(),
                                            "Accept: application/vnd.github+json".into(),
                                            "-H".into(),
                                            "X-GitHub-Api-Version: 2026-03-10".into(),
                                        ],
                                        cancellation,
                                    )
                                    .await;
                                let Ok(polled) = polled else {
                                    return GhActionResult::unknown(format!(
                                        "Cannot confirm async merge for PR #{}; inspect GitHub before retrying",
                                        target.number
                                    ));
                                };
                                if !polled.status.success() {
                                    return GhActionResult::unknown(format!(
                                        "Cannot confirm async merge for PR #{}: {}; inspect GitHub before retrying",
                                        target.number,
                                        output_failure(&polled).0
                                    ));
                                }
                                match crate::mutations::parse_async_merge_response(
                                    &polled.stdout_text(),
                                    &target.head_ref_oid,
                                    AsyncMergeEndpoint::Poll,
                                ) {
                                    Ok(AsyncMergeOutcome::Succeeded) => {
                                        return GhActionResult::queued();
                                    }
                                    Ok(AsyncMergeOutcome::Pending { uuid: polled_uuid })
                                        if polled_uuid == uuid =>
                                    {
                                        continue;
                                    }
                                    Ok(AsyncMergeOutcome::Pending { .. }) => {
                                        return GhActionResult::unknown(
                                            "GitHub returned a different async merge request UUID; inspect GitHub before retrying",
                                        );
                                    }
                                    Ok(AsyncMergeOutcome::Failed(error)) => {
                                        return self
                                            .queue_rejected(target, error, cancellation)
                                            .await;
                                    }
                                    Err(error) => {
                                        return GhActionResult::unknown(format!(
                                            "Cannot confirm async merge for PR #{}: {error}; inspect GitHub before retrying",
                                            target.number
                                        ));
                                    }
                                }
                            }
                            return GhActionResult::unknown(format!(
                                "Async merge is still pending for PR #{} after 60 seconds; inspect GitHub before retrying",
                                target.number
                            ));
                        }
                        Ok(AsyncMergeOutcome::Failed(error)) => {
                            return self.queue_rejected(target, error, cancellation).await;
                        }
                        Err(error) => {
                            return GhActionResult::unknown(format!(
                                "Cannot confirm async merge for PR #{}: {error}; inspect GitHub before retrying",
                                target.number
                            ));
                        }
                    }
                }
                Err(e) => {
                    return GhActionResult::unknown(format!(
                        "async merge outcome unknown: {e}; inspect PR #{} before retrying",
                        target.number
                    ));
                }
            }
        }
        self.classic_arm(target, cancellation).await
    }

    /// Only a proven terminal rejection permits the alternate arm operation.
    /// Immediate and asynchronously polled failures have identical semantics.
    async fn queue_rejected(
        &self,
        target: &PrMergeTarget,
        error: String,
        cancellation: &CancellationToken,
    ) -> GhActionResult {
        if missing_workflow_scope(&error) {
            return GhActionResult::error(format!("{error} {WORKFLOW_SCOPE_REMEDY}"));
        }
        if !not_yet_enqueueable(&error) && !checks_still_pending(&error) {
            return GhActionResult::error(error);
        }
        let armed = self.classic_arm(target, cancellation).await;
        if armed.is_ok() || armed.ambiguous {
            return armed;
        }
        let pending = checks_still_pending(&error);
        GhActionResult::failed(
            format!(
                "{error} (arming instead also failed: {})",
                result_error(&armed)
            ),
            pending,
        )
    }

    async fn classic_arm(
        &self,
        target: &PrMergeTarget,
        cancellation: &CancellationToken,
    ) -> GhActionResult {
        let mut args: Vec<String> = vec![
            "api".into(),
            "graphql".into(),
            "-f".into(),
            "query=mutation($prId: ID!, $method: PullRequestMergeMethod!, $expectedHeadOid: GitObjectID) { enablePullRequestAutoMerge(input: {pullRequestId:$prId,mergeMethod:$method,expectedHeadOid:$expectedHeadOid}) { pullRequest { number } } }".into(),
            "-f".into(),
            format!("prId={}", target.id),
            "-f".into(),
            "method=REBASE".into(),
        ];
        // Arm only the head the user saw; GitHub rejects the mutation if the
        // PR moved since. An unset variable leaves the head unpinned.
        if !target.head_ref_oid.is_empty() {
            args.extend([
                "-f".into(),
                format!("expectedHeadOid={}", target.head_ref_oid),
            ]);
        }
        self.write(args, cancellation).await
    }

    pub async fn disable_auto_merge(
        &self,
        target: &PrMergeTarget,
        cancellation: &CancellationToken,
    ) -> GhActionResult {
        if self
            .merge_requests
            .lock()
            .map(|s| s.contains(&target.number))
            .unwrap_or(true)
        {
            return GhActionResult::error(format!(
                "merge request for PR #{} is still processing; wait before cancelling",
                target.number
            ));
        }
        if target.id.is_empty() {
            return GhActionResult::error(format!(
                "cannot inspect #{}: missing PR node id",
                target.number
            ));
        }
        let query = "query($prId: ID!) { node(id:$prId) { ... on PullRequest { mergeQueueEntry { id } autoMergeRequest { enabledAt } } } }";
        let out = match self
            .run(
                [
                    "api",
                    "graphql",
                    "-f",
                    &format!("query={query}"),
                    "-f",
                    &format!("prId={}", target.id),
                ],
                cancellation,
            )
            .await
        {
            Ok(out) if out.status.success() => out,
            Ok(out) => {
                return GhActionResult::error(format!(
                    "cannot inspect #{}'s merge state: {}",
                    target.number,
                    output_failure(&out).0
                ));
            }
            Err(e) => {
                return GhActionResult::error(format!(
                    "cannot inspect #{}'s merge state: {e}",
                    target.number
                ));
            }
        };
        let kind = match parse_merge_arm_probe(&out.stdout) {
            Ok(kind) => kind,
            Err(error) => {
                return GhActionResult::error(format!(
                    "cannot inspect #{}'s merge state: {error}",
                    target.number
                ));
            }
        };
        if kind == "none" {
            return GhActionResult::error(format!(
                "#{} has neither a merge-queue entry nor classic auto-merge armed",
                target.number
            ));
        }
        if kind == "queue" || kind == "both" {
            let dequeue = self.write(["api".into(), "graphql".into(), "-f".into(), "query=mutation($prId: ID!) { dequeuePullRequest(input:{id:$prId}) { mergeQueueEntry { position } } }".into(), "-f".into(), format!("prId={}",target.id)], cancellation).await;
            if !dequeue.is_ok() || kind == "queue" {
                return dequeue;
            }
        }
        self.write(
            [
                "pr".into(),
                "merge".into(),
                target.number.to_string(),
                "--disable-auto".into(),
            ],
            cancellation,
        )
        .await
    }

    pub async fn fetch_failed_run_log(
        &self,
        branch: &str,
        cancellation: &CancellationToken,
    ) -> Result<(u64, Vec<String>), GithubError> {
        let id = match self.latest_failed_run(branch, cancellation).await {
            Some(id) => id?,
            None => {
                let out = self
                    .run(
                        [
                            "run",
                            "list",
                            "--branch",
                            branch,
                            "--status",
                            "failure",
                            "--limit",
                            "1",
                            "--json",
                            "databaseId",
                        ],
                        cancellation,
                    )
                    .await?;
                if !out.status.success() {
                    return Err(classify_output(&out));
                }
                let runs: Vec<Value> = serde_json::from_slice(&out.stdout)
                    .map_err(|e| GithubError::Protocol(format!("invalid run list: {e}")))?;
                runs.first()
                    .and_then(|v| v.get("databaseId"))
                    .and_then(Value::as_u64)
                    .ok_or_else(|| GithubError::Protocol("no failed workflow run".into()))?
            }
        };
        // Which steps failed and their lines come from the run's log
        // archive, which gh downloads and reads.
        let out = self
            .run(
                ["run", "view", &id.to_string(), "--log-failed"],
                cancellation,
            )
            .await?;
        if !out.status.success() {
            return Err(classify_output(&out));
        }
        Ok((id, out.stdout_text().lines().map(str::to_owned).collect()))
    }

    /// The branch's latest failed workflow run, as `gh run list` finds it,
    /// read over HTTPS. `None` when this client reads through gh.
    async fn latest_failed_run(
        &self,
        branch: &str,
        cancellation: &CancellationToken,
    ) -> Option<Result<u64, GithubError>> {
        self.http(cancellation).await?;
        let repo = match self.repository(cancellation).await {
            Ok(repo) => repo.as_str(),
            Err(error) => return Some(Err(error)),
        };
        let path = format!(
            "repos/{repo}/actions/runs?branch={}&status=failure&per_page=1",
            encode_ref_path(branch)
        );
        let out = match self.over_http(&Call::Get(&path), cancellation).await? {
            Ok(out) => out,
            Err(error) => return Some(Err(error)),
        };
        if !out.ok {
            return Some(Err(out.failure()));
        }
        Some(
            serde_json::from_slice::<Value>(&out.body)
                .map_err(|e| GithubError::Protocol(format!("invalid run list: {e}")))
                .and_then(|runs| {
                    runs.pointer("/workflow_runs/0/id")
                        .and_then(Value::as_u64)
                        .ok_or_else(|| GithubError::Protocol("no failed workflow run".into()))
                }),
        )
    }

    /// Top contributors intersected with authors active on the default branch
    /// in the previous ~six months. If the recency probe fails, preserve the
    /// contributor list rather than turning an outage into an empty picker.
    pub async fn fetch_repo_contributors(
        &self,
        cancellation: &CancellationToken,
    ) -> Result<Vec<Contributor>, GithubError> {
        let mut cache = self.contributors_cache.lock().await;
        if let Some((updated_at, contributors)) = cache.as_ref()
            && updated_at.elapsed() < PICKER_CACHE_TTL
        {
            return Ok(contributors.clone());
        }
        let contributors = self.fetch_repo_contributors_uncached(cancellation).await?;
        *cache = Some((tokio::time::Instant::now(), contributors.clone()));
        Ok(contributors)
    }

    /// Current authenticated login, cached with the picker contributor data.
    pub async fn viewer_login(
        &self,
        cancellation: &CancellationToken,
    ) -> Result<String, GithubError> {
        let mut cache = self.viewer_login_cache.lock().await;
        if let Some((updated_at, login)) = cache.as_ref()
            && updated_at.elapsed() < PICKER_CACHE_TTL
        {
            return Ok(login.clone());
        }
        let output = self.login_reply(cancellation).await?;
        if !output.ok {
            return Err(output.failure());
        }
        let login = String::from_utf8_lossy(&output.body).trim().to_owned();
        if login.is_empty() {
            return Err(GithubError::Protocol(
                "authenticated GitHub user response omitted login".into(),
            ));
        }
        *cache = Some((tokio::time::Instant::now(), login.clone()));
        Ok(login)
    }

    async fn fetch_repo_contributors_uncached(
        &self,
        cancellation: &CancellationToken,
    ) -> Result<Vec<Contributor>, GithubError> {
        let repo = self.repository(cancellation).await?.as_str();
        let contributors = self
            .rest_get(
                &format!("repos/{repo}/contributors?per_page=100"),
                cancellation,
            )
            .await?;
        if !contributors.ok {
            return Err(contributors.failure());
        }
        let raw: Vec<Value> = serde_json::from_slice(&contributors.body)
            .map_err(|e| GithubError::Protocol(format!("invalid contributor list: {e}")))?;
        let since = (OffsetDateTime::now_utc() - time::Duration::days(183))
            .format(&Rfc3339)
            .unwrap_or_default();
        let mut active = std::collections::HashSet::<String>::new();
        let mut recency_ok = true;
        for page in 1..=5 {
            let commits = self
                .rest_get(
                    &format!("repos/{repo}/commits?since={since}&per_page=100&page={page}"),
                    cancellation,
                )
                .await;
            let Ok(commits) = commits else {
                recency_ok = false;
                break;
            };
            if !commits.ok {
                recency_ok = false;
                break;
            }
            let Ok(entries) = serde_json::from_slice::<Vec<Value>>(&commits.body) else {
                recency_ok = false;
                break;
            };
            let n = entries.len();
            for entry in entries {
                if let Some(login) = str_at(&entry, "/author/login") {
                    active.insert(login.to_owned());
                }
            }
            if n < 100 {
                break;
            }
        }
        Ok(raw
            .into_iter()
            .filter_map(|c| {
                let login = str_at(&c, "/login")?;
                if str_at(&c, "/type") == Some("Bot") || login.ends_with("[bot]") {
                    return None;
                }
                if recency_ok && !active.is_empty() && !active.contains(login) {
                    return None;
                }
                Some(Contributor {
                    login: login.into(),
                    contributions: c.get("contributions").and_then(Value::as_u64).unwrap_or(0),
                })
            })
            .collect())
    }
}

/// A PR's GitHub stack, with the members that merge along with it.
struct PrStack {
    number: u64,
    base: String,
    below: Vec<StackMember>,
}

struct StackMember {
    number: u64,
    head: String,
    base: String,
}

impl PrStack {
    fn below_text(&self) -> String {
        if self.below.is_empty() {
            return String::new();
        }
        let list = self
            .below
            .iter()
            .map(|member| format!("#{} ({} → {})", member.number, member.head, member.base))
            .collect::<Vec<_>>()
            .join(", ");
        format!(" (below it: {list})")
    }
}

struct MergeGuard {
    requests: Arc<Mutex<HashSet<u64>>>,
    number: u64,
}
impl MergeGuard {
    fn acquire(requests: Arc<Mutex<HashSet<u64>>>, number: u64) -> Result<Self, String> {
        let mut set = requests
            .lock()
            .map_err(|_| "merge request state is unavailable".to_owned())?;
        if !set.insert(number) {
            return Err(format!(
                "#{}: merge request still processing; wait for its result",
                number
            ));
        }
        drop(set);
        Ok(Self { requests, number })
    }
}
impl Drop for MergeGuard {
    fn drop(&mut self) {
        if let Ok(mut set) = self.requests.lock() {
            set.remove(&self.number);
        }
    }
}

/// A finished gh request as the read paths judge it.
fn gh_reply(mut out: ProcessOutput) -> ApiReply {
    let reset_at_ms = take_response_headers(&mut out.stdout)
        .and_then(|headers| header_reset_ms(&headers, epoch_ms()));
    ApiReply {
        ok: out.status.success(),
        diagnostics: out.stderr_text(),
        body: out.stdout,
        reset_at_ms,
    }
}

/// Split the status line and headers `gh api --include` prints off the
/// front of `stdout`, leaving the body. `None` when there are none.
fn take_response_headers(stdout: &mut Vec<u8>) -> Option<String> {
    if !stdout.starts_with(b"HTTP/") {
        return None;
    }
    let find = |gap: &[u8]| stdout.windows(gap.len()).position(|window| window == gap);
    let (end, gap) = match (find(b"\r\n\r\n"), find(b"\n\n")) {
        (Some(crlf), Some(lf)) if lf < crlf => (lf, 2),
        (Some(crlf), _) => (crlf, 4),
        (None, Some(lf)) => (lf, 2),
        (None, None) => return None,
    };
    let headers = String::from_utf8_lossy(&stdout[..end]).into_owned();
    stdout.drain(..end + gap);
    Some(headers)
}

/// When the limit these response headers report exhausted lifts, in epoch
/// milliseconds: `retry-after` for a secondary limit, else the reset of a
/// primary limit with nothing remaining. `None` while budget remains.
fn header_reset_ms(headers: &str, now_ms: u64) -> Option<u64> {
    let number = |name: &str| {
        headers
            .lines()
            .filter_map(|line| line.split_once(':'))
            .find(|(key, _)| key.trim().eq_ignore_ascii_case(name))
            .and_then(|(_, value)| value.trim().parse::<u64>().ok())
    };
    if let Some(seconds) = number("retry-after") {
        return Some(now_ms.saturating_add(seconds.saturating_mul(1000)));
    }
    (number("x-ratelimit-remaining") == Some(0))
        .then(|| number("x-ratelimit-reset"))
        .flatten()
        .map(|seconds| seconds.saturating_mul(1000))
}

fn with_reset(error: GithubError, reset: Option<u64>) -> GithubError {
    match error {
        GithubError::RateLimit {
            message,
            reset_at_ms: None,
        } => GithubError::RateLimit {
            message,
            reset_at_ms: reset,
        },
        other => other,
    }
}

fn epoch_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| {
            elapsed.as_millis().min(u128::from(u64::MAX)) as u64
        })
}

fn classify_output(output: &ProcessOutput) -> GithubError {
    let (message, transient) = output_failure(output);
    if is_rate_limit(&message) {
        GithubError::RateLimit {
            message,
            reset_at_ms: None,
        }
    } else if transient {
        GithubError::Transient { message }
    } else {
        GithubError::Command(message)
    }
}

fn result_error(value: &GhActionResult) -> &str {
    value.error.as_deref().unwrap_or("success")
}

/// Percent-encode a ref name for a REST path. Git allows `#`, `?` and `%` in
/// branch names; unencoded, `feature?x` would address (and delete) `feature`.
fn encode_ref_path(name: &str) -> String {
    let mut encoded = String::with_capacity(name.len());
    for byte in name.bytes() {
        if byte.is_ascii_alphanumeric() || b"-._~/".contains(&byte) {
            encoded.push(byte as char);
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    encoded
}

/// `gh pr view <branch>` exits nonzero both when the branch has no PR and on
/// any failure. Only the former (or a repository without a GitHub remote,
/// which cannot have PRs) is evidence of absence.
fn proves_no_pull_request(output: &ProcessOutput) -> bool {
    let text = format!("{}\n{}", output.stderr_text(), output.stdout_text()).to_lowercase();
    // gh has worded this "no pull requests found for branch" and "no open
    // pull requests found for branch" across versions.
    text.contains("pull requests found for branch")
        || text.contains("no pull requests found")
        || text.contains("no git remotes found")
        || text.contains(
            "none of the git remotes configured for this repository point to a known github host",
        )
}

fn pr_outcomes_query(numbers: &[u64]) -> String {
    let fields = numbers
        .iter()
        .map(|number| {
            format!("p{number}: pullRequest(number: {number}) {{ state mergeCommit {{ oid }} }}")
        })
        .collect::<Vec<_>>()
        .join(" ");
    format!(
        "query($owner: String!, $name: String!) {{ repository(owner: $owner, name: $name) {{ {fields} }} }}"
    )
}

fn parse_pr_outcomes(
    bytes: &[u8],
    numbers: &[u64],
) -> Result<std::collections::BTreeMap<u64, PrOutcome>, GithubError> {
    let body: Value = serde_json::from_slice(bytes)
        .map_err(|e| GithubError::Protocol(format!("invalid pull request JSON: {e}")))?;
    for error in body
        .get("errors")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let missing = error.get("type").and_then(Value::as_str) == Some("NOT_FOUND")
            && error
                .pointer("/path/1")
                .and_then(Value::as_str)
                .is_some_and(|alias| alias.starts_with('p'));
        if !missing {
            return Err(GithubError::Protocol(format!(
                "GitHub returned errors for the pull request read: {}",
                error
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown error")
            )));
        }
    }
    let repository = body
        .pointer("/data/repository")
        .and_then(Value::as_object)
        .ok_or_else(|| GithubError::Protocol("GitHub omitted the repository".into()))?;
    let mut outcomes = std::collections::BTreeMap::new();
    for number in numbers {
        let Some(node) = repository
            .get(&format!("p{number}"))
            .filter(|node| !node.is_null())
        else {
            continue;
        };
        let state = node.get("state").and_then(Value::as_str).ok_or_else(|| {
            GithubError::Protocol(format!("GitHub omitted the state of #{number}"))
        })?;
        outcomes.insert(
            *number,
            PrOutcome {
                state: state.to_owned(),
                merge_commit_oid: node
                    .pointer("/mergeCommit/oid")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
            },
        );
    }
    Ok(outcomes)
}

fn parse_live_pr(bytes: &[u8]) -> Result<LivePrInfo, GithubError> {
    let v: Value = serde_json::from_slice(bytes)
        .map_err(|e| GithubError::Protocol(format!("invalid PR info: {e}")))?;
    let number = v
        .get("number")
        .and_then(Value::as_u64)
        .filter(|number| *number > 0)
        .ok_or_else(|| GithubError::Protocol("PR info omitted its number".into()))?;
    // An unrecognized state must not read as OPEN: callers retarget open PRs
    // and treat MERGED as landing evidence.
    let state = str_at(&v, "/state")
        .filter(|s| ["OPEN", "CLOSED", "MERGED"].contains(s))
        .ok_or_else(|| GithubError::Protocol(format!("PR #{number} has no recognized state")))?;
    Ok(LivePrInfo {
        number,
        base_ref_name: str_at(&v, "/baseRefName").unwrap_or_default().into(),
        state: state.into(),
        is_draft: v.get("isDraft").and_then(Value::as_bool).unwrap_or(false),
        title: str_at(&v, "/title").unwrap_or_default().into(),
        id: str_at(&v, "/id").unwrap_or_default().into(),
        head_ref_oid: str_at(&v, "/headRefOid").unwrap_or_default().into(),
    })
}

fn parse_queued_pull_requests(
    bytes: &[u8],
    ids: &[String],
) -> Result<std::collections::BTreeSet<String>, GithubError> {
    let value: Value = serde_json::from_slice(bytes)
        .map_err(|e| GithubError::Protocol(format!("invalid merge queue reply: {e}")))?;
    if value
        .get("errors")
        .and_then(Value::as_array)
        .is_some_and(|errors| !errors.is_empty())
    {
        return Err(GithubError::Protocol(
            "merge queue reply carried errors".into(),
        ));
    }
    let nodes = value
        .pointer("/data/nodes")
        .and_then(Value::as_array)
        .ok_or_else(|| GithubError::Protocol("merge queue reply has no nodes".into()))?;
    let mut queued = std::collections::BTreeSet::new();
    for id in ids {
        let node = nodes
            .iter()
            .find(|node| str_at(node, "/id") == Some(id))
            .filter(|node| node.get("mergeQueueEntry").is_some())
            .ok_or_else(|| {
                GithubError::Protocol(format!("merge queue reply omitted pull request {id}"))
            })?;
        if str_at(node, "/mergeQueueEntry/id").is_some_and(|entry| !entry.is_empty()) {
            queued.insert(id.clone());
        }
    }
    Ok(queued)
}

fn str_at<'a>(value: &'a Value, ptr: &str) -> Option<&'a str> {
    value.pointer(ptr).and_then(Value::as_str)
}

fn build_query(
    branches: &[String],
    with_queue: bool,
    owner: &str,
    repo: &str,
    base: &str,
    comment_limit: usize,
) -> (String, Vec<(String, String)>) {
    let var_decls = (0..branches.len())
        .map(|i| format!("$b{i}: String!"))
        .collect::<Vec<_>>()
        .join(", ");
    // Newest-created first: a branch reused after a merge has its current PR
    // (open, or the latest merged) first however recently older ones changed.
    let aliases = (0..branches.len()).map(|i| format!("wt_{i}: pullRequests(first:2,headRefName:$b{i},orderBy:{{field:CREATED_AT,direction:DESC}}) {{ nodes {{ ...PrFields }} }}")).collect::<Vec<_>>().join("\n");
    let merge_queue = if with_queue {
        "mergeQueue(branch:$mergeQueueBranch) { entries(first:MERGE_QUEUE_PAGE) { nodes { enqueuedAt estimatedTimeToMerge position state pullRequest { headRefName } } } }"
            .replace("MERGE_QUEUE_PAGE", &MERGE_QUEUE_PAGE.to_string())
    } else {
        String::new()
    };
    let merge_var = if with_queue {
        ", $mergeQueueBranch: String!"
    } else {
        ""
    };
    let fragment = PR_FRAGMENT.replace("COMMENT_FETCH_LIMIT", &comment_limit.to_string());
    let query = format!(
        "query($owner:String!,$name:String!{merge_var},{var_decls}) {{ repository(owner:$owner,name:$name) {{ {aliases} {merge_queue} }} {RATE_LIMIT_FIELD} }} {fragment}"
    );
    let mut vars = vec![("owner".into(), owner.into()), ("name".into(), repo.into())];
    if with_queue {
        vars.push(("mergeQueueBranch".into(), base.into()));
    }
    vars.extend(
        branches
            .iter()
            .enumerate()
            .map(|(i, b)| (format!("b{i}"), b.clone())),
    );
    (query, vars)
}

fn parse_merge_queue_probe(bytes: &[u8]) -> Result<Option<String>, String> {
    let value: Value =
        serde_json::from_slice(bytes).map_err(|e| format!("invalid merge queue response: {e}"))?;
    if let Some(errors) = value
        .get("errors")
        .and_then(Value::as_array)
        .filter(|errors| !errors.is_empty())
    {
        let message = errors
            .iter()
            .map(|error| {
                error
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("GraphQL error")
            })
            .collect::<Vec<_>>()
            .join("; ");
        return Err(message);
    }
    let repository = value
        .pointer("/data/repository")
        .ok_or_else(|| "response omitted data.repository".to_owned())?;
    let queue = repository
        .get("mergeQueue")
        .ok_or_else(|| "response omitted repository.mergeQueue".to_owned())?;
    if queue.is_null() {
        return Ok(None);
    }
    let id = queue
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .ok_or_else(|| "response contained a merge queue without an id".to_owned())?;
    Ok(Some(id.to_owned()))
}

fn parse_merge_arm_probe(bytes: &[u8]) -> Result<&'static str, String> {
    let value: Value =
        serde_json::from_slice(bytes).map_err(|e| format!("invalid GitHub response: {e}"))?;
    if let Some(errors) = value
        .get("errors")
        .and_then(Value::as_array)
        .filter(|errors| !errors.is_empty())
    {
        let message = errors
            .iter()
            .map(|error| {
                error
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("GraphQL error")
            })
            .collect::<Vec<_>>()
            .join("; ");
        return Err(message);
    }
    let node = value
        .pointer("/data/node")
        .filter(|node| node.is_object())
        .ok_or_else(|| "incomplete response; missing pull request".to_owned())?;
    if !node.as_object().is_some_and(|node| {
        node.contains_key("mergeQueueEntry") && node.contains_key("autoMergeRequest")
    }) {
        return Err("incomplete response; merge state fields are missing".into());
    }
    Ok(crate::mutations::merge_arm_kind(node))
}

const PR_FRAGMENT: &str = r#"fragment PrFields on PullRequest {
id number url title headRefName headRefOid baseRefName mergeCommit { oid } isDraft state mergeable mergeStateStatus mergedAt closedAt reviewDecision
reviewRequests(first:20) { totalCount nodes { requestedReviewer { __typename ... on User { login } ... on Team { combinedSlug } } } }
suggestedReviewers { reviewer { login } isAuthor isCommenter }
autoMergeRequest { enabledAt mergeMethod }
commits(last:1) { nodes { commit { committedDate statusCheckRollup { contexts(first:50) { nodes { __typename ... on CheckRun { name status conclusion startedAt checkSuite { workflowRun { databaseId workflow { databaseId } } } } ... on StatusContext { context state createdAt } } } } } } }
reviewThreads(first:50) { pageInfo { hasNextPage endCursor } nodes { id isResolved } }
comments(last:COMMENT_FETCH_LIMIT) { nodes { author { login __typename } body createdAt updatedAt } }
reviews(last:10) { nodes { author { login __typename } body state createdAt } }
timelineItems(last:1, itemTypes:[REMOVED_FROM_MERGE_QUEUE_EVENT]) { nodes { ... on RemovedFromMergeQueueEvent { reason createdAt beforeCommit { oid } } } }
}"#;

/// Asked in every read, so each reply says what it cost and what is left.
const RATE_LIMIT_FIELD: &str = "rateLimit { cost remaining resetAt limit }";

/// Threads one author read asks about. Each costs one of the hundred
/// requests a GraphQL point buys.
const THREAD_AUTHOR_PAGE: usize = 100;

/// Review threads one follow-up page asks for.
const THREAD_PAGE: usize = 100;

/// Review threads read for one pull request, over every page. One with more
/// reports its thread counts as lower bounds.
const THREADS_PER_PR_MAX: usize = 300;

/// Pull requests one follow-up page request asks about.
const THREAD_PAGE_PRS: usize = 20;

/// One chunk's data, and the selected PR nodes that need a follow-up read:
/// more review threads than the first page holds, or unresolved threads
/// whose author is still unread.
#[derive(Debug)]
struct ChunkRead {
    data: GithubData,
    unread: Vec<Value>,
}

/// The reply's `rateLimit`. `None` when the server reports none or the
/// values do not describe a budget.
fn parse_rate_limit(reply: &Value) -> Option<RateLimit> {
    let rate = reply.pointer("/data/rateLimit")?;
    let number = |key: &str| rate.get(key).and_then(Value::as_u64);
    let reset = OffsetDateTime::parse(rate.get("resetAt")?.as_str()?, &Rfc3339).ok()?;
    Some(RateLimit {
        limit: number("limit").filter(|limit| *limit > 0)?,
        remaining: number("remaining")?,
        cost: number("cost")?,
        reset_at_ms: u64::try_from(reset.unix_timestamp_nanos() / 1_000_000).ok()?,
    })
}

/// Which wt process this is, so the log says who spent the budget: the
/// subcommand it was started with, or `tui` for none.
fn process_role() -> &'static str {
    static ROLE: std::sync::OnceLock<&'static str> = std::sync::OnceLock::new();
    ROLE.get_or_init(|| role_of(std::env::args().skip(1)))
}

/// Every wt subcommand and alias. Only these reach the log as a role: a
/// flag's value (a path, a directory, a message) is none of them. The
/// command line's own test keeps this in step with it.
pub const ROLES: &[&str] = &[
    "_action-worker",
    "_claude-hook",
    "_delete-removed-checkouts",
    "_destroy",
    "_dev-giveup",
    "_dev-supervise",
    "_gh-guard",
    "_git-guard",
    "_hello",
    "_host",
    "_install-dependencies",
    "_maintain-origin",
    "_inventory",
    "_managed",
    "_remote",
    "_restack-worker",
    "_session",
    "_snapshot",
    "_workload",
    "agent",
    "archive",
    "auth",
    "automations",
    "babysit",
    "base",
    "claude",
    "clean",
    "cleanup",
    "codex",
    "controller",
    "dev",
    "doctor",
    "done",
    "edge",
    "events",
    "fleet",
    "guide",
    "help",
    "history",
    "hold",
    "init",
    "install",
    "issue",
    "list",
    "logs",
    "ls",
    "manager",
    "mark",
    "merge",
    "new",
    "next",
    "notify",
    "open",
    "orphans",
    "owed",
    "perf",
    "protocol",
    "remote",
    "remove",
    "restack",
    "restore",
    "rm",
    "rollback",
    "section",
    "service",
    "skills",
    "stages",
    "state",
    "status",
    "title",
    "update",
    "version",
    "wait",
    "wake",
    "watch",
];

/// The first argument that is a subcommand; `tui` when there are no
/// arguments but flags, and `wt` when there are and none is a subcommand.
fn role_of(args: impl Iterator<Item = String>) -> &'static str {
    let mut words = false;
    for arg in args {
        if let Some(role) = ROLES.iter().find(|role| **role == arg) {
            return role;
        }
        words |= !arg.starts_with('-');
    }
    if words { "wt" } else { "tui" }
}

/// Add one request's budget reading to a read's total: costs add up, and
/// what remains is the lowest figure among the windows still open.
fn spend(total: &mut Option<RateLimit>, next: Option<RateLimit>) {
    spend_at(total, next, epoch_ms());
}

/// GitHub counts one token's requests against more than one window at a
/// time, each with its own reset, and answers from whichever counted the
/// request. The window that runs out first is the one with the least left,
/// so that reading stands; a window whose reset has passed says nothing.
fn spend_at(total: &mut Option<RateLimit>, next: Option<RateLimit>, now_ms: u64) {
    let Some(next) = next else { return };
    *total = Some(match *total {
        None => next,
        Some(seen) => {
            let open = |rate: RateLimit| rate.reset_at_ms > now_ms;
            let lowest = if seen.reset_at_ms == next.reset_at_ms || (open(seen) && open(next)) {
                if next.remaining < seen.remaining {
                    next
                } else {
                    seen
                }
            } else if open(seen) != open(next) {
                if open(next) { next } else { seen }
            } else if next.reset_at_ms > seen.reset_at_ms {
                next
            } else {
                seen
            };
            RateLimit {
                limit: lowest.limit,
                cost: seen.cost.saturating_add(next.cost),
                remaining: lowest.remaining,
                reset_at_ms: lowest.reset_at_ms,
            }
        }
    });
}

/// A reply's GraphQL errors as the failure they are, if it has any.
fn graphql_errors(reply: &Value) -> Option<GithubError> {
    let errors = reply
        .get("errors")
        .and_then(Value::as_array)
        .filter(|errors| !errors.is_empty())?;
    let message = errors
        .iter()
        .map(|e| {
            e.get("message")
                .and_then(Value::as_str)
                .unwrap_or("GraphQL error")
        })
        .collect::<Vec<_>>()
        .join("\n");
    Some(if is_rate_limit(&message) {
        GithubError::RateLimit {
            message,
            reset_at_ms: None,
        }
    } else if crate::checks::is_transient_failure("", &message, false) {
        GithubError::Transient { message }
    } else {
        GithubError::Protocol(message)
    })
}

/// An unresolved thread whose first comment's author the reply left out.
fn thread_needs_author(thread: &Value) -> bool {
    thread.get("isResolved").and_then(Value::as_bool) == Some(false)
        && thread
            .pointer("/comments/nodes")
            .and_then(Value::as_array)
            .is_none()
}

fn threads(pr: &Value) -> impl Iterator<Item = &Value> {
    pr.pointer("/reviewThreads/nodes")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
}

/// Whether GitHub holds review threads of `pr` that were not read.
fn has_more_threads(pr: &Value) -> bool {
    pr.pointer("/reviewThreads/pageInfo/hasNextPage")
        .and_then(Value::as_bool)
        == Some(true)
}

/// The pull request's ID, the cursor after its last thread read and how
/// many threads to ask for next, while more follow and the cap leaves room.
/// The ID and the cursor are written into the page query, so only GitHub's
/// ID alphabet may pass.
fn next_thread_page(pr: &Value) -> Option<(&str, &str, usize)> {
    let room = THREADS_PER_PR_MAX.saturating_sub(threads(pr).count());
    if !has_more_threads(pr) || room == 0 {
        return None;
    }
    Some((
        str_at(pr, "/id").filter(|id| is_node_id(id))?,
        str_at(pr, "/reviewThreads/pageInfo/endCursor").filter(|cursor| is_node_id(cursor))?,
        room.min(THREAD_PAGE),
    ))
}

fn more_threads_query(pages: &[(String, String, usize)]) -> String {
    let nodes = pages
        .iter()
        .enumerate()
        .map(|(i, (id, cursor, first))| {
            format!("p{i}: node(id:\"{id}\") {{ ... on PullRequest {{ reviewThreads(first:{first}, after:\"{cursor}\") {{ pageInfo {{ hasNextPage endCursor }} nodes {{ id isResolved }} }} }} }}")
        })
        .collect::<Vec<_>>()
        .join(" ");
    format!("query {{ {nodes} {RATE_LIMIT_FIELD} }}")
}

/// The next page of review threads of each of the `asked` pull requests,
/// in order. A page that is missing, or holds an unresolved thread that
/// cannot be asked about, fails the whole reply.
fn parse_more_threads(
    bytes: &[u8],
    asked: usize,
) -> Result<(Vec<Value>, Option<RateLimit>), GithubError> {
    let mut reply: Value = serde_json::from_slice(bytes).map_err(|e| GithubError::Transient {
        message: format!("unparseable GitHub JSON: {e}"),
    })?;
    if let Some(error) = graphql_errors(&reply) {
        return Err(error);
    }
    let rate = parse_rate_limit(&reply);
    let mut pages = Vec::with_capacity(asked);
    for i in 0..asked {
        let page = reply
            .pointer_mut(&format!("/data/p{i}/reviewThreads"))
            .map(Value::take)
            .filter(|page| {
                page.pointer("/pageInfo/hasNextPage")
                    .is_some_and(Value::is_boolean)
                    && page
                        .get("nodes")
                        .and_then(Value::as_array)
                        .is_some_and(|nodes| {
                            nodes.iter().all(|thread| {
                                match thread.get("isResolved").and_then(Value::as_bool) {
                                    Some(true) => true,
                                    Some(false) => str_at(thread, "/id").is_some_and(is_node_id),
                                    None => false,
                                }
                            })
                        })
            })
            .ok_or_else(|| {
                GithubError::Protocol(format!(
                    "incomplete or invalid GitHub review thread page for p{i}"
                ))
            })?;
        pages.push(page);
    }
    Ok((pages, rate))
}

/// Add a follow-up page to the threads of `pr`; its page info replaces the
/// one before it.
fn append_threads(pr: &mut Value, mut page: Value) {
    let more = page
        .get_mut("nodes")
        .and_then(Value::as_array_mut)
        .map(std::mem::take)
        .unwrap_or_default();
    let Some(threads) = pr.get_mut("reviewThreads") else {
        return;
    };
    if let Some(nodes) = threads.get_mut("nodes").and_then(Value::as_array_mut) {
        nodes.extend(more);
    }
    threads["pageInfo"] = page["pageInfo"].take();
}

fn unread_thread_ids(pr: &Value) -> Vec<String> {
    threads(pr)
        .filter(|thread| thread_needs_author(thread))
        .filter_map(|thread| str_at(thread, "/id").map(str::to_owned))
        .collect()
}

/// Node IDs are written into the author query, so only GitHub's ID alphabet
/// may pass.
fn is_node_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_-=+/".contains(&b))
}

fn thread_authors_query(ids: &[String]) -> String {
    let nodes = ids
        .iter()
        .enumerate()
        .map(|(i, id)| {
            format!("t{i}: node(id:\"{id}\") {{ ... on PullRequestReviewThread {{ comments(first:1) {{ nodes {{ author {{ login __typename }} }} }} }} }}")
        })
        .collect::<Vec<_>>()
        .join(" ");
    format!("query {{ {nodes} {RATE_LIMIT_FIELD} }}")
}

/// Whether a reply that carries GraphQL errors can still be the answer.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Reply {
    /// Any error fails the read.
    Clean,
    /// The parser reads the errors and decides.
    WithErrors,
}

/// Whether `error` only says that the node asked for under one of the
/// `t<n>` aliases is gone.
fn thread_not_found(error: &Value) -> bool {
    error.get("type").and_then(Value::as_str) == Some("NOT_FOUND")
        && error
            .pointer("/path/0")
            .and_then(Value::as_str)
            .and_then(|alias| alias.strip_prefix('t'))
            .is_some_and(|index| index.parse::<usize>().is_ok())
}

/// Each asked thread's first-comment author (`null` for a deleted account),
/// by thread ID. A thread the reply leaves out fails the read. A thread
/// that comes back `null` was deleted since the batched query listed it, or
/// cannot be read: that is retried, and when `settle` says no retry is
/// left its author is `null` too, so one thread never fails the fleet.
fn parse_thread_authors(
    bytes: &[u8],
    ids: &[String],
    settle: bool,
) -> Result<(HashMap<String, Value>, Option<RateLimit>), GithubError> {
    let mut reply: Value = serde_json::from_slice(bytes).map_err(|e| GithubError::Transient {
        message: format!("unparseable GitHub JSON: {e}"),
    })?;
    // GitHub reports each missing node as an error beside its `null`.
    if let Some(errors) = reply.get_mut("errors").and_then(Value::as_array_mut) {
        errors.retain(|error| !thread_not_found(error));
    }
    if let Some(error) = graphql_errors(&reply) {
        return Err(error);
    }
    let mut authors = HashMap::new();
    for (i, id) in ids.iter().enumerate() {
        if reply
            .pointer(&format!("/data/t{i}"))
            .is_some_and(Value::is_null)
        {
            if !settle {
                return Err(GithubError::Transient {
                    message: format!("GitHub returned no review thread for t{i}"),
                });
            }
            tracing::warn!(thread = %id, "review thread unreadable; its author is unknown");
            authors.insert(id.clone(), Value::Null);
            continue;
        }
        let comments = reply
            .pointer(&format!("/data/t{i}/comments/nodes"))
            .and_then(Value::as_array)
            .ok_or_else(|| {
                GithubError::Protocol(format!(
                    "incomplete or invalid GitHub review thread payload for t{i}"
                ))
            })?;
        let author = comments
            .first()
            .and_then(|comment| comment.get("author"))
            .cloned()
            .unwrap_or(Value::Null);
        authors.insert(id.clone(), author);
    }
    Ok((authors, parse_rate_limit(&reply)))
}

/// Give each thread its author in the shape the batched query used to
/// return, so one parser reads both.
fn set_thread_authors(pr: &mut Value, authors: &HashMap<String, Value>) {
    let Some(threads) = pr
        .pointer_mut("/reviewThreads/nodes")
        .and_then(Value::as_array_mut)
    else {
        return;
    };
    for thread in threads {
        let Some(author) = str_at(thread, "/id").and_then(|id| authors.get(id)) else {
            continue;
        };
        thread["comments"] = serde_json::json!({"nodes": [{"author": author}]});
    }
}

/// Merge queue entries one read asks for. The query does not paginate, so a
/// full page may not be the whole queue.
const MERGE_QUEUE_PAGE: usize = 50;

fn parse_chunk(
    bytes: &[u8],
    branches: &[String],
    with_queue: bool,
    options: &GithubOptions,
) -> Result<ChunkRead, GithubError> {
    let value: Value = serde_json::from_slice(bytes).map_err(|e| GithubError::Transient {
        message: format!("unparseable GitHub JSON: {e}"),
    })?;
    if let Some(error) = graphql_errors(&value) {
        return Err(error);
    }
    let repo = value
        .pointer("/data/repository")
        .ok_or_else(|| GithubError::Protocol("missing GitHub repository payload".into()))?;
    let mut data = GithubData {
        rate_limit: parse_rate_limit(&value),
        ..GithubData::default()
    };
    let mut unread = Vec::new();
    for (i, branch) in branches.iter().enumerate() {
        let invalid = || {
            GithubError::Protocol(format!(
                "incomplete or invalid GitHub PR payload for wt_{i}"
            ))
        };
        let nodes = repo
            .get(format!("wt_{i}"))
            .and_then(|v| v.get("nodes"))
            .and_then(Value::as_array)
            .ok_or_else(invalid)?;
        // Coverage is certified for the whole batch after this returns. Only an
        // explicit empty connection proves absence; malformed nodes must never
        // disappear through parse_pr's optional result or its display defaults.
        let prs = nodes
            .iter()
            .map(|node| {
                if str_at(node, "/headRefName") != Some(branch.as_str())
                    || !matches!(str_at(node, "/state"), Some("OPEN" | "CLOSED" | "MERGED"))
                    || node.get("isDraft").and_then(Value::as_bool).is_none()
                    || !node
                        .get("number")
                        .and_then(Value::as_u64)
                        .is_some_and(|n| n > 0)
                    || ["/id", "/url", "/headRefOid", "/baseRefName"]
                        .iter()
                        .any(|path| !str_at(node, path).is_some_and(|v| !v.is_empty()))
                {
                    return Err(invalid());
                }
                parse_pr(node, options).ok_or_else(invalid)
            })
            .collect::<Result<Vec<_>, _>>()?;
        let selected = prs.iter().position(|pr| pr.state == "OPEN").unwrap_or(0);
        if let Some(pr) = prs.into_iter().nth(selected) {
            let node = &nodes[selected];
            let mut pending = threads(node).filter(|thread| thread_needs_author(thread));
            let unread_authors = if let Some(first) = pending.next() {
                // A thread that cannot be asked about would count as nobody's.
                if !std::iter::once(first)
                    .chain(pending)
                    .all(|thread| str_at(thread, "/id").is_some_and(is_node_id))
                {
                    return Err(invalid());
                }
                true
            } else {
                false
            };
            // Only an open pull request's threads still ask for anyone.
            if unread_authors || (pr.state == "OPEN" && next_thread_page(node).is_some()) {
                unread.push(node.clone());
            }
            data.prs.insert(pr.head_ref_name.clone(), pr);
        }
    }
    // A base branch with no merge queue answers `mergeQueue: null`: nothing
    // is queued, and that is the whole answer.
    data.merge_queue_complete = with_queue && repo.get("mergeQueue").is_some_and(Value::is_null);
    if with_queue
        && let Some(nodes) = repo
            .pointer("/mergeQueue/entries/nodes")
            .and_then(Value::as_array)
    {
        data.merge_queue_complete = nodes.len() < MERGE_QUEUE_PAGE;
        for item in nodes {
            let Some(head) = str_at(item, "/pullRequest/headRefName") else {
                continue;
            };
            let state = match str_at(item, "/state").unwrap_or("") {
                "AWAITING_CHECKS" => MergeQueueState::AwaitingChecks,
                "LOCKED" => MergeQueueState::Locked,
                "MERGEABLE" => MergeQueueState::Mergeable,
                "QUEUED" => MergeQueueState::Queued,
                _ => MergeQueueState::Unmergeable,
            };
            data.merge_queue.insert(
                head.into(),
                MergeQueueEntry {
                    head_ref_name: head.into(),
                    position: item.get("position").and_then(Value::as_u64).unwrap_or(0) as u32,
                    state,
                    enqueued_at: str_at(item, "/enqueuedAt").unwrap_or_default().into(),
                    estimated_time_to_merge: item
                        .get("estimatedTimeToMerge")
                        .and_then(Value::as_u64),
                },
            );
        }
    }
    Ok(ChunkRead { data, unread })
}

fn parse_pr(pr: &Value, options: &GithubOptions) -> Option<PullRequest> {
    let contexts = pr
        .pointer("/commits/nodes/0/commit/statusCheckRollup/contexts/nodes")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let (mut checks, mut failed_checks) = rollup_pr_checks(
        &contexts,
        &options.ignored_checks,
        &options.review_bot_contexts,
        pr.get("isDraft").and_then(Value::as_bool).unwrap_or(false),
    );
    let state = str_at(pr, "/state").unwrap_or("OPEN");
    if options.repo_has_ci && state == "OPEN" && checks == PrChecks::None {
        checks = PrChecks::Pending;
    }
    let request_nodes = pr
        .pointer("/reviewRequests/nodes")
        .and_then(Value::as_array);
    let requested_reviewers: Vec<String> = request_nodes
        .into_iter()
        .flatten()
        .filter_map(|n| {
            let r = n.get("requestedReviewer")?;
            match str_at(r, "/__typename") {
                Some("User") => str_at(r, "/login").map(str::to_owned),
                Some("Team") => str_at(r, "/combinedSlug").map(str::to_owned),
                _ => None,
            }
        })
        .collect();
    let decision = str_at(pr, "/reviewDecision");
    let review = if state != "OPEN" {
        PrReview::None
    } else {
        match decision {
            Some("APPROVED") => PrReview::Approved,
            Some("CHANGES_REQUESTED") if !has_stale_changes_request(pr, &requested_reviewers) => {
                PrReview::ChangesRequested
            }
            Some("CHANGES_REQUESTED") => PrReview::Pending,
            _ if requested_reviewers.is_empty() => PrReview::Unrequested,
            _ => PrReview::Pending,
        }
    };
    let comments = human_comments(pr, &options.review_bot_login);
    let threads = pr.pointer("/reviewThreads/nodes").and_then(Value::as_array);
    let unresolved_threads_total = threads
        .into_iter()
        .flatten()
        .filter(|t| t.get("isResolved").and_then(Value::as_bool) == Some(false))
        .count() as u32;
    let unresolved_threads = threads
        .into_iter()
        .flatten()
        .filter(|t| {
            t.get("isResolved").and_then(Value::as_bool) == Some(false)
                && human_author(
                    t.pointer("/comments/nodes/0/author"),
                    &options.review_bot_login,
                )
        })
        .count() as u32;
    let review_bot = review_bot_status(pr, state, &contexts, options);
    // A gate bot's failed check that no open finding explains is the check
    // itself failing: the bot could not finish, or its last finding was
    // resolved and nothing ran it again. It counts with the other checks.
    if let Some(name) = unexplained_gate_failure(pr, state, &contexts, options, &review_bot) {
        checks = PrChecks::Fail;
        failed_checks.push(name.to_owned());
    }
    let review_bot = Some(review_bot);
    Some(PullRequest {
        id: str_at(pr, "/id").map(str::to_owned),
        number: pr.get("number")?.as_u64()?,
        url: str_at(pr, "/url")?.into(),
        head_ref_name: str_at(pr, "/headRefName")?.into(),
        head_ref_oid: str_at(pr, "/headRefOid").map(str::to_owned),
        base_ref_name: str_at(pr, "/baseRefName").unwrap_or_default().into(),
        merge_commit_oid: str_at(pr, "/mergeCommit/oid").map(str::to_owned),
        title: str_at(pr, "/title").unwrap_or_default().into(),
        is_draft: pr.get("isDraft").and_then(Value::as_bool).unwrap_or(false),
        state: state.into(),
        mergeable: str_at(pr, "/mergeable").map(str::to_owned),
        merge_state_status: str_at(pr, "/mergeStateStatus").map(str::to_owned),
        checks,
        failed_checks: if state == "OPEN" {
            failed_checks
        } else {
            Vec::new()
        },
        review,
        review_requests: pr
            .pointer("/reviewRequests/totalCount")
            .and_then(Value::as_u64)
            .unwrap_or(0) as u32,
        requested_reviewers,
        suggested_reviewers: pr
            .get("suggestedReviewers")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|v| {
                Some(SuggestedReviewer {
                    login: str_at(v, "/reviewer/login")?.into(),
                    is_author: v.get("isAuthor").and_then(Value::as_bool).unwrap_or(false),
                    is_commenter: v
                        .get("isCommenter")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                })
            })
            .collect(),
        review_bot,
        auto_merge: pr
            .get("autoMergeRequest")
            .filter(|v| !v.is_null())
            .and_then(|v| {
                Some(AutoMerge {
                    enabled_at: str_at(v, "/enabledAt")?.into(),
                    merge_method: match str_at(v, "/mergeMethod")? {
                        "MERGE" => AutoMergeMethod::Merge,
                        "SQUASH" => AutoMergeMethod::Squash,
                        _ => AutoMergeMethod::Rebase,
                    },
                })
            }),
        comments,
        unresolved_threads,
        unresolved_threads_total,
        unresolved_threads_more: has_more_threads(pr),
        merged_at: str_at(pr, "/mergedAt").map(str::to_owned),
        closed_at: str_at(pr, "/closedAt").map(str::to_owned),
        queue_removal: pr.pointer("/timelineItems/nodes/0").and_then(|event| {
            let at = OffsetDateTime::parse(str_at(event, "/createdAt")?, &Rfc3339).ok()?;
            Some(QueueRemoval {
                reason: str_at(event, "/reason").unwrap_or_default().into(),
                at_ms: u64::try_from(at.unix_timestamp_nanos() / 1_000_000).ok()?,
                before_commit_oid: str_at(event, "/beforeCommit/oid").map(str::to_owned),
            })
        }),
    })
}

fn human_author(author: Option<&Value>, bot_login: &str) -> bool {
    let Some(a) = author else { return false };
    let Some(login) = str_at(a, "/login") else {
        return false;
    };
    str_at(a, "/__typename") != Some("Bot")
        && login.trim_end_matches("[bot]") != bot_login.trim_end_matches("[bot]")
}
fn human_comments(pr: &Value, bot_login: &str) -> Vec<PrComment> {
    let mut out = Vec::new();
    for path in ["/comments/nodes", "/reviews/nodes"] {
        for c in pr
            .pointer(path)
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            if !human_author(c.get("author"), bot_login) {
                continue;
            }
            let body = str_at(c, "/body").unwrap_or("").trim();
            if body.is_empty() {
                continue;
            }
            out.push(PrComment {
                author: str_at(c, "/author/login").unwrap_or_default().into(),
                body: body.into(),
                created_at: str_at(c, "/createdAt").unwrap_or_default().into(),
            });
        }
    }
    out.sort_by(|a, b| b.created_at.cmp(&a.created_at));
    out.truncate(10);
    out
}

fn review_requests_query() -> &'static str {
    r#"query { search(query:"is:pr is:open review-requested:@me",type:ISSUE,first:50) { nodes { ... on PullRequest { number url title isDraft createdAt updatedAt author { login } repository { nameWithOwner } headRefName headRefOid additions deletions changedFiles reviewDecision comments { totalCount } commits(last:1) { nodes { commit { statusCheckRollup { contexts(first:50) { nodes { __typename ... on CheckRun { name status conclusion startedAt checkSuite { workflowRun { databaseId workflow { databaseId } } } } ... on StatusContext { context state createdAt } } } } } } } } } } }"#
}
fn parse_review_request(v: &Value, options: &GithubOptions) -> Option<ReviewRequestPr> {
    let repo = str_at(v, "/repository/nameWithOwner").unwrap_or_default();
    if options
        .ignored_review_repositories
        .iter()
        .any(|r| r.trim().eq_ignore_ascii_case(repo.trim()))
    {
        return None;
    }
    let checks = rollup_pr_checks(
        v.pointer("/commits/nodes/0/commit/statusCheckRollup/contexts/nodes")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]),
        &options.ignored_checks,
        &options.review_bot_contexts,
        v.get("isDraft").and_then(Value::as_bool).unwrap_or(false),
    )
    .0;
    Some(ReviewRequestPr {
        number: v.get("number")?.as_u64()?,
        url: str_at(v, "/url")?.into(),
        title: str_at(v, "/title")?.into(),
        repo_name_with_owner: repo.into(),
        head_ref_name: str_at(v, "/headRefName").map(str::to_owned),
        head_ref_oid: str_at(v, "/headRefOid").map(str::to_owned),
        author: str_at(v, "/author/login").map(str::to_owned),
        is_draft: v.get("isDraft").and_then(Value::as_bool).unwrap_or(false),
        checks: if options.repo_has_ci && checks == PrChecks::None {
            PrChecks::Pending
        } else {
            checks
        },
        review_decision: str_at(v, "/reviewDecision")
            .filter(|s| ["APPROVED", "CHANGES_REQUESTED", "REVIEW_REQUIRED"].contains(s))
            .map(str::to_owned),
        additions: v.get("additions").and_then(Value::as_u64).unwrap_or(0),
        deletions: v.get("deletions").and_then(Value::as_u64).unwrap_or(0),
        changed_files: v.get("changedFiles").and_then(Value::as_u64).unwrap_or(0),
        comment_count: v
            .pointer("/comments/totalCount")
            .and_then(Value::as_u64)
            .unwrap_or(0),
        created_at: str_at(v, "/createdAt").unwrap_or_default().into(),
        updated_at: str_at(v, "/updatedAt").unwrap_or_default().into(),
    })
}

fn is_bot(login: Option<&str>, configured: &str) -> bool {
    login.is_some_and(|l| {
        l == configured || l.trim_end_matches("[bot]") == configured.trim_end_matches("[bot]")
    })
}
fn has_stale_changes_request(pr: &Value, requested: &[String]) -> bool {
    if requested.is_empty() {
        return false;
    }
    let requested: std::collections::HashSet<_> = requested.iter().map(String::as_str).collect();
    let mut seen = std::collections::HashSet::new();
    for review in pr
        .pointer("/reviews/nodes")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .rev()
    {
        let Some(author) = str_at(review, "/author/login") else {
            continue;
        };
        if seen.contains(author) {
            continue;
        }
        let Some(state) = str_at(review, "/state") else {
            continue;
        };
        if !["APPROVED", "CHANGES_REQUESTED", "DISMISSED"].contains(&state) {
            continue;
        }
        seen.insert(author);
        if state == "CHANGES_REQUESTED" && requested.contains(author) {
            return true;
        }
    }
    false
}
fn bot_context_state(contexts: &[Value], options: &GithubOptions) -> Option<bool> {
    let mut done = false;
    for check in contexts {
        let Some(name) = str_at(check, "/name").or_else(|| str_at(check, "/context")) else {
            continue;
        };
        if !options
            .review_bot_contexts
            .iter()
            .any(|p| wildcard_eq(p, name))
        {
            continue;
        }
        let pending = if str_at(check, "/__typename") == Some("CheckRun") {
            str_at(check, "/status").is_some_and(|s| s != "COMPLETED")
        } else {
            matches!(str_at(check, "/state"), Some("PENDING" | "EXPECTED"))
        };
        if pending {
            return Some(true);
        }
        done = true;
    }
    if done { Some(false) } else { None }
}
/// What the bot's newest check context on the head commit says about this
/// head. Only a review that succeeded is one: CodeRabbit ends its check as
/// skipped when it does not review (wrong base, paused, too many files) and
/// as neutral when a rate limit stops it, and both complete like a review.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HeadReview {
    Pending,
    Reviewed,
    /// Ended as a failed check. A gate bot ends this way while one of its
    /// findings is open; for any other bot it is no review.
    Failed,
    NotReviewed,
}
fn bot_head_review(contexts: &[Value], options: &GithubOptions) -> Option<HeadReview> {
    bot_head_check(contexts, options).map(|(review, _)| review)
}
/// The bot's newest check context on the head commit, with its name.
fn bot_head_check<'a>(
    contexts: &'a [Value],
    options: &GithubOptions,
) -> Option<(HeadReview, &'a str)> {
    let mut newest: Option<(&str, HeadReview, &str)> = None;
    for check in contexts {
        let Some(name) = str_at(check, "/name").or_else(|| str_at(check, "/context")) else {
            continue;
        };
        if !options
            .review_bot_contexts
            .iter()
            .any(|p| wildcard_eq(p, name))
        {
            continue;
        }
        let (at, review) = if str_at(check, "/__typename") == Some("CheckRun") {
            let review = if str_at(check, "/status").is_some_and(|s| s != "COMPLETED") {
                HeadReview::Pending
            } else if str_at(check, "/conclusion") == Some("SUCCESS") {
                HeadReview::Reviewed
            } else if crate::checks::check_failed(check) {
                HeadReview::Failed
            } else {
                HeadReview::NotReviewed
            };
            (str_at(check, "/startedAt"), review)
        } else {
            let review = match str_at(check, "/state") {
                Some("PENDING" | "EXPECTED") => HeadReview::Pending,
                Some("SUCCESS") => HeadReview::Reviewed,
                _ if crate::checks::check_failed(check) => HeadReview::Failed,
                _ => HeadReview::NotReviewed,
            };
            (str_at(check, "/createdAt"), review)
        };
        // A run not started yet is the newest; otherwise the later start wins,
        // and a tie goes to the later context in GitHub's list.
        let at = at.unwrap_or("\u{10FFFF}");
        if newest.is_none_or(|(seen, _, _)| at >= seen) {
            newest = Some((at, review, name));
        }
    }
    newest.map(|(_, review, name)| (review, name))
}
fn unexplained_gate_failure<'a>(
    pr: &Value,
    state: &str,
    contexts: &'a [Value],
    options: &GithubOptions,
    bot: &ReviewBotStatus,
) -> Option<&'a str> {
    // Threads left unread may hold the finding that explains the failure.
    if !options.review_bot_gate || state != "OPEN" || bot.unresolved > 0 || has_more_threads(pr) {
        return None;
    }
    match bot_head_check(contexts, options) {
        Some((HeadReview::Failed, name)) => Some(name),
        _ => None,
    }
}
fn has_marker(body: &str, marker: &str) -> bool {
    body.lines()
        .take(3)
        .any(|line| line.trim_start().starts_with(marker))
}
fn review_bot_status(
    pr: &Value,
    state: &str,
    contexts: &[Value],
    options: &GithubOptions,
) -> ReviewBotStatus {
    let none = || ReviewBotStatus {
        state: "none".into(),
        unresolved: 0,
        stale: None,
    };
    if state != "OPEN" {
        return none();
    }
    if options.review_bot_mode == ReviewBotMode::Checklist {
        let mut summaries = std::collections::BTreeMap::<String, (String, String, String)>::new();
        let mut ack: Option<(String, String)> = None;
        for c in pr
            .pointer("/comments/nodes")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            if !is_bot(str_at(c, "/author/login"), &options.review_bot_login) {
                continue;
            }
            let body = str_at(c, "/body").unwrap_or("");
            let created = str_at(c, "/createdAt").unwrap_or("");
            let updated = str_at(c, "/updatedAt").unwrap_or(created);
            let marker = options
                .review_bot_summary_markers
                .iter()
                .filter(|m| has_marker(body, m))
                .max_by_key(|m| m.len());
            if let Some(marker) = marker {
                let e = summaries.entry(marker.clone()).or_insert((
                    created.into(),
                    updated.into(),
                    body.into(),
                ));
                if created > e.0.as_str() {
                    *e = (created.into(), updated.into(), body.into());
                }
            } else if options
                .review_bot_pending_marker
                .as_deref()
                .is_some_and(|m| has_marker(body, m))
                && ack.as_ref().is_none_or(|a| created > a.0.as_str())
            {
                ack = Some((created.into(), updated.into()));
            }
        }
        let live: Vec<_> = summaries.values().collect();
        let unresolved: u32 = live
            .iter()
            .map(|(_, _, body)| crate::count_unticked_review_boxes(body))
            .sum();
        let newest = live.iter().map(|(c, _, _)| c.as_str()).max();
        let covers = pr
            .pointer("/headRefOid")
            .and_then(Value::as_str)
            .filter(|h| h.len() >= 7)
            .is_some_and(|h| live.iter().any(|(_, _, body)| body.contains(&h[..7])));
        let ctx = bot_context_state(contexts, options);
        let head_date = str_at(pr, "/commits/nodes/0/commit/committedDate");
        let stale =
            newest.is_some_and(|n| !covers && ctx.is_none() && head_date.is_some_and(|d| n < d));
        let touched = live.iter().map(|(_, u, _)| u.as_str()).max();
        let rerunning = ack
            .as_ref()
            .is_some_and(|(created, _)| touched.is_none_or(|t| created.as_str() > t));
        if unresolved > 0 {
            return ReviewBotStatus {
                state: "unresolved".into(),
                unresolved,
                stale: Some(stale),
            };
        }
        if ctx == Some(true) || rerunning {
            return ReviewBotStatus {
                state: "pending".into(),
                unresolved: 0,
                stale: None,
            };
        }
        if !live.is_empty() {
            return ReviewBotStatus {
                state: "clean".into(),
                unresolved: 0,
                stale: Some(stale),
            };
        }
        return none();
    }
    let unresolved = pr
        .pointer("/reviewThreads/nodes")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|t| {
            t.get("isResolved").and_then(Value::as_bool) == Some(false)
                && is_bot(
                    str_at(t, "/comments/nodes/0/author/login"),
                    &options.review_bot_login,
                )
        })
        .count() as u32;
    let head = bot_head_review(contexts, options);
    // A gate bot fails its check while a finding is open, so with open
    // threads that failure is its review of this head.
    let gate_failed = options.review_bot_gate && head == Some(HeadReview::Failed);
    if unresolved > 0 {
        // Open threads are findings on some earlier head until the bot's
        // review of this one succeeds. A bot that reports no check context
        // gives no head to compare, so its threads stand as they are.
        let stale = (!options.review_bot_contexts.is_empty())
            .then_some(head != Some(HeadReview::Reviewed) && !gate_failed);
        return ReviewBotStatus {
            state: "unresolved".into(),
            unresolved,
            stale,
        };
    }
    match head {
        Some(HeadReview::Pending) => ReviewBotStatus {
            state: "pending".into(),
            unresolved: 0,
            stale: None,
        },
        // The bot finished and none of the threads read is its own, but
        // GitHub holds threads that were not read: a finding may be among
        // them, so this is not a clean review.
        Some(HeadReview::Reviewed) if has_more_threads(pr) => ReviewBotStatus {
            state: "pending".into(),
            unresolved: 0,
            stale: None,
        },
        // The same for a gate's failure: its finding may be among them.
        Some(HeadReview::Failed) if gate_failed && has_more_threads(pr) => ReviewBotStatus {
            state: "pending".into(),
            unresolved: 0,
            stale: None,
        },
        Some(HeadReview::Reviewed) => ReviewBotStatus {
            state: "clean".into(),
            unresolved: 0,
            stale: None,
        },
        // Skipped, rate limited, failed or cancelled: no review of this head.
        Some(HeadReview::Failed | HeadReview::NotReviewed) | None => none(),
    }
}

#[cfg(test)]
#[path = "http_tests.rs"]
mod http_tests;

#[cfg(test)]
mod transport_tests {
    use super::*;
    use std::{fs, os::unix::fs::PermissionsExt};
    use tempfile::tempdir;
    use tokio_util::sync::CancellationToken;
    use wt_platform::process::ProcessRunner;

    /// The chunk's data alone, for tests that are not about thread authors.
    fn parse_chunk(
        bytes: &[u8],
        branches: &[String],
        with_queue: bool,
        options: &GithubOptions,
    ) -> Result<GithubData, GithubError> {
        super::parse_chunk(bytes, branches, with_queue, options).map(|read| read.data)
    }

    pub(super) fn options() -> GithubOptions {
        GithubOptions {
            base_branch: "main".into(),
            reviewers_enabled: true,
            ignored_checks: vec![],
            review_bot_name: "CodeRabbit".into(),
            review_bot_login: "coderabbitai".into(),
            review_bot_contexts: vec!["CodeRabbit".into()],
            review_bot_mode: ReviewBotMode::Threads,
            review_bot_summary_markers: vec![],
            review_bot_pending_marker: None,
            review_bot_gate: false,
            ignored_review_repositories: vec![],
            repo_has_ci: true,
        }
    }

    /// A write interrupted after `gh` started may have reached GitHub and is
    /// unknown; a rejected request or a missing CLI is a definite failure.
    #[tokio::test]
    async fn interrupted_writes_are_unknown_and_rejections_are_definite() {
        let dir = tempdir().unwrap();
        let script = |name: &str, body: &str| {
            let path = dir.path().join(name);
            fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
            let mut permissions = fs::metadata(&path).unwrap().permissions();
            permissions.set_mode(0o755);
            fs::set_permissions(&path, permissions).unwrap();
            path
        };
        let client = |program: std::path::PathBuf| {
            GithubClient::new(ProcessRunner::default(), dir.path().to_owned(), options())
                .with_gh_program(program)
        };
        let slow = client(script("slow-gh", "sleep 30"));
        let cancel = CancellationToken::new();
        let pending = slow.mark_pull_request_ready(7, &cancel);
        tokio::pin!(pending);
        tokio::select! {
            _ = &mut pending => panic!("the write should still be running"),
            _ = tokio::time::sleep(std::time::Duration::from_millis(200)) => cancel.cancel(),
        }
        let result = pending.await;
        assert!(!result.ok && result.ambiguous, "{result:?}");

        let rejected = client(script(
            "rejecting-gh",
            "echo 'GraphQL: not allowed' >&2; exit 1",
        ))
        .mark_pull_request_ready(7, &CancellationToken::new())
        .await;
        assert!(!rejected.ok && !rejected.ambiguous, "{rejected:?}");

        let missing = client(dir.path().join("no-such-gh"))
            .mark_pull_request_ready(7, &CancellationToken::new())
            .await;
        assert!(!missing.ok && !missing.ambiguous, "{missing:?}");
    }

    pub(super) fn fake_gh(dir: &std::path::Path, name: &str, body: &str) -> std::path::PathBuf {
        let path = dir.join(name);
        fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        let mut permissions = fs::metadata(&path).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&path, permissions).unwrap();
        path
    }

    #[tokio::test]
    async fn repository_keeps_rate_limits_and_reuses_a_resolved_slug() {
        let dir = tempdir().unwrap();
        let cancel = CancellationToken::new();
        let limited = GithubClient::new(ProcessRunner::default(), dir.path().to_owned(), options())
            .with_gh_program(fake_gh(
                dir.path(),
                "limited",
                "echo 'HTTP 403: You have exceeded a secondary rate limit.' >&2; exit 1",
            ));
        assert!(matches!(
            limited.repository(&cancel).await,
            Err(GithubError::RateLimit { .. })
        ));
        let calls = dir.path().join("calls");
        let gh = fake_gh(
            dir.path(),
            "view",
            &format!(
                "echo call >> '{}'; echo '{{\"nameWithOwner\":\"owner/repo\"}}'",
                calls.display()
            ),
        );
        let client = || {
            GithubClient::new(ProcessRunner::default(), dir.path().to_owned(), options())
                .with_gh_program(gh.clone())
        };
        let first = client().repository(&cancel).await.unwrap();
        // A fresh client for the same checkout does not ask again.
        assert_eq!(client().repository(&cancel).await.unwrap(), first);
        assert_eq!(fs::read_to_string(&calls).unwrap().lines().count(), 1);
    }

    /// Only gh's explicit "no PR" answer proves absence; any other failure,
    /// or an unrecognized state, must not read as "no PR" or as OPEN.
    #[tokio::test]
    async fn view_pr_distinguishes_absence_from_failure() {
        let dir = tempdir().unwrap();
        let view = |name: &str, body: &str| {
            GithubClient::new(ProcessRunner::default(), dir.path().to_owned(), options())
                .with_gh_program(fake_gh(dir.path(), name, body))
        };
        let cancel = CancellationToken::new();
        let absent = view(
            "absent",
            "echo 'no pull requests found for branch \"topic\"' >&2; exit 1",
        );
        assert!(absent.view_pr("topic", &cancel).await.unwrap().is_none());
        let unauthenticated = view(
            "unauthenticated",
            "echo 'HTTP 401: Bad credentials' >&2; exit 1",
        );
        assert!(unauthenticated.view_pr("topic", &cancel).await.is_err());
        let rate_limited = view("rate-limited", "echo 'API rate limit exceeded' >&2; exit 1");
        assert!(matches!(
            rate_limited.view_pr("topic", &cancel).await,
            Err(GithubError::RateLimit { .. })
        ));
        let unknown_state = view(
            "unknown-state",
            "printf '%s' '{\"number\":3,\"state\":\"WEIRD\",\"baseRefName\":\"main\"}'",
        );
        assert!(unknown_state.view_pr("topic", &cancel).await.is_err());
        let merged = view(
            "merged",
            "printf '%s' '{\"number\":3,\"state\":\"MERGED\",\"baseRefName\":\"main\",\"headRefOid\":\"abc\"}'",
        );
        let merged = merged.view_pr("topic", &cancel).await.unwrap().unwrap();
        assert_eq!(
            (merged.state.as_str(), merged.head_ref_oid.as_str()),
            ("MERGED", "abc")
        );
    }

    /// A cancelled batched read is reported at once; it is not retried as a
    /// transient failure with backoff.
    #[tokio::test]
    async fn cancelled_batch_read_is_not_retried() {
        let dir = tempdir().unwrap();
        let script = fake_gh(dir.path(), "slow-gh", "echo call >> calls; sleep 30");
        let client = GithubClient::new(ProcessRunner::default(), dir.path().to_owned(), options())
            .with_gh_program(script)
            .with_repository(RepoSlug::parse("acme/app").unwrap());
        let cancel = CancellationToken::new();
        let branches = vec!["feature".to_owned()];
        let read = client.fetch_worktrees(&branches, &cancel);
        tokio::pin!(read);
        tokio::select! {
            _ = &mut read => panic!("the read should still be running"),
            _ = tokio::time::sleep(std::time::Duration::from_millis(300)) => cancel.cancel(),
        }
        let result = tokio::time::timeout(std::time::Duration::from_secs(1), read)
            .await
            .expect("cancellation must not wait out retry backoff");
        assert!(result.is_err());
        assert_eq!(
            fs::read_to_string(dir.path().join("calls"))
                .unwrap()
                .lines()
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn remote_branch_deletion_encodes_the_ref_path() {
        let dir = tempdir().unwrap();
        let script = fake_gh(dir.path(), "gh", "printf '%s\\n' \"$@\" > args");
        let client = GithubClient::new(ProcessRunner::default(), dir.path().to_owned(), options())
            .with_gh_program(script)
            .with_repository(RepoSlug::parse("acme/app").unwrap());
        let result = client
            .delete_remote_branch("team/fix?x#1%", &CancellationToken::new())
            .await;
        assert!(result.ok, "{result:?}");
        let args = fs::read_to_string(dir.path().join("args")).unwrap();
        assert!(
            args.lines()
                .any(|line| line == "repos/acme/app/git/refs/heads/team/fix%3Fx%231%25"),
            "{args}"
        );
    }

    /// One open PR with the given review threads, as the batched query
    /// returns it.
    fn pr_reply(threads: serde_json::Value) -> String {
        serde_json::json!({"data":{"rateLimit":{"cost":1,"remaining":4990,"limit":5000,"resetAt":"2026-10-04T13:00:00Z"},"repository":{"wt_0":{"nodes":[{"id":"PR_node","number":17,"url":"https://github.com/acme/app/pull/17","title":"A title","headRefName":"feature/a","headRefOid":"abc1234","baseRefName":"main","isDraft":false,"state":"OPEN","mergeable":"MERGEABLE","mergeStateStatus":"CLEAN","reviewDecision":"APPROVED","reviewRequests":{"totalCount":1,"nodes":[{"requestedReviewer":{"__typename":"User","login":"reviewer"}}]},"suggestedReviewers":[{"reviewer":{"login":"suggested"},"isAuthor":false,"isCommenter":true}],"autoMergeRequest":null,"commits":{"nodes":[{"commit":{"committedDate":"2026-10-01T12:00:00Z","statusCheckRollup":{"contexts":{"nodes":[{"__typename":"CheckRun","name":"build","status":"COMPLETED","conclusion":"SUCCESS","startedAt":"2026-10-02T12:00:00Z"}]}}}}]},"reviewThreads":{"nodes":threads},"comments":{"nodes":[{"author":{"login":"person","__typename":"User"},"body":"hello","createdAt":"2026-10-03T12:00:00Z"}]},"reviews":{"nodes":[]},"mergedAt":null,"closedAt":null}]}}}}).to_string()
    }

    /// A fake gh that answers the batched query with `prs` and the thread
    /// author query with `authors`, and counts the author queries.
    fn two_query_gh(dir: &std::path::Path, prs: &str, authors: &str) -> std::path::PathBuf {
        fs::write(dir.join("prs.json"), prs).unwrap();
        fs::write(dir.join("authors.json"), authors).unwrap();
        fake_gh(
            dir,
            "fake-gh",
            &format!(
                "case \"$*\" in\n*PullRequestReviewThread*) echo asked >> '{0}/author-queries'; cat '{0}/authors.json';;\n*) cat '{0}/prs.json';;\nesac",
                dir.display()
            ),
        )
    }

    #[tokio::test]
    async fn fake_gh_graphql_fixture_preserves_pr_fields() {
        let dir = tempdir().unwrap();
        let script = two_query_gh(
            dir.path(),
            &pr_reply(serde_json::json!([
                {"id":"PRRT_human","isResolved":false},
                {"id":"PRRT_bot","isResolved":false},
                {"id":"PRRT_gone","isResolved":false},
                {"id":"PRRT_done","isResolved":true}
            ])),
            r#"{"data":{"t0":{"comments":{"nodes":[{"author":{"login":"person","__typename":"User"}}]}},"t1":{"comments":{"nodes":[{"author":{"login":"coderabbitai","__typename":"Bot"}}]}},"t2":{"comments":{"nodes":[{"author":null}]}},"rateLimit":{"cost":1,"remaining":4989,"limit":5000,"resetAt":"2026-10-04T13:00:00Z"}}}"#,
        );
        let client = GithubClient::new(ProcessRunner::default(), dir.path().to_owned(), options())
            .with_gh_program(script)
            .with_repository(RepoSlug::parse("acme/app").unwrap());
        let data = client
            .fetch_worktrees(&["feature/a".into()], &CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(data.covered_branches, ["feature/a".to_owned()].into());
        let pr = &data.prs["feature/a"];
        assert_eq!(pr.number, 17);
        assert_eq!(pr.checks, PrChecks::Pass);
        assert_eq!(pr.review, PrReview::Approved);
        assert_eq!(pr.requested_reviewers, ["reviewer"]);
        assert_eq!(pr.suggested_reviewers[0].login, "suggested");
        assert_eq!(pr.comments[0].body, "hello");
        // Authors come from the follow-up read: one person, the review bot,
        // and a deleted account that counts as neither.
        assert_eq!(pr.unresolved_threads_total, 3);
        assert_eq!(pr.unresolved_threads, 1);
        let bot = pr.review_bot.as_ref().unwrap();
        assert_eq!((bot.state.as_str(), bot.unresolved), ("unresolved", 1));
        // Both requests are counted in what the read cost.
        assert_eq!(
            data.rate_limit,
            Some(RateLimit {
                limit: 5000,
                remaining: 4989,
                cost: 2,
                reset_at_ms: 1_791_118_800_000,
            })
        );
        assert_eq!(
            fs::read_to_string(dir.path().join("author-queries"))
                .unwrap()
                .lines()
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn thread_authors_are_read_only_for_unresolved_threads_and_fail_closed() {
        let cancel = CancellationToken::new();
        let client = |dir: &std::path::Path, script| {
            GithubClient::new(ProcessRunner::default(), dir.to_owned(), options())
                .with_gh_program(script)
                .with_repository(RepoSlug::parse("acme/app").unwrap())
        };
        // Nothing unresolved: the batched query is the whole read.
        let dir = tempdir().unwrap();
        let script = two_query_gh(
            dir.path(),
            &pr_reply(serde_json::json!([{"id":"PRRT_done","isResolved":true}])),
            "{}",
        );
        let data = client(dir.path(), script)
            .fetch_worktrees(&["feature/a".into()], &cancel)
            .await
            .unwrap();
        assert_eq!(data.prs["feature/a"].unresolved_threads_total, 0);
        assert_eq!(data.rate_limit.unwrap().cost, 1);
        assert!(!dir.path().join("author-queries").exists());

        // An author read that fails, or leaves a thread out, fails the read.
        let unresolved = pr_reply(serde_json::json!([
            {"id":"PRRT_a","isResolved":false},
            {"id":"PRRT_b","isResolved":false}
        ]));
        for (authors, rate_limited) in [
            (r#"{"data":{"t0":{"comments":{"nodes":[]}}}}"#, false),
            (
                r#"{"data":{"t0":{"comments":{"nodes":[]}},"t1":{}}}"#,
                false,
            ),
            (
                r#"{"data":null,"errors":[{"type":"RATE_LIMITED","message":"API rate limit exceeded"}]}"#,
                true,
            ),
        ] {
            let dir = tempdir().unwrap();
            let script = two_query_gh(dir.path(), &unresolved, authors);
            let result = client(dir.path(), script)
                .fetch_worktrees(&["feature/a".into()], &cancel)
                .await;
            match result {
                Err(GithubError::RateLimit { .. }) if rate_limited => {}
                Err(GithubError::Protocol(_)) if !rate_limited => {}
                other => panic!("{authors} gave {other:?}"),
            }
        }

        // A thread that cannot be asked about is not counted as nobody's.
        for thread in [
            serde_json::json!({"isResolved":false}),
            serde_json::json!({"id":"x\") { id } evil: node(id:\"y","isResolved":false}),
        ] {
            let reply = pr_reply(serde_json::json!([thread]));
            assert!(matches!(
                super::parse_chunk(reply.as_bytes(), &["feature/a".into()], false, &options()),
                Err(GithubError::Protocol(_))
            ));
        }
    }

    /// [`pr_reply`] whose thread connection says more threads follow.
    pub(super) fn paged_pr_reply(threads: serde_json::Value, cursor: &str) -> String {
        let mut reply: serde_json::Value = serde_json::from_str(&pr_reply(threads)).unwrap();
        reply["data"]["repository"]["wt_0"]["nodes"][0]["reviewThreads"]["pageInfo"] =
            serde_json::json!({"hasNextPage": true, "endCursor": cursor});
        reply.to_string()
    }

    #[tokio::test]
    async fn threads_past_the_first_page_are_read_only_when_github_says_more_follow() {
        let cancel = CancellationToken::new();
        let authors = r#"{"data":{"t0":{"comments":{"nodes":[{"author":{"login":"person","__typename":"User"}}]}},"t1":{"comments":{"nodes":[{"author":{"login":"other","__typename":"User"}}]}}}}"#;
        let first = serde_json::json!([
            {"id":"PRRT_a","isResolved":false},
            {"id":"PRRT_done","isResolved":true}
        ]);
        // `page` answers the follow-up page query.
        let read = |prs: String, page: &'static str| {
            let cancel = cancel.clone();
            async move {
                let dir = tempdir().unwrap();
                fs::write(dir.path().join("prs.json"), prs).unwrap();
                fs::write(dir.path().join("page.json"), page).unwrap();
                fs::write(dir.path().join("authors.json"), authors).unwrap();
                let script = fake_gh(
                    dir.path(),
                    "fake-gh",
                    &format!(
                        "cd '{}'\ncase \"$*\" in\n*PullRequestReviewThread*) echo \"$*\" >> author-queries; cat authors.json;;\n*after:*) echo \"$*\" >> page-queries; cat page.json;;\n*) cat prs.json;;\nesac",
                        dir.path().display()
                    ),
                );
                let result =
                    GithubClient::new(ProcessRunner::default(), dir.path().to_owned(), options())
                        .with_gh_program(script)
                        .with_repository(RepoSlug::parse("acme/app").unwrap())
                        .fetch_worktrees(&["feature/a".into()], &cancel)
                        .await;
                let asked =
                    |name: &str| fs::read_to_string(dir.path().join(name)).unwrap_or_default();
                (result, asked("page-queries"), asked("author-queries"))
            }
        };
        let whole = r#"{"data":{"p0":{"reviewThreads":{"pageInfo":{"hasNextPage":false,"endCursor":"Y3Vyc29yOjUx"},"nodes":[{"id":"PRRT_b","isResolved":false},{"id":"PRRT_c","isResolved":true}]}},"rateLimit":{"cost":1,"remaining":4989,"limit":5000,"resetAt":"2026-10-04T13:00:00Z"}}}"#;

        // One page holds every thread: no page is asked for.
        let (result, pages, _) = read(pr_reply(first.clone()), whole).await;
        let data = result.unwrap();
        let pr = &data.prs["feature/a"];
        assert_eq!(
            (pr.unresolved_threads_total, pr.unresolved_threads_more),
            (1, false)
        );
        assert_eq!(pages, "");

        // More follow: the next page is asked for by cursor, and its threads
        // are counted and have their authors read like the first page's.
        let (result, pages, authors_asked) =
            read(paged_pr_reply(first.clone(), "Y3Vyc29yOjUw"), whole).await;
        let data = result.unwrap();
        let pr = &data.prs["feature/a"];
        assert_eq!(
            (
                pr.unresolved_threads_total,
                pr.unresolved_threads,
                pr.unresolved_threads_more
            ),
            (2, 2, false)
        );
        assert_eq!(pages.lines().count(), 1);
        assert!(
            pages.contains(r#"p0: node(id:"PR_node") { ... on PullRequest { reviewThreads(first:100, after:"Y3Vyc29yOjUw")"#),
            "{pages}"
        );
        assert!(authors_asked.contains("PRRT_a") && authors_asked.contains("PRRT_b"));
        assert_eq!(data.rate_limit.unwrap().cost, 2);

        // A page that cannot be read does not fail the fleet's read: the
        // count stands as a lower bound.
        for page in [
            r#"{"data":{"p0":null}}"#,
            r#"{"data":{"p0":{"reviewThreads":{"pageInfo":{"hasNextPage":false},"nodes":[{"isResolved":false}]}}}}"#,
        ] {
            let (result, pages, _) =
                read(paged_pr_reply(first.clone(), "Y3Vyc29yOjUw"), page).await;
            let data = result.unwrap();
            let pr = &data.prs["feature/a"];
            assert_eq!(
                (pr.unresolved_threads_total, pr.unresolved_threads_more),
                (1, true),
                "{page}"
            );
            assert_eq!(pages.lines().count(), 1);
            assert_eq!(data.covered_branches, ["feature/a".to_owned()].into());
        }

        // A rate limit still fails the read, so the caller backs off.
        let (result, ..) = read(
            paged_pr_reply(first.clone(), "Y3Vyc29yOjUw"),
            r#"{"data":null,"errors":[{"type":"RATE_LIMITED","message":"API rate limit exceeded"}]}"#,
        )
        .await;
        assert!(
            matches!(result, Err(GithubError::RateLimit { .. })),
            "{result:?}"
        );

        // A cursor that cannot be written into a query is never sent.
        let (result, pages, _) = read(
            paged_pr_reply(first, "x\") { id } evil: node(id:\"y"),
            whole,
        )
        .await;
        assert!(result.unwrap().prs["feature/a"].unresolved_threads_more);
        assert_eq!(pages, "");
    }

    #[test]
    fn thread_pages_stop_at_the_cap_and_leave_the_count_a_lower_bound() {
        let node = |count: usize| {
            let threads: Vec<_> = (0..count)
                .map(|n| serde_json::json!({"id": format!("PRRT_{n}"), "isResolved": true}))
                .collect();
            serde_json::json!({"id":"PR_node","reviewThreads":{"pageInfo":{"hasNextPage":true,"endCursor":"abc"},"nodes":threads}})
        };
        assert_eq!(next_thread_page(&node(50)), Some(("PR_node", "abc", 100)));
        assert_eq!(next_thread_page(&node(250)), Some(("PR_node", "abc", 50)));
        let full = node(THREADS_PER_PR_MAX);
        assert_eq!(next_thread_page(&full), None);
        assert!(has_more_threads(&full));
        // The last page read replaces the page info.
        let mut read = node(50);
        append_threads(
            &mut read,
            serde_json::json!({"pageInfo":{"hasNextPage":false,"endCursor":"def"},"nodes":[{"id":"PRRT_x","isResolved":false}]}),
        );
        assert_eq!(threads(&read).count(), 51);
        assert!(!has_more_threads(&read));
        assert_eq!(next_thread_page(&read), None);
    }

    /// A thread deleted between the two requests comes back `null` with a
    /// NOT_FOUND error, and gh exits non-zero for it.
    #[tokio::test]
    async fn a_thread_that_comes_back_null_is_retried_and_then_only_its_author_is_unknown() {
        let cancel = CancellationToken::new();
        let unresolved = pr_reply(serde_json::json!([
            {"id":"PRRT_a","isResolved":false},
            {"id":"PRRT_gone","isResolved":false}
        ]));
        let gone = r#"{"data":{"t0":{"comments":{"nodes":[{"author":{"login":"person","__typename":"User"}}]}},"t1":null},"errors":[{"type":"NOT_FOUND","path":["t1"],"message":"Could not resolve to a node with the global id of 'PRRT_gone'"}]}"#;
        let whole = r#"{"data":{"t0":{"comments":{"nodes":[{"author":{"login":"person","__typename":"User"}}]}},"t1":{"comments":{"nodes":[{"author":{"login":"other","__typename":"User"}}]}}}}"#;
        let gh = |dir: &std::path::Path, authors: &str| {
            fs::write(dir.join("prs.json"), &unresolved).unwrap();
            fs::write(dir.join("gone.json"), gone).unwrap();
            fs::write(dir.join("whole.json"), whole).unwrap();
            let script = fake_gh(
                dir,
                "fake-gh",
                &format!(
                    "cd '{}'\ncase \"$*\" in\n*PullRequestReviewThread*) echo asked >> author-queries\n{authors};;\n*) cat prs.json;;\nesac",
                    dir.display()
                ),
            );
            GithubClient::new(ProcessRunner::default(), dir.to_owned(), options())
                .with_gh_program(script)
                .with_repository(RepoSlug::parse("acme/app").unwrap())
        };
        let asked = |dir: &std::path::Path| {
            fs::read_to_string(dir.join("author-queries"))
                .unwrap()
                .lines()
                .count()
        };
        let not_found = "cat gone.json; echo 'gh: Could not resolve to a node' >&2; exit 1";

        // Gone on the first request only: the retry's answer is the whole one.
        let dir = tempdir().unwrap();
        let data = gh(
            dir.path(),
            &format!("if [ -e seen ]; then cat whole.json; else touch seen; {not_found}; fi"),
        )
        .fetch_worktrees(&["feature/a".into()], &cancel)
        .await
        .unwrap();
        assert_eq!(asked(dir.path()), 2);
        let pr = &data.prs["feature/a"];
        assert_eq!((pr.unresolved_threads_total, pr.unresolved_threads), (2, 2));

        // Gone for good: the read succeeds, and that thread is nobody's.
        let dir = tempdir().unwrap();
        let data = gh(dir.path(), not_found)
            .fetch_worktrees(&["feature/a".into()], &cancel)
            .await
            .unwrap();
        assert_eq!(asked(dir.path()), MAX_ATTEMPTS);
        let pr = &data.prs["feature/a"];
        assert_eq!((pr.unresolved_threads_total, pr.unresolved_threads), (2, 1));
        assert_eq!(data.covered_branches, ["feature/a".to_owned()].into());
        assert!(data.observed_at_ms.is_some());

        // Any other error beside the null still fails the whole read.
        let settled = |reply: &str| {
            parse_thread_authors(
                reply.as_bytes(),
                &["PRRT_a".into(), "PRRT_gone".into()],
                true,
            )
        };
        assert!(settled(gone).is_ok());
        assert!(matches!(
            settled(&gone.replace("NOT_FOUND", "FORBIDDEN")),
            Err(GithubError::Protocol(_))
        ));
        assert!(matches!(
            settled(&gone.replace(r#"["t1"]"#, r#"["rateLimit"]"#)),
            Err(GithubError::Protocol(_))
        ));
    }

    #[test]
    fn the_batched_query_asks_no_per_thread_connection_and_reports_its_cost() {
        let branches: Vec<String> = (0..CHUNK_SIZE).map(|n| format!("feature/{n}")).collect();
        let (query, _) = build_query(&branches, true, "owner", "repo", "main", 10);
        assert_eq!(query.matches('{').count(), query.matches('}').count());
        assert!(query.contains(
            "reviewThreads(first:50) { pageInfo { hasNextPage endCursor } nodes { id isResolved } }"
        ));
        assert!(query.ends_with(&PR_FRAGMENT.replace("COMMENT_FETCH_LIMIT", "10")));
        assert!(query.contains("} rateLimit { cost remaining resetAt limit } }"));
        // GitHub charges one point per hundred requests, and counts one
        // request per connection per parent node. Per branch: the PR
        // connection, then for each of its two PRs the review requests, the
        // commit, its check contexts, the threads, the comments, the
        // reviews and the latest merge-queue removal. A chunk of eight, with
        // the merge queue, rounds to a point.
        let fragment = &PR_FRAGMENT[PR_FRAGMENT.find('{').unwrap()..];
        let connections = fragment.matches("(first:").count() + fragment.matches("(last:").count();
        assert_eq!(connections, 7);
        let requests = CHUNK_SIZE * (1 + 2 * connections) + 1;
        assert_eq!(requests, 121);
        assert_eq!((requests as f64 / 100.0).round() as u64, 1);
        // The author read asks one thread per alias, by ID.
        let authors = thread_authors_query(&["PRRT_a".into(), "PRRT_b".into()]);
        assert_eq!(authors.matches('{').count(), authors.matches('}').count());
        assert!(authors.contains(
            r#"t1: node(id:"PRRT_b") { ... on PullRequestReviewThread { comments(first:1)"#
        ));
        assert!(authors.ends_with("rateLimit { cost remaining resetAt limit } }"));
    }

    /// The latest removal from a merge queue is read with its reason, time
    /// and the head it was removed at; a pull request never removed has none.
    #[test]
    fn the_latest_merge_queue_removal_is_read_with_its_reason() {
        let mut reply: serde_json::Value =
            serde_json::from_str(&pr_reply(serde_json::json!([]))).unwrap();
        let read = |reply: &serde_json::Value| {
            parse_chunk(
                reply.to_string().as_bytes(),
                &["feature/a".into()],
                false,
                &options(),
            )
            .unwrap()
            .prs["feature/a"]
                .clone()
        };
        assert_eq!(read(&reply).queue_removal, None);
        reply["data"]["repository"]["wt_0"]["nodes"][0]["timelineItems"] = serde_json::json!({"nodes":[
            {"reason":"FAILED_CHECKS","createdAt":"2026-10-03T12:00:00Z","beforeCommit":{"oid":"abc1234"}}
        ]});
        let pr = read(&reply);
        assert_eq!(
            pr.queue_removal,
            Some(QueueRemoval {
                reason: "FAILED_CHECKS".into(),
                at_ms: 1_791_028_800_000,
                before_commit_oid: Some("abc1234".into()),
            })
        );
        // Data written before the field existed still parses, and the field
        // is left out of what is written when there is nothing to say.
        let mut json = serde_json::to_value(&pr).unwrap();
        assert_eq!(json["queueRemoval"]["atMs"], 1_791_028_800_000u64);
        json.as_object_mut().unwrap().remove("queueRemoval");
        let older: PullRequest = serde_json::from_value(json.clone()).unwrap();
        assert_eq!(older.queue_removal, None);
        assert_eq!(serde_json::to_value(&older).unwrap(), json);
    }

    #[test]
    fn a_reply_without_a_budget_reads_as_none_and_requests_add_up() {
        let rate = |reply: serde_json::Value| parse_rate_limit(&serde_json::json!({"data": reply}));
        // GitHub Enterprise with rate limiting off, and a server without the field.
        assert_eq!(rate(serde_json::json!({"rateLimit": null})), None);
        assert_eq!(rate(serde_json::json!({})), None);
        assert_eq!(
            rate(
                serde_json::json!({"rateLimit":{"cost":1,"remaining":0,"limit":0,"resetAt":"2026-10-04T13:00:00Z"}})
            ),
            None
        );
        let read = |cost, remaining, reset_at_ms| RateLimit {
            limit: 5000,
            remaining,
            cost,
            reset_at_ms,
        };
        let mut total = None;
        spend_at(&mut total, None, 500);
        assert_eq!(total, None);
        // Chunks finish in any order: the lowest figure of a window stands.
        spend_at(&mut total, Some(read(1, 90, 1_000)), 500);
        spend_at(&mut total, Some(read(1, 91, 1_000)), 500);
        spend_at(&mut total, None, 500);
        assert_eq!(total, Some(read(2, 90, 1_000)));
        // A second window open at the same time does not hide the one that
        // runs out first, whichever of them resets later.
        spend_at(&mut total, Some(read(1, 4_999, 2_000)), 500);
        assert_eq!(total, Some(read(3, 90, 1_000)));
        spend_at(&mut total, Some(read(1, 40, 800)), 500);
        assert_eq!(total, Some(read(4, 40, 800)));
        // Once a window has reset, a reply from an open one replaces it.
        spend_at(&mut total, Some(read(1, 4_999, 2_000)), 900);
        assert_eq!(total, Some(read(5, 4_999, 2_000)));
        spend_at(&mut total, Some(read(1, 3, 850)), 900);
        assert_eq!(total, Some(read(6, 4_999, 2_000)));
    }

    /// With threads left unread, a finished bot with no finding among the
    /// threads that were read has not been shown to be clean.
    #[test]
    fn a_finished_bot_is_not_clean_while_threads_are_unread() {
        let contexts = [serde_json::json!({
            "__typename": "CheckRun", "name": "CodeRabbit", "status": "COMPLETED", "conclusion": "SUCCESS"
        })];
        let pr = |more: bool| serde_json::json!({"reviewThreads": {"nodes": [], "pageInfo": {"hasNextPage": more}}});
        let state = |more| review_bot_status(&pr(more), "OPEN", &contexts, &options()).state;
        assert_eq!(state(false), "clean");
        assert_eq!(state(true), "pending");
    }

    fn coderabbit(status: &str, conclusion: Option<&str>, started: &str) -> Value {
        serde_json::json!({
            "__typename": "CheckRun", "name": "CodeRabbit", "status": status,
            "conclusion": conclusion, "startedAt": started
        })
    }

    fn thread(resolved: bool) -> Value {
        serde_json::json!({"isResolved": resolved, "comments": {"nodes": [{"author": {"login": "coderabbitai"}}]}})
    }

    /// A check that completed without succeeding is no review: CodeRabbit's
    /// skips and rate limits complete too, and once read as clean.
    #[test]
    fn a_skipped_or_rate_limited_review_is_not_clean() {
        let pr = serde_json::json!({"reviewThreads": {"nodes": []}});
        let state = |conclusion| {
            review_bot_status(
                &pr,
                "OPEN",
                &[coderabbit(
                    "COMPLETED",
                    Some(conclusion),
                    "2026-12-02T10:00:00Z",
                )],
                &options(),
            )
            .state
        };
        assert_eq!(state("SUCCESS"), "clean");
        for conclusion in ["SKIPPED", "NEUTRAL", "FAILURE", "CANCELLED", "TIMED_OUT"] {
            assert_eq!(state(conclusion), "none", "{conclusion}");
        }
    }

    /// The newest run on the head decides, whichever order GitHub lists them.
    #[test]
    fn the_newest_bot_run_on_the_head_decides() {
        let pr = serde_json::json!({"reviewThreads": {"nodes": []}});
        let skipped = coderabbit("COMPLETED", Some("SKIPPED"), "2026-12-02T10:00:00Z");
        let reviewed = coderabbit("COMPLETED", Some("SUCCESS"), "2026-12-02T11:00:00Z");
        let stuck = coderabbit("IN_PROGRESS", None, "2026-12-02T09:00:00Z");
        let state = |contexts: &[Value]| review_bot_status(&pr, "OPEN", contexts, &options()).state;
        assert_eq!(state(&[reviewed.clone(), skipped.clone()]), "clean");
        assert_eq!(state(&[skipped.clone(), reviewed.clone()]), "clean");
        assert_eq!(state(&[stuck, reviewed.clone()]), "clean");
        let queued =
            serde_json::json!({"__typename": "CheckRun", "name": "CodeRabbit", "status": "QUEUED"});
        assert_eq!(state(&[reviewed, queued]), "pending");
    }

    /// Open threads count as a review of this head only once the bot's
    /// review of it succeeded; until then they are an older head's findings.
    #[test]
    fn open_threads_are_stale_until_the_head_is_reviewed() {
        let pr = serde_json::json!({"reviewThreads": {"nodes": [thread(false), thread(true)]}});
        let status = |contexts: &[Value]| review_bot_status(&pr, "OPEN", contexts, &options());
        let reviewed = status(&[coderabbit(
            "COMPLETED",
            Some("SUCCESS"),
            "2026-12-02T11:00:00Z",
        )]);
        assert_eq!(
            (reviewed.state.as_str(), reviewed.unresolved, reviewed.stale),
            ("unresolved", 1, Some(false))
        );
        for contexts in [
            vec![coderabbit("IN_PROGRESS", None, "2026-12-02T12:00:00Z")],
            vec![coderabbit(
                "COMPLETED",
                Some("SKIPPED"),
                "2026-12-02T12:00:00Z",
            )],
            vec![],
        ] {
            let status = status(&contexts);
            assert_eq!(
                (status.state.as_str(), status.stale),
                ("unresolved", Some(true)),
                "{contexts:?}"
            );
        }
        let mut no_contexts = options();
        no_contexts.review_bot_contexts.clear();
        assert_eq!(
            review_bot_status(&pr, "OPEN", &[], &no_contexts).stale,
            None
        );
    }

    fn gate_options() -> GithubOptions {
        GithubOptions {
            review_bot_name: "Gate".into(),
            review_bot_login: "gatebot".into(),
            review_bot_contexts: vec!["Gate".into()],
            review_bot_gate: true,
            ..options()
        }
    }

    fn gate_pr(conclusion: &str, threads: Value, more: bool) -> Value {
        serde_json::json!({
            "number": 7, "url": "https://example.test/pr/7", "headRefName": "feature/a", "state": "OPEN",
            "commits": {"nodes": [{"commit": {"statusCheckRollup": {"contexts": {"nodes": [
                {"__typename": "CheckRun", "name": "CI", "status": "COMPLETED", "conclusion": "SUCCESS"},
                {"__typename": "CheckRun", "name": "Gate", "status": "COMPLETED", "conclusion": conclusion}
            ]}}}}]},
            "reviewThreads": {"nodes": threads, "pageInfo": {"hasNextPage": more}}
        })
    }

    fn gate_thread(resolved: bool) -> Value {
        serde_json::json!({"isResolved": resolved, "comments": {"nodes": [{"author": {"login": "gatebot"}}]}})
    }

    /// A gate bot's check fails while a finding is open. With an open thread
    /// that failure is the review of this head, and the thread explains it:
    /// the finding is the bot track's, not a failed check as well.
    #[test]
    fn a_gate_bots_failure_with_an_open_finding_is_its_review_of_this_head() {
        let pr = gate_pr("FAILURE", serde_json::json!([gate_thread(false)]), false);
        let parsed = parse_pr(&pr, &gate_options()).unwrap();
        let bot = parsed.review_bot.unwrap();
        assert_eq!(
            (bot.state.as_str(), bot.unresolved, bot.stale),
            ("unresolved", 1, Some(false))
        );
        assert_eq!(parsed.checks, PrChecks::Pass);
        assert!(parsed.failed_checks.is_empty());

        // Any other bot's failed check is no review: the thread is an older head's.
        let advisory = GithubOptions {
            review_bot_gate: false,
            ..gate_options()
        };
        let parsed = parse_pr(&pr, &advisory).unwrap();
        assert_eq!(parsed.review_bot.unwrap().stale, Some(true));
        assert_eq!(parsed.checks, PrChecks::Pass);
    }

    /// With no open finding the gate's failure is the check's own: the bot
    /// could not finish, or the last finding was resolved and nothing ran it
    /// again. Nothing else would report it, so it is a failed check.
    #[test]
    fn a_gate_bots_failure_no_finding_explains_is_a_failed_check() {
        let resolved = serde_json::json!([gate_thread(true)]);
        let parsed = parse_pr(
            &gate_pr("FAILURE", resolved.clone(), false),
            &gate_options(),
        )
        .unwrap();
        assert_eq!(parsed.review_bot.unwrap().state, "none");
        assert_eq!(parsed.checks, PrChecks::Fail);
        assert_eq!(parsed.failed_checks, ["Gate"]);

        // Threads left unread may hold the finding.
        let parsed =
            parse_pr(&gate_pr("FAILURE", resolved.clone(), true), &gate_options()).unwrap();
        assert_eq!(parsed.review_bot.unwrap().state, "pending");
        assert_eq!(parsed.checks, PrChecks::Pass);

        // A superseded or skipped run is not a failure, and a pass is clean.
        let parsed = parse_pr(
            &gate_pr("NEUTRAL", resolved.clone(), false),
            &gate_options(),
        )
        .unwrap();
        assert_eq!(parsed.review_bot.unwrap().state, "none");
        assert_eq!(parsed.checks, PrChecks::Pass);
        let parsed = parse_pr(
            &gate_pr("SUCCESS", resolved.clone(), false),
            &gate_options(),
        )
        .unwrap();
        assert_eq!(parsed.review_bot.unwrap().state, "clean");

        // An advisory bot's failure never reaches the checks.
        let advisory = GithubOptions {
            review_bot_gate: false,
            ..gate_options()
        };
        let parsed = parse_pr(&gate_pr("FAILURE", resolved, false), &advisory).unwrap();
        assert_eq!(parsed.checks, PrChecks::Pass);
        assert!(parsed.failed_checks.is_empty());
    }

    #[test]
    fn a_read_is_logged_under_the_subcommand_that_made_it() {
        let role = |args: &[&str]| role_of(args.iter().map(|arg| (*arg).to_owned()));
        assert_eq!(role(&[]), "tui");
        assert_eq!(role(&["events", "serve"]), "events");
        assert_eq!(role(&["--json", "wait", "green"]), "wait");
        // A flag's value is skipped, and never logged.
        assert_eq!(role(&["--config", "/Users/a/wt.toml", "ls"]), "ls");
        assert_eq!(role(&["-C", "dir", "status"]), "status");
        assert_eq!(role(&["--config", "foo"]), "wt");
        assert_eq!(role(&["--verbose"]), "tui");
    }

    /// The probe asks for nothing but the budget, and reports each window
    /// once at its lowest figure.
    #[tokio::test]
    async fn budget_probes_report_each_window_once() {
        let dir = tempdir().unwrap();
        // Only a probe takes a number: what else the client asks gh (the
        // repository, a token) runs beside the probes in any order. Each run
        // appends a line to probe-gh.log so a failure shows which process
        // took which number: this has failed on Linux CI alone, with the
        // 13:00 window at 4000, as if two probes both took 0.
        let body = r#"argv=$(printf %s "$*" | cksum)
case "$*" in *viewer*|*repository*) echo "pid=$$ ppid=$PPID argv=$argv exit 9" >> "$0.log"; exit 9;; *rateLimit*) ;; *) echo "pid=$$ ppid=$PPID argv=$argv exit 9" >> "$0.log"; exit 9;; esac
n=0; tries=""; until mkdir "$0.$n" 2>/dev/null; do tries="$tries $n:$?"; n=$((n + 1)); done
echo "pid=$$ ppid=$PPID t=$(date +%s%N) n=$n failed=[$tries] argv=$argv zero=$0" >> "$0.log"
if [ $((n % 2)) = 0 ]; then
  echo '{"data":{"rateLimit":{"cost":1,"remaining":'$((4000 - n))',"limit":5000,"resetAt":"2026-10-04T13:00:00Z"}}}'
else
  echo '{"data":{"rateLimit":{"cost":1,"remaining":4900,"limit":5000,"resetAt":"2026-10-04T13:20:00Z"}}}'
fi"#;
        let client = GithubClient::new(ProcessRunner::default(), dir.path().to_owned(), options())
            .with_gh_program(fake_gh(dir.path(), "probe-gh", body));
        // Every probe must answer, and the windows are read from these same
        // replies: a second round would skip a lost probe silently, leaving
        // a window's lowest figure to which probe it was.
        let replies = client.budget_replies(4, &CancellationToken::new()).await;
        let shown = format!("{replies:?}");
        let diagnosis = || {
            let log = fs::read_to_string(dir.path().join("probe-gh.log")).unwrap_or_default();
            let mut entries: Vec<_> = fs::read_dir(dir.path())
                .unwrap()
                .filter_map(Result::ok)
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .collect();
            entries.sort();
            format!("replies: {shown}\nfake gh log:\n{log}temp dir: {entries:?}")
        };
        let lost = replies
            .iter()
            .filter(|reply| !matches!(reply, Ok(Some(_))))
            .count();
        assert_eq!(lost, 0, "{}", diagnosis());
        let windows = GithubClient::budget_windows_of(replies).unwrap();
        assert_eq!(windows.len(), 2, "{windows:?}\n{}", diagnosis());
        assert!(
            windows[0].reset_at_ms < windows[1].reset_at_ms,
            "{windows:?}\n{}",
            diagnosis()
        );
        assert!(
            windows[0].remaining <= 3_998,
            "{windows:?}\n{}",
            diagnosis()
        );
        assert_eq!(
            (windows[1].remaining, windows[1].cost),
            (4_900, 0),
            "{}",
            diagnosis()
        );
    }

    #[tokio::test]
    async fn a_rate_limited_reply_names_its_reset_from_the_response_headers() {
        let mut out = b"HTTP/2.0 200 OK\r\nX-Ratelimit-Remaining: 0\r\nX-Ratelimit-Reset: 1791118800\r\n\r\n{\"data\":null}".to_vec();
        let headers = take_response_headers(&mut out).unwrap();
        assert_eq!(out, b"{\"data\":null}");
        assert_eq!(header_reset_ms(&headers, 5), Some(1_791_118_800_000));
        // Budget left means no wait; a secondary limit says how long.
        assert_eq!(
            header_reset_ms("X-Ratelimit-Remaining: 12\nX-Ratelimit-Reset: 99", 5),
            None
        );
        assert_eq!(header_reset_ms("Retry-After: 60", 5), Some(60_005));
        // Output without headers (an older gh, a fixture) is all body.
        let mut plain = b"{}".to_vec();
        assert_eq!(take_response_headers(&mut plain), None);
        assert_eq!(plain, b"{}");

        let dir = tempdir().unwrap();
        let limited = "printf 'HTTP/2.0 200 OK\\r\\nx-ratelimit-remaining: 0\\r\\nx-ratelimit-reset: 1791118800\\r\\n\\r\\n'; echo '{\"data\":null,\"errors\":[{\"type\":\"RATE_LIMITED\",\"message\":\"API rate limit exceeded for user ID 1.\"}]}'; echo 'gh: API rate limit exceeded for user ID 1.' >&2; exit 1";
        let client = |name: &str, body: &str| {
            GithubClient::new(ProcessRunner::default(), dir.path().to_owned(), options())
                .with_gh_program(fake_gh(dir.path(), name, body))
                .with_repository(RepoSlug::parse("acme/app").unwrap())
        };
        let cancel = CancellationToken::new();
        let error = client("limited-gh", limited)
            .fetch_worktrees(&["feature/a".into()], &cancel)
            .await
            .unwrap_err();
        assert_eq!(error.rate_limit_reset_ms(), Some(1_791_118_800_000));
        let error = client("limited-gh", limited)
            .fetch_pull_request_outcomes(&[7], &cancel)
            .await
            .unwrap_err();
        assert_eq!(error.rate_limit_reset_ms(), Some(1_791_118_800_000));
        // No headers: the limit is still recognised, its reset unknown.
        let error = client(
            "bare-gh",
            "echo 'gh: API rate limit exceeded for user ID 1.' >&2; exit 1",
        )
        .fetch_worktrees(&["feature/a".into()], &cancel)
        .await
        .unwrap_err();
        assert!(matches!(
            error,
            GithubError::RateLimit {
                reset_at_ms: None,
                ..
            }
        ));
    }

    #[tokio::test]
    async fn reviewer_picker_identity_and_contributors_are_cached_per_client() {
        let dir = tempdir().unwrap();
        let script = dir.path().join("fake-gh");
        let calls = dir.path().join("calls.jsonl");
        fs::write(
            &script,
            format!(
                r#"#!/usr/bin/env python3
import json, sys
args=sys.argv[1:]
with open({calls:?}, 'a') as f: f.write(json.dumps(args)+'\n')
if args[:2] == ['api', 'user']:
    print('reviewer')
elif len(args) > 1 and args[1].startswith('repos/acme/repo/contributors'):
    print('[{{"login":"author","contributions":7}}]')
elif len(args) > 1 and args[1].startswith('repos/acme/repo/commits'):
    print('[]')
else:
    raise SystemExit('unexpected gh args: ' + repr(args))
"#,
                calls = calls.to_string_lossy()
            ),
        )
        .unwrap();
        let mut permissions = fs::metadata(&script).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&script, permissions).unwrap();
        let client = GithubClient::new(ProcessRunner::default(), dir.path().to_owned(), options())
            .with_gh_program(script)
            .with_repository(RepoSlug::parse("acme/repo").unwrap());
        let cancellation = CancellationToken::new();

        assert_eq!(
            client.viewer_login(&cancellation).await.unwrap(),
            "reviewer"
        );
        assert_eq!(
            client.clone().viewer_login(&cancellation).await.unwrap(),
            "reviewer"
        );
        let contributors = client.fetch_repo_contributors(&cancellation).await.unwrap();
        let again = client
            .clone()
            .fetch_repo_contributors(&cancellation)
            .await
            .unwrap();
        assert_eq!(contributors, again);
        assert_eq!(contributors[0].login, "author");
        assert_eq!(fs::read_to_string(calls).unwrap().lines().count(), 3);
    }

    #[test]
    fn malformed_success_payload_does_not_become_empty_data() {
        let result = parse_chunk(br#"{"data":{}}"#, &["feature/a".into()], false, &options());
        assert!(matches!(result, Err(GithubError::Protocol { .. })));
        let gql = parse_chunk(
            br#"{"data":{"repository":{}},"errors":[{"message":"rate limit exceeded"}]}"#,
            &["feature/a".into()],
            false,
            &options(),
        );
        assert!(matches!(gql, Err(GithubError::RateLimit { .. })));
    }

    #[test]
    fn every_requested_alias_requires_an_explicit_nodes_array() {
        for repository in [
            serde_json::json!(null),
            serde_json::json!({}),
            serde_json::json!({"wt_0": null}),
            serde_json::json!({"wt_0": {}}),
            serde_json::json!({"wt_0": {"nodes": null}}),
            serde_json::json!({"wt_0": {"nodes": {}}}),
            // A complete first alias cannot certify an omitted second alias.
            serde_json::json!({"wt_0": {"nodes": []}}),
        ] {
            let bytes =
                serde_json::to_vec(&serde_json::json!({"data": {"repository": repository}}))
                    .unwrap();
            assert!(
                matches!(
                    parse_chunk(
                        &bytes,
                        &["feature/a".into(), "feature/b".into()],
                        false,
                        &options()
                    ),
                    Err(GithubError::Protocol(_))
                ),
                "accepted {repository}"
            );
        }
        let data = parse_chunk(
            br#"{"data":{"repository":{"wt_0":{"nodes":[]},"wt_1":{"nodes":[]}}}}"#,
            &["feature/a".into(), "feature/b".into()],
            false,
            &options(),
        )
        .unwrap();
        assert!(data.prs.is_empty());
    }

    #[test]
    fn malformed_pr_nodes_fail_the_batch_instead_of_certifying_absence() {
        let valid = serde_json::json!({
            "id": "PR_a", "number": 1, "url": "https://github.com/acme/app/pull/1",
            "headRefName": "feature/a", "headRefOid": "abc123", "baseRefName": "main",
            "state": "OPEN", "isDraft": false,
        });
        let mut invalid_nodes = vec![serde_json::json!(null), serde_json::json!({})];
        for field in [
            "id",
            "number",
            "url",
            "headRefName",
            "headRefOid",
            "baseRefName",
            "state",
            "isDraft",
        ] {
            let mut node = valid.clone();
            node.as_object_mut().unwrap().remove(field);
            invalid_nodes.push(node);
        }
        for (field, value) in [
            ("headRefName", serde_json::json!("feature/other")),
            ("state", serde_json::json!("UNKNOWN")),
            ("isDraft", serde_json::json!("false")),
            ("number", serde_json::json!(0)),
            ("headRefOid", serde_json::json!("")),
        ] {
            let mut node = valid.clone();
            node[field] = value;
            invalid_nodes.push(node);
        }
        for invalid in invalid_nodes {
            // Validate even an unselected node behind an otherwise valid OPEN PR.
            for nodes in [
                serde_json::json!([invalid]),
                serde_json::json!([valid, invalid]),
            ] {
                let bytes = serde_json::to_vec(
                    &serde_json::json!({"data": {"repository": {"wt_0": {"nodes": nodes}}}}),
                )
                .unwrap();
                assert!(
                    matches!(
                        parse_chunk(&bytes, &["feature/a".into()], false, &options()),
                        Err(GithubError::Protocol(_))
                    ),
                    "accepted {nodes}"
                );
            }
        }
        let bytes = serde_json::to_vec(
            &serde_json::json!({"data": {"repository": {"wt_0": {"nodes": [valid]}}}}),
        )
        .unwrap();
        assert_eq!(
            parse_chunk(&bytes, &["feature/a".into()], false, &options())
                .unwrap()
                .prs["feature/a"]
                .number,
            1
        );
    }

    #[test]
    fn checklist_bot_counts_live_findings_and_marks_old_head_stale() {
        let mut opts = options();
        opts.review_bot_mode = ReviewBotMode::Checklist;
        opts.review_bot_login = "review-bot".into();
        opts.review_bot_summary_markers = vec!["<!-- summary -->".into()];
        opts.review_bot_pending_marker = Some("<!-- pending -->".into());
        let pr = serde_json::json!({"headRefOid":"abcdef0123456789","commits":{"nodes":[{"commit":{"committedDate":"2026-10-04T00:00:00Z"}}]},"comments":{"nodes":[{"author":{"login":"review-bot[bot]"},"body":"<!-- summary -->\n- [ ] Fix this\n```md\n- [ ] example\n```","createdAt":"2026-10-01T00:00:00Z"}]}});
        let status = review_bot_status(&pr, "OPEN", &[], &opts);
        assert_eq!(status.state, "unresolved");
        assert_eq!(status.unresolved, 1);
        assert_eq!(status.stale, Some(true));
        assert_eq!(
            crate::count_unticked_review_boxes("- [ ] one\n~~~\n- [ ] ignored\n~~~\n  - [ ] two"),
            2
        );
    }

    fn checklist_options() -> GithubOptions {
        GithubOptions {
            review_bot_mode: ReviewBotMode::Checklist,
            review_bot_login: "review-bot".into(),
            review_bot_summary_markers: vec!["<!-- summary -->".into()],
            review_bot_pending_marker: Some("<!-- pending -->".into()),
            ..options()
        }
    }

    fn bot_comment(body: &str, created: &str, updated: &str) -> Value {
        serde_json::json!({"author": {"login": "review-bot[bot]"}, "body": body, "createdAt": created, "updatedAt": updated})
    }

    fn checklist_pr(comments: Vec<Value>) -> Value {
        serde_json::json!({
            "headRefOid": "abcdef0123456789",
            "commits": {"nodes": [{"commit": {"committedDate": "2026-10-05T00:00:00Z"}}]},
            "comments": {"nodes": comments}
        })
    }

    fn checklist_state(comments: Vec<Value>, contexts: &[Value]) -> (String, u32, Option<bool>) {
        let status = review_bot_status(
            &checklist_pr(comments),
            "OPEN",
            contexts,
            &checklist_options(),
        );
        (status.state, status.unresolved, status.stale)
    }

    #[test]
    fn a_checklist_bots_newest_summary_decides_whatever_order_github_lists_them() {
        let old = bot_comment(
            "<!-- summary -->\n- [ ] Fix this",
            "2026-10-01T00:00:00Z",
            "2026-10-01T00:00:00Z",
        );
        let new = bot_comment(
            "<!-- summary -->\n- [x] Fix this",
            "2026-10-06T00:00:00Z",
            "2026-10-06T00:00:00Z",
        );
        for comments in [
            vec![old.clone(), new.clone()],
            vec![new.clone(), old.clone()],
        ] {
            assert_eq!(
                checklist_state(comments, &[]),
                ("clean".into(), 0, Some(false))
            );
        }
        assert_eq!(checklist_state(vec![], &[]), ("none".into(), 0, None));
    }

    /// A pending marker newer than the summary's last edit means the bot is
    /// reviewing again; an older one, or any other bot comment, does not.
    #[test]
    fn a_checklist_bot_is_pending_only_after_its_newest_pending_marker() {
        let summary = bot_comment(
            "<!-- summary -->\n- [x] Fixed",
            "2026-10-06T00:00:00Z",
            "2026-10-07T00:00:00Z",
        );
        let ack = |at: &str| bot_comment("<!-- pending -->\nReviewing", at, at);
        let chatter = bot_comment(
            "Thanks for the update",
            "2026-10-08T00:00:00Z",
            "2026-10-08T00:00:00Z",
        );
        assert_eq!(
            checklist_state(vec![summary.clone(), ack("2026-10-08T00:00:00Z")], &[]).0,
            "pending"
        );
        assert_eq!(
            checklist_state(vec![ack("2026-10-06T12:00:00Z"), summary.clone()], &[]).0,
            "clean"
        );
        assert_eq!(
            checklist_state(vec![summary.clone(), chatter], &[]).0,
            "clean"
        );
        assert_eq!(
            checklist_state(
                vec![
                    ack("2026-10-06T12:00:00Z"),
                    summary.clone(),
                    ack("2026-10-08T00:00:00Z")
                ],
                &[]
            )
            .0,
            "pending"
        );
    }

    /// Only the bot's own check contexts say it is still running, whether
    /// they are check runs or commit statuses.
    #[test]
    fn a_checklist_bot_is_pending_while_its_own_context_runs() {
        let summary = bot_comment(
            "<!-- summary -->\n- [x] Fixed",
            "2026-10-06T00:00:00Z",
            "2026-10-06T00:00:00Z",
        );
        let run = |status: &str| serde_json::json!({"__typename": "CheckRun", "name": "CodeRabbit", "status": status});
        let commit_status = |state: &str| serde_json::json!({"__typename": "StatusContext", "context": "CodeRabbit", "state": state});
        let other =
            serde_json::json!({"__typename": "CheckRun", "name": "Tests", "status": "IN_PROGRESS"});
        let state = |contexts: &[Value]| checklist_state(vec![summary.clone()], contexts).0;
        assert_eq!(state(&[run("IN_PROGRESS")]), "pending");
        assert_eq!(state(&[commit_status("PENDING")]), "pending");
        assert_eq!(state(&[run("COMPLETED")]), "clean");
        assert_eq!(state(&[commit_status("SUCCESS")]), "clean");
        assert_eq!(state(&[other, run("COMPLETED")]), "clean");
    }

    /// A summary older than the head is stale unless it names the head or
    /// the bot reports a check context for it.
    #[test]
    fn a_checklist_summary_is_stale_only_when_nothing_ties_it_to_the_head() {
        let summary =
            |body: &str| bot_comment(body, "2026-10-01T00:00:00Z", "2026-10-01T00:00:00Z");
        assert_eq!(
            checklist_state(
                vec![summary("<!-- summary -->\nReviewed abcdef0\n- [x] ok")],
                &[]
            )
            .2,
            Some(false)
        );
        assert_eq!(
            checklist_state(vec![summary("<!-- summary -->\n- [x] ok")], &[]).2,
            Some(true)
        );
        let done = serde_json::json!({"__typename": "CheckRun", "name": "CodeRabbit", "status": "COMPLETED"});
        assert_eq!(
            checklist_state(vec![summary("<!-- summary -->\n- [x] ok")], &[done]).2,
            Some(false)
        );
    }

    /// A bot that reports through commit statuses is read like one that
    /// reports check runs.
    #[test]
    fn a_bot_commit_status_is_its_review_of_the_head() {
        let pr = serde_json::json!({"reviewThreads": {"nodes": []}});
        let status = |state: &str| serde_json::json!({"__typename": "StatusContext", "context": "CodeRabbit", "state": state, "createdAt": "2026-12-02T10:00:00Z"});
        let state = |s: &str| review_bot_status(&pr, "OPEN", &[status(s)], &options()).state;
        assert_eq!(state("PENDING"), "pending");
        assert_eq!(state("EXPECTED"), "pending");
        assert_eq!(state("SUCCESS"), "clean");
        assert_eq!(state("FAILURE"), "none");

        // A gate's failed status with an open finding is its review of this head.
        let gate = |s: &str| serde_json::json!({"__typename": "StatusContext", "context": "Gate", "state": s, "createdAt": "2026-12-02T10:00:00Z"});
        let open = serde_json::json!({"reviewThreads": {"nodes": [gate_thread(false)]}});
        let stale = |s: &str| review_bot_status(&open, "OPEN", &[gate(s)], &gate_options()).stale;
        assert_eq!(stale("FAILURE"), Some(false));
        assert_eq!(stale("SUCCESS"), Some(false));
        assert_eq!(stale("PENDING"), Some(true));
    }

    /// A re-requested reviewer whose last decisive review asked for changes
    /// is waited on again; other reviewers' requests still stand.
    #[test]
    fn a_changes_request_is_pending_once_its_reviewer_is_asked_again() {
        let pr = |requested: &[&str], reviews: Value| {
            let requests: Vec<_> = requested
                .iter()
                .map(|login| serde_json::json!({"requestedReviewer": {"__typename": "User", "login": login}}))
                .collect();
            serde_json::json!({
                "number": 7, "url": "https://example.test/pr/7", "headRefName": "feature/a", "state": "OPEN",
                "reviewDecision": "CHANGES_REQUESTED",
                "reviewRequests": {"nodes": requests},
                "reviews": {"nodes": reviews}
            })
        };
        let review = |login: &str, state: &str| serde_json::json!({"author": {"login": login}, "state": state, "body": ""});
        let decide = |requested: &[&str], reviews: Value| {
            parse_pr(&pr(requested, reviews), &options())
                .unwrap()
                .review
        };
        let alice_asked_for_changes = serde_json::json!([review("alice", "CHANGES_REQUESTED")]);
        assert_eq!(
            decide(&["alice"], alice_asked_for_changes.clone()),
            PrReview::Pending
        );
        assert_eq!(
            decide(&[], alice_asked_for_changes.clone()),
            PrReview::ChangesRequested
        );
        assert_eq!(
            decide(&["bob"], alice_asked_for_changes),
            PrReview::ChangesRequested
        );
        // Alice's newest decisive review approved; Bob's changes request stands.
        let reviews = serde_json::json!([
            review("bob", "CHANGES_REQUESTED"),
            review("alice", "CHANGES_REQUESTED"),
            review("alice", "APPROVED"),
            review("alice", "COMMENTED"),
        ]);
        assert_eq!(decide(&["alice"], reviews), PrReview::ChangesRequested);
    }

    #[test]
    fn only_human_comments_are_shown_newest_first() {
        let comment = |login: &str, typename: &str, body: &str, at: &str| serde_json::json!({"author": {"__typename": typename, "login": login}, "body": body, "createdAt": at});
        let pr = serde_json::json!({
            "comments": {"nodes": [
                comment("alice", "User", "first", "2026-10-01T00:00:00Z"),
                comment("github-actions", "Bot", "deploy preview", "2026-10-02T00:00:00Z"),
                comment("coderabbitai", "User", "summary", "2026-10-03T00:00:00Z"),
                comment("bob", "User", "  ", "2026-10-04T00:00:00Z"),
            ]},
            "reviews": {"nodes": [comment("bob", "User", "looks good", "2026-10-05T00:00:00Z")]}
        });
        let shown: Vec<_> = human_comments(&pr, "coderabbitai[bot]")
            .into_iter()
            .map(|c| (c.author, c.body))
            .collect();
        assert_eq!(
            shown,
            [
                ("bob".to_owned(), "looks good".to_owned()),
                ("alice".to_owned(), "first".to_owned())
            ]
        );
    }

    #[test]
    fn a_review_request_with_no_checks_yet_is_pending_where_the_repository_has_ci() {
        let node = |contexts: Value| {
            serde_json::json!({
                "number": 9, "url": "https://example.test/pr/9", "title": "Review me",
                "repository": {"nameWithOwner": "acme/app"},
                "commits": {"nodes": [{"commit": {"statusCheckRollup": {"contexts": {"nodes": contexts}}}}]}
            })
        };
        let passing = serde_json::json!([{"__typename": "CheckRun", "name": "Tests", "status": "COMPLETED", "conclusion": "SUCCESS", "startedAt": "2026-10-01T00:00:00Z"}]);
        let without_ci = GithubOptions {
            repo_has_ci: false,
            ..options()
        };
        let checks = |v: Value, o: &GithubOptions| parse_review_request(&v, o).unwrap().checks;
        assert_eq!(
            checks(node(serde_json::json!([])), &options()),
            PrChecks::Pending
        );
        assert_eq!(
            checks(node(serde_json::json!([])), &without_ci),
            PrChecks::None
        );
        assert_eq!(checks(node(passing), &options()), PrChecks::Pass);
    }

    #[test]
    fn a_full_page_of_queue_entries_is_not_the_whole_queue() {
        let chunk = |entries: usize, with_queue: bool| {
            let nodes: Vec<_> = (0..entries)
                .map(|n| {
                    serde_json::json!({
                        "state": "QUEUED", "position": n, "enqueuedAt": "2026-10-09T00:00:00Z",
                        "pullRequest": {"headRefName": format!("feature/{n}")}
                    })
                })
                .collect();
            let body = serde_json::json!({"data": {"repository": {
                "wt_0": {"nodes": []},
                "mergeQueue": {"entries": {"nodes": nodes}}
            }}});
            parse_chunk(
                body.to_string().as_bytes(),
                &["feature/a".into()],
                with_queue,
                &options(),
            )
            .unwrap()
        };
        let short = chunk(MERGE_QUEUE_PAGE - 1, true);
        assert_eq!(short.merge_queue.len(), MERGE_QUEUE_PAGE - 1);
        assert!(short.merge_queue_complete);
        assert!(!chunk(MERGE_QUEUE_PAGE, true).merge_queue_complete);
        // A chunk that did not ask for the queue says nothing about it.
        assert!(!chunk(0, false).merge_queue_complete);
        // A base branch without a merge queue has nothing queued.
        let none = parse_chunk(
            br#"{"data":{"repository":{"wt_0":{"nodes":[]},"mergeQueue":null}}}"#,
            &["feature/a".into()],
            true,
            &options(),
        )
        .unwrap();
        assert!(none.merge_queue_complete);
        let (query, _) = build_query(&["feature/a".into()], true, "owner", "repo", "main", 30);
        assert!(query.contains(&format!("entries(first:{MERGE_QUEUE_PAGE})")));
    }

    #[test]
    fn branch_names_are_variables_and_only_queue_chunk_needs_queue() {
        let branch = "feature/$staging".to_owned();
        let (with_queue, vars) = build_query(
            std::slice::from_ref(&branch),
            true,
            "owner",
            "repo",
            "release",
            30,
        );
        assert_eq!(
            with_queue.matches('{').count(),
            with_queue.matches('}').count()
        );
        assert!(with_queue.contains("mergeQueue(branch:$mergeQueueBranch)"));
        assert!(!with_queue.contains(&branch));
        assert!(
            vars.iter()
                .any(|(key, value)| key == "b0" && value == &branch)
        );
        let (without_queue, _) = build_query(&[branch], false, "owner", "repo", "release", 10);
        assert_eq!(
            without_queue.matches('{').count(),
            without_queue.matches('}').count()
        );
        assert!(!without_queue.contains("mergeQueue("));
    }

    #[test]
    fn review_request_query_is_complete() {
        let query = review_requests_query();
        assert!(query.starts_with("query "));
        assert_eq!(query.matches('{').count(), query.matches('}').count());
    }

    #[tokio::test]
    async fn string_graphql_variables_use_untyped_gh_fields() {
        let dir = tempdir().unwrap();
        let fixture = dir.path().join("response.json");
        fs::write(
            &fixture,
            r#"{"data":{"repository":{"wt_0":{"nodes":[]},"wt_1":{"nodes":[]},"wt_2":{"nodes":[]}}}}"#,
        )
        .unwrap();
        let args_file = dir.path().join("args.txt");
        let script = dir.path().join("fake-gh");
        fs::write(
            &script,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\ncat '{}'\n",
                args_file.display(),
                fixture.display()
            ),
        )
        .unwrap();
        let mut permissions = fs::metadata(&script).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&script, permissions).unwrap();
        let client = GithubClient::new(ProcessRunner::default(), dir.path().to_owned(), options())
            .with_gh_program(script)
            .with_repository(RepoSlug::parse("acme/app").unwrap());
        let branches = ["false", "2026", "@me"].map(str::to_owned);
        client
            .fetch_worktrees(&branches, &CancellationToken::new())
            .await
            .unwrap();

        let args = fs::read_to_string(args_file).unwrap();
        let args: Vec<_> = args.lines().collect();
        assert!(args.windows(2).any(|pair| pair == ["-f", "b0=false"]));
        assert!(args.windows(2).any(|pair| pair == ["-f", "b1=2026"]));
        assert!(args.windows(2).any(|pair| pair == ["-f", "b2=@me"]));
        assert!(!args.contains(&"-F"));
    }

    #[tokio::test]
    async fn failed_queue_probe_never_falls_back_to_classic_arm() {
        let dir = tempdir().unwrap();
        let fixture = dir.path().join("response.json");
        fs::write(
            &fixture,
            r#"{"data":{"repository":{"mergeQueue":null}},"errors":[{"message":"rate limit exceeded"}]}"#,
        )
        .unwrap();
        let calls = dir.path().join("calls.txt");
        let script = dir.path().join("fake-gh");
        fs::write(
            &script,
            format!(
                "#!/bin/sh\necho call >> '{}'\ncat '{}'\n",
                calls.display(),
                fixture.display()
            ),
        )
        .unwrap();
        let mut permissions = fs::metadata(&script).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&script, permissions).unwrap();
        let client = GithubClient::new(ProcessRunner::default(), dir.path().to_owned(), options())
            .with_gh_program(script)
            .with_repository(RepoSlug::parse("acme/app").unwrap());
        let result = client
            .arm_auto_merge(
                &PrMergeTarget {
                    id: "PR_node".into(),
                    number: 42,
                    base_ref_name: "release".into(),
                    head_ref_oid: "deadbeef".into(),
                    landing: MergeLanding::default(),
                },
                &CancellationToken::new(),
            )
            .await;
        assert!(!result.is_ok());
        assert!(
            result
                .error
                .unwrap()
                .contains("refusing to arm classic auto-merge")
        );
        assert_eq!(fs::read_to_string(calls).unwrap().lines().count(), 1);
    }

    /// Exercise the wire contract with the real process runner. The fake gh
    /// sends one pending submission, one pending GET, then a terminal result.
    async fn async_merge_fixture(
        terminal: &str,
        wrong_head: bool,
        submission_code: u16,
    ) -> (GhActionResult, String) {
        merge_rejection_fixture(terminal, wrong_head, submission_code, false).await
    }

    async fn merge_rejection_fixture(
        terminal: &str,
        wrong_head: bool,
        submission_code: u16,
        classic_fails: bool,
    ) -> (GhActionResult, String) {
        let dir = tempdir().unwrap();
        let uuid = "01234567-89ab-cdef-0123-456789abcdef";
        let pending = |code, head| {
            format!(
                "HTTP/2 {code}\r\n\r\n{}",
                serde_json::json!({
                    "status":"pending", "details":{"message":"pending", "uuid":uuid,
                    "expected_head_sha":head,"merge_action":"merge_queue","merge_method":"default","bypass_rules":false}
                })
            )
        };
        fs::write(
            dir.path().join("submit"),
            if submission_code == 400 {
                terminal.to_owned()
            } else {
                pending(submission_code, "deadbeef")
            },
        )
        .unwrap();
        fs::write(
            dir.path().join("poll"),
            pending(200, if wrong_head { "other" } else { "deadbeef" }),
        )
        .unwrap();
        fs::write(dir.path().join("terminal"), terminal).unwrap();
        if classic_fails {
            fs::write(dir.path().join("classic-fails"), "").unwrap();
        }
        let script = dir.path().join("fake-gh");
        fs::write(
            &script,
            r#"#!/bin/sh
printf '%s\n' "$*" >> calls
case "$*" in
  *'query=query('* ) printf '%s' '{"data":{"repository":{"mergeQueue":{"id":"MQ"}}}}' ;;
  *'--method PUT'* ) cat submit; if head -1 submit | grep -Eq '400|409'; then exit 1; fi ;;
  *'--method GET'* )
    if test -f polled; then cat terminal; else touch polled; cat poll; fi ;;
  *'enablePullRequestAutoMerge'* )
    if test -f classic-fails; then echo 'required checks have not reported' >&2; exit 1; fi
    printf '%s' '{"data":{"enablePullRequestAutoMerge":{"pullRequest":{"number":42}}}}' ;;
  * ) exit 99 ;;
esac
"#,
        )
        .unwrap();
        let mut permissions = fs::metadata(&script).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&script, permissions).unwrap();
        let client = GithubClient::new(ProcessRunner::default(), dir.path().to_owned(), options())
            .with_gh_program(script)
            .with_repository(RepoSlug::parse("acme/app").unwrap());
        let result = client
            .arm_auto_merge(
                &PrMergeTarget {
                    id: "PR_node".into(),
                    number: 42,
                    base_ref_name: "release".into(),
                    head_ref_oid: "deadbeef".into(),
                    landing: MergeLanding::default(),
                },
                &CancellationToken::new(),
            )
            .await;
        (
            result,
            fs::read_to_string(dir.path().join("calls")).unwrap(),
        )
    }

    const RELEASE_BELOW: &str = r#"{"number":5,"head":{"ref":"staging"},"base":{"ref":"main"}},{"number":6,"head":{"ref":"m/a"},"base":{"ref":"staging"}}"#;
    const CLEAN_BELOW: &str = r#"{"number":6,"head":{"ref":"m/a"},"base":{"ref":"staging"}}"#;

    /// A fake gh whose PR #42 tops GitHub stack #7 on `stack_base`, above
    /// `below`, for a worktree landing on `lands_on` (trunks staging, main).
    async fn stack_fixture(
        stack_base: &str,
        below: &str,
        lands_on: &str,
        classic_error: Option<&str>,
    ) -> (GhActionResult, String) {
        let dir = tempdir().unwrap();
        let script = dir.path().join("fake-gh");
        let classic = match classic_error {
            Some(error) => format!("echo '{error}' >&2; exit 1"),
            None => "printf '%s' '{\"data\":{\"enablePullRequestAutoMerge\":{\"pullRequest\":{\"number\":42}}}}'".into(),
        };
        fs::write(
            &script,
            format!(
                r#"#!/bin/sh
printf '%s\n' "$*" >> calls
case "$*" in
  *'repos/acme/app/pulls/42'* ) printf '%s' '{{"number":42,"stack":{{"id":1,"number":7,"position":3,"size":3,"base":{{"ref":"{stack_base}"}}}}}}' ;;
  *'repos/acme/app/stacks/7'* ) printf '%s' '{{"pull_requests":[{below},{{"number":42,"head":{{"ref":"m/b"}},"base":{{"ref":"m/a"}}}}]}}' ;;
  *'query=query('* ) printf '%s' '{{"data":{{"repository":{{"mergeQueue":null}}}}}}' ;;
  *'enablePullRequestAutoMerge'* ) {classic} ;;
  * ) exit 99 ;;
esac
"#
            ),
        )
        .unwrap();
        let mut permissions = fs::metadata(&script).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&script, permissions).unwrap();
        let client = GithubClient::new(ProcessRunner::default(), dir.path().to_owned(), options())
            .with_gh_program(script)
            .with_repository(RepoSlug::parse("acme/app").unwrap());
        let result = client
            .enable_auto_merge(
                &PrMergeTarget {
                    id: "PR_node".into(),
                    number: 42,
                    base_ref_name: "m/a".into(),
                    head_ref_oid: "deadbeef".into(),
                    landing: MergeLanding {
                        lands_on: lands_on.into(),
                        trunks: vec!["staging".into(), "main".into()],
                    },
                },
                &CancellationToken::new(),
            )
            .await;
        let calls = fs::read_to_string(dir.path().join("calls")).unwrap_or_default();
        (result, calls)
    }

    fn wrote_nothing(calls: &str) -> bool {
        !calls.contains("mergeQueue")
            && !calls.contains("enablePullRequestAutoMerge")
            && !calls.contains("merge-async")
    }

    #[tokio::test]
    async fn a_stack_based_on_another_trunk_is_refused_before_any_merge_write() {
        let (result, calls) = stack_fixture("main", CLEAN_BELOW, "staging", None).await;
        assert!(!result.ok && !result.ambiguous, "{result:?}");
        let error = result.error.unwrap();
        assert!(
            error.contains("based on main, but this worktree lands on staging"),
            "{error}"
        );
        assert!(
            error.contains("do not merge it through the merge API"),
            "{error}"
        );
        assert!(wrote_nothing(&calls), "{calls}");
    }

    #[tokio::test]
    async fn a_release_pr_below_is_refused_even_when_the_stack_base_matches() {
        // The incident shape, and a hotfix row that lands on main.
        for (stack_base, lands_on) in [("main", "staging"), ("main", "main")] {
            let (result, calls) = stack_fixture(stack_base, RELEASE_BELOW, lands_on, None).await;
            let error = result.error.unwrap();
            assert!(error.contains("#5 (staging → main) is below it"), "{error}");
            assert!(
                error.contains("below it: #5 (staging → main), #6 (m/a → staging)"),
                "{error}"
            );
            assert!(wrote_nothing(&calls), "{calls}");
        }
    }

    #[tokio::test]
    async fn a_clean_stack_on_the_landing_trunk_arms_and_explains_githubs_stacked_refusal() {
        let (result, _) = stack_fixture("staging", CLEAN_BELOW, "staging", None).await;
        assert!(result.ok, "{result:?}");
        // A chain ending at a parent wt no longer has lands on the trunk.
        let (result, _) = stack_fixture("staging", CLEAN_BELOW, "m/merged-parent", None).await;
        assert!(result.ok, "{result:?}");

        let (result, _) = stack_fixture(
            "staging",
            CLEAN_BELOW,
            "staging",
            Some("Auto-merge is not supported for stacked pull requests"),
        )
        .await;
        let error = result.error.unwrap();
        assert!(
            error.contains("#42 is in GitHub stack #7 on staging (below it: #6"),
            "{error}"
        );
        assert!(error.contains("Dissolve the stack"), "{error}");
    }

    #[tokio::test]
    async fn an_unreadable_stack_refuses_and_keeps_transient_failures_retryable() {
        let dir = tempdir().unwrap();
        let script = dir.path().join("fake-gh");
        fs::write(
            &script,
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> calls\necho 'HTTP 502: Bad Gateway' >&2\nexit 1\n",
        )
        .unwrap();
        let mut permissions = fs::metadata(&script).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&script, permissions).unwrap();
        let client = GithubClient::new(ProcessRunner::default(), dir.path().to_owned(), options())
            .with_gh_program(script)
            .with_repository(RepoSlug::parse("acme/app").unwrap());
        let result = client
            .enable_auto_merge(
                &PrMergeTarget {
                    id: "PR_node".into(),
                    number: 42,
                    base_ref_name: "staging".into(),
                    head_ref_oid: "deadbeef".into(),
                    landing: MergeLanding::default(),
                },
                &CancellationToken::new(),
            )
            .await;
        assert!(!result.ok && !result.ambiguous, "{result:?}");
        assert!(
            result
                .error
                .unwrap()
                .contains("cannot tell whether #42 is in a GitHub stack")
        );
        let calls = fs::read_to_string(dir.path().join("calls")).unwrap();
        assert!(wrote_nothing(&calls), "{calls}");
    }

    #[tokio::test]
    async fn terminal_queue_rejections_arm_identically_before_or_after_polling() {
        for classic_fails in [false, true] {
            for submission_code in [400, 202] {
                let terminal_code = if submission_code == 400 { 400 } else { 200 };
                let terminal = format!(
                    "HTTP/2 {terminal_code}\n\n{{\"status\":\"failed\",\"details\":{{\"message\":\"Required status check CI is pending\"}}}}"
                );
                let (result, calls) =
                    merge_rejection_fixture(&terminal, false, submission_code, classic_fails).await;
                assert_eq!(result.ok, !classic_fails, "{result:?}");
                assert!(!result.ambiguous);
                assert_eq!(result.retryable == Some(true), classic_fails);
                assert_eq!(calls.matches("enablePullRequestAutoMerge").count(), 1);
                // The classic arm is pinned to the head the user saw.
                assert_eq!(calls.matches("expectedHeadOid=deadbeef").count(), 1);
                assert_eq!(calls.matches("--method PUT").count(), 1);
                assert_eq!(
                    calls.matches("--method GET").count(),
                    if submission_code == 400 { 0 } else { 2 }
                );
            }
        }
    }

    #[tokio::test]
    async fn async_merge_polls_http_200_pending_until_enqueued_without_resubmitting() {
        let (result, calls) = async_merge_fixture(
            "HTTP/2 200\n\n{\"status\":\"enqueued\",\"details\":{\"message\":\"added\"}}",
            false,
            202,
        )
        .await;
        assert!(result.ok, "{result:?}");
        assert_eq!(calls.matches("--method PUT").count(), 1);
        assert_eq!(calls.matches("--method GET").count(), 2);
    }

    #[tokio::test]
    async fn async_merge_existing_matching_request_is_polled_despite_gh_conflict_exit() {
        let (result, calls) = async_merge_fixture(
            "HTTP/2 200\n\n{\"status\":\"enqueued\",\"details\":{\"message\":\"added\"}}",
            false,
            409,
        )
        .await;
        assert!(result.ok, "{result:?}");
        assert_eq!(calls.matches("--method PUT").count(), 1);
        assert_eq!(calls.matches("--method GET").count(), 2);
    }

    #[tokio::test]
    async fn async_merge_malformed_submission_is_unknown_without_a_fallback_write() {
        let (result, calls) = async_merge_fixture("unused", false, 200).await;
        assert!(result.ambiguous);
        assert_ne!(result.retryable, Some(true));
        assert_eq!(calls.lines().count(), 2); // queue probe and the one submission
    }

    #[tokio::test]
    async fn async_merge_polled_failure_is_definitive_without_resubmitting() {
        let (result, calls) = async_merge_fixture(
            "HTTP/2 200\n\n{\"status\":\"failed\",\"details\":{\"message\":\"head changed\"}}",
            false,
            202,
        )
        .await;
        assert!(!result.ok);
        assert!(!result.ambiguous);
        assert_ne!(result.retryable, Some(true));
        assert_eq!(result.error.as_deref(), Some("head changed"));
        assert_eq!(calls.matches("--method PUT").count(), 1);
        assert_eq!(calls.matches("--method GET").count(), 2);
    }

    #[tokio::test]
    async fn async_merge_mismatched_or_unreadable_poll_remains_ambiguous() {
        for wrong_head in [true, false] {
            let (result, calls) = async_merge_fixture("broken response", wrong_head, 202).await;
            assert!(!result.ok);
            assert!(result.ambiguous);
            assert_ne!(result.retryable, Some(true));
            assert!(!calls.contains("enablePullRequestAutoMerge"));
            assert_eq!(calls.matches("--method PUT").count(), 1);
            assert_eq!(
                calls.matches("--method GET").count(),
                if wrong_head { 1 } else { 2 }
            );
        }
    }

    #[test]
    fn merge_queue_probe_distinguishes_absence_from_unknown() {
        assert_eq!(
            parse_merge_queue_probe(br#"{"data":{"repository":{"mergeQueue":null}}}"#),
            Ok(None)
        );
        assert_eq!(
            parse_merge_queue_probe(br#"{"data":{"repository":{"mergeQueue":{"id":"MQ_1"}}}}"#),
            Ok(Some("MQ_1".into()))
        );
        assert!(parse_merge_queue_probe(br#"{"data":{"repository":{}}}"#).is_err());
        assert!(parse_merge_queue_probe(
            br#"{"data":{"repository":{"mergeQueue":null}},"errors":[{"message":"not authorized"}]}"#
        )
        .is_err());
    }

    #[test]
    fn queued_pull_requests_need_an_answer_for_every_id() {
        let ids = ["PR_a".to_owned(), "PR_b".to_owned()];
        let queued = parse_queued_pull_requests(
            br#"{"data":{"nodes":[{"id":"PR_a","mergeQueueEntry":{"id":"Q"}},{"id":"PR_b","mergeQueueEntry":null}]}}"#,
            &ids,
        )
        .unwrap();
        assert_eq!(queued.into_iter().collect::<Vec<_>>(), ["PR_a"]);
        for partial in [
            br#"{"data":{"nodes":[{"id":"PR_a","mergeQueueEntry":null},null]}}"#.as_slice(),
            br#"{"data":{"nodes":[{"id":"PR_a","mergeQueueEntry":null},{"id":"PR_b"}]}}"#,
            br#"{"data":{"nodes":[{"id":"PR_a","mergeQueueEntry":null},{"id":"PR_b","mergeQueueEntry":null}]},"errors":[{"message":"partial"}]}"#,
        ] {
            assert!(parse_queued_pull_requests(partial, &ids).is_err());
        }
    }

    #[test]
    fn merge_arm_probe_requires_a_complete_error_free_pr_state() {
        assert_eq!(
            parse_merge_arm_probe(
                br#"{"data":{"node":{"mergeQueueEntry":null,"autoMergeRequest":null}}}"#
            ),
            Ok("none")
        );
        assert_eq!(
            parse_merge_arm_probe(
                br#"{"data":{"node":{"mergeQueueEntry":{"id":"Q"},"autoMergeRequest":null}}}"#
            ),
            Ok("queue")
        );
        assert!(parse_merge_arm_probe(br#"{"data":{"node":{}}}"#).is_err());
        assert!(parse_merge_arm_probe(
            br#"{"data":{"node":{"mergeQueueEntry":null,"autoMergeRequest":null}},"errors":[{"message":"partial result"}]}"#
        )
        .is_err());
    }

    #[test]
    fn pull_request_outcomes_skip_unknown_numbers_and_fail_closed_otherwise() {
        assert_eq!(
            pr_outcomes_query(&[7, 12]),
            "query($owner: String!, $name: String!) { repository(owner: $owner, name: $name) { p7: pullRequest(number: 7) { state mergeCommit { oid } } p12: pullRequest(number: 12) { state mergeCommit { oid } } } }"
        );
        let reply = serde_json::json!({
            "data": {"repository": {
                "p7": {"state": "MERGED", "mergeCommit": {"oid": "abc"}},
                "p12": {"state": "OPEN", "mergeCommit": null},
                "p99": null,
            }},
            "errors": [{"type": "NOT_FOUND", "path": ["repository", "p99"], "message": "no such PR"}],
        });
        let outcomes = parse_pr_outcomes(reply.to_string().as_bytes(), &[7, 12, 99]).unwrap();
        assert_eq!(outcomes.len(), 2);
        assert_eq!(outcomes[&7].merge_commit_oid.as_deref(), Some("abc"));
        assert_eq!(
            (
                outcomes[&12].state.as_str(),
                &outcomes[&12].merge_commit_oid
            ),
            ("OPEN", &None)
        );
        for broken in [
            serde_json::json!({"data": {"repository": {"p7": null}}, "errors": [{"type": "RATE_LIMITED", "message": "slow down"}]}),
            serde_json::json!({"data": null}),
            serde_json::json!({"data": {"repository": {"p7": {"mergeCommit": null}}}}),
        ] {
            assert!(parse_pr_outcomes(broken.to_string().as_bytes(), &[7]).is_err());
        }
    }
}
