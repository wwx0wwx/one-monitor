//! monitor-hub: collects from monitor agents and serves the panel.
//!
//! No configuration is required to start. Everything beyond the listen address
//! and the database path is configured in the panel and stored in SQLite,
//! leaving no config file to track and no secrets in plaintext TOML.

mod agent_ws;
mod api;
mod auth;
mod confirmation;
mod db;
mod frontend;
mod geo;
mod notify;
mod stream;
mod upload;

use sha2::Digest;

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, RwLock};

use anyhow::Result;
use axum::extract::{Path, State};
use axum::http::{header, Extensions, HeaderMap, StatusCode, Version};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post, put};
use axum::Router;
use chrono::{Datelike, Local, Months, NaiveDate};
use tokio::signal::unix::{signal, SignalKind};
use tower_http::compression::Predicate;
use tracing::{info, warn};

use agent_ws::Agent;
use db::Db;

pub type Shared = Arc<App>;

pub struct App {
    pub db: Db,
    /// Every connected agent: its outbound channel, the session that opened it,
    /// and its latest report. A single map, since connectivity and current
    /// figures are one fact about a node rather than two. See `agent_ws`.
    pub agents: RwLock<HashMap<i64, Agent>>,
    /// Shared live snapshot cache, pre-compressed gzip frames, and versioned
    /// WebSocket broadcaster (`v1`, `v1+?gzip`, `v2+delta`). See `stream`.
    pub live: stream::LiveHub,
    /// What the site is called and how its status page is to look, with the
    /// millisecond it was read: once a second at most rather than once per
    /// request, the public page asking for it on every load. See
    /// `api::site_facts`.
    pub facts: Mutex<(i64, serde_json::Value)>,
    pub throttle: auth::Throttle,
    /// Failed agent registrations, counted separately from failed sign-ins: the
    /// two have different threat models, and a batch install run with a stale
    /// key must not lock the operator out of the panel.
    pub registrations: auth::Throttle,
    /// Failed second-factor codes, counted globally rather than per address;
    /// see `auth::TotpFailures`.
    pub totp: auth::TotpFailures,
    pub http: reqwest::Client,
    /// Public base URL when `--site` was given, empty otherwise. In the default
    /// case the hub is reached at whatever ip:port the browser used and the
    /// panel falls back to its own origin. Behind a reverse proxy it must be
    /// set, or a loopback listener would place 127.0.0.1 in the install commands
    /// the panel builds.
    pub site: String,
    /// Parent directory containing one folder per installed public theme.
    pub themes: PathBuf,
    /// Where one-time credentials land: the initial password file, 0600,
    /// removed at the sign-in that spends it. A field rather than derived from
    /// `themes` so tests point it at a tempdir instead of the working tree.
    pub secrets: PathBuf,
    /// Alerts on their way out; see `notify::send`.
    pub delivery: Mutex<notify::Status>,
    pub notes: tokio::sync::mpsc::Sender<notify::Note>,
    /// Per-node serialization gate covering agent session install, inbound
    /// frame accounting, teardown, node deletion, and token rotation. Prevents
    /// a replaced connection's in-flight frame from executing `db.accumulate()`
    /// after its successor has been installed, without holding the global
    /// `agents` lock across DB I/O.
    pub node_gates: Mutex<HashMap<i64, Arc<tokio::sync::Mutex<()>>>>,
    /// Bounds concurrent blocking agent DB dispatches so hundreds of active
    /// nodes contending on SQLite's single writer never explode Tokio's
    /// blocking thread pool.
    pub agent_db_gate: Arc<tokio::sync::Semaphore>,
    /// Per-node minute aggregation state decoupled from transient agent sockets
    /// so brief disconnects preserve mid-minute samples and flush completed
    /// minutes instead of dropping them.
    pub minutes: Mutex<HashMap<i64, agent_ws::MinuteState>>,
    /// Per-node GeoIP lookup rate limit, kept per `App` instance rather than
    /// process-global so delete/restore and parallel tests stay isolated.
    pub geo_asked: Mutex<HashMap<i64, std::time::Instant>>,
    /// Shared pacing, 429 backoff, and IP cache for online `ipinfo.io` lookups.
    pub geo_online: geo::OnlineGeo,
    /// Caps concurrent Argon2 verification per hub instance (avoids OOM floods
    /// in production without cross-test contention in parallel unit tests).
    pub confirmations: confirmation::Tickets,
    pub password_gate: tokio::sync::Semaphore,
    /// Broadcast shutdown flag observed by long-lived streams and background
    /// tasks so graceful SIGTERM drains cleanly without Tokio runtime panics.
    pub shutdown: tokio::sync::watch::Receiver<bool>,
}

impl App {
    fn new(
        db: Db,
        site: String,
        themes: PathBuf,
        secrets: PathBuf,
        notes: tokio::sync::mpsc::Sender<notify::Note>,
        shutdown: tokio::sync::watch::Receiver<bool>,
    ) -> Self {
        Self {
            db,
            agents: RwLock::default(),
            live: stream::LiveHub::new(),
            facts: Mutex::new((0, serde_json::Value::Null)),
            throttle: auth::Throttle::default(),
            registrations: auth::Throttle::default(),
            totp: auth::TotpFailures::default(),
            http: reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(15))
                .build()
                .expect("http client"),
            site,
            themes,
            secrets,
            notes,
            delivery: Default::default(),
            node_gates: Mutex::default(),
            agent_db_gate: Arc::new(tokio::sync::Semaphore::new(4)),
            minutes: Mutex::default(),
            geo_asked: Mutex::default(),
            geo_online: geo::OnlineGeo::default(),
            confirmations: Default::default(),
            password_gate: auth::password_gate(),
            shutdown,
        }
    }

    pub fn node_gate(&self, node_id: i64) -> Arc<tokio::sync::Mutex<()>> {
        self.node_gates
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(node_id)
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    #[cfg(test)]
    pub fn for_test(db: Db) -> Self {
        // Nothing delivers in tests; `notify::send` drops into the closed channel.
        // The secrets dir is a fresh tempdir each call, one that goes away with
        // the test: the one-time password file a `first_run` writes never lands
        // in the working tree, never collides with a parallel test's, and never
        // outlives the test either.
        Self::new(
            db,
            String::new(),
            PathBuf::from("themes"),
            crate::test_support::scratch_dir("monitor-hub-unit"),
            tokio::sync::mpsc::channel(1).0,
            tokio::sync::watch::channel(false).1,
        )
    }

    pub fn public_page(&self) -> bool {
        matches!(self.db.checked_setting("public_page").as_ref().map(|v| v.as_deref()), Ok(None | Some("on")))
    }

    /// Whether a session cookie may be marked Secure. With `--site` this follows
    /// its scheme; without one the hub does not know the address it was reached
    /// on and must rely on the request: a TLS-terminating proxy sets
    /// `X-Forwarded-Proto`, while a hub answering plain HTTP directly has no such
    /// header. Marking the cookie Secure over plain HTTP would cause the browser
    /// to discard the session.
    ///
    /// When no proxy header is present the browser's own `Origin` -- set on
    /// every POST the panel makes, and not a header a plain-HTTP page can fake
    /// for its https counterpart -- and Cloudflare's `CF-Visitor` are tried, in
    /// that order: both name the scheme the browser actually used where a proxy
    /// that forwards neither would leave it unknown.
    ///
    /// The proxy headers are supplied by the trusted reverse proxy. Provisioning
    /// also checks them along with the request's Host/Origin; the listener must
    /// remain publicly unreachable so callers cannot bypass that proxy.
    pub fn secure_cookies(&self, headers: &HeaderMap) -> bool {
        if !self.site.is_empty() {
            return !self.site.starts_with("http://");
        }
        forwarded_proto(headers).is_some_and(|p| p == "https")
            || origin_is_https(headers)
            || cf_visitor_https(headers)
    }
}

/// The scheme the browser used, as reported by a reverse proxy. Chained proxies
/// append to the header, so the browser's own hop is the first value.
fn forwarded_proto(headers: &HeaderMap) -> Option<&str> {
    let chain = headers.get("x-forwarded-proto")?.to_str().ok()?;
    Some(chain.split(',').next()?.trim())
}

/// The scheme of the request's own `Origin`, which the browser sets on every
/// cross-origin-capable write the panel issues. Unlike the proxy headers this
/// one is minted by the browser from the address bar, so behind a proxy that
/// forwards no `X-Forwarded-Proto` it is still the truth.
fn origin_is_https(headers: &HeaderMap) -> bool {
    headers
        .get(header::ORIGIN)
        .and_then(|v| v.to_str().ok())
        .and_then(|origin| reqwest::Url::parse(origin).ok())
        .is_some_and(|url| url.scheme() == "https")
}

/// Cloudflare's own report of the scheme the browser used, present when the
/// orange cloud fronts the hub. `{"scheme":"https"}` exactly; anything else is
/// not a claim of https.
fn cf_visitor_https(headers: &HeaderMap) -> bool {
    headers
        .get("cf-visitor")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| serde_json::from_str::<serde_json::Value>(v).ok())
        .is_some_and(|v| v.get("scheme") == Some(&serde_json::json!("https")))
}

/// Rejects a browser write that names a site other than this one.
///
/// SameSite=Lax already keeps the session cookie off a cross-site POST, and the
/// JSON extractor refuses the content types a plain form can carry; this is the
/// third lock, closing what neither covers: a cross-site request that carries no
/// cookie at all, such as a sign-in CSRF that posts credentials from another
/// page. Only a request that both carries `Origin` and names a different host
/// is refused -- curl, the agent installer and the agents themselves send no
/// Origin and pass untouched, and a read is never refused.
/// Rejects cross-origin API writes and WebSocket upgrades. Fails closed if an
/// `Origin` header is present but unreadable, or if `Host` is missing when
/// `Origin` is sent, and enforces HTTPS scheme alignment when the hub or proxy
/// indicates HTTPS.
pub(crate) fn origin_matches_request(app: &App, headers: &HeaderMap) -> bool {
    let Some(raw_origin) = headers.get(header::ORIGIN) else {
        return true;
    };
    let Ok(origin) = raw_origin.to_str() else {
        return false;
    };
    let Some(host) = headers.get(header::HOST).and_then(|v| v.to_str().ok()) else {
        return false;
    };
    let require_https =
        forwarded_proto(headers).map_or_else(|| app.site.starts_with("https://"), |scheme| scheme == "https");
    origin_names_host_checked(origin, host, require_https)
}

