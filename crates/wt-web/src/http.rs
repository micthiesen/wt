//! The HTTPS server and its few routes. Every route that shows or changes
//! anything takes a [`WebDevice`] from [`signed_in`]; the rest are the page's
//! own files and the exchange of a code for a credential.

use std::{
    collections::HashMap,
    net::IpAddr,
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};

use axum::{
    Extension, Router,
    body::{Body, Bytes},
    extract::{Path, Request, State},
    http::{
        HeaderMap, HeaderValue, StatusCode, Uri,
        header::{self, HeaderName},
    },
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use futures_util::StreamExt as _;
use hyper::server::conn::http1;
use hyper_util::{
    rt::{TokioIo, TokioTimer},
    service::TowerToHyperService,
};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::{
    net::{TcpListener, TcpStream},
    sync::{Semaphore, mpsc},
    task::JoinSet,
};
use tokio_rustls::TlsAcceptor;
use tokio_util::sync::CancellationToken;
use wt_harness::claude_conversation::Item;
use wt_store::{
    WEB_DEVICE_IDLE_MS, WebAccept, WebDevice, WebMessage, WebMessageState as MessageState,
};

use crate::{
    auth,
    hub::{Hub, View},
};

const CONNECTIONS: usize = 128;
/// Of those, how many one address may hold, so that no stranger on the
/// network keeps the phone out. A reverse proxy named in `allow` carries every
/// phone and is not held to it.
const CONNECTIONS_EACH: usize = 24;
const HANDSHAKE: Duration = Duration::from_secs(10);
const HEADERS: Duration = Duration::from_secs(20);
/// Reading a request's body. The page gives its longest message 65 s.
const BODY: Duration = Duration::from_secs(90);
const BODY_BYTES: usize = 512 * 1024;
/// The longest message taken, in characters. Far past anything typed, and
/// small enough for every way into a session.
const TEXT_MAX: usize = 100_000;
/// A reverse proxy drops a stream that is silent for a minute (nginx's
/// `proxy_read_timeout`), and the page takes silence for a lost connection.
const HEARTBEAT: Duration = Duration::from_secs(15);
/// How long a phone may leave a frame unread before its stream ends.
const FRAME_WRITE: Duration = Duration::from_secs(30);
/// How often an open stream checks that its phone is still signed in.
const RECHECK: Duration = Duration::from_secs(2);
/// Items sent when a page opens, and with each step back.
const PAGE: usize = 150;
/// Settled messages sent along, so the page can clear what it still holds.
const SETTLED_SENT: usize = 40;

/// `__Host-` binds it to one host over HTTPS: no other host can set it.
const COOKIE: &str = "__Host-wt";
/// The page sends it with every request. Another site cannot, without a
/// preflight that nothing here answers.
const PAGE_HEADER: HeaderName = HeaderName::from_static("x-wt");

const CSP: &str = "default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self'; \
     connect-src 'self'; manifest-src 'self'; worker-src 'self'; base-uri 'none'; \
     form-action 'none'; frame-ancestors 'none'; require-trusted-types-for 'script'; \
     trusted-types wt";

/// The page's files: path, type, contents. `BUILD` in a text is filled in.
const FILES: [(&str, &str, &[u8]); 10] = [
    (
        "/",
        "text/html; charset=utf-8",
        include_bytes!("../assets/index.html"),
    ),
    (
        "/app.js",
        "text/javascript; charset=utf-8",
        include_bytes!("../assets/app.js"),
    ),
    (
        "/md.js",
        "text/javascript; charset=utf-8",
        include_bytes!("../assets/md.js"),
    ),
    (
        "/sw.js",
        "text/javascript; charset=utf-8",
        include_bytes!("../assets/sw.js"),
    ),
    (
        "/app.css",
        "text/css; charset=utf-8",
        include_bytes!("../assets/app.css"),
    ),
    (
        "/manifest.webmanifest",
        "application/manifest+json",
        include_bytes!("../assets/manifest.webmanifest"),
    ),
    (
        "/icon-180.png",
        "image/png",
        include_bytes!("../assets/icon-180.png"),
    ),
    (
        "/icon-192.png",
        "image/png",
        include_bytes!("../assets/icon-192.png"),
    ),
    (
        "/icon-512.png",
        "image/png",
        include_bytes!("../assets/icon-512.png"),
    ),
    (
        "/icon-maskable-512.png",
        "image/png",
        include_bytes!("../assets/icon-maskable-512.png"),
    ),
];

/// Stands in the page's files for the hash of them all.
const BUILD: &str = "__BUILD__";

/// The page's port, held by one process at a time.
pub struct Listener {
    tcp: TcpListener,
    tls: TlsAcceptor,
}

/// Take the port, waiting while another process holds it. `None` when the
/// page cannot be served or the wait was cancelled.
pub async fn listen(hub: &Hub, token: &CancellationToken) -> Option<Listener> {
    let web = &hub.context.config.web;
    let state_db = hub.context.config.paths.state_db.clone();
    let tls = match tokio::task::spawn_blocking(move || crate::tls::config(&state_db)).await {
        Ok(Ok(tls)) => TlsAcceptor::from(tls),
        Ok(Err(error)) => {
            tracing::error!(error = %format!("{error:#}"), "the phone page has no certificate and is off");
            return None;
        }
        Err(_) => return None,
    };
    // Another process may hold the port for a while: the wt this one
    // replaces, for one.
    let mut told = false;
    let tcp = loop {
        match TcpListener::bind((web.host, web.port)).await {
            Ok(listener) => break listener,
            Err(error) => {
                if !std::mem::replace(&mut told, true) {
                    tracing::warn!(port = web.port, %error, "the phone page cannot listen yet");
                }
                tokio::select! {
                    () = token.cancelled() => return None,
                    () = tokio::time::sleep(Duration::from_secs(5)) => {}
                }
            }
        }
    };
    tracing::info!(port = web.port, "the phone page is on");
    Some(Listener { tcp, tls })
}

pub async fn serve(hub: Arc<Hub>, listener: Listener, token: CancellationToken) {
    let web = &hub.context.config.web;
    let app = router(hub.clone(), token.clone());
    let slots = Arc::new(Semaphore::new(CONNECTIONS));
    let mut connections = JoinSet::new();
    let peers = Peers::default();
    loop {
        let accepted = tokio::select! {
            () = token.cancelled() => break,
            accepted = listener.tcp.accept() => accepted,
        };
        while connections.try_join_next().is_some() {}
        let Ok((stream, peer)) = accepted else {
            tokio::time::sleep(Duration::from_millis(100)).await;
            continue;
        };
        if !may_connect(&web.allow, peer.ip()) {
            continue;
        }
        let trusted = peer.ip().to_canonical().is_loopback() || !web.allow.is_empty();
        let Some(place) = peers.enter(
            peer.ip(),
            if trusted {
                CONNECTIONS
            } else {
                CONNECTIONS_EACH
            },
        ) else {
            continue;
        };
        let Ok(slot) = slots.clone().try_acquire_owned() else {
            continue;
        };
        let (tls, app) = (listener.tls.clone(), app.clone());
        connections.spawn(async move {
            let _held = (slot, place);
            connection(tls, app, stream).await;
        });
    }
    connections.shutdown().await;
}

/// How many connections each address holds.
#[derive(Clone, Default)]
struct Peers(Arc<Mutex<HashMap<IpAddr, usize>>>);

struct Place(Peers, IpAddr);

impl Peers {
    fn counts(&self) -> std::sync::MutexGuard<'_, HashMap<IpAddr, usize>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn enter(&self, peer: IpAddr, most: usize) -> Option<Place> {
        let mut counts = self.counts();
        let held = counts.entry(peer).or_default();
        if *held >= most {
            return None;
        }
        *held += 1;
        Some(Place(self.clone(), peer))
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        let mut counts = self.0.counts();
        if let Some(held) = counts.get_mut(&self.1) {
            *held -= 1;
            if *held == 0 {
                counts.remove(&self.1);
            }
        }
    }
}

fn may_connect(allow: &[IpAddr], peer: IpAddr) -> bool {
    let peer = peer.to_canonical();
    allow.is_empty() || peer.is_loopback() || allow.contains(&peer)
}

async fn connection(tls: TlsAcceptor, app: Router, stream: TcpStream) {
    let _ = stream.set_nodelay(true);
    let Ok(Ok(stream)) = tokio::time::timeout(HANDSHAKE, tls.accept(stream)).await else {
        return;
    };
    let mut builder = http1::Builder::new();
    builder
        .timer(TokioTimer::new())
        .header_read_timeout(Some(HEADERS))
        .max_headers(64)
        .max_header_size(16 * 1024);
    // Its errors are phones that went away.
    let _ = builder
        .serve_connection(TokioIo::new(stream), TowerToHyperService::new(app))
        .await;
}

#[derive(Clone)]
struct App {
    hub: Arc<Hub>,
    token: CancellationToken,
    /// A hash of the page's files: its cache's name and their tag.
    build: Arc<str>,
}

fn router(hub: Arc<Hub>, token: CancellationToken) -> Router {
    let files: Vec<u8> = FILES
        .iter()
        .flat_map(|(_, _, contents)| contents.iter().copied())
        .collect();
    let app = App {
        hub,
        token,
        build: auth::digest(&String::from_utf8_lossy(&files))[..16].into(),
    };
    let private = Router::new()
        .route("/api/stream", get(stream))
        .route("/api/older", get(older))
        .route("/api/messages", post(send))
        .route("/api/messages/{id}/cancel", post(cancel))
        .route("/api/messages/{id}/dismiss", post(dismiss))
        .route("/api/sign-out", post(sign_out))
        .layer(middleware::from_fn_with_state(app.clone(), signed_in));
    Router::new()
        .route("/api/pair", post(pair))
        .merge(private)
        // Outside `signed_in` and `pair`: neither runs for a request that
        // another site made.
        .layer(middleware::from_fn(from_the_page))
        .fallback(file)
        .layer(middleware::from_fn(with_headers))
        .with_state(app)
}