pub async fn same_origin(
    axum::extract::State(app): axum::extract::State<Shared>,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let method = req.method().clone();
    let path = req.uri().path().to_owned();
    if path.starts_with("/api/")
        && !matches!(method, axum::http::Method::GET | axum::http::Method::HEAD | axum::http::Method::OPTIONS)
        && !origin_matches_request(&app, req.headers())
    {
        return (StatusCode::FORBIDDEN, "请求被拒绝：来源站点与面板地址不一致（反代需透传 Host 与 Origin）")
            .into_response();
    }
    next.run(req).await
}

/// Marks every API response `Cache-Control: no-store`, every non-1xx response
/// `X-Content-Type-Options: nosniff`, and every `/admin` document with
/// anti-clickjacking headers (`X-Frame-Options` + `CSP frame-ancestors`) so
/// even bare reverse-proxy templates protect the panel.
async fn no_store(req: axum::extract::Request, next: axum::middleware::Next) -> Response {
    let path = req.uri().path().to_owned();
    let is_api = path.starts_with("/api/");
    let is_admin = path == "/admin" || path.starts_with("/admin/");
    let mut response = next.run(req).await;
    if is_api && !response.headers().contains_key(header::CACHE_CONTROL) {
        response.headers_mut().insert(header::CACHE_CONTROL, "no-store".parse().expect("static value"));
    }
    if !response.status().is_informational() {
        response
            .headers_mut()
            .insert(header::X_CONTENT_TYPE_OPTIONS, "nosniff".parse().expect("static value"));
        if is_admin {
            response.headers_mut().insert(header::X_FRAME_OPTIONS, "DENY".parse().expect("static value"));
            response.headers_mut().insert(
                header::CONTENT_SECURITY_POLICY,
                "frame-ancestors 'none'".parse().expect("static value"),
            );
        }
    }
    response
}

/// Whether `Origin` (an absolute http/https URL) addresses the same host and
/// effective port that `Host` names.
#[cfg(test)]
pub(crate) fn origin_names_host(origin: &str, host: &str) -> bool {
    origin_names_host_checked(origin, host, false)
}

pub(crate) fn origin_names_host_checked(origin: &str, host: &str, require_https: bool) -> bool {
    let Ok(url) = reqwest::Url::parse(origin) else { return false };
    if !matches!(url.scheme(), "http" | "https") {
        return false;
    }
    if require_https && url.scheme() != "https" {
        return false;
    }
    let Some(origin_host) = url.host_str() else { return false };
    let host = host.split('/').next().unwrap_or("");
    let (host_name, host_port) = match host.rsplit_once(':') {
        Some((name, port)) if !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) => {
            (name, Some(port))
        }
        _ => (host, None),
    };
    fn unbracketed(v: &str) -> &str {
        v.trim_start_matches('[').trim_end_matches(']')
    }
    if !unbracketed(host_name).eq_ignore_ascii_case(unbracketed(origin_host)) {
        return false;
    }
    match (url.port(), url.port_or_known_default(), host_port) {
        // Explicit port in Host must match Origin's effective port (so default-port
        // http://host cannot pass against Host: host:8443).
        (_, Some(origin_port), Some(named)) => origin_port.to_string() == named,
        // Implicit default port in Host matches only an Origin with no explicit
        // non-default port (`url.port()` is already None for default ports).
        (None, _, None) => true,
        _ => false,
    }
}

/// Temp directories for the tests, that go away with the test that asked.
#[cfg(test)]
pub(crate) mod test_support {
    use std::path::PathBuf;

    /// Directories created on one thread, removed when the thread ends. Each
    /// test has its own, so a test that forgets to clean up -- or panics before
    /// it can -- leaves nothing behind in the temp directory.
    pub(crate) struct RemoveOnExit(pub(crate) Vec<PathBuf>);

    impl Drop for RemoveOnExit {
        fn drop(&mut self) {
            for dir in &self.0 {
                let _ = std::fs::remove_dir_all(dir);
            }
        }
    }

    thread_local! {
        static DIRECTORIES: std::cell::RefCell<RemoveOnExit> =
            const { std::cell::RefCell::new(RemoveOnExit(Vec::new())) };
    }

    /// A path no other call gets, under the temp directory, removed when the
    /// calling thread -- a test's -- ends.
    pub(crate) fn scratch_dir(prefix: &str) -> PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static DIRS: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "{prefix}-{}-{}",
            std::process::id(),
            DIRS.fetch_add(1, Ordering::Relaxed)
        ));
        DIRECTORIES.with_borrow_mut(|dirs| dirs.0.push(dir.clone()));
        dir
    }
}

/// Where the agent binaries are published, and at which codename release. The
/// repository also publishes the hub and the themes, so "latest" no longer
/// names an agent release; the codename does, and moving to the next one (pio →
/// voy → cas → new → jun) means moving this tag in the same change that cuts it. Not
/// settings: redirecting them implies a fork, which rebuilds these lines anyway.
const AGENT_REPO: &str = "wwx0wwx/one-monitor";
const AGENT_TAG: &str = "jun";

/// The sha256 of every agent binary `AGENT_TAG` published, `<arch> <sha>` per
/// line, beside `web-theme.pin` and held to the same discipline: the digest is
/// committed in the same change that moves `AGENT_TAG`, so a release and the
/// bytes it names cannot drift apart. This is what turns the relay below from
/// "bytes as GitHub or the configured mirror serves them" into "bytes this
/// build was pinned to": a `github_proxy` can no longer swap the binary that
/// `install.sh` runs as root, because whatever arrives must hash to a value
/// already in this repository.
const AGENT_PIN: &str = include_str!("../agent.pin");

/// The digest `AGENT_PIN` names for `arch`, if the pin file holds one. A pin
/// without the architecture serves no bytes at all rather than unverified ones.
fn pinned_sha(arch: &str) -> Option<&'static str> {
    AGENT_PIN.lines().find_map(|line| {
        let (name, sha) = line.trim().split_once(' ')?;
        (name == arch && !sha.is_empty()).then_some(sha)
    })
}

/// An agent binary is under 2 MiB, and the cap allows four times that: what it
/// rules out is a hostile mirror answering with an endless stream, which is
/// cut off here rather than filling the memory the unit file allows.
const MAX_AGENT_BYTES: u64 = 8 * 1024 * 1024;

/// Reads a response body up to `cap` bytes and no further. `Response::bytes`
/// would buffer whatever arrives; the two places that fetch fixed-size
/// artifacts from outside -- the agent release and a geoip database -- cap the
/// answer instead, so a mirror that misbehaves costs one error, not the memory
/// the unit file allows.
pub(crate) async fn read_capped(res: &mut reqwest::Response, cap: u64) -> Result<Vec<u8>, anyhow::Error> {
    let mut out = Vec::new();
    while let Some(chunk) = res.chunk().await? {
        if out.len() as u64 + chunk.len() as u64 > cap {
            anyhow::bail!("the answer is larger than the {cap} bytes this fetch allows");
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

/// The one-line installer pasted onto a new VPS.
async fn install_script() -> Response {
    ([(header::CONTENT_TYPE, "text/x-shellscript")], include_str!("../install.sh")).into_response()
}

/// Where the hub fetches an agent release, behind the panel's GitHub proxy when
/// one is configured. The proxy belongs to the hub rather than to each install
/// command: a hub that cannot reach github.com cannot relay to any node, so the
/// answer is the same for all of them.
///
/// This URL is fetched on an anonymous request, so setting it redirects that
/// path. It remains within the bounds `agent_binary` already enforces: four
/// concurrent transfers, a deadline on the whole fetch, a capped body, and the
/// pinned digest.
fn release_url(app: &App, arch: &str) -> String {
    proxied(
        app,
        format!(
            "https://github.com/{AGENT_REPO}/releases/download/{AGENT_TAG}/monitor-agent-{arch}-unknown-linux-musl"
        ),
    )
}

/// Places the panel's GitHub proxy in front of a github.com URL when one is
/// set. Shared by the agent relay and the theme updater: a hub that cannot reach
/// github.com for one cannot reach it for the other.
pub fn proxied(app: &App, url: String) -> String {
    match app.db.get("github_proxy").filter(|v| !v.trim().is_empty()) {
        Some(proxy) => format!("{}/{url}", proxy.trim().trim_end_matches('/')),
        None => url,
    }
}

/// A scratch path's removal, tied to the scope that does the work.
///
/// A handler dropped at an await point -- its client gone, the proxy timed the
/// request out -- takes everything after that await with it, the `remove_file`
/// that was to follow included. So a cleanup that must not depend on the
/// request outliving the work lives in one of these, held by whatever runs the
/// work: the path goes when the guard does, on every way out, and one already
/// gone costs nothing. A directory tree goes the same way as a file.
pub(crate) struct Scratch(pub(crate) PathBuf);

impl Scratch {
    pub(crate) fn new(path: impl Into<PathBuf>) -> Self {
        Self(path.into())
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        if std::fs::remove_file(&self.0).is_err() {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
}

/// Removes, from the hub's own three directories, what an interrupted
/// operation leaves: an export or an import cut short by a crash or a kill, a
/// theme archive that never got installed, a GeoIP database that never finished
/// downloading, an upload that was walked out on. Useless once the process that
/// wrote it is gone, and the export, the import and the upload are a whole
/// backup in one file.
///
/// By the names the hub itself gives these, and nowhere but its own three
/// directories: everything else in them is the operator's.
///
/// Called at startup, when nothing can be in flight and `older_than` is zero,
/// and once an hour with a day. The hourly pass meets operations in flight --
/// an export of a large database being written, a restore between its upload
/// and its copy into the live file, a theme archive about to be unpacked, a
/// GeoIP database minutes into its download -- so there nothing under a day old
/// is touched: a file in use was written moments ago, and one that has sat
/// untouched for a day belongs to no operation. That is also what keeps an
/// upload a panel may still be sending to: those have a fixed name, so a fresh
/// one is in use and a day old one is an upload nobody is going to finish. The
/// panel takes a vanished upload in stride -- it starts the transfer over --
/// and so loses nothing it would not send again.
pub(crate) fn sweep_scratch(app: &App, older_than: std::time::Duration) -> Vec<PathBuf> {
    sweep_scratch_at(app, older_than, std::time::SystemTime::now())
}

/// [`sweep_scratch`] with the clock passed in, so the tests can let a day pass.
fn sweep_scratch_at(app: &App, older_than: std::time::Duration, now: std::time::SystemTime) -> Vec<PathBuf> {
    let file = app.db.file();
    let database = std::path::Path::new(&file);
    let (dir, name) = (
        database.parent().map(std::path::Path::to_path_buf),
        database.file_name().map(|n| n.to_string_lossy().into_owned()),
    );
    let ends = |name: &str, suffixes: &[&str]| suffixes.iter().any(|s| name.ends_with(s));
    let called = |path: &std::path::Path| {
        path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
    };
    let is_chunk = |file: &str, prefix: &str| {
        file.strip_prefix(prefix)
            .and_then(|v| v.strip_suffix(".tmp"))
            .is_some_and(|id| id.len() == 64 && id.bytes().all(|b| b.is_ascii_hexdigit()))
    };
    let stale = |path: &std::path::Path| aged(path, older_than, now);
    let mut removed = Vec::new();
    if let (Some(dir), Some(name)) = (dir, name.filter(|n| !n.is_empty())) {
        let scratch = ["backup", "restoring"].map(|kind| format!("{name}.{kind}-"));
        // What a restore reads: the backup the operator sent, all of it.
        let upload = format!("{name}.upload");
        // Stale for the scratch of an export or an import as for the upload:
        // the hourly pass finds those under way too.
        removed.extend(remove_where(&dir, |path| {
            let file = called(path);
            path.is_file()
                && stale(path)
                && ((scratch.iter().any(|start| file.starts_with(start))
                    && ends(&file, &[".tmp", ".tmp-wal", ".tmp-shm", ".tmp-journal"]))
                    || is_chunk(&file, &format!("{upload}-"))
                    || file == upload)
        }));
    }
    // A theme archive between its last piece and its installation; the upload it
    // came from; and the directory an installation unpacks into, or moves the
    // theme it replaces aside to, when a kill leaves it there.
    removed.extend(remove_where(&app.themes, |path| {
        let file = called(path);
        stale(path)
            && ((file.starts_with(".installing-") && ends(&file, &[".tar.gz"]) && path.is_file())
                || ((file == ".upload.tar.gz" || is_chunk(&file, ".upload-")) && path.is_file())
                || ((file.starts_with(".staging-") || file.starts_with(".replaced-")) && path.is_dir()))
    }));
    // A database of a few MiB is minutes coming down on a slow line.
    if let Some(geoip) = app.themes.parent().map(|data| data.join("geoip")) {
        removed.extend(remove_where(&geoip, |path| {
            let file = called(path);
            stale(path) && file.starts_with("country.") && ends(&file, &[".part", ".tmp"]) && path.is_file()
        }));
    }
    removed
}

/// Whether `path` was last written at least `older_than` ago. Zero asks only
/// that it exists; a file whose age cannot be read is never old enough.
fn aged(path: &std::path::Path, older_than: std::time::Duration, now: std::time::SystemTime) -> bool {
    older_than.is_zero()
        || std::fs::metadata(path)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|m| now.duration_since(m).ok())
            .is_some_and(|age| age >= older_than)
}

/// The entries of `dir` that `is_one` names, removed -- a file as a file, a
/// directory with what it holds. Judged on the entry itself, not on where a
/// link points: a link is never followed, and one that merely carries such a
/// name stays where it is.
fn remove_where(dir: &std::path::Path, is_one: impl Fn(&std::path::Path) -> bool) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else { return Vec::new() };
    entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| is_one(path))
        .filter(|path| match std::fs::symlink_metadata(path) {
            Ok(meta) if meta.is_dir() => std::fs::remove_dir_all(path).is_ok(),
            Ok(meta) if meta.is_file() => std::fs::remove_file(path).is_ok(),
            _ => false,
        })
        .collect()
}

/// Keeps every installed hub trusting private-network proxies as it did.
///
/// A fresh install no longer does: the hub listens on loopback behind a proxy
/// on the same host, which needs no such trust, and a hub reachable from a
/// private network hands anyone on it the power to name their own address in
/// `X-Forwarded-For` -- the login throttle's key, and what the session list
/// shows. An upgrade must not change that under an operator who never touched
/// the switch, so a database that predates this has the trust written out as
/// the explicit "on" it was already living by. A fresh database is told from an
/// installed one by the password, which only `first_run` writes -- and it
/// writes the "off" row before the password, so by the time there is a password
/// to see there is a row to read, whichever order the two are called in.
fn keep_private_proxy_trust(app: &App) {
    if app.db.get("admin_password_hash").is_none() {
        return;
    }
    if !matches!(
        app.db.checked_setting("trust_private_xff").as_ref().map(|v| v.as_deref()),
        Ok(None | Some(""))
    ) {
        return;
    }
    match app.db.set("trust_private_xff", "on") {
        Ok(()) => info!(
            "trusting X-Forwarded-For from private-network proxies as this hub always has; \
             the switch is now explicit, under Settings"
        ),
        Err(e) => warn!("could not record how private-network proxies are trusted: {e:#}"),
    }
}

/// How many release downloads the hub relays concurrently.
///
/// This route takes no credentials, and one request costs an outbound fetch from
/// GitHub plus 1.8 MB of egress -- the most expensive operation an anonymous
/// caller can request. Streaming bounds the memory each transfer holds; this
/// bounds how many may run, closing the same gap as the password gate in `auth`.
///
/// Four, because a node installs once: a handful of machines set up together is
/// the expected load, not a sustained workload. Refused rather than queued, for
/// the same reason.
const RELAY_SLOTS: usize = 4;
static RELAY_GATE: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(RELAY_SLOTS);

/// Longest a relay may hold its permit: the fetch and the hash, not the send --
/// the response body is a buffer already in memory, so a client that stops
/// reading cannot stretch a permit past the download it paid for.
const RELAY_DEADLINE: std::time::Duration = std::time::Duration::from_secs(180);

/// Each architecture's agent, kept once it has been fetched and found to hash
/// to what `agent.pin` names: `[x86_64, aarch64]`.
///
/// Those bytes cannot change while this binary runs -- a different file would
/// fail the pin -- so every request after the first is answered from memory
/// instead of sending the hub out to GitHub, or to the mirror in front of it,
/// again. That outbound fetch is the dearest thing an anonymous caller can ask
/// for, and it was asked for once per node. Under 2 MiB each, against a unit
/// file that allows 256 MiB.
static RELAYED: [std::sync::OnceLock<axum::body::Bytes>; 2] =
    [std::sync::OnceLock::new(), std::sync::OnceLock::new()];

/// Where `arch`'s verified agent is kept, for the two architectures there is one.
fn relayed(arch: &str) -> Option<&'static std::sync::OnceLock<axum::body::Bytes>> {
    match arch {
        "x86_64" => Some(&RELAYED[0]),
        "aarch64" => Some(&RELAYED[1]),
        _ => None,
    }
}

/// Serves the agent binary from the hub itself, so a node that can reach the hub
/// can install without reaching GitHub: IPv6-only machines cannot resolve
/// github.com, and neither can blocked networks.
///
/// The bytes are verified against `AGENT_PIN` after the fetch and before a byte
/// is relayed, so what `install.sh` executes as root is what this repository
/// was pinned to -- not what GitHub, or the `github_proxy` mirror the panel
/// fronts it with, happens to serve today. A mismatch refuses the install
/// loudly rather than passing it on quietly; an operator who sees it should
/// suspect the mirror, not fix it by removing the pin.
///
/// Buffered rather than streamed for that check: four permits x 1.8 MiB against
/// the unit file's MemoryMax=256M leaves the ceiling far away, and a hash needs
/// the whole body anyway.
async fn agent_binary(State(app): State<Shared>, Path(arch): Path<String>) -> Response {
    let Some(cache) = relayed(&arch) else {
        return (StatusCode::NOT_FOUND, "unknown architecture").into_response();
    };
    if let Some(bytes) = cache.get() {
        return ([(header::CONTENT_TYPE, "application/octet-stream")], bytes.clone()).into_response();
    }
    let Some(pinned) = pinned_sha(&arch) else {
        warn!("agent.pin holds no digest for {arch}; refusing to relay unverified bytes");
        return (StatusCode::INTERNAL_SERVER_ERROR, "no pinned digest for this architecture").into_response();
    };
    let Ok(_permit) = RELAY_GATE.try_acquire() else {
        return (StatusCode::SERVICE_UNAVAILABLE, "too many downloads in flight, try again").into_response();
    };
    let url = release_url(&app, &arch);
    // The default client timeout is sized for API calls, not a 1.8 MB download.
    let fetched = app.http.get(&url).timeout(RELAY_DEADLINE).send().await;
    let res = match fetched {
        Ok(res) if res.status().is_success() => res,
        Ok(res) => {
            return (StatusCode::BAD_GATEWAY, format!("release download failed: {}", res.status()))
                .into_response()
        }
        Err(e) => {
            warn!("agent binary {arch} fetch failed: {e}");
            return (StatusCode::BAD_GATEWAY, "release download failed").into_response();
        }
    };
    let mut res = res;
    let bytes = match read_capped(&mut res, MAX_AGENT_BYTES).await {
        Ok(bytes) => bytes,
        Err(e) => {
            warn!("agent binary {arch} read failed: {e}");
            return (StatusCode::BAD_GATEWAY, "release download failed").into_response();
        }
    };
    let got = hex::encode(sha2::Sha256::digest(&bytes));
    if got != pinned {
        // The pin, the tag, and the mirror disagree. Never the caller's fault,
        // and never something to serve anyway: these bytes run as root.
        warn!(
            "agent binary {arch} hashes to {got}, not the {pinned} agent.pin names; \
             refusing to relay. If AGENT_TAG moved without agent.pin, fix the pin; \
             if it did not, the github_proxy mirror is serving something else"
        );
        return (StatusCode::BAD_GATEWAY, "release does not match the pinned digest; refusing")
            .into_response();
    }
    let bytes = axum::body::Bytes::from(bytes);
    // Lost only a race with another request that finished the same fetch.
    let _ = cache.set(bytes.clone());
    ([(header::CONTENT_TYPE, "application/octet-stream")], bytes).into_response()
}

// ---- startup ----

struct Args {
    listen: SocketAddr,
    /// True when `--listen` was omitted, the only case where a refused v6
    /// wildcard may fall back to v4 silently: an explicitly named address is
    /// taken literally.
    listen_defaulted: bool,
    database: String,
    site: String,
    themes: PathBuf,
    restore_to_new: Option<String>,
}

/// The default listen address. A v6 wildcard also accepts IPv4 through
/// v4-mapped addresses, so one socket serves both -- but only where the kernel
/// permits it: `bindv6only=1` makes it v6-only and drops every IPv4 node, and a
/// kernel booted with `ipv6.disable=1` has no `/proc/sys/net/ipv6` and cannot
/// bind the address at all.
///
/// The proc read is justified because the failure is silent at both ends: a
/// v6-only node has no route to an IPv4 address, so it simply never connects.
fn default_listen() -> &'static str {
    match std::fs::read_to_string("/proc/sys/net/ipv6/bindv6only") {
        Ok(flag) if flag.trim() == "0" => "[::]:28080",
        _ => "0.0.0.0:28080",
    }
}