async fn with_headers(request: Request, next: Next) -> Response {
    let mut response = next.run(request).await;
    let headers = response.headers_mut();
    for (name, value) in [
        (header::CONTENT_SECURITY_POLICY, CSP),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        (header::REFERRER_POLICY, "no-referrer"),
        (header::X_FRAME_OPTIONS, "DENY"),
        (
            HeaderName::from_static("cross-origin-opener-policy"),
            "same-origin",
        ),
        (
            HeaderName::from_static("cross-origin-resource-policy"),
            "same-origin",
        ),
    ] {
        headers.insert(name, HeaderValue::from_static(value));
    }
    headers
        .entry(header::CACHE_CONTROL)
        .or_insert(HeaderValue::from_static("no-store"));
    response
}

async fn file(State(app): State<App>, request: Request) -> Response {
    let path = request.uri().path();
    let tag = format!("\"{}\"", app.build);
    let headers = |kind: &'static str| {
        [
            (header::CONTENT_TYPE, kind.to_owned()),
            // Asked for again each time, so an update shows at once.
            (header::CACHE_CONTROL, "no-cache".to_owned()),
            (header::ETAG, tag.clone()),
        ]
    };
    let Some((_, kind, contents)) = FILES.iter().find(|(file, _, _)| *file == path) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if request
        .headers()
        .get(header::IF_NONE_MATCH)
        .is_some_and(|held| held.as_bytes() == tag.as_bytes())
    {
        return (StatusCode::NOT_MODIFIED, headers(kind)).into_response();
    }
    match std::str::from_utf8(contents) {
        Ok(text) => (headers(kind), text.replace(BUILD, &app.build)).into_response(),
        Err(_) => (headers(kind), *contents).into_response(),
    }
}