fn parse_args() -> Result<Args> {
    let mut listen = None;
    let mut database = "monitor.db".to_owned();
    let mut site = String::new();
    let mut themes = None;
    let mut restore_to_new = None;
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        let mut value = || it.next().unwrap_or_default();
        match arg.as_str() {
            "--listen" => listen = Some(value()),
            "--db" => database = value(),
            "--restore-to-new" => restore_to_new = Some(value()),
            "--site" => site = value(),
            "--themes" => themes = Some(PathBuf::from(value())),
            "-h" | "--help" => {
                println!(
                    "monitor-hub {}\n\n\
                     Usage: monitor-hub [--listen [::]:28080] [--db monitor.db] [--themes themes] [--site https://hub.example.com]\n\n\
                     Offline: monitor-hub --restore-to-new BACKUP.db --db NEW.db\n\n\
                     --listen defaults to [::]:28080, one socket serving IPv6 and IPv4\n\
                     both; where the kernel has no dual-stack sockets it is 0.0.0.0:28080.\n\
                     --themes defaults to a themes/ directory beside the database.\n\
                     --site is only needed behind a reverse proxy, where the address the\n\
                     panel is reached on is not the one agents should use. Left out, the\n\
                     hub answers on whatever ip:port it is asked, and the panel builds\n\
                     install commands from the address in the browser's bar.",
                    env!("CARGO_PKG_VERSION")
                );
                std::process::exit(0);
            }
            other => anyhow::bail!("unknown argument: {other}"),
        }
    }
    let listen_defaulted = listen.is_none();
    let listen: SocketAddr = listen.unwrap_or_else(|| default_listen().to_owned()).parse()?;
    let themes = themes.unwrap_or_else(|| {
        std::path::Path::new(&database).parent().unwrap_or_else(|| std::path::Path::new(".")).join("themes")
    });
    Ok(Args {
        listen,
        listen_defaulted,
        restore_to_new,
        database,
        site: site.trim_end_matches('/').to_owned(),
        themes,
    })
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_env("MONITOR_LOG")
                .unwrap_or_else(|_| "monitor_hub=info,tower_http=warn".into()),
        )
        .init();

    let args = parse_args()?;
    if let Some(source) = args.restore_to_new {
        let nodes = upload::restore_to_new(&source, &args.database)?;
        println!("Verified and restored {nodes} nodes into a new database. Sessions cleared.");
        return Ok(());
    }
    // Register SIGTERM before opening the database or binding the listener so
    // an early stop signal during startup triggers graceful shutdown (exit 0)
    // instead of the kernel's default termination (-15).
    let mut term = signal(SignalKind::terminate()).expect("listen for SIGTERM");
    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    let stopping = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let signal_task = {
        let shutdown_tx = shutdown_tx.clone();
        let stopping = stopping.clone();
        tokio::spawn(async move {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = term.recv() => {}
            }
            info!("shutting down");
            stopping.store(true, std::sync::atomic::Ordering::Release);
            let _ = shutdown_tx.send(true);
        })
    };

    std::fs::create_dir_all(&args.themes)?;
    let (notes, inbox) = tokio::sync::mpsc::channel(notify::QUEUE);
    // One-time credentials live beside the database, with the themes directory:
    // everything the operator backs up and moves together.
    let secrets = args.themes.parent().map(|p| p.to_path_buf()).unwrap_or_else(|| PathBuf::from("."));
    let app = Arc::new(App::new(
        Db::open(&args.database)?,
        args.site.clone(),
        args.themes.clone(),
        secrets,
        notes,
        shutdown_rx.clone(),
    ));
    let url = advertised_url(&args.site, args.listen);
    first_run(&app, &url)?;
    keep_private_proxy_trust(&app);
    for left in sweep_scratch(&app, std::time::Duration::ZERO) {
        info!("removed {}, left behind by an interrupted operation", left.display());
    }
    if *shutdown_rx.borrow() {
        signal_task.abort();
        return Ok(());
    }
    if exposed_over_plain_http(&url) {
        warn!(
            "this hub answers plain HTTP at {url}; sessions and agent tokens travel in the clear. \
             Put it behind a TLS reverse proxy -- the panel builds install commands from the \
             browser's own address, so nothing here has to change -- then --listen 127.0.0.1:PORT \
             so this port is no longer reachable in the clear"
        );
    }
    // The warning above derives from --site, the address the operator
    // advertises. This one derives from the socket actually open, and the two
    // diverge in the deployment that needs it most: `--site https://...` with
    // --listen left at its wildcard default prints nothing while the port answers
    // plain HTTP to anyone who finds it. The provisioning gate in `api` and the
    // X-Forwarded-Proto cookie flag both assume the proxy cannot be bypassed.
    else if !args.listen.ip().is_loopback() {
        warn!(
            "listening on {} in the clear. If a TLS proxy fronts this hub, callers can still reach \
             this port directly and set their own X-Forwarded-Proto -- --listen 127.0.0.1:{} so the \
             proxy is the only way in",
            args.listen,
            args.listen.port()
        );
    }
    // Checked once here, because the answer is static: `provisioning_allowed`
    // measures every request against --site, so a value that is not an https
    // domain permanently refuses adding and installing nodes however the panel is
    // reached. That refusal names the browser's address and the reverse proxy,
    // both of which are correct here, while the debug line naming --site is off
    // at the default log level. A warning rather than a fatal error: the hub
    // still serves everything else, and an operator upgrading into this check
    // should not lose a running hub. `install-hub.sh` refuses the same values
    // where they are entered.
    if !args.site.is_empty() && api::https_domain(&args.site).is_none() {
        warn!(
            "--site {} is not an https domain entry, so adding and installing nodes will be refused \
             however the panel is reached: it has to be https://, a domain rather than an address, \
             and nothing after the host",
            args.site
        );
    }

    let router = Router::new()
        // Agents.
        .route("/api/agent/ws", get(agent_ws::handler))
        .route("/api/agent/register", post(api::agent_register))
        .route("/install.sh", get(install_script))
        .route("/agent/{arch}", get(agent_binary))
        // Lightweight health probe for external monitors and container checks.
        .route("/healthz", get(|| async { (StatusCode::OK, "ok") }))
        // Convenience redirect for visitors guessing `/login` instead of `/admin/`.
        .route("/login", get(|| async { axum::response::Redirect::temporary("/admin/") }))
        // Read paths; the public page reaches these unauthenticated.
        .route("/api/me", get(api::me))
        .route("/api/nodes", get(api::nodes))
        .route("/api/nodes/{id}/metrics", get(api::metrics))
        .route("/api/ws", get(api::live_ws))
        .route("/api/themes/{short}/config", get(api::theme_config))
        // Sign-in.
        .route("/api/auth/confirm", post(confirmation::issue))
        .route("/api/auth/login", post(auth::login))
        .route("/api/auth/logout", post(auth::logout))
        .route("/api/auth/totp", get(auth::totp_begin).put(auth::totp_confirm).delete(auth::totp_disable))
        // Panel.
        .route("/api/nodes", post(api::create_node))
        .route("/api/register-window", post(api::open_register).delete(api::close_register))
        .route("/api/nodes/order", put(api::reorder_nodes))
        .route("/api/nodes/{id}", put(api::update_node).delete(api::delete_node))
        .route("/api/nodes/{id}/token", get(api::reveal_token).post(api::reset_token))
        .route("/api/nodes/{id}/traffic", put(api::patch_traffic))
        .route("/api/ping-tasks", get(api::ping_tasks).post(api::save_ping_task))
        .route("/api/ping-tasks/{id}", delete(api::delete_ping_task))
        .route("/api/sessions", get(api::sessions))
        .route("/api/sessions/{id}", delete(api::delete_session))
        .route("/api/settings", get(api::settings).put(api::save_settings))
        .route("/api/notify/status", get(notify::status))
        .route("/api/notify/test", post(notify::test))
        .route("/api/themes", get(api::themes))
        .route("/api/themes/{short}", delete(api::delete_theme))
        .route("/api/themes/{short}/preview", get(api::theme_preview))
        .route("/api/themes/{short}/update", post(api::update_theme))
        .route("/api/themes/{short}/config", put(api::save_theme_config))
        .route("/api/db", get(api::db_stats))
        .route("/api/db/backup", get(api::db_backup))
        .route("/api/db/vacuum", post(api::db_vacuum))
        .route("/api/geoip/recalculate", post(api::geoip_recalculate))
        .route("/api/geoip/update", post(api::geoip_update))
        .fallback(frontend::serve)
        // A report is a few hundred bytes; anything larger is not a report.
        // Layered before the merge below so the chunked uploads keep their own,
        // higher ceiling: layers only wrap the routes already in the router.
        .layer(tower_http::limit::RequestBodyLimitLayer::new(64 * 1024))
        // The two chunked uploads, merged beneath the origin gate rather than
        // beside it. They raise the ceiling on a single request -- one 4 MiB
        // piece -- not on the file behind it: a 256 MiB backup arrives as 64
        // such requests, so no reverse proxy needs to know the database size.
        // The whole-file ceilings live on `total` and are checked before the
        // first byte is sent.
        .merge(
            Router::new()
                .route("/api/db/restore", post(api::db_restore))
                .route("/api/themes", post(api::upload_theme))
                .layer(tower_http::limit::RequestBodyLimitLayer::new(api::MAX_CHUNK))
                .with_state(app.clone()),
        )
        // Cross-site writes are refused before any handler spends anything on
        // them -- layered after the merge so the two upload routes, the heaviest
        // writes the panel makes, stand behind the same gate as every other.
        // Reads, and requests without an Origin at all, pass through.
        .layer(axum::middleware::from_fn_with_state(app.clone(), same_origin))
        // Every /api answer is either per-request state or a credential, and
        // neither may sit in a shared cache: the panel's settings and session
        // list carry as much as the token read that already sets no-store
        // itself. Inserted rather than appended so handlers that name their own
        // policy (no-store on tokens and backups) keep it, and skipped for the
        // streamed frames, which carry their own per-tick freshness.
        .layer(axum::middleware::from_fn(no_store))
        // Excludes the agent binary and database backups: both are already
        // compressed and both are megabytes, so deflating them would consume the
        // cores argon2 and the SQLite writer share for no gain.
        .layer(
            tower_http::compression::CompressionLayer::new().compress_when(
                tower_http::compression::predicate::DefaultPredicate::new()
                    .and(tower_http::compression::predicate::NotForContentType::const_new(
                        "application/octet-stream",
                    ))
                    .and(|status: StatusCode, _: Version, _: &HeaderMap, _: &Extensions| {
                        status != StatusCode::SWITCHING_PROTOCOLS
                    }),
            ),
        )
        .with_state(app.clone());

    let listener = match tokio::net::TcpListener::bind(args.listen).await {
        Ok(listener) => listener,
        // A host that refuses the dual-stack wildcard must still start, and on
        // such a host IPv4 is all there is to serve.
        Err(e) if args.listen_defaulted && args.listen.is_ipv6() => {
            let v4 = SocketAddr::from(([0, 0, 0, 0], args.listen.port()));
            warn!("could not bind {} ({e}); falling back to {v4}", args.listen);
            tokio::net::TcpListener::bind(v4).await?
        }
        Err(e) => return Err(e.into()),
    };
    if *shutdown_rx.borrow() {
        signal_task.abort();
        return Ok(());
    }
    info!("listening on {} ({url})", listener.local_addr()?);

    let housekeeping_task = tokio::spawn(housekeeping(app.clone(), shutdown_rx.clone(), stopping.clone()));
    let deliver_task = tokio::spawn(notify::deliver(app.clone(), inbox, shutdown_rx.clone()));
    let watch_task = tokio::spawn(notify::watch(app.clone(), shutdown_rx.clone()));
    let broadcaster_task = tokio::spawn(stream::run_broadcaster(app.clone(), shutdown_rx.clone()));
    let flusher_task = tokio::spawn(telemetry_flusher(app.clone(), shutdown_rx.clone(), stopping.clone()));

    let serve_result = axum::serve(listener, router.into_make_service_with_connect_info::<SocketAddr>())
        .with_graceful_shutdown(wait_shutdown(shutdown_rx.clone()))
        .await;

    stopping.store(true, std::sync::atomic::Ordering::Release);
    let _ = shutdown_tx.send(true);
    signal_task.abort();

    // Wait for background tasks to finish their current DB step before the
    // Tokio runtime drops, avoiding shutdown timer panics on exit.
    let mut tasks = [housekeeping_task, watch_task, deliver_task, broadcaster_task, flusher_task];
    let drain = async {
        for task in &mut tasks {
            let _ = task.await;
        }
    };
    if tokio::time::timeout(std::time::Duration::from_secs(5), drain).await.is_err() {
        for task in &tasks {
            task.abort();
        }
    }
    // Final synchronous flush so zero buffered traffic, metrics, or pings are
    // lost on graceful restart/shutdown.
    let app_flush = app.clone();
    let _ = tokio::task::spawn_blocking(move || {
        if let Err(e) = app_flush.db.flush_telemetry(true) {
            warn!("final telemetry flush on shutdown failed: {e:#}");
        }
    })
    .await;
    serve_result?;
    Ok(())
}

/// Resolves once the shared shutdown signal turns true (including if it already
/// fired before this future was first polled).
pub(crate) async fn wait_shutdown(mut rx: tokio::sync::watch::Receiver<bool>) {
    let _ = rx.wait_for(|&stop| stop).await;
}

/// The address printed at startup: `--site` when given, otherwise the listen
/// address with any wildcard resolved to a concrete one, since
/// `http://0.0.0.0:28080` cannot be opened in a browser.
fn advertised_url(site: &str, listen: SocketAddr) -> String {
    if !site.is_empty() {
        return site.to_owned();
    }
    let ip =
        if listen.ip().is_unspecified() { outbound_ip().unwrap_or_else(|| listen.ip()) } else { listen.ip() };
    format!("http://{}", SocketAddr::new(ip, listen.port()))
}

/// This host's own address on its outbound route. Asking the kernel to route a
/// datagram it never sends is the cheapest way to select one interface among
/// several, and it answers without any network traffic. Behind NAT it yields the
/// private address, since the hub cannot know its public one, which is why
/// install-hub.sh prints the address it looked up instead.
fn outbound_ip() -> Option<IpAddr> {
    [("0.0.0.0:0", "1.1.1.1:80"), ("[::]:0", "[2606:4700:4700::1111]:80")].into_iter().find_map(
        |(bind, route_to)| {
            let socket = std::net::UdpSocket::bind(bind).ok()?;
            socket.connect(route_to).ok()?;
            socket.local_addr().ok().map(|addr| addr.ip())
        },
    )
}

/// True when the hub's own address transmits cookies and tokens in the clear.
/// Plain HTTP to loopback is local development; to anything else it means the
/// session cookie is readable by every intermediate hop.
///
/// A hub behind a TLS-terminating proxy or tunnel is excluded by either route:
/// `--site` is then the https:// address even though the listener speaks plain
/// HTTP, and without one the listener is on loopback, unreachable by others.
fn exposed_over_plain_http(site: &str) -> bool {
    let Some(rest) = site.strip_prefix("http://") else {
        return false;
    };
    !host_is_loopback(rest)
}

/// Loopback test over an `authority` such as `example.com:8080` or `[::1]:8080`.
/// IPv6 literals are bracketed, so the port is not split off at the first
/// colon.
fn host_is_loopback(authority: &str) -> bool {
    let authority = authority.split('/').next().unwrap_or("");
    // RFC 3986 places userinfo before the host, so `127.0.0.1:28080@example.com`
    // reads as loopback to any check splitting at the first colon while the
    // browser resolves the name that follows -- and this decides whether the
    // plaintext warning is printed at all. `provisioning_allowed` parses --site
    // with reqwest::Url and strips it there; both must agree.
    let authority = authority.rsplit('@').next().unwrap_or("");
    let host = match authority.strip_prefix('[') {
        Some(v6) => v6.split(']').next().unwrap_or(""),
        None => authority.split(':').next().unwrap_or(""),
    };
    // Parsed rather than prefix-matched: `127.example.com` is a registered name
    // resolving wherever its owner points it, and reading it as loopback would
    // suppress the only warning that the cookie travels in the clear.
    host.is_empty() || host == "localhost" || host.parse::<IpAddr>().is_ok_and(|a| a.is_loopback())
}

/// Sets a one-time admin password when the database is first created, since a
/// fresh hub is otherwise inaccessible until the operator has signed in once.
///
/// The password is written to `<secrets>/initial-password`, 0600, and never to
/// stdout: a unit's stdout lands in the journal, readable by the adm and
/// systemd-journal groups for as long as the logs live, and the hub cannot
/// unsay it there. The file is removed by the sign-in that spends the
/// credential, so what remains afterwards is the hash and nothing else.
///
/// No latency probes are seeded. The old set of three Zhejiang carrier probes
/// assumed a Chinese audience every fresh install has to prove it does not
/// have; an operator who wants the delay page populated adds a probe under
/// 延迟检测 in a few clicks, with targets they chose.
pub(crate) fn first_run(app: &App, url: &str) -> Result<()> {
    if app.db.checked_setting("admin_password_hash")?.is_some() {
        return Ok(());
    }
    let password = auth::random_token()[..24].to_owned();
    // The file lands before the hash does. The other order -- hash committed,
    // then a disk error takes the process down -- leaves a restart facing a
    // database that already has a password and no file holding it: every later
    // boot takes the early return above and the credential is unreachable
    // forever. Writing the file first inverts the failure: a restart that finds
    // no hash generates a fresh password and overwrites the file, which an
    // operator who just watched the first boot fail reads instead.
    let file = app.secrets.join("initial-password");
    std::fs::create_dir_all(&app.secrets)?;
    // Owner-only from its first byte rather than from a chmod after the write:
    // between the two it would hold the administrator's password under
    // whatever the umask allows, in a directory anyone may walk where the
    // deployment is not the installer's.
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    std::io::Write::write_all(&mut options.open(&file)?, format!("{password}\n").as_bytes())?;
    // A file an earlier hub left with wider permissions keeps them through the
    // rewrite above, which only truncates.
    #[cfg(unix)]
    std::fs::set_permissions(&file, {
        use std::os::unix::fs::PermissionsExt;
        std::fs::Permissions::from_mode(0o600)
    })?;
    // Written out rather than left to the default, on the very first start, and
    // before the password: `keep_private_proxy_trust` tells a fresh database
    // from one installed before this by the absence of a password, so the row
    // has to be there the moment there is one. The other order left a start
    // that failed between the two writes to be read, on the next one, as an old
    // install that never touched the switch -- and trusted. A row that says
    // "off" keeps a fresh install from being taken for that.
    app.db.set("trust_private_xff", "off")?;
    app.db.set("initial_password_active", "on")?;
    app.db.set("admin_password_hash", &auth::hash_password(&password)?)?;
    println!(
        "\n  Monitor hub is ready.\n\n  \
         Sign in at {url}/admin\n  \
         Password: in {} (0600, removed at first sign-in)\n\n  \
         Change it, and set up two-factor, under Security.\n",
        file.display()
    );
    Ok(())
}

/// Billing cycles as whole months. `once` has none, so it never rolls over.
fn cycle_months(cycle: &str) -> Option<u32> {
    Some(match cycle {
        "monthly" => 1,
        "quarterly" => 3,
        "semiannual" => 6,
        "yearly" => 12,
        "biennial" => 24,
        "triennial" => 36,
        "quadrennial" => 48,
        "quinquennial" => 60,
        _ => return None,
    })
}

/// Advances `date` by `months`, targeting `anchor_day` clamped to the target
/// month's final calendar day so month-end billing dates recover after short
/// months (e.g. Jan 31 → Feb 28 → Mar 31 → Apr 30 → May 31).
fn add_months_anchored(date: NaiveDate, months: u32, anchor_day: u32) -> Option<NaiveDate> {
    let shifted = date.checked_add_months(Months::new(months))?;
    let target_day = anchor_day.max(date.day()).clamp(1, 31);
    let last = NaiveDate::from_ymd_opt(
        if shifted.month() == 12 { shifted.year() + 1 } else { shifted.year() },
        if shifted.month() == 12 { 1 } else { shifted.month() + 1 },
        1,
    )?
    .pred_opt()?
    .day();
    NaiveDate::from_ymd_opt(shifted.year(), shifted.month(), target_day.min(last))
}

/// A node still reporting past its expiry date has been renewed, so the date is
/// rolled forward by whole cycles until it lies in the future.
fn renewed(expires: NaiveDate, cycle: &str, today: NaiveDate, anchor_day: Option<u32>) -> Option<NaiveDate> {
    let step = cycle_months(cycle)?;
    let anchor = anchor_day.unwrap_or_else(|| expires.day()).max(expires.day());
    let mut next = expires;
    while next < today {
        next = add_months_anchored(next, step, anchor)?;
    }
    (next != expires).then_some(next)
}