/// What a browser says about where a request comes from must be this page.
fn is_from_the_page(headers: &HeaderMap) -> bool {
    let text = |name: &HeaderName| headers.get(name).and_then(|value| value.to_str().ok());
    if headers.get(&PAGE_HEADER).is_none() {
        return false;
    }
    if headers.contains_key("sec-fetch-site")
        && text(&HeaderName::from_static("sec-fetch-site")) != Some("same-origin")
    {
        return false;
    }
    if !headers.contains_key(header::ORIGIN) {
        return true;
    }
    // A reverse proxy may pass the host on without its port.
    let host = |text: &str| {
        text.parse::<Uri>()
            .ok()
            .and_then(|uri| uri.host().map(str::to_ascii_lowercase))
    };
    match (
        text(&header::ORIGIN).and_then(host),
        text(&header::HOST).and_then(host),
    ) {
        (Some(origin), Some(here)) => origin == here,
        _ => false,
    }
}

async fn from_the_page(request: Request, next: Next) -> Response {
    if is_from_the_page(request.headers()) {
        next.run(request).await
    } else {
        StatusCode::FORBIDDEN.into_response()
    }
}

/// The credential a request carries, hashed.
#[derive(Clone)]
struct Credential(String);

fn token(headers: &HeaderMap) -> Option<&str> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|cookies| cookies.to_str().ok())
        .flat_map(|cookies| cookies.split(';'))
        .find_map(|cookie| cookie.trim().strip_prefix(COOKIE)?.strip_prefix('='))
}

fn credential(headers: &HeaderMap) -> Option<Credential> {
    token(headers).map(|token| Credential(auth::digest(token)))
}

fn cookie(token: &str, seconds: i64) -> [(HeaderName, String); 1] {
    [(
        header::SET_COOKIE,
        format!("{COOKIE}={token}; Path=/; Secure; HttpOnly; SameSite=Strict; Max-Age={seconds}"),
    )]
}

async fn device(hub: &Hub, credential: &Credential) -> anyhow::Result<Option<WebDevice>> {
    let hash = credential.0.clone();
    hub.context
        .database
        .call(move |store| Ok(store.web_device(&hash)?))
        .await
}

async fn signed_in(State(app): State<App>, mut request: Request, next: Next) -> Response {
    let Some(credential) = credential(request.headers()) else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    match device(&app.hub, &credential).await {
        Ok(Some(device)) => {
            request.extensions_mut().insert(device);
            request.extensions_mut().insert(credential);
            next.run(request).await
        }
        Ok(None) => StatusCode::UNAUTHORIZED.into_response(),
        Err(error) => failed(&error),
    }
}

fn reply(value: &Value) -> Response {
    (
        [(header::CONTENT_TYPE, "application/json")],
        value.to_string(),
    )
        .into_response()
}

/// The page keeps what it holds and tries again on any 5xx.
fn failed(error: &anyhow::Error) -> Response {
    tracing::warn!(error = %format!("{error:#}"), "a phone request failed");
    StatusCode::SERVICE_UNAVAILABLE.into_response()
}

async fn body<T: serde::de::DeserializeOwned>(request: Request) -> Result<T, StatusCode> {
    let read = axum::body::to_bytes(request.into_body(), BODY_BYTES);
    match tokio::time::timeout(BODY, read).await {
        Ok(Ok(bytes)) => serde_json::from_slice(&bytes).map_err(|_| StatusCode::BAD_REQUEST),
        Ok(Err(_)) => Err(StatusCode::PAYLOAD_TOO_LARGE),
        Err(_) => Err(StatusCode::REQUEST_TIMEOUT),
    }
}