pub(crate) fn renew_online_nodes(app: &App) -> Result<()> {
    // The hub's local timezone, as with the traffic boundaries: an expiry date
    // is one a person entered, and on a UTC+8 hub `Utc` reports the previous day
    // until 08:00 while the panel already shows it expired.
    let today = Local::now().date_naive();
    let online: Vec<i64> = app.agents.read().unwrap_or_else(|e| e.into_inner()).keys().copied().collect();
    let nodes = app.db.nodes()?;
    let anchors = app.db.renew_anchors()?;
    let mut rolled = Vec::new();
    for node in &nodes {
        // Opt-in per node: a machine still reporting past its plan is as likely
        // to deserve a hand-entered date as an automatic roll.
        if !node.auto_renew || !online.contains(&node.id) {
            continue;
        }
        let Some(expires) = node.expires_at.as_deref().and_then(|d| d.parse::<NaiveDate>().ok()) else {
            continue;
        };
        let anchor = anchors.get(&node.id).copied().unwrap_or_else(|| expires.day()).max(expires.day());
        let Some(next) = renewed(expires, &node.billing_cycle, today, Some(anchor)) else { continue };
        app.db.set_expiry(node.id, &next.to_string(), (anchor >= 29).then_some(anchor))?;
        info!("node {} is still up past {expires}, expiry rolled to {next}", node.name);
        rolled.push((node.name.as_str(), format!("{expires} → {next}")));
    }
    notify::renewed(app, rolled);
    Ok(())
}

/// Coalesced telemetry persistence loop:
/// - Every 60s: flushes dirty `traffic` + `last_seen` rows in one small (~4-page) transaction.
/// - Every 5 minutes (or on local calendar day rollover / buffer backstop):
///   flushes buffered `metric` + `ping_record` rows in the same single transaction
///   so multiple minutes per node land on the same B-tree leaf page.
async fn telemetry_flusher(
    app: Shared,
    shutdown: tokio::sync::watch::Receiver<bool>,
    stopping: Arc<std::sync::atomic::AtomicBool>,
) {
    let mut ticker = tokio::time::interval(std::time::Duration::from_secs(60));
    ticker.tick().await;
    let mut ticks: u64 = 0;
    let mut last_day = Local::now().date_naive();
    loop {
        tokio::select! {
            biased;
            _ = wait_shutdown(shutdown.clone()) => break,
            _ = ticker.tick() => {}
        }
        if stopping.load(std::sync::atomic::Ordering::Acquire) {
            break;
        }
        ticks += 1;
        let today = Local::now().date_naive();
        let day_rolled = today != last_day;
        last_day = today;
        let include_history = day_rolled || ticks.is_multiple_of(5) || app.db.telemetry_needs_flush();
        if day_rolled {
            api::invalidate_snapshot(&app);
        }
        let app_bg = app.clone();
        let _ = tokio::task::spawn_blocking(move || {
            if let Err(e) = app_bg.db.flush_telemetry(include_history) {
                warn!("periodic telemetry flush failed: {e:#}");
            }
        })
        .await;
    }
}