#[derive(Deserialize)]
struct Pair {
    code: String,
    #[serde(default)]
    name: String,
}

async fn pair(State(app): State<App>, request: Request) -> Response {
    let pair: Pair = match body(request).await {
        Ok(pair) => pair,
        Err(status) => return status.into_response(),
    };
    let hub = &app.hub;
    match hub
        .context
        .database
        .call(|store| Ok(store.web_pairing_open()?))
        .await
    {
        Ok(true) => {}
        Ok(false) => return StatusCode::FORBIDDEN.into_response(),
        Err(error) => return failed(&error),
    }
    let Ok(token) = auth::new_token() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let name: String = wt_core::sanitize_terminal_text(&pair.name)
        .chars()
        .take(40)
        .collect();
    let name = match name.trim() {
        "" => "Phone".to_owned(),
        name => name.to_owned(),
    };
    let (code, hash) = (auth::pairing_code_hash(&pair.code), auth::digest(&token));
    let paired = app
        .hub
        .context
        .database
        .call(move |store| Ok(store.web_redeem(&code, &hash, &name)?))
        .await;
    match paired {
        Ok(Some(device)) => {
            tracing::info!(device = %device.id, "a phone signed in to the manager page");
            (
                cookie(&token, WEB_DEVICE_IDLE_MS / 1000),
                StatusCode::NO_CONTENT,
            )
                .into_response()
        }
        Ok(None) => {
            tracing::warn!("a wrong or expired sign-in code was tried on the manager page");
            StatusCode::FORBIDDEN.into_response()
        }
        Err(error) => failed(&error),
    }
}

async fn sign_out(State(app): State<App>, Extension(device): Extension<WebDevice>) -> Response {
    let revoked = app
        .hub
        .context
        .database
        .call(move |store| Ok(store.web_revoke(Some(&device.id))?))
        .await;
    app.hub.messages_changed();
    match revoked {
        Ok(_) => (cookie("", 0), StatusCode::NO_CONTENT).into_response(),
        Err(error) => failed(&error),
    }
}

#[derive(Deserialize)]
struct Send {
    id: String,
    text: String,
    #[serde(default)]
    steer: bool,
    /// The uncertain message this one is sent instead of.
    #[serde(default)]
    replaces: Option<String>,
}