/// Expires sessions, trims history, rolls over expiry dates and sends the daily
/// expiry digest, once an hour. All SQLite work runs on a blocking thread in
/// bounded chunks so startup readiness and live traffic are never stalled.
async fn housekeeping(
    app: Shared,
    shutdown: tokio::sync::watch::Receiver<bool>,
    stopping: Arc<std::sync::atomic::AtomicBool>,
) {
    let mut ticker = tokio::time::interval(std::time::Duration::from_secs(3_600));
    loop {
        tokio::select! {
            biased;
            _ = wait_shutdown(shutdown.clone()) => break,
            _ = ticker.tick() => {}
        }
        if stopping.load(std::sync::atomic::Ordering::Acquire) {
            break;
        }
        let (app_bg, stopping_bg) = (app.clone(), stopping.clone());
        let _ = tokio::task::spawn_blocking(move || {
            let keep = (app_bg.db.retention_metrics_days(), app_bg.db.retention_ping_days());
            if let Err(e) = app_bg
                .db
                .prune_until(keep.0, keep.1, || stopping_bg.load(std::sync::atomic::Ordering::Acquire))
            {
                warn!("pruning history failed: {e:#}");
            }
            if stopping_bg.load(std::sync::atomic::Ordering::Acquire) {
                return;
            }
            if let Err(e) = app_bg.db.expire_sessions() {
                warn!("expiring sessions failed: {e:#}");
            }
            // What an interrupted operation left, a day on: an upload nobody is
            // finishing -- the backup or theme archive as it arrived, left by a
            // dialog closed or a tab navigated away from -- and what a kill ended
            // under way, an export, a restore, an install, a download. Anything
            // younger may be the one running now.
            for left in sweep_scratch(&app_bg, std::time::Duration::from_secs(86_400)) {
                info!("removed {}, an upload nothing finished", left.display());
            }
            if let Err(e) = renew_online_nodes(&app_bg) {
                warn!("rolling expiry dates failed: {e:#}");
            }
            agent_ws::retry_missing_countries(&app_bg);
        })
        .await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::{StatusCode, Uri};

    fn app(site: &str) -> App {
        App::new(
            Db::open(":memory:").unwrap(),
            site.into(),
            PathBuf::from("themes"),
            crate::test_support::scratch_dir("monitor-hub-test"),
            tokio::sync::mpsc::channel(1).0,
            tokio::sync::watch::channel(false).1,
        )
    }

    /// An instance on a database file under `dir`, with the themes and the
    /// GeoIP directory beside it, as a deployment has them.
    fn file_app(dir: &std::path::Path) -> App {
        let themes = dir.join("themes");
        std::fs::create_dir_all(&themes).unwrap();
        App::new(
            Db::open(dir.join("monitor.db").to_str().unwrap()).unwrap(),
            String::new(),
            themes.clone(),
            dir.to_path_buf(),
            tokio::sync::mpsc::channel(1).0,
            tokio::sync::watch::channel(false).1,
        )
    }

    /// A request as a reverse proxy would forward it, or as it arrives with none
    /// in front.
    fn proto(forwarded: Option<&str>) -> HeaderMap {
        let mut headers = HeaderMap::new();
        if let Some(scheme) = forwarded {
            headers.insert("x-forwarded-proto", scheme.parse().unwrap());
        }
        headers
    }

    /// Whichever wildcard this kernel supports must parse and carry the default
    /// port; a typo here would surface only as a refused bind at startup.
    #[test]
    fn the_default_listener_is_a_wildcard_on_the_default_port() {
        let addr: SocketAddr = default_listen().parse().expect("the default must parse");
        assert!(addr.ip().is_unspecified(), "{addr}");
        assert_eq!(addr.port(), 28_080);
    }

    #[test]
    fn an_expired_node_that_is_still_up_rolls_forward_whole_cycles() {
        let d = |s: &str| s.parse::<NaiveDate>().unwrap();
        // One day past a monthly expiry: the next month, clamped to its end.
        assert_eq!(renewed(d("2026-01-31"), "monthly", d("2026-02-01"), None), Some(d("2026-02-28")));
        // Month-end anchor recovers after short months: Jan 31 → Feb 28 → Mar 31 → Apr 30 → May 31.
        let feb = renewed(d("2027-01-31"), "monthly", d("2027-02-01"), Some(31)).unwrap();
        assert_eq!(feb, d("2027-02-28"));
        let mar = renewed(feb, "monthly", d("2027-03-01"), Some(31)).unwrap();
        assert_eq!(mar, d("2027-03-31"));
        let apr = renewed(mar, "monthly", d("2027-04-01"), Some(31)).unwrap();
        assert_eq!(apr, d("2027-04-30"));
        let may = renewed(apr, "monthly", d("2027-05-01"), Some(31)).unwrap();
        assert_eq!(may, d("2027-05-31"));
        // Skipping multiple cycles in one jump also preserves the original anchor day.
        assert_eq!(renewed(d("2027-01-31"), "monthly", d("2027-05-01"), None), Some(d("2027-05-31")));
        // Leap-day yearly plans return to Feb 29 on the next leap year.
        assert_eq!(renewed(d("2024-02-29"), "yearly", d("2028-02-01"), Some(29)), Some(d("2028-02-29")));
        // Years overdue: cycles are added until the date is in the future.
        assert_eq!(renewed(d("2024-03-10"), "yearly", d("2026-08-28"), None), Some(d("2027-03-10")));
        // Not yet due, and one-off billing: both left unchanged.
        assert_eq!(renewed(d("2026-09-01"), "monthly", d("2026-08-28"), None), None);
        assert_eq!(renewed(d("2020-01-01"), "once", d("2026-08-28"), None), None);
    }

    #[test]
    fn renewal_anchor_survives_expiry_updates_and_clears_on_manual_override_or_delete() {
        let app = app("");
        let id = app
            .db
            .create_node(
                &db::Node {
                    name: "month-end".into(),
                    billing_cycle: "monthly".into(),
                    expires_at: Some("2027-01-31".into()),
                    auto_renew: true,
                    ..Default::default()
                },
                "tok-anchor",
            )
            .unwrap();
        assert_eq!(app.db.renew_anchors().unwrap().get(&id), Some(&31));
        // Rolling to Feb 28 keeps the 31-day anchor.
        app.db.set_expiry(id, "2027-02-28", Some(31)).unwrap();
        assert_eq!(app.db.renew_anchors().unwrap().get(&id), Some(&31));
        // Manual edit to the 15th clears the anchor.
        let patch: db::NodePatch =
            serde_json::from_value(serde_json::json!({"expires_at": "2027-03-15"})).unwrap();
        app.db.update_node(id, &patch).unwrap();
        assert_eq!(app.db.renew_anchors().unwrap().get(&id), None);
        // Setting back to the 30th records 30, and deleting the node cleans it up.
        let patch: db::NodePatch =
            serde_json::from_value(serde_json::json!({"expires_at": "2027-04-30"})).unwrap();
        app.db.update_node(id, &patch).unwrap();
        assert_eq!(app.db.renew_anchors().unwrap().get(&id), Some(&30));
        app.db.delete_node(id).unwrap();
        assert!(app.db.renew_anchors().unwrap().is_empty());
    }

    #[tokio::test]
    async fn an_unknown_api_path_is_a_404_not_the_single_page_app() {
        let app = Arc::new(app("http://localhost:8080"));
        let spa = |p: &str| frontend::serve(State(app.clone()), HeaderMap::new(), p.parse::<Uri>().unwrap());

        // The case that would conceal a misconfigured OAuth callback.
        assert_eq!(spa("/api/oauth_callback?code=x").await.status(), StatusCode::NOT_FOUND);
        assert_eq!(spa("/api/nope").await.status(), StatusCode::NOT_FOUND);
        assert_eq!(spa("/api").await.status(), StatusCode::NOT_FOUND);

        // Client-side routes still fall through to the app.
        assert_eq!(spa("/admin").await.status(), StatusCode::OK);
        assert_eq!(spa("/").await.status(), StatusCode::OK);
        // A path merely beginning with "api" is not an API path.
        assert_eq!(spa("/apiary").await.status(), StatusCode::OK);

        // A path naming a file is not a client route either: answering
        // /robots.txt with the app shell hands a 200 HTML page to whatever
        // asked for a file.
        for file in ["/robots.txt", "/favicon.ico", "/random.txt"] {
            assert_eq!(spa(file).await.status(), StatusCode::NOT_FOUND, "{file}");
        }
    }

    /// A build writes hashed filenames under `assets/`, so a miss there means a
    /// tab left open across a deploy. Answering with index.html would hand a
    /// script tag HTML, failing on MIME type long after the request that caused
    /// it. Both bundles share the same fallback, so both must refuse.
    #[tokio::test]
    async fn a_missing_hashed_asset_is_a_404_not_the_single_page_app() {
        let app = Arc::new(app("http://localhost:8080"));
        let spa = |p: &str| frontend::serve(State(app.clone()), HeaderMap::new(), p.parse::<Uri>().unwrap());

        assert_eq!(spa("/assets/index-STALE.js").await.status(), StatusCode::NOT_FOUND);
        assert_eq!(spa("/admin/assets/index-STALE.js").await.status(), StatusCode::NOT_FOUND);

        // A route merely beginning with those letters is still a route.
        assert_eq!(spa("/assetsomething").await.status(), StatusCode::OK);
        // A deep client route still reloads into the app.
        assert_eq!(spa("/node/7").await.status(), StatusCode::OK);
    }

    /// What determines the Secure flag: `--site` when set, otherwise the proxy in
    /// front -- the default ip:port deployment, where the hub does not know its
    /// own address.
    #[test]
    fn the_cookie_flag_follows_site_when_it_is_set_and_the_proxy_when_it_is_not() {
        // Local development: no Secure flag, or the browser discards the cookie
        // entirely.
        for local in ["http://127.0.0.1:28080", "http://localhost:28080", "http://[::1]:28080"] {
            assert!(!app(local).secure_cookies(&proto(None)), "{local}");
            assert!(!exposed_over_plain_http(local), "{local} is not exposed");
        }
        // A configured --site takes precedence over the request in both
        // directions: operator configuration outranks a client-settable header.
        assert!(app("https://hub.example.com").secure_cookies(&proto(Some("http"))));
        assert!(!app("http://hub.example.com").secure_cookies(&proto(Some("https"))));
        assert!(!exposed_over_plain_http("https://m.example.com"));
        // A registered name is not an address however it begins: reading one as
        // loopback would suppress the plaintext-cookie warning.
        assert!(exposed_over_plain_http("http://127.example.com"));
        assert!(exposed_over_plain_http("http://127.0.0.1.nip.io"));
        // Nor is userinfo an address: the host follows the '@', and reading the
        // part before it as loopback suppresses the same warning.
        assert!(exposed_over_plain_http("http://127.0.0.1:28080@hub.example.com"));
        assert!(!app("http://127.0.0.1:28080@hub.example.com").secure_cookies(&proto(None)));

        // Without --site the proxy's header is the only indication of scheme.
        let bare = app("");
        assert!(!bare.secure_cookies(&proto(None)), "plain HTTP, answered directly");
        assert!(bare.secure_cookies(&proto(Some("https"))));
        // Chained proxies append, so the browser's own hop is the first value.
        assert!(bare.secure_cookies(&proto(Some("https, http"))));
        assert!(!bare.secure_cookies(&proto(Some("http, https"))));
    }

    /// A hub serving in the clear must report it, and a wildcard listener is not
    /// an address anyone can open. Both concern the URL the hub advertises, which
    /// is `--site` only when one is set.
    #[test]
    fn the_advertised_url_resolves_a_wildcard_listener_and_defers_to_site() {
        let listen = |s: &str| s.parse::<SocketAddr>().unwrap();
        assert_eq!(
            advertised_url("https://hub.example.com", listen("127.0.0.1:28080")),
            "https://hub.example.com"
        );
        assert_eq!(advertised_url("", listen("127.0.0.1:9911")), "http://127.0.0.1:9911");
        assert_eq!(advertised_url("", listen("[::1]:9911")), "http://[::1]:9911");
        // Genuinely in the clear: warn, and still no Secure flag, which is what
        // makes the warning worth printing.
        for remote in ["http://203.0.113.10:28080", "http://hub.example.com"] {
            assert!(!app(remote).secure_cookies(&proto(None)), "{remote}");
            assert!(exposed_over_plain_http(remote), "{remote} is exposed");
        }

        let resolved = advertised_url("", listen("0.0.0.0:28080"));
        assert!(resolved.starts_with("http://") && resolved.ends_with(":28080"), "{resolved}");
        // A host with no outbound route keeps the wildcard, there being nothing
        // else to print; anywhere else the wildcard must not appear.
        if outbound_ip().is_some() {
            assert!(!resolved.contains("0.0.0.0"), "{resolved}");
            assert!(exposed_over_plain_http(&resolved), "{resolved} is exposed");
        }
    }

    #[test]
    fn the_public_page_is_on_unless_it_is_switched_off() {
        let app = app("http://x");
        assert!(app.public_page());
        app.db.set("public_page", "off").unwrap();
        assert!(!app.public_page());
        app.db.set("public_page", "on").unwrap();
        assert!(app.public_page());
    }

    /// The pin names both architectures the relay serves, in the one digest
    /// format the check reads, and nothing for an architecture it does not.
    /// A line of the wrong shape is skipped rather than half-parsed: the check
    /// that consumes this refuses to serve without a digest, so a malformed pin
    /// stops installs instead of weakening them.
    #[test]
    fn the_agent_pin_names_both_architectures_and_only_them() {
        for arch in ["x86_64", "aarch64"] {
            let sha = pinned_sha(arch).unwrap_or_else(|| panic!("{arch} must be pinned"));
            assert_eq!(sha.len(), 64, "{arch}: a sha256 is 64 hex characters");
            assert!(sha.chars().all(|c| c.is_ascii_hexdigit()), "{arch}: hex only");
        }
        assert!(pinned_sha("riscv64").is_none(), "an unpinned architecture has no digest");
    }

    /// What the cross-origin gate compares: an Origin naming the Host passes in
    /// every spelling the panel and its proxies produce, and one naming anything
    /// else does not. Ports are compared when the Origin carries one, and an
    /// IPv6 literal compares by its address rather than its brackets.
    #[test]
    fn an_origin_is_judged_against_the_host_it_names() {
        let ok = [
            ("https://hub.example.com", "hub.example.com"),
            ("https://hub.example.com", "hub.example.com:443"),
            ("https://hub.example.com:8443", "hub.example.com:8443"),
            ("http://127.0.0.1:28080", "127.0.0.1:28080"),
            ("http://[::1]:28080", "[::1]:28080"),
            ("https://HUB.Example.com", "hub.example.com"),
        ];
        for (origin, host) in ok {
            assert!(origin_names_host(origin, host), "{origin} names {host}");
        }
        let refused = [
            ("https://evil.example", "hub.example.com"),
            ("https://hub.example.com:9999", "hub.example.com"),
            ("https://hub.example.com:9999", "hub.example.com:8443"),
            ("https://127.0.0.1:28080@evil.example", "127.0.0.1:28080"),
            ("not a url", "hub.example.com"),
        ];
        for (origin, host) in refused {
            assert!(!origin_names_host(origin, host), "{origin} must not pass for {host}");
        }
        assert!(
            !origin_names_host("http://hub.example.com", "hub.example.com:8443"),
            "default port in Origin must not match an explicit non-default port in Host"
        );
        assert!(
            !origin_names_host_checked("http://hub.example.com", "hub.example.com", true),
            "plaintext http Origin must not pass when HTTPS is required"
        );
        assert!(origin_names_host_checked("https://hub.example.com", "hub.example.com", true));
    }

    /// The proxy is a hub setting rather than an install-command argument, so
    /// this is the only place the URL is built. A trailing slash in the setting
    /// must not become a double slash the proxy will not match. The URL itself
    /// names the pinned codename tag rather than "latest", whose release in the
    /// monorepo may be the hub's or a theme's.
    #[test]
    fn a_github_proxy_prefixes_the_release_url_and_an_empty_one_does_not() {
        let app = app("");
        let direct = release_url(&app, "x86_64");
        assert!(
            direct.starts_with(&format!("https://github.com/{AGENT_REPO}/releases/download/{AGENT_TAG}/")),
            "{direct}"
        );

        for set in ["https://ghfast.top", "https://ghfast.top/", "  https://ghfast.top/  "] {
            app.db.set("github_proxy", set).unwrap();
            assert_eq!(release_url(&app, "x86_64"), format!("https://ghfast.top/{direct}"), "{set:?}");
        }
        // Cleared in the panel, which stores an empty string rather than removing
        // the row.
        app.db.set("github_proxy", "").unwrap();
        assert_eq!(release_url(&app, "x86_64"), direct);
    }

    #[test]
    fn first_run_sets_a_password_once_and_leaves_it_alone_after() {
        let app = app("http://x");
        first_run(&app, "http://x").unwrap();
        let hash = app.db.get("admin_password_hash").unwrap();
        assert!(hash.starts_with("$argon2"));
        first_run(&app, "http://x").unwrap();
        assert_eq!(app.db.get("admin_password_hash").unwrap(), hash, "must not rotate on restart");
    }

    /// A first boot that dies writing the password file must leave no hash
    /// behind: the other order committed the hash first, and the restart then
    /// took the "already initialised" early return forever -- a hub that starts
    /// and can never be signed in to. With the file first, a failed boot simply
    /// tries again.
    #[test]
    fn a_first_boot_that_fails_to_write_the_password_file_leaves_no_hash_behind() {
        let app = app("http://x");
        // A file where the secrets directory should be: create_dir_all fails,
        // standing in for the disk-full or read-only data directory.
        let name = app.secrets.file_name().unwrap().to_string_lossy().into_owned();
        let blocker = app.secrets.with_file_name(format!("{name}.blocker"));
        std::fs::write(&blocker, b"").unwrap();
        let mut blocked = app;
        blocked.secrets = blocker.clone();

        assert!(first_run(&blocked, "http://x").is_err(), "the write fails");
        assert!(
            blocked.db.get("admin_password_hash").is_none(),
            "a restart must get a fresh password, not a hash with no credential behind it"
        );

        // The retry, on a data directory that works this time: the file the
        // failed boot never wrote lands now.
        blocked.secrets = app_secrets_dir();
        first_run(&blocked, "http://x").unwrap();
        assert!(blocked.secrets.join("initial-password").is_file());
        assert!(blocked.db.get("admin_password_hash").is_some());
        let _ = std::fs::remove_file(&blocker);
        let _ = std::fs::remove_dir_all(&blocked.secrets);
    }

    /// A fresh tempdir for the test above's second half, separate from the
    /// helper's own (which `blocked` no longer owns).
    fn app_secrets_dir() -> PathBuf {
        std::env::temp_dir().join(format!(
            "monitor-hub-firstrun-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        ))
    }

    /// The one-time password is a 0600 file beside the database, never stdout:
    /// a unit's stdout is the journal, and the journal outlives the credential.
    /// What it holds opens the door the hash guards, and the sign-in that
    /// spends it removes it -- asserted here against `verify_password`, the
    /// same check the login route runs.
    #[test]
    fn the_one_time_password_lands_in_a_private_file_the_first_sign_in_removes() {
        use std::os::unix::fs::PermissionsExt;
        let app = app("http://x");
        first_run(&app, "http://x").unwrap();
        let file = app.secrets.join("initial-password");
        let written = std::fs::read_to_string(&file).unwrap();
        let password = written.trim();
        assert_eq!(password.len(), 24, "the 24-character one-time password");
        let hash = app.db.get("admin_password_hash").unwrap();
        assert!(
            crate::auth::verify_password(password, &hash),
            "what the file holds is what the hash was made from"
        );
        let mode = std::fs::metadata(&file).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600, "owner only");

        // The spending sign-in removes it, and only that: a restart before any
        // sign-in keeps the file where the operator was told it is.
        first_run(&app, "http://x").unwrap();
        assert!(file.exists(), "a restart alone must not remove it");
        let _ = std::fs::remove_file(&file);
        let _ = std::fs::remove_dir_all(&app.secrets);
    }

    /// Nothing is seeded on a first boot: no probe, no node, no assumption
    /// about which network the operator measures. The delay page answers an
    /// empty fleet like any other page.
    #[test]
    fn a_first_boot_seeds_no_probes() {
        let app = app("http://x");
        first_run(&app, "http://x").unwrap();
        assert!(app.db.ping_tasks().unwrap().is_empty(), "no carrier probes are assumed");
        let _ = std::fs::remove_dir_all(&app.secrets);
    }

    #[test]
    fn a_scratch_guard_removes_what_it_names_when_it_goes_out_of_scope() {
        let base = crate::test_support::scratch_dir("monitor-hub-guard");
        std::fs::create_dir_all(base.join("tree").join("inner")).unwrap();
        let (file, tree, gone) = (base.join("file.tmp"), base.join("tree"), base.join("already-gone.tmp"));
        std::fs::write(&file, "half written").unwrap();
        {
            let (_file, _tree) = (Scratch::new(&file), Scratch::new(&tree));
            assert!(file.is_file() && tree.is_dir(), "still there while the guards live");
        }
        assert!(!file.exists() && !tree.exists(), "gone with them, a file and a tree alike");
        // One naming a path that is already gone is no error.
        drop(Scratch::new(&gone));
    }

    /// What an interrupted export, restore, theme install and download leave,
    /// an upload walked out on, and the directories a killed theme install
    /// leaves -- and nothing that is the operator's.
    #[test]
    fn startup_removes_what_interrupted_operations_left_and_nothing_else() {
        let base = crate::test_support::scratch_dir("monitor-hub-sweep");
        std::fs::create_dir_all(base.join("geoip")).unwrap();
        let app = file_app(&base);
        let (themes, geoip) = (app.themes.clone(), base.join("geoip"));
        let stale = [
            base.join("monitor.db.backup-80b4d5e38cec9855.tmp"),
            base.join("monitor.db.restoring-1f2e3d4c5b6a7988.tmp"),
            base.join("monitor.db.restoring-1f2e3d4c5b6a7988.tmp-wal"),
            // The rollback journal SQLite keeps beside a copy while a write is under way.
            base.join("monitor.db.restoring-1f2e3d4c5b6a7988.tmp-journal"),
            // A restore upload and a theme upload that nobody finished: the
            // backup and the archive exactly as they arrived.
            base.join("monitor.db.upload"),
            themes.join(".upload.tar.gz"),
            themes.join(".installing-9a8b7c6d5e4f3210.tar.gz"),
            geoip.join("country.5c4b3a2a1b0c9d8e.part"),
            // The fixed names the GeoIP download used before it named per call.
            geoip.join("country.part"),
        ];
        for path in &stale {
            std::fs::write(path, "left over").unwrap();
        }
        // What a theme install makes and a kill leaves where it was: the
        // directory being unpacked into, and the theme it was replacing, moved
        // aside.
        let leftovers = [themes.join(".staging-9a8b7c6d5e4f3210"), themes.join(".replaced-1f2e3d4c5b6a7988")];
        for dir in &leftovers {
            std::fs::create_dir_all(dir.join("dist")).unwrap();
            std::fs::write(dir.join("dist/index.html"), "half of it").unwrap();
        }
        let kept = [
            geoip.join("country.mmdb"),
            base.join("notes.txt"),
            base.join("my-backup-notes.tmp"),
            base.join("monitor.db.backup-notes"),
            themes.join("komari-likely/dist/index.html"),
        ];
        for path in &kept {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "the operator's").unwrap();
        }

        let removed = sweep_scratch(&app, std::time::Duration::ZERO);

        assert_eq!(removed.len(), stale.len() + leftovers.len(), "removed {removed:?}");
        for path in stale.iter().chain(&leftovers) {
            assert!(!path.exists(), "{} should have been removed", path.display());
        }
        for path in &kept {
            assert!(path.is_file(), "{} is not the hub's to remove", path.display());
        }
        assert!(themes.join("komari-likely").is_dir() && base.join("monitor.db").is_file());
    }

    /// The hourly pass meets operations in flight: an export being written, a
    /// restore between its upload and its copy, a theme archive about to be
    /// unpacked, a GeoIP database half downloaded, and a panel a minute into
    /// sending a backup. The hub must not pull any of them from under the
    /// operation. Only what has sat untouched for a day is nobody's.
    #[test]
    fn the_hourly_pass_leaves_what_an_operation_may_still_be_using() {
        let base = crate::test_support::scratch_dir("monitor-hub-sweep-hourly");
        std::fs::create_dir_all(base.join("geoip")).unwrap();
        let app = file_app(&base);
        let themes = app.themes.clone();
        let in_use = [
            base.join("monitor.db.backup-80b4d5e38cec9855.tmp"),
            base.join("monitor.db.restoring-1f2e3d4c5b6a7988.tmp"),
            base.join("monitor.db.upload"),
            themes.join(".upload.tar.gz"),
            themes.join(".installing-9a8b7c6d5e4f3210.tar.gz"),
            base.join("geoip/country.5c4b3a2a1b0c9d8e.part"),
        ];
        for path in &in_use {
            std::fs::write(path, "half of it").unwrap();
        }
        std::fs::create_dir_all(themes.join(".staging-fresh/dist")).unwrap();
        let day = std::time::Duration::from_secs(86_400);
        let now = std::time::SystemTime::now();
        let two_days_later = now + std::time::Duration::from_secs(2 * 86_400);

        assert!(sweep_scratch_at(&app, day, now).is_empty(), "while the operations are under way");
        assert!(in_use.iter().all(|p| p.is_file()) && themes.join(".staging-fresh").is_dir());

        let removed = sweep_scratch_at(&app, day, two_days_later);
        assert_eq!(removed.len(), in_use.len() + 1, "removed {removed:?}");
        assert!(in_use.iter().all(|p| !p.exists()) && !themes.join(".staging-fresh").exists());
    }

    /// A fresh install does not trust private-network proxies; an installed one
    /// keeps trusting them as it always did, and one whose operator said no
    /// keeps that.
    #[test]
    fn a_fresh_install_does_not_trust_private_proxies_and_an_installed_one_keeps_doing_so() {
        let fresh = app("https://x");
        keep_private_proxy_trust(&fresh);
        assert!(!crate::auth::trust_private_xff(&fresh));
        assert_eq!(fresh.db.get("trust_private_xff"), None, "nothing is written for a fresh database");

        // Installed before the switch existed: no row, or a blank one.
        for blank in [None, Some("")] {
            let installed = app("https://x");
            installed.db.set("admin_password_hash", "a hash").unwrap();
            if let Some(blank) = blank {
                installed.db.set("trust_private_xff", blank).unwrap();
            }
            keep_private_proxy_trust(&installed);
            assert!(crate::auth::trust_private_xff(&installed), "as it always did");
            assert_eq!(installed.db.get("trust_private_xff").as_deref(), Some("on"));
        }

        let refused = app("https://x");
        refused.db.set("admin_password_hash", "a hash").unwrap();
        refused.db.set("trust_private_xff", "off").unwrap();
        keep_private_proxy_trust(&refused);
        assert!(!crate::auth::trust_private_xff(&refused));
    }

    /// The start after the first one has a password to see, and must not take
    /// a fresh install for an old one on that account -- in the order the hub
    /// runs the two, `first_run` first. And what a first start leaves if it is
    /// cut off after writing the row but before the password: no password, so
    /// nothing to be taken for an old install, and the next start completes it.
    #[test]
    fn a_fresh_install_is_still_untrusting_on_its_second_start() {
        let fresh = app("https://x");
        first_run(&fresh, "https://x").unwrap();
        keep_private_proxy_trust(&fresh);
        assert_eq!(fresh.db.get("trust_private_xff").as_deref(), Some("off"));
        assert!(!crate::auth::trust_private_xff(&fresh));

        let cut_short = app("https://x");
        cut_short.db.set("trust_private_xff", "off").unwrap();
        keep_private_proxy_trust(&cut_short);
        assert_eq!(cut_short.db.get("trust_private_xff").as_deref(), Some("off"), "no password yet");
        assert_eq!(cut_short.db.get("admin_password_hash"), None, "nothing written that was not asked for");
        first_run(&cut_short, "https://x").unwrap();
        keep_private_proxy_trust(&cut_short);
        assert_eq!(cut_short.db.get("trust_private_xff").as_deref(), Some("off"));
        assert!(!crate::auth::trust_private_xff(&cut_short));
    }

    /// Where each architecture's verified agent is kept once fetched.
    #[test]
    fn each_architecture_has_one_place_its_verified_agent_is_kept() {
        let (x86, arm) = (relayed("x86_64").unwrap(), relayed("aarch64").unwrap());
        assert!(!std::ptr::eq(x86, arm), "a slot of its own, not one shared");
        assert!(relayed("riscv64").is_none());
    }
}