/// The phone makes the ids: a UUID each.
fn valid_id(id: &str) -> bool {
    id.len() == 36
        && id
            .bytes()
            .all(|byte| byte == b'-' || byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// Answered only once the message is stored, and with the same row however
/// often it is sent.
async fn send(
    State(app): State<App>,
    Extension(device): Extension<WebDevice>,
    request: Request,
) -> Response {
    let send: Send = match body(request).await {
        Ok(send) => send,
        Err(status) => return status.into_response(),
    };
    if !valid_id(&send.id) || send.text.trim().is_empty() {
        return StatusCode::BAD_REQUEST.into_response();
    }
    if send.text.chars().count() > TEXT_MAX {
        return StatusCode::PAYLOAD_TOO_LARGE.into_response();
    }
    let stored = app
        .hub
        .context
        .database
        .call(move |store| {
            Ok(store.web_accept(
                &send.id,
                &device.id,
                &send.text,
                send.steer,
                send.replaces.as_deref(),
            )?)
        })
        .await;
    match stored {
        Ok(Some(WebAccept::Row(message))) => {
            app.hub.accepted.notify_one();
            app.hub.messages_changed();
            reply(&json!({ "message": shown(&message) }))
        }
        Ok(Some(WebAccept::Conflict)) => StatusCode::CONFLICT.into_response(),
        Ok(None) => StatusCode::UNAUTHORIZED.into_response(),
        Err(error) => failed(&error),
    }
}

async fn cancel(
    State(app): State<App>,
    Extension(device): Extension<WebDevice>,
    Path(id): Path<String>,
) -> Response {
    if !valid_id(&id) {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let cancelled = app
        .hub
        .context
        .database
        .call(move |store| Ok(store.web_cancel(&id, &device.id)?))
        .await;
    app.hub.messages_changed();
    match cancelled {
        Ok(message) => reply(&json!({ "message": shown(&message) })),
        Err(error) => failed(&error),
    }
}

/// The person has dealt with an uncertain message.
async fn dismiss(State(app): State<App>, Path(id): Path<String>) -> Response {
    let dismissed = app
        .hub
        .context
        .database
        .call(move |store| {
            Ok(store.web_advance(
                &id,
                &[MessageState::Uncertain],
                MessageState::Dismissed,
                None,
            )?)
        })
        .await;
    app.hub.messages_changed();
    match dismissed {
        Ok(_) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => failed(&error),
    }
}

/// A message as the page gets it: one that is settled without its text,
/// which the conversation has.
fn shown(message: &WebMessage) -> Value {
    let mut value = serde_json::to_value(message).unwrap_or_default();
    if message.state.settled()
        && let Some(fields) = value.as_object_mut()
    {
        fields.remove("text");
    }
    value
}

fn query<'a>(uri: &'a Uri, name: &str) -> Option<&'a str> {
    uri.query()?
        .split('&')
        .filter_map(|pair| pair.split_once('='))
        .find_map(|(key, value)| (key == name).then_some(value))
}

async fn older(State(app): State<App>, uri: Uri) -> Response {
    let (Some(epoch), Some(before)) = (query(&uri, "epoch"), query(&uri, "before")) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let Some(view) = app.hub.view().filter(|view| view.epoch == epoch) else {
        return StatusCode::CONFLICT.into_response();
    };
    let Some(end) = view.items.iter().position(|item| item.id == before) else {
        return StatusCode::CONFLICT.into_response();
    };
    let start = end.saturating_sub(PAGE);
    reply(&json!({ "items": &view.items[start..end], "more": start > 0 }))
}

/// What one stream has sent, to send only what is new.
struct Sent {
    epoch: String,
    rev: u64,
    parts: Option<Arc<View>>,
}

/// The next line for a page that has `sent`, or `None` when it has it all.
/// One line holds one state: a message leaves the list in the same line in
/// which it appears in the conversation.
fn frame(sent: &mut Sent, view: &Arc<View>) -> Option<Value> {
    let mut frame = serde_json::Map::new();
    let new = |item: &&Arc<Item>| item.rev > sent.rev;
    // A page that was away for long starts over: what it lacks can reach back
    // past the items kept, and that hole would not show.
    let reset = sent.epoch != view.epoch || view.items.iter().filter(new).nth(PAGE).is_some();
    if reset {
        let start = view.items.len().saturating_sub(PAGE);
        frame.insert("reset".into(), true.into());
        frame.insert("more".into(), (start > 0).into());
        frame.insert("truncated".into(), view.truncated.into());
        frame.insert("items".into(), json!(&view.items[start..]));
    } else if sent.rev != view.rev {
        let news: Vec<&Arc<Item>> = view.items.iter().filter(new).collect();
        if !news.is_empty() {
            frame.insert("items".into(), json!(news));
        }
    }
    let before = sent.parts.as_deref();
    if before.is_none_or(|before| before.session != view.session) {
        frame.insert("session".into(), json!(view.session));
    }
    if before.is_none_or(|before| before.messages != view.messages || before.marks != view.marks) {
        let settled = view
            .messages
            .iter()
            .filter(|message| message.state.settled())
            .count();
        let mut skip = settled.saturating_sub(SETTLED_SENT);
        let messages: Vec<Value> = view
            .messages
            .iter()
            .filter(|message| {
                let skipped = message.state.settled() && skip > 0;
                skip -= usize::from(skipped);
                !skipped
            })
            .map(shown)
            .collect();
        frame.insert("messages".into(), messages.into());
        frame.insert("marks".into(), json!(view.marks));
    }
    sent.epoch.clone_from(&view.epoch);
    sent.rev = view.rev;
    sent.parts = Some(view.clone());
    if frame.is_empty() {
        return None;
    }
    frame.insert("epoch".into(), view.epoch.clone().into());
    frame.insert("rev".into(), view.rev.into());
    frame.insert("now".into(), wt_app_core::feeds::epoch_ms().into());
    Some(frame.into())
}

/// The live page: one JSON object a line, for as long as the phone listens
/// and stays signed in. `epoch` and `rev` name the last line it has.
async fn stream(
    State(app): State<App>,
    Extension(device): Extension<WebDevice>,
    Extension(credential): Extension<Credential>,
    headers: HeaderMap,
    uri: Uri,
) -> Response {
    let mut sent = Sent {
        epoch: query(&uri, "epoch").unwrap_or_default().to_owned(),
        rev: query(&uri, "rev")
            .and_then(|rev| rev.parse().ok())
            .unwrap_or_default(),
        parts: None,
    };
    let seen = app
        .hub
        .context
        .database
        .call(move |store| Ok(store.web_device_seen(&device.id)?))
        .await;
    if let Err(error) = seen {
        return failed(&error);
    }
    let (lines, body) = mpsc::channel::<Bytes>(2);
    let hub = app.hub.clone();
    tokio::spawn(async move {
        let (_viewer, mut view) = hub.open();
        let mut heartbeat = tokio::time::interval(HEARTBEAT);
        let mut recheck = tokio::time::interval(RECHECK);
        heartbeat.tick().await;
        recheck.tick().await;
        view.mark_changed();
        loop {
            let line = tokio::select! {
                () = app.token.cancelled() => return,
                () = lines.closed() => return,
                changed = view.changed() => {
                    if changed.is_err() {
                        return;
                    }
                    let Some(view) = view.borrow_and_update().clone() else {
                        continue;
                    };
                    match frame(&mut sent, &view) {
                        Some(mut frame) => {
                            // Another wt may have files the page lacks.
                            if frame.get("reset").is_some() {
                                frame["build"] = (*app.build).into();
                            }
                            frame.to_string()
                        }
                        None => continue,
                    }
                }
                _ = heartbeat.tick() => String::new(),
                _ = recheck.tick() => match super::http::device(&hub, &credential).await {
                    Ok(Some(_)) => continue,
                    Ok(None) => return,
                    Err(_) => continue,
                }
            };
            let written = lines.send_timeout(Bytes::from(line + "\n"), FRAME_WRITE);
            if written.await.is_err() {
                return;
            }
        }
    });
    let body = futures_util::stream::unfold(body, |mut body| async move {
        let line = body.recv().await?;
        Some((Ok::<_, std::convert::Infallible>(line), body))
    });
    (
        // A phone in use stays signed in: the browser counts from the last
        // time it was given the cookie, wt from the last use.
        cookie(
            token(&headers).unwrap_or_default(),
            WEB_DEVICE_IDLE_MS / 1000,
        ),
        [
            (header::CONTENT_TYPE, "application/x-ndjson"),
            // nginx holds a reply back in its buffers without this.
            (HeaderName::from_static("x-accel-buffering"), "no"),
        ],
        Body::from_stream(body.boxed()),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use wt_harness::claude_conversation::Body as Content;

    use super::*;

    fn headers(pairs: &[(&str, &str)]) -> HeaderMap {
        pairs
            .iter()
            .map(|(name, value)| {
                (
                    name.parse::<HeaderName>().unwrap(),
                    HeaderValue::from_str(value).unwrap(),
                )
            })
            .collect()
    }

    #[test]
    fn only_the_page_itself_may_ask() {
        let host = ("host", "wt.example:8790");
        let page = ("x-wt", "1");
        let ok = |pairs: &[(&str, &str)]| is_from_the_page(&headers(pairs));
        assert!(ok(&[host, page]));
        assert!(ok(&[host, page, ("origin", "https://wt.example:8790")]));
        // Behind a proxy that passes the host without its port.
        assert!(ok(&[
            ("host", "wt.example"),
            page,
            ("origin", "https://wt.example:8443"),
            ("sec-fetch-site", "same-origin"),
        ]));
        assert!(!ok(&[host]));
        assert!(!ok(&[host, page, ("origin", "https://evil.example")]));
        assert!(!ok(&[host, page, ("origin", "null")]));
        assert!(!ok(&[host, page, ("sec-fetch-site", "same-site")]));
    }

    fn view(items: std::ops::Range<u64>) -> Arc<View> {
        let last = items.end - 1;
        let items = items.map(|n| {
            Arc::new(Item {
                id: n.to_string(),
                n,
                rev: n,
                at: None,
                body: Content::Interrupted,
            })
        });
        Arc::new(View {
            epoch: "e".into(),
            rev: last,
            items: items.collect(),
            ..View::default()
        })
    }

    #[test]
    fn a_page_that_was_away_for_long_starts_over_and_knows_there_is_more() {
        let mut sent = Sent {
            epoch: "e".into(),
            rev: 100,
            parts: None,
        };
        let caught_up = frame(&mut sent, &view(1..111)).unwrap();
        assert_eq!(caught_up.get("reset"), None);
        assert_eq!(caught_up["items"].as_array().unwrap().len(), 10);
        // Items 111 to 499 are no longer kept: the page would never miss them.
        let started_over = frame(&mut sent, &view(500..1500)).unwrap();
        assert_eq!(started_over["reset"], true);
        assert_eq!(started_over["more"], true);
        let items = started_over["items"].as_array().unwrap();
        assert_eq!(
            (items.len(), &items[PAGE - 1]["id"]),
            (PAGE, &json!("1499"))
        );
    }

    #[test]
    fn the_page_and_wt_take_messages_of_the_same_length() {
        let page = include_str!("../assets/app.js");
        let limit = page
            .split_once("const TEXT_MOST = ")
            .and_then(|(_, rest)| rest.split_once(';'))
            .map(|(limit, _)| limit.replace('_', ""));
        assert_eq!(limit, Some(TEXT_MAX.to_string()));
    }

    #[test]
    fn an_allow_list_names_who_may_connect_and_keeps_this_machine() {
        let ip = |text: &str| text.parse::<IpAddr>().unwrap();
        assert!(may_connect(&[], ip("192.0.2.1")));
        let allow = [ip("192.0.2.7")];
        assert!(may_connect(&allow, ip("192.0.2.7")));
        assert!(may_connect(&allow, ip("::ffff:192.0.2.7")));
        assert!(may_connect(&allow, ip("127.0.0.1")));
        assert!(!may_connect(&allow, ip("192.0.2.8")));
    }

    #[test]
    fn one_address_cannot_take_every_connection() {
        let peers = Peers::default();
        let ip = |text: &str| text.parse::<IpAddr>().unwrap();
        let held: Vec<_> = (0..2).map(|_| peers.enter(ip("192.0.2.1"), 2)).collect();
        assert!(held.iter().all(Option::is_some));
        assert!(peers.enter(ip("192.0.2.1"), 2).is_none());
        assert!(peers.enter(ip("192.0.2.2"), 2).is_some());
        drop(held);
        assert!(peers.counts().is_empty());
        assert!(peers.enter(ip("192.0.2.1"), 2).is_some());
    }

    #[test]
    fn a_credential_is_read_among_other_cookies() {
        let held = |text: &str| credential(&headers(&[("cookie", text)])).map(|found| found.0);
        assert_eq!(held("a=b; __Host-wt=abc; c=d"), Some(auth::digest("abc")));
        assert_eq!(held("wt=abc; x__Host-wt=abc"), None);
        assert_eq!(held("__Host-wt2=abc"), None);
    }
}
