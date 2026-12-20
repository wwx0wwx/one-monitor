//! Outbound alerts through a Telegram bot, a webhook with a JSON body template,
//! or both. Channels are read from the settings at send time, so a panel edit
//! applies to the next alert.
//!
//! Events: a node going offline and returning, a billing period's traffic
//! crossing the threshold and the full allowance, expiry dates approaching or
//! rolled forward, and a sign-in to the panel.

use std::collections::{HashMap, HashSet};
use std::net::IpAddr;
use std::sync::OnceLock;
use std::time::Duration;

use anyhow::Result;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use chrono::{DateTime, Local, NaiveDate, TimeZone, Timelike, Utc};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue, CONTENT_TYPE};
use serde_json::{json, Value};
use tokio::sync::mpsc;
use tracing::{debug, warn};

use crate::api::Admin;
use crate::{App, Shared};

/// One alert. `node` lists the node names it concerns, comma-separated, and is
/// empty for a sign-in.
#[derive(Debug, Clone, Default)]
pub struct Note {
    pub event: &'static str,
    pub node: String,
    pub title: String,
    pub message: String,
    /// Unix seconds, stamped when queued: delivery can trail the event by minutes
    /// while a channel is retried.
    pub time: i64,
}

/// Alerts awaiting delivery. A channel that stays down holds each alert for
/// about a minute per channel (`ATTEMPTS` × the 15 s client timeout plus the
/// pauses), so the queue can fill; beyond it alerts are dropped with a warning
/// rather than held in memory without bound.
pub const QUEUE: usize = 64;
const ATTEMPTS: u32 = 3;
const RETRY: Duration = Duration::from_secs(10);

/// Nodes listed in one alert before the rest are only counted. Discord rejects a
/// message over 2000 characters and WeCom one over 2048 bytes, and an outage on
/// the hub's side names every node at once; twenty lines of typical names stay
/// within both.
const LISTED: usize = 20;

/// Ceiling on a rendered message, in bytes of UTF-8. `LISTED` alone does not
/// bound it: node names come from the operator, and a list of twenty long ones
/// -- or a single detail line from a template -- still crosses the 2000-odd
/// characters the stricter channels reject, and a rejection is a 4xx the
/// delivery does not retry, so the alert is lost outright. Chars are counted on
/// a boundary, keeping the message valid UTF-8 however it was cut.
const MESSAGE_BYTES: usize = 1_800;

/// Ceiling on the comma-separated `node` field, in characters. Telegram allows
/// 4096 in a message and a template that interpolates `{{node}}` places this
/// field inside it; a fleet of long names would otherwise silently exceed it.
const NODE_CHARS: usize = 300;

/// How often connectivity and traffic are examined. An offline alert therefore
/// trails the grace period by at most this interval.
const SWEEP: Duration = Duration::from_secs(30);

/// A node that returned from an absence longer than the grace period within
/// `FLAP_WINDOW` of going away again is flapping, and that absence is reported
/// only once it lasts `FLAP_GRACE`. Simulated over an hour at the default grace,
/// a node up for one minute and down for four otherwise sends 23 alerts.
const FLAP_WINDOW: i64 = 3_600;
const FLAP_GRACE: i64 = 1_800;

pub const DEFAULT_BODY: &str =
    r#"{"event":"{{event}}","node":"{{node}}","title":"{{title}}","message":"{{message}}"}"#;
pub const DEFAULT_TEXT: &str = "{{title}}\n{{message}}";

/// Numeric settings as `(key, min, max, default)`.
const NUMBERS: [(&str, i64, i64, i64); 3] = [
    // Minutes a node may stay away before it is reported. Agents reconnect within
    // seconds of a network or hub interruption, which one minute already covers.
    // Capped at FLAP_GRACE: a longer grace would outwait a flapping node too, and
    // the absence clock, kept in memory, restarts with the hub, so every restart
    // during an outage would delay its alert by up to one more grace period.
    // Nodes expected to stay down for hours have their alerts switched off.
    ("notify_grace", 1, FLAP_GRACE / 60, 3),
    // Percent of the allowance that raises the first traffic alert; 0 disables
    // traffic alerts.
    ("notify_traffic", 0, 100, 80),
    // Days ahead an expiry is listed; 0 disables both expiry reminders and
    // renewal notices.
    ("notify_expiry", 0, 365, 7),
];

/// Credentials, reported to the panel only as set or unset. A webhook URL is
/// commonly the credential itself (Discord, Slack, DingTalk, WeCom, Bark).
const SECRETS: [&str; 3] = ["notify_telegram_token", "notify_webhook_url", "notify_webhook_headers"];

fn number(app: &App, key: &str) -> i64 {
    let (_, min, max, default) =
        NUMBERS.iter().copied().find(|(k, ..)| *k == key).expect("a numeric setting");
    app.db.get(key).and_then(|v| v.parse().ok()).filter(|n| (min..=max).contains(n)).unwrap_or(default)
}

fn setting(app: &App, key: &str) -> Option<String> {
    app.db.get(key).filter(|v| !v.is_empty())
}

/// A template setting, where empty means `default`.
fn template(app: &App, key: &str, default: &str) -> String {
    setting(app, key).unwrap_or_else(|| default.into())
}

/// The notification half of `GET /api/settings`, defaults filled in so that the
/// panel can echo every value back unchanged.
pub fn settings(app: &App, out: &mut serde_json::Map<String, Value>) {
    for (key, ..) in NUMBERS {
        out.insert(key.into(), json!(number(app, key).to_string()));
    }
    let login = if app.db.get("notify_login").as_deref() == Some("off") { "off" } else { "on" };
    out.insert("notify_login".into(), json!(login));
    out.insert("notify_telegram_chat".into(), json!(app.db.get("notify_telegram_chat").unwrap_or_default()));
    out.insert("notify_telegram_text".into(), json!(template(app, "notify_telegram_text", DEFAULT_TEXT)));
    out.insert("notify_webhook_body".into(), json!(template(app, "notify_webhook_body", DEFAULT_BODY)));
    for key in SECRETS {
        out.insert(format!("{key}_set"), json!(setting(app, key).is_some()));
    }
}

/// Why a notification setting cannot be stored, or `None` when it can.
pub fn setting_error(key: &str, value: &str) -> Option<String> {
    if let Some((_, min, max, _)) = NUMBERS.iter().find(|(k, ..)| *k == key) {
        let fits = value.parse::<i64>().is_ok_and(|n| (*min..=*max).contains(&n));
        return (!fits).then(|| format!("{key} must be a number from {min} to {max}"));
    }
    let only = |s: &str, extra: &[u8]| {
        !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || extra.contains(&b))
    };
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    let problem = match key {
        "notify_login" => (!matches!(value, "on" | "off")).then_some("notify_login must be on or off"),
        "notify_webhook_headers" => return parse_headers(value).err(),
        // Empty clears a channel's field, or restores a template's default.
        "notify_telegram_token"
        | "notify_telegram_chat"
        | "notify_webhook_url"
        | "notify_telegram_text"
        | "notify_webhook_body"
            if value.is_empty() =>
        {
            None
        }
        "notify_telegram_text" => None,
        // Interpolated into the request path, so only the shape BotFather issues
        // is accepted.
        "notify_telegram_token" => {
            (!value.split_once(':').is_some_and(|(id, secret)| digits(id) && only(secret, b"_-")))
                .then_some("Telegram bot token must look like 123456:ABC-DEF")
        }
        "notify_telegram_chat" => {
            let valid = match value.strip_prefix('@') {
                Some(name) => only(name, b"_"),
                None => digits(value.strip_prefix('-').unwrap_or(value)),
            };
            (!valid).then_some("Telegram chat must be a numeric id or an @username")
        }
        // Plain http is accepted: a relay on the hub's own host or network is a
        // common target, and only an admin can set this. Link-local literals are
        // the one host a webhook never runs on: that space holds the cloud
        // metadata services, and refusing a literal here is immediate where the
        // resolution check at send time only names a hostname once it answers.
        "notify_webhook_url" => {
            let url = reqwest::Url::parse(value).ok();
            if !url.as_ref().is_some_and(|u| matches!(u.scheme(), "http" | "https")) {
                return Some("webhook URL must start with http:// or https://".into());
            }
            let literal = url.as_ref().and_then(|u| u.host_str()).is_some_and(|host| {
                host.trim_matches(|c| c == '[' || c == ']').parse::<IpAddr>().is_ok_and(forbidden_ip)
            });
            (literal).then_some(
                "the webhook host is a cloud metadata or link-local address, where nothing receives \
                 notifications",
            )
        }
        "notify_webhook_body" => serde_json::from_str::<Value>(&render(value, &sample(), r#"s"i\te"#, true))
            .is_err()
            .then_some("webhook body must be valid JSON once filled in; keep each placeholder inside quotes"),
        _ => return Some(format!("unknown setting: {key}")),
    };
    problem.map(Into::into)
}

/// Values that exercise every escape the body template must survive.
fn sample() -> Note {
    Note {
        event: "test",
        node: r#"a"b\c"#.into(),
        title: "{{message}}".into(),
        message: "line\nline".into(),
        ..Default::default()
    }
}

/// `Name: value`, one per line. Values are never echoed in an error: they are
/// typically the credential.
fn parse_headers(text: &str) -> Result<Vec<(HeaderName, HeaderValue)>, String> {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(|line| {
            let (name, value) =
                line.split_once(':').ok_or("every webhook header line must read Name: value")?;
            let name = HeaderName::try_from(name.trim())
                .map_err(|_| format!("invalid header name {:?}", name.trim()))?;
            let value = HeaderValue::try_from(value.trim())
                .map_err(|_| format!("invalid value for header {name}"))?;
            Ok((name, value))
        })
        .collect()
}

/// Substitutes the placeholders in a single pass, JSON-escaping each value when
/// `json` is set so it is valid inside a string literal. A second pass would also
/// substitute placeholders contained in the inserted values, such as a node name.
fn render(template: &str, note: &Note, site: &str, json: bool) -> String {
    let time = clock(note.time);
    let fields = [
        ("{{event}}", note.event),
        ("{{node}}", note.node.as_str()),
        ("{{title}}", note.title.as_str()),
        ("{{message}}", note.message.as_str()),
        ("{{site}}", site),
        ("{{time}}", time.as_str()),
    ];
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(at) = rest.find("{{") {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        match fields.iter().find(|(key, _)| rest.starts_with(key)) {
            Some((key, value)) => {
                if json {
                    let quoted = Value::from(*value).to_string();
                    out.push_str(&quoted[1..quoted.len() - 1]);
                } else {
                    out.push_str(value);
                }
                rest = &rest[key.len()..];
            }
            None => {
                out.push_str("{{");
                rest = &rest[2..];
            }
        }
    }
    out.push_str(rest);
    out
}

enum Channel {
    Telegram { token: String, chat: String, text: String },
    Webhook { url: String, headers: String, body: String },
}

impl Channel {
    fn name(&self) -> &'static str {
        match self {
            Channel::Telegram { .. } => "telegram",
            Channel::Webhook { .. } => "webhook",
        }
    }
}

fn channels(app: &App) -> Vec<Channel> {
    let mut out = Vec::new();
    if let (Some(token), Some(chat)) =
        (setting(app, "notify_telegram_token"), setting(app, "notify_telegram_chat"))
    {
        out.push(Channel::Telegram {
            token,
            chat,
            text: template(app, "notify_telegram_text", DEFAULT_TEXT),
        });
    }
    if let Some(url) = setting(app, "notify_webhook_url") {
        let headers = app.db.get("notify_webhook_headers").unwrap_or_default();
        out.push(Channel::Webhook { url, headers, body: template(app, "notify_webhook_body", DEFAULT_BODY) });
    }
    out
}

/// Why a delivery failed, and whether another attempt could change that. A
/// refused credential or a malformed request fails identically every time, and
/// retrying it would hold the queue for 20 s per alert.
struct Failure {
    retry: bool,
    /// How long to wait before the next attempt, when `retry` is set. Absent
    /// means the fixed `RETRY`; a Telegram 429 names its own window in
    /// `retry_after`, and waiting less than that only spends another attempt
    /// inside the window the service asked the hub to stay out of.
    wait: Option<Duration>,
    reason: String,
}

/// The client alerts are sent with, separate from `App::http` because it must not
/// follow redirects. reqwest resends a POST answered with 301 or 302 as a GET
/// without its body, which the far end typically accepts: the panel would report
/// success while nothing arrives. A redirect to another host also withholds only
/// `Authorization` and cookies, so a credential header such as `X-Gotify-Key`
/// would follow it. Built on first use, so a hub without channels never
/// allocates it.
///
/// The build failure that `expect` would turn into a panic is returned instead:
/// `deliver` runs as its own spawned task with nobody to unwind into, and a
/// panic there would end deliveries for the life of the process while the queue
/// silently filled and dropped. A hub that cannot build a client at all fails
/// each alert, loudly, on its own merits.
fn client() -> Result<&'static reqwest::Client, Failure> {
    static CLIENT: OnceLock<Result<reqwest::Client, String>> = OnceLock::new();
    CLIENT
        .get_or_init(|| {
            reqwest::Client::builder()
                .timeout(Duration::from_secs(15))
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .map_err(|e| e.to_string())
        })
        .as_ref()
        .map_err(|reason| Failure { retry: false, wait: None, reason: reason.clone() })
}

/// Link-local space in either family: 169.254.0.0/16 and fe80::/10.
///
/// This is where the cloud metadata services live -- 169.254.169.254 and its
/// equivalents answer there on every provider -- and nothing else routable. A
/// webhook has no business in it: a relay on the hub's own host is 127.0.0.1,
/// one on its network is RFC1918 or ULA, and both stay allowed. An admin
/// session turned hostile -- a stolen cookie, a cross-site write -- would
/// otherwise read the instance's identity credentials out of the metadata
/// endpoint through this channel, which sends whatever the URL's owner asks.
/// Addresses where cloud instance metadata endpoints live and no notification
/// relay belongs:
/// - IPv4 link-local `169.254.0.0/16` (AWS/GCP/Azure IMDS)
/// - IPv4 CGNAT `100.64.0.0/10` (Alibaba Cloud ECS IMDS `100.100.100.200`)
/// - IPv6 link-local `fe80::/10`
/// - AWS IPv6 IMDS `fd00:ec2::254`
pub(crate) fn forbidden_ip(ip: IpAddr) -> bool {
    const AWS_V6_IMDS: std::net::Ipv6Addr = std::net::Ipv6Addr::new(0xfd00, 0x0ec2, 0, 0, 0, 0, 0, 0x0254);
    match ip.to_canonical() {
        IpAddr::V4(v4) => {
            let [a, b, ..] = v4.octets();
            v4.is_link_local() || (a == 100 && (64..=127).contains(&b))
        }
        IpAddr::V6(v6) => (v6.segments()[0] & 0xffc0 == 0xfe80) || v6 == AWS_V6_IMDS,
    }
}

/// Resolves a webhook target once, rejects any cloud-metadata/link-local
/// answer, and returns a client pinned to the verified addresses so reqwest
/// never performs a second DNS lookup (closing DNS-rebinding TOCTOU).
async fn webhook_client(url: &str) -> Result<reqwest::Client, Failure> {
    let parsed = reqwest::Url::parse(url).map_err(|e| Failure {
        retry: false,
        wait: None,
        reason: format!("invalid webhook URL: {e}"),
    })?;
    let host = parsed.host_str().ok_or_else(|| Failure {
        retry: false,
        wait: None,
        reason: "webhook URL has no host".into(),
    })?;
    let bare = host.trim_start_matches('[').trim_end_matches(']');
    let blocked = || Failure {
        retry: false,
        wait: None,
        reason: "the webhook host resolves to a cloud metadata or link-local address".into(),
    };
    if let Ok(ip) = bare.parse::<IpAddr>() {
        if forbidden_ip(ip) {
            return Err(blocked());
        }
        return Ok(client()?.clone());
    }
    let port = parsed.port_or_known_default().unwrap_or(80);
    let addrs: Vec<std::net::SocketAddr> = tokio::net::lookup_host((bare, port))
        .await
        .map_err(|e| Failure { retry: true, wait: None, reason: format!("DNS lookup failed: {e}") })?
        .collect();
    if addrs.is_empty() {
        return Err(Failure { retry: true, wait: None, reason: "DNS lookup returned no addresses".into() });
    }
    if addrs.iter().any(|a| forbidden_ip(a.ip())) {
        return Err(blocked());
    }
    reqwest::Client::builder()
        .timeout(Duration::from_secs(15))
        .redirect(reqwest::redirect::Policy::none())
        .resolve_to_addrs(bare, &addrs)
        .build()
        .map_err(|e| Failure { retry: false, wait: None, reason: e.to_string() })
}

/// Extracts a short structured error message from a JSON response (Telegram's
/// `description`, Discord's `message`, WeCom's `errmsg`), avoiding reflecting
/// raw internal HTML/text pages back to the caller.
fn error_detail(body: &str) -> String {
    let Ok(val) = serde_json::from_str::<Value>(body) else { return String::new() };
    for key in ["description", "message", "errmsg", "error"] {
        if let Some(s) = val.get(key).and_then(Value::as_str) {
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                return trimmed.chars().take(200).collect();
            }
        }
    }
    String::new()
}

async fn post(app: &App, channel: &Channel, note: &Note) -> Result<(), Failure> {
    let site = site_name(app);
    let request = match channel {
        // Plain text: under a parse mode Telegram rejects a message whose node
        // name happens to contain markup.
        Channel::Telegram { token, chat, text } => client()?
            .post(format!("https://api.telegram.org/bot{token}/sendMessage"))
            .json(&json!({"chat_id": chat, "text": render(text, note, &site, false)})),
        Channel::Webhook { url, headers, body } => {
            let pinned = webhook_client(url).await?;
            // `insert` into one map: `RequestBuilder::header` and `HeaderMap::extend`
            // both append, which would send a configured Content-Type alongside the
            // default instead of in its place.
            let mut map = HeaderMap::new();
            map.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
            for (name, value) in
                parse_headers(headers).map_err(|reason| Failure { retry: false, wait: None, reason })?
            {
                map.insert(name, value);
            }
            pinned.post(url).headers(map).body(render(body, note, &site, true))
        }
    };
    // The URL is stripped from the error: Telegram's carries the bot token and a
    // webhook's is often the credential, and the error reaches both the journal
    // and the panel.
    let mut response = request.send().await.map_err(|e| Failure {
        retry: true,
        wait: None,
        reason: format!("{:#}", anyhow::Error::from(e.without_url())),
    })?;
    let status = response.status();
    if status.is_success() {
        return Ok(());
    }
    if status.is_redirection() {
        let reason = format!("{status}: the URL redirects; enter the address it redirects to");
        return Err(Failure { retry: false, wait: None, reason });
    }
    let head = response.chunk().await.ok().flatten().unwrap_or_default();
    let body = String::from_utf8_lossy(&head);
    let detail = error_detail(&body);
    let reason = if detail.is_empty() { status.to_string() } else { format!("{status}: {detail}") };
    if status == StatusCode::TOO_MANY_REQUESTS {
        return Err(Failure { retry: true, wait: retry_wait(&body), reason });
    }
    Err(Failure { retry: status.is_server_error(), wait: None, reason })
}

/// The pause a Telegram 429 asks for, from its `parameters.retry_after`
/// seconds. Absent when the body names none -- any other rate-limiting endpoint,
/// or a body that failed to parse -- and the fixed `RETRY` applies instead.
/// Capped, so a hostile or misbehaving endpoint cannot park the queue with a
/// number it made up.
fn retry_wait(body: &str) -> Option<Duration> {
    let secs = serde_json::from_str::<Value>(body).ok()?.get("parameters")?.get("retry_after")?.as_i64()?;
    Some(Duration::from_secs(secs.clamp(1, 60) as u64))
}

/// Queues an alert without waiting, so that sign-in and housekeeping never
/// stall behind a slow channel.
#[derive(Default, serde::Serialize)]
pub struct Status {
    dropped: u64,
    success: u64,
    failed: u64,
    last_success: Option<(String, i64)>,
    last_failure: Option<(String, i64)>,
    pending: Vec<(String, bool, i64)>,
}
fn tracking(app: &App) -> std::sync::MutexGuard<'_, Status> {
    app.delivery.lock().unwrap_or_else(|e| e.into_inner())
}
pub async fn status(_: Admin, State(app): State<Shared>) -> Json<Value> {
    Json(json!(*tracking(&app)))
}

fn result(app: &App, channel: &Channel, ok: bool) {
    let mut status = tracking(app);
    let stamp = Some((channel.name().into(), Utc::now().timestamp()));
    if ok {
        status.success += 1;
        status.last_success = stamp;
    } else {
        status.failed += 1;
        status.last_failure = stamp;
    }
}

pub fn send(app: &App, mut note: Note) {
    note.time = Utc::now().timestamp();
    if let Err(e) = app.notes.try_send(note) {
        let note = e.into_inner();
        tracking(app).dropped += 1;
        warn!("notification queue unavailable; dropped {:?}", note.title);
    }
}

/// Delivers queued alerts one at a time, every channel in parallel.
///
/// At most once: an alert that exhausts its attempts is dropped, and the state
/// that produced it (`down_since`, the traffic step, the digest date) already
/// records it as sent, so it is not raised again.
///
/// The channels run concurrently because their failures are independent: a
/// webhook that hangs to its timeout would otherwise hold Telegram's copy of
/// the same alert -- and every alert behind it -- for the retries it alone
/// needs, and a queue filled during such an outage drops what it was holding
/// them for.
pub async fn deliver(
    app: Shared,
    mut inbox: mpsc::Receiver<Note>,
    shutdown: tokio::sync::watch::Receiver<bool>,
) {
    loop {
        let note = tokio::select! {
            biased;
            _ = crate::wait_shutdown(shutdown.clone()) => break,
            note = inbox.recv() => match note {
                Some(note) => note,
                None => break,
            },
        };
        let deliveries: Vec<_> = channels(&app)
            .into_iter()
            .map(|channel| {
                let (app, note, shutdown) = (app.clone(), note.clone(), shutdown.clone());
                tokio::spawn(async move { deliver_through(&app, channel, &note, shutdown).await })
            })
            .collect();
        if deliveries.is_empty() {
            tracking(&app).dropped += 1;
        }
        for delivery in deliveries {
            // Nothing to observe: the task logs its own outcome, and a join
            // error is itself a panic this loop must not inherit.
            if delivery.await.is_err() {
                tracking(&app).dropped += 1;
            }
        }
    }
}

/// One alert through one channel, to its own retries and its own conclusion.
async fn deliver_through(
    app: &App,
    channel: Channel,
    note: &Note,
    shutdown: tokio::sync::watch::Receiver<bool>,
) {
    for attempt in 1..=ATTEMPTS {
        let posted = tokio::select! {
            biased;
            _ = crate::wait_shutdown(shutdown.clone()) => return,
            res = post(app, &channel, note) => res,
        };
        match posted {
            Ok(()) => return result(app, &channel, true),
            Err(f) if !f.retry || attempt == ATTEMPTS => {
                result(app, &channel, false);
                warn!("{} alert {:?} not delivered: {}", channel.name(), note.title, f.reason);
                return;
            }
            Err(f) => {
                debug!("{} alert {:?}, attempt {attempt}: {}", channel.name(), note.title, f.reason);
                tokio::select! {
                    biased;
                    _ = crate::wait_shutdown(shutdown.clone()) => return,
                    _ = tokio::time::sleep(f.wait.unwrap_or(RETRY)) => {}
                }
            }
        }
    }
}

/// `POST /api/notify/test`: one alert through every configured channel, past the
/// queue and its retries, so each channel's own error reaches the panel.
pub async fn test(_: Admin, State(app): State<Shared>) -> Response {
    let channels = channels(&app);
    if channels.is_empty() {
        return (StatusCode::BAD_REQUEST, "no notification channel is configured").into_response();
    }
    let note = Note {
        event: "test",
        title: "✅ 测试通知".into(),
        message: "收到这条说明通知渠道可用".into(),
        time: Utc::now().timestamp(),
        ..Default::default()
    };
    let mut failed = Vec::new();
    for channel in &channels {
        let posted = post(&app, channel, &note).await;
        result(&app, channel, posted.is_ok());
        if let Err(f) = posted {
            failed.push(format!("{}: {}", channel.name(), f.reason));
        }
    }
    if failed.is_empty() {
        Json(json!({"sent": channels.iter().map(Channel::name).collect::<Vec<_>>()})).into_response()
    } else {
        (StatusCode::BAD_GATEWAY, failed.join("; ")).into_response()
    }
}

pub fn signed_in(app: &App, how: &str, ip: IpAddr) {
    if app.db.get("notify_login").as_deref() != Some("off") {
        let message = format!("{how} · 来自 {ip}");
        send(app, Note { event: "login", title: "🔑 面板登录".into(), message, ..Default::default() });
    }
}

/// Expiry dates that housekeeping rolled forward, as `(name, "old → new")`.
pub fn renewed(app: &App, items: Vec<(&str, String)>) {
    if number(app, "notify_expiry") > 0 {
        if let Some(note) = batch("renew", "🔁", "已自动续期", items) {
            send(app, note);
        }
    }
}

/// Once a day from 09:00 hub time, the nodes expiring within the configured
/// window. The date is stored once sent, so a restart does not repeat it, and
/// not while no channel is configured, so one configured later that day still
/// receives the digest.
pub fn expiry_digest(app: &App, now: DateTime<Local>) -> Result<Option<Note>> {
    let days = number(app, "notify_expiry");
    let today = now.date_naive();
    if days == 0 || now.hour() < 9 || channels(app).is_empty() {
        return Ok(None);
    }
    let mut sent = app
        .db
        .checked_setting("notify_expiry_nodes")?
        .and_then(|data| serde_json::from_str::<(NaiveDate, HashSet<(i64, NaiveDate)>)>(&data).ok())
        .filter(|(day, _)| *day == today)
        .map(|(_, set)| set)
        .unwrap_or_default();
    let mut soon: Vec<(NaiveDate, String)> = app
        .db
        .nodes()?
        .into_iter()
        .filter_map(|n| {
            let date = n.expires_at.as_deref()?.parse::<NaiveDate>().ok()?;
            ((0..=days).contains(&(date - today).num_days()) && sent.insert((n.id, date)))
                .then_some((date, n.name))
        })
        .collect();
    if soon.is_empty() {
        return Ok(None);
    }
    soon.sort();
    app.db.set("notify_expiry_nodes", &serde_json::to_string(&(today, sent))?)?;
    let items = soon
        .iter()
        .map(|(date, name)| {
            let left = match (*date - today).num_days() {
                0 => "今天到期".into(),
                d => format!("还剩 {d} 天"),
            };
            (name.as_str(), format!("{date} {left}"))
        })
        .collect();
    Ok(batch("expiry", "⏳", "即将到期", items))
}

/// One alert for any number of nodes: a list in the message, the names in
/// `node`. `None` when there is nothing to say.
fn batch(event: &'static str, mark: &str, what: &str, items: Vec<(&str, String)>) -> Option<Note> {
    let (title, message) = match items.as_slice() {
        [] => return None,
        [(name, detail)] => (format!("{mark} {name} {what}"), truncate_bytes(detail, MESSAGE_BYTES)),
        _ => {
            // Both ceilings: the item count bounds the work, and the UTF-8 byte
            // budget bounds the rendered length for byte-limited endpoints
            // (WeCom 2048 B, Telegram 4096 B).
            let mut lines: Vec<String> = Vec::new();
            let mut spent = 0usize;
            let mut listed = 0usize;
            for (name, detail) in items.iter() {
                if listed >= LISTED {
                    break;
                }
                let line = format!("{name} · {detail}");
                // Plus one for the newline that joins it to the rest.
                if spent + line.len() + 1 > MESSAGE_BYTES {
                    if lines.is_empty() {
                        lines.push(truncate_bytes(&line, MESSAGE_BYTES));
                        listed = 1;
                    }
                    break;
                }
                spent += line.len() + 1;
                listed += 1;
                lines.push(line);
            }
            if items.len() > listed {
                lines.push(format!("……另外 {} 台", items.len() - listed));
            }
            (format!("{mark} {} 台节点{what}", items.len()), lines.join("\n"))
        }
    };
    let node = items.iter().map(|(name, _)| *name).collect::<Vec<_>>().join(", ");
    let node = truncate_chars(&node, NODE_CHARS);
    Some(Note { event, node, title, message, ..Default::default() })
}

/// Cuts `text` to at most `max_bytes` UTF-8 bytes on a character boundary,
/// appending `'…'` (3 bytes) whenever truncated.
fn truncate_bytes(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    let budget = max_bytes.saturating_sub('…'.len_utf8());
    let mut end = 0;
    for (idx, ch) in text.char_indices() {
        if idx + ch.len_utf8() > budget {
            break;
        }
        end = idx + ch.len_utf8();
    }
    let mut out = text[..end].to_owned();
    out.push('…');
    out
}

/// `text` cut to at most `max` characters, on a character boundary, with an
/// ellipsis wherever something was cut. Lengths in this module are budgets
/// against character limits the far ends state in characters (Discord) or
/// bytes (WeCom, Telegram); counting characters bounds both from above for
/// the text involved, and never splits what it cuts.
fn truncate_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_owned();
    }
    let mut cut: String = text.chars().take(max.saturating_sub(1)).collect();
    cut.push('…');
    cut
}

/// Sweep state that need not outlive the process.
#[derive(Default)]
pub struct Watch {
    /// Set after the first sweep, which records the traffic steps already reached
    /// without announcing them again after a restart.
    primed: bool,
    /// Per node, the billing period and the traffic step last announced in it.
    traffic: HashMap<i64, (String, i64)>,
    /// Per absent node, when a sweep first found it absent. Absence is measured
    /// from here rather than from `last_seen`, which an agent reporting every few
    /// minutes leaves minutes old: measured from that, a restart of such an agent
    /// caught by a single sweep would already be past the grace period. After a
    /// hub restart the first sweep finds every node absent, which also gives each
    /// agent the whole grace period to reconnect.
    absent: HashMap<i64, i64>,
    /// Per node, when it last returned from an absence longer than the grace
    /// period. Absences shorter than that, such as an agent restart, do not count.
    returned: HashMap<i64, i64>,
}

pub async fn watch(app: Shared, shutdown: tokio::sync::watch::Receiver<bool>) {
    let mut watch = Watch::default();
    let mut ticker = tokio::time::interval(SWEEP);
    loop {
        tokio::select! {
            biased;
            _ = crate::wait_shutdown(shutdown.clone()) => break,
            _ = ticker.tick() => {}
        }
        if *shutdown.borrow() {
            break;
        }
        let app_bg = app.clone();
        let (returned, notes) = match tokio::task::spawn_blocking(move || {
            let mut out = Vec::new();
            match expiry_digest(&app_bg, Local::now()) {
                Ok(Some(note)) => out.push(note),
                Ok(None) => {}
                Err(e) => warn!("expiry digest failed: {e:#}"),
            }
            crate::agent_ws::flush_idle_minutes(&app_bg, Utc::now().timestamp());
            match sweep(&app_bg, &mut watch, Utc::now().timestamp()) {
                Ok(batch) => out.extend(batch),
                Err(e) => warn!("notification sweep failed: {e:#}"),
            }
            (watch, out)
        })
        .await
        {
            Ok(pair) => pair,
            Err(e) => {
                warn!("notification sweep task failed: {e:#}");
                break;
            }
        };
        watch = returned;
        for note in notes {
            send(&app, note);
        }
    }
}

/// One pass over every node. Nodes going offline, nodes returning and traffic
/// crossings are each gathered into one alert per pass. An outage on the hub's
/// side, which drops every agent within about 30 s, therefore produces one or
/// two alerts rather than one per node (two for 40 nodes in simulation), and the
/// rate stays below the 20 messages a minute that Telegram groups, DingTalk and
/// WeCom accept.
///
/// A return is announced only after an offline alert, whether or not the node
/// still has alerts enabled: brief disconnections within the grace period stay
/// silent in both directions. Nothing is recorded as announced while no channel
/// is configured, so configuring one afterwards still reports nodes already down
/// and traffic already past a step.
fn sweep(app: &App, watch: &mut Watch, now: i64) -> Result<Vec<Note>> {
    let online: HashSet<i64> = app.agents.read().unwrap_or_else(|e| e.into_inner()).keys().copied().collect();
    let nodes = app.db.nodes()?;
    // Drop state for deleted nodes. New ids come from the durable sequence.
    let mut pending = Vec::new();
    let ids: HashSet<i64> = nodes.iter().map(|n| n.id).collect();
    watch.absent.retain(|id, _| ids.contains(id));
    watch.returned.retain(|id, _| ids.contains(id));
    watch.traffic.retain(|id, _| ids.contains(id));
    let grace = number(app, "notify_grace") * 60;
    let armed = !channels(app).is_empty();
    let (mut down, mut up) = (Vec::new(), Vec::new());
    for node in &nodes {
        if online.contains(&node.id) {
            if watch.absent.remove(&node.id).is_some_and(|since| now - since >= grace) {
                watch.returned.insert(node.id, now);
            }
            if node.down_since > 0 {
                app.db.set_down_since(node.id, 0)?;
                up.push((node.name.as_str(), format!("离线 {}", span(now - node.down_since))));
            }
            continue;
        }
        // A node that has never reported cannot be announced, and tracking its
        // absence would count its first connection as a return from an outage.
        if node.last_seen == 0 {
            continue;
        }
        let since = *watch.absent.entry(node.id).or_insert(now);
        let flapping = watch.returned.get(&node.id).is_some_and(|back| since - back < FLAP_WINDOW);
        let wait = if flapping { FLAP_GRACE } else { grace };
        if armed && node.notify && node.down_since == 0 && now - since < wait {
            pending.push((node.name.clone(), flapping, since + wait));
        }
        if armed && node.notify && node.down_since == 0 && now - since >= wait {
            app.db.set_down_since(node.id, node.last_seen)?;
            down.push((node.name.as_str(), format!("最后上报 {}", clock(node.last_seen))));
        }
    }
    tracking(app).pending = pending;
    let mut notes: Vec<Note> = [batch("offline", "🔴", "离线", down), batch("online", "🟢", "恢复在线", up)]
        .into_iter()
        .flatten()
        .collect();

    let percent = number(app, "notify_traffic");
    let mut metered = Vec::new();
    let traffic = if percent > 0 && armed { app.db.all_traffic() } else { HashMap::new() };
    for node in nodes.iter().filter(|n| n.traffic_limit > 0) {
        let Some(t) = traffic.get(&node.id) else { continue };
        let used = match node.traffic_mode.as_str() {
            "up" => t.month_tx,
            "down" => t.month_rx,
            "max" => t.month_rx.max(t.month_tx),
            _ => t.month_rx.saturating_add(t.month_tx),
        };
        // i128: 100 × a limit near i64::MAX would overflow.
        let reached = |p: i64| used as i128 * 100 >= node.traffic_limit as i128 * p as i128;
        let step = if reached(100) {
            100
        } else if reached(percent) {
            percent
        } else {
            0
        };
        // A step below the one recorded is a manual correction; storing it lets the
        // same crossing be announced again.
        let last = watch.traffic.insert(node.id, (t.month_start.clone(), step));
        let told = last.is_some_and(|(period, last)| period == t.month_start && last >= step);
        if step == 0 || told || !watch.primed {
            continue;
        }
        let mode = match node.traffic_mode.as_str() {
            "up" => "仅上行",
            "down" => "仅下行",
            "max" => "取较大值",
            _ => "上下行相加",
        };
        let share = used as i128 * 100 / node.traffic_limit as i128;
        let detail = format!(
            "已用 {share}%，{} / {}（{mode}），本期自 {} 起",
            gib(used),
            gib(node.traffic_limit),
            t.month_start
        );
        metered.push((node.name.as_str(), detail));
    }
    notes.extend(batch("traffic", "⚠️", "流量提醒", metered));
    watch.primed = true;
    Ok(notes)
}

fn span(seconds: i64) -> String {
    let minutes = seconds.max(0) / 60;
    match (minutes / 1_440, minutes / 60 % 24, minutes % 60) {
        (0, 0, m) => format!("{m} 分钟"),
        (0, h, m) => format!("{h} 小时 {m} 分钟"),
        (d, h, _) => format!("{d} 天 {h} 小时"),
    }
}

fn site_name(app: &App) -> String {
    setting(app, "site_name").unwrap_or_else(|| "Monitor".into())
}

/// Hub-local time with its offset: a hub in a container commonly runs on UTC
/// while its operator reads local time.
fn clock(ts: i64) -> String {
    Local.timestamp_opt(ts, 0).single().map(|t| t.format("%m-%d %H:%M %:z").to_string()).unwrap_or_default()
}

/// GiB, labelled GB as in the panel.
fn gib(bytes: i64) -> String {
    format!("{:.2} GB", bytes as f64 / (1u64 << 30) as f64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_ws::Agent;
    use crate::db::{Db, Node, NodePatch, TrafficPatch};

    fn app() -> App {
        App::for_test(Db::open(":memory:").unwrap())
    }

    fn node(app: &App, name: &str, notify: bool, last_seen: i64) -> i64 {
        let id = app
            .db
            .create_node(&Node { name: name.into(), traffic_reset_day: 1, ..Default::default() }, name)
            .unwrap();
        app.db.update_node(id, &NodePatch { notify: Some(notify), ..Default::default() }).unwrap();
        app.db.touch_seen(id, last_seen).unwrap();
        id
    }

    fn connect(app: &App, id: i64) {
        let (tx, _) = mpsc::channel(1);
        app.agents.write().unwrap().insert(id, Agent::new(1, tx));
    }

    /// Offline alerts are only marked while a channel exists to carry them.
    fn with_channel(app: &App) {
        app.db.set("notify_webhook_url", "http://127.0.0.1:9/").unwrap();
    }

    #[test]
    fn a_rendered_body_stays_json_whatever_the_values_contain() {
        let body = render(
            r#"{"t":"{{title}}","m":"{{message}}","n":"{{node}}","s":"{{site}}","x":"{{other}}"}"#,
            &sample(),
            r#"my "hub""#,
            true,
        );
        let parsed: Value = serde_json::from_str(&body).unwrap();
        // Single pass: the title's own "{{message}}" is text, not a placeholder.
        assert_eq!(parsed["t"], "{{message}}");
        assert_eq!(parsed["m"], "line\nline");
        assert_eq!(parsed["n"], r#"a"b\c"#);
        assert_eq!(parsed["s"], r#"my "hub""#);
        assert_eq!(parsed["x"], "{{other}}", "an unknown placeholder is left as written");
        // Telegram's text is not JSON: the same values arrive unescaped.
        assert_eq!(
            render("[{{site}}] {{node}}\n{{message}}", &sample(), "hub", false),
            "[hub] a\"b\\c\nline\nline"
        );

        assert_eq!(setting_error("notify_webhook_body", DEFAULT_BODY), None);
        assert!(setting_error("notify_webhook_body", r#"{"content": {{title}}}"#).is_some(), "unquoted");
        assert!(setting_error("notify_webhook_headers", "Authorization Bearer x").is_some());
        assert_eq!(setting_error("notify_webhook_headers", "Authorization: Bearer x\n\nX-Id: 1"), None);
        assert!(setting_error("notify_telegram_token", "123:abc/../x").is_some(), "goes into the path");
        assert_eq!(setting_error("notify_telegram_token", "123456:AA-b_c"), None);
        for chat in ["-1001234", "42", "@my_channel", ""] {
            assert_eq!(setting_error("notify_telegram_chat", chat), None, "{chat}");
        }
        assert!(setting_error("notify_telegram_chat", "-").is_some());
        assert!(setting_error("notify_webhook_url", "ftp://x").is_some());
        assert!(
            setting_error("notify_expiry_sent", "2026-01-01").is_some(),
            "internal state is not a setting"
        );
        assert!(setting_error("notify_unknown", "").is_some(), "an empty value does not make a key known");

        // A long list is cut to what Discord and WeCom accept; `node` stays whole.
        let names: Vec<String> = (0..60).map(|i| format!("n{i}")).collect();
        let note =
            batch("offline", "🔴", "离线", names.iter().map(|n| (n.as_str(), "d".into())).collect()).unwrap();
        assert_eq!(note.title, "🔴 60 台节点离线");
        assert_eq!(note.message.lines().count(), LISTED + 1);
        assert!(note.message.ends_with("……另外 40 台"));
        assert_eq!(note.node.split(", ").count(), 60);

        // Fewer items than LISTED, but long names: the byte budget cuts the
        // list where the item count would not, and the count line says so.
        let long: Vec<String> = (0..60).map(|i| format!("server-with-a-very-long-name-{i:03}")).collect();
        let note = batch(
            "offline",
            "🔴",
            "离线",
            long.iter().map(|n| (n.as_str(), "a long detail line".into())).collect(),
        )
        .unwrap();
        assert!(note.message.len() <= MESSAGE_BYTES + "……另外 60 台".len(), "{} bytes", note.message.len());
        assert!(note.message.contains("……另外"), "the truncation is named, not silent");
        assert!(note.node.chars().count() <= NODE_CHARS, "the node field is bounded too");
        assert!(note.node.ends_with('…'));

        // A single item with a long detail is truncated without the list
        // machinery, and short text passes through byte for byte.
        let single = batch("offline", "🔴", "离线", vec![("a", "x".repeat(9_000))]).unwrap();
        assert!(single.message.chars().count() <= MESSAGE_BYTES);
        assert_eq!(truncate_chars("short", MESSAGE_BYTES), "short");
        assert_eq!(truncate_chars("精确边界值", 4), "精确边…");

        // Telegram's 429 names its window; anything else falls back to the
        // fixed pause, and a window the endpoint made up is capped.
        assert_eq!(
            retry_wait(r#"{"ok":false,"parameters":{"retry_after":25}}"#),
            Some(Duration::from_secs(25))
        );
        assert_eq!(retry_wait(r#"{"parameters":{"retry_after":9000}}"#), Some(Duration::from_secs(60)));
        assert_eq!(retry_wait(r#"{"ok":false,"description":"Too Many Requests"}"#), None);
        assert_eq!(retry_wait("not json"), None);
    }

    /// Link-local is refused and everything a relay actually runs on is not:
    /// the same-host relay (127.0.0.1) and the network one (RFC1918, ULA) are
    /// documented targets, the metadata space is not. A v4-mapped address is
    /// the same address.
    #[test]
    fn a_webhook_belongs_nowhere_in_link_local_space_and_anywhere_a_relay_runs() {
        let ip = |s: &str| s.parse::<IpAddr>().unwrap();
        for refused in [
            "169.254.169.254",
            "169.254.0.1",
            "100.100.100.200",
            "fe80::1",
            "fd00:ec2::254",
            "::ffff:169.254.169.254",
            "::ffff:100.100.100.200",
        ] {
            assert!(forbidden_ip(ip(refused)), "{refused}");
        }
        for allowed in
            ["127.0.0.1", "::1", "10.0.0.5", "172.18.0.4", "192.168.1.6", "fd00::1", "203.0.113.10"]
        {
            assert!(!forbidden_ip(ip(allowed)), "{allowed}");
        }

        // The settings gate refuses the literal form immediately; the send-time
        // check covers names that resolve there.
        assert!(setting_error("notify_webhook_url", "http://169.254.169.254/hook").is_some());
        assert!(setting_error("notify_webhook_url", "http://100.100.100.200/latest/meta-data/").is_some());
        assert!(setting_error("notify_webhook_url", "http://[fe80::1]/hook").is_some());
        assert!(setting_error("notify_webhook_url", "http://[fd00:ec2::254]/hook").is_some());
        assert_eq!(setting_error("notify_webhook_url", "http://127.0.0.1:8080/hook"), None);
        assert_eq!(setting_error("notify_webhook_url", "http://10.0.0.5:8080/hook"), None);
    }

    #[tokio::test]
    async fn a_webhook_url_names_its_link_local_target_however_it_is_spelled() {
        assert!(webhook_client("http://169.254.169.254/latest/meta-data/").await.is_err());
        assert!(webhook_client("http://100.100.100.200/latest/meta-data/").await.is_err());
        assert!(webhook_client("https://[fe80::1]:8443/hook").await.is_err());
        assert!(webhook_client("http://[fd00:ec2::254]/latest/meta-data/").await.is_err());
        assert!(webhook_client("http://127.0.0.1:9099/hook").await.is_ok());
        assert!(webhook_client("http://localhost:9099/hook").await.is_ok());
        assert!(webhook_client("not a url").await.is_err());
    }

    #[test]
    fn offline_is_announced_once_after_the_grace_period_and_paired_with_the_return() {
        let app = app();
        let now = 1_000_000;
        let a = node(&app, "a", true, now - 600);
        node(&app, "b", true, now - 600);
        let quiet = node(&app, "quiet", false, now - 600);
        let brief = node(&app, "brief", true, now - 600);
        let mut watch = Watch { primed: true, ..Default::default() };

        // Nothing is marked while no channel could carry the alert, so the nodes
        // are still reported once one is configured.
        assert!(sweep(&app, &mut watch, now).unwrap().is_empty(), "the grace period starts when seen absent");
        assert!(sweep(&app, &mut watch, now + 180).unwrap().is_empty(), "no channel");
        with_channel(&app);
        connect(&app, brief);
        let notes = sweep(&app, &mut watch, now + 210).unwrap();
        assert_eq!(notes.len(), 1, "two nodes down in one sweep are one alert");
        assert_eq!(notes[0].title, "🔴 2 台节点离线");
        assert_eq!(notes[0].node, "a, b", "not the opted-out node, nor one back within the grace period");
        assert!(sweep(&app, &mut watch, now + 240).unwrap().is_empty(), "announced once");

        // A restart forgets nothing that was announced: the state is in the row.
        let mut restarted = Watch::default();
        assert!(sweep(&app, &mut restarted, now + 300).unwrap().is_empty());
        assert!(sweep(&app, &mut restarted, now + 900).unwrap().is_empty());

        connect(&app, a);
        connect(&app, quiet);
        let notes = sweep(&app, &mut restarted, now + 900).unwrap();
        assert_eq!(notes.len(), 1);
        assert_eq!(notes[0].event, "online");
        assert_eq!(notes[0].title, "🟢 a 恢复在线", "only the node whose absence was announced");
        assert_eq!(notes[0].message, "离线 25 分钟");
        assert!(sweep(&app, &mut restarted, now + 930).unwrap().is_empty());
    }

    /// `last_seen` is written once a minute at best, and once per report for an
    /// agent reporting less often. Measured from it, a restart of an agent on a
    /// five-minute interval would be past the grace period the moment a sweep
    /// caught it.
    #[test]
    fn a_restart_is_not_an_outage_however_old_the_last_report_is() {
        let app = app();
        with_channel(&app);
        let now = 1_000_000;
        let id = node(&app, "slow", true, now - 240);
        connect(&app, id);
        let mut watch = Watch { primed: true, ..Default::default() };
        assert!(sweep(&app, &mut watch, now).unwrap().is_empty());
        app.agents.write().unwrap().remove(&id);
        assert!(sweep(&app, &mut watch, now + 30).unwrap().is_empty(), "absent for one sweep");
        connect(&app, id);
        assert!(sweep(&app, &mut watch, now + 60).unwrap().is_empty());
    }

    #[test]
    fn a_flapping_node_is_reported_only_once_an_absence_outlasts_half_an_hour() {
        let app = app();
        let t = 1_000_000;
        with_channel(&app);
        let id = node(&app, "flappy", true, t);
        let mut watch = Watch { primed: true, ..Default::default() };
        let mut at = |now: i64| -> Vec<&'static str> {
            sweep(&app, &mut watch, now).unwrap().into_iter().map(|n| n.event).collect()
        };
        let back = |now| {
            connect(&app, id);
            app.db.touch_seen(id, now).unwrap();
        };
        let gone = |last_seen| {
            app.agents.write().unwrap().remove(&id);
            app.db.touch_seen(id, last_seen).unwrap();
        };

        // A five-minute absence is an ordinary outage.
        assert!(at(t).is_empty());
        assert_eq!(at(t + 300), ["offline"]);
        back(t + 330);
        assert_eq!(at(t + 330), ["online"]);
        // Gone again ten minutes later: flapping, so ten minutes pass in silence,
        // but an absence that reaches half an hour is still reported.
        gone(t + 900);
        assert!(at(t + 900).is_empty());
        assert!(at(t + 1_500).is_empty());
        assert_eq!(at(t + 2_700), ["offline"]);
        back(t + 2_730);
        assert_eq!(at(t + 2_730), ["online"]);

        // An hour online restores the ordinary grace period.
        gone(t + 2_730 + 3_600);
        assert!(at(t + 2_730 + 3_600).is_empty());
        assert_eq!(at(t + 2_730 + 3_600 + 180), ["offline"]);
        back(t + 6_600);
        at(t + 6_600);

        // A 30-second absence, an agent restart, is not a flap.
        gone(t + 10_800);
        at(t + 10_830);
        back(t + 10_860);
        at(t + 10_860);
        gone(t + 11_000);
        assert!(at(t + 11_000).is_empty());
        assert_eq!(at(t + 11_180), ["offline"], "the next absence keeps the ordinary grace period");
    }

    /// A node's first connection is not a return from an outage, and a new
    /// node carries no inherited state: either would put it on the flapping
    /// grace period or suppress its first traffic alert. Ids are no longer
    /// reused, but a restored backup can still name an id this process has
    /// state for, so the sweep's own bookkeeping must stay per-id clean.
    #[test]
    fn a_new_node_starts_with_no_absence_return_or_traffic_step() {
        let app = app();
        with_channel(&app);
        let (t, gb) = (1_000_000, 1i64 << 30);
        let metered = |id: i64| {
            app.db
                .update_node(id, &NodePatch { traffic_limit: Some(100 * gb), ..Default::default() })
                .unwrap();
            let patch = TrafficPatch { month_rx: Some(90 * gb), month_tx: Some(0), ..Default::default() };
            app.db.set_traffic(id, &patch).unwrap();
        };
        let mut watch = Watch { primed: true, ..Default::default() };
        let mut at = |now: i64| -> Vec<&'static str> {
            sweep(&app, &mut watch, now).unwrap().into_iter().map(|n| n.event).collect()
        };

        let old = node(&app, "old", false, t);
        metered(old);
        assert_eq!(at(t), ["traffic"]);
        app.db.delete_node(old).unwrap();
        assert!(at(t + 30).is_empty());

        let new = node(&app, "new", true, 0);
        assert_ne!(
            new, old,
            "a deleted node's id is not reused; the new node's state must be clean on its own"
        );
        metered(new);
        assert_eq!(at(t + 60), ["traffic"]);
        connect(&app, new);
        app.db.touch_seen(new, t + 600).unwrap();
        assert!(at(t + 600).is_empty());
        app.agents.write().unwrap().remove(&new);
        assert!(at(t + 630).is_empty());
        assert_eq!(at(t + 810), ["offline"], "the ordinary grace period");
    }

    #[test]
    fn traffic_is_announced_at_the_threshold_and_at_the_allowance_once_each() {
        let app = app();
        let id = node(&app, "t", false, 0);
        let gb = 1i64 << 30;
        app.db.update_node(id, &NodePatch { traffic_limit: Some(100 * gb), ..Default::default() }).unwrap();
        let mut watch = Watch::default();
        let used = |month_rx: i64| {
            app.db.set_traffic(
                id,
                &TrafficPatch { month_rx: Some(month_rx), month_tx: Some(0), ..Default::default() },
            )
        };
        let titles = |watch: &mut Watch| -> Vec<String> {
            let notes = sweep(&app, watch, 0).unwrap().into_iter().filter(|n| n.event == "traffic");
            notes.map(|n| format!("{} {}", n.title, n.message.split('，').next().unwrap())).collect()
        };

        used(85 * gb).unwrap();
        assert!(titles(&mut watch).is_empty());
        assert!(titles(&mut watch).is_empty(), "no channel");
        with_channel(&app);
        assert_eq!(
            titles(&mut watch),
            ["⚠️ t 流量提醒 已用 85%"],
            "a crossing made before the channel existed"
        );
        let mut watch = Watch::default();
        assert!(titles(&mut watch).is_empty(), "the first sweep after a start records, it does not repeat");
        used(10 * gb).unwrap();
        assert!(titles(&mut watch).is_empty(), "below the threshold");
        used(81 * gb).unwrap();
        assert_eq!(
            titles(&mut watch),
            ["⚠️ t 流量提醒 已用 81%"],
            "a correction downward re-arms the crossing"
        );
        used(95 * gb).unwrap();
        assert!(titles(&mut watch).is_empty(), "no alert per percent between the two steps");
        used(100 * gb).unwrap();
        assert_eq!(titles(&mut watch), ["⚠️ t 流量提醒 已用 100%"]);
        assert!(titles(&mut watch).is_empty());
    }

    #[test]
    fn the_expiry_digest_is_sent_once_a_day_from_nine() {
        let app = app();
        let at = |h| Local.with_ymd_and_hms(2026, 9, 15, h, 0, 0).unwrap();
        for (name, date) in
            [("later", "2026-09-30"), ("soon", "2026-09-20"), ("today", "2026-09-15"), ("gone", "2026-09-14")]
        {
            let id = node(&app, name, false, 0);
            app.db.set_expiry(id, date, None).unwrap();
        }
        // A one-time node without an expiry date is skipped, while a one-time
        // node with an explicit expiry date still participates in reminders.
        let once_perm_id = node(&app, "oneoff-perm", false, 0);
        app.db
            .update_node(
                once_perm_id,
                &NodePatch { billing_cycle: Some("once".into()), ..Default::default() },
            )
            .unwrap();
        let once_dated_id = node(&app, "oneoff-dated", false, 0);
        app.db
            .update_node(
                once_dated_id,
                &NodePatch {
                    billing_cycle: Some("once".into()),
                    expires_at: Some(Some("2026-09-15".into())),
                    ..Default::default()
                },
            )
            .unwrap();
        assert!(expiry_digest(&app, at(8)).unwrap().is_none(), "not before nine");
        assert!(expiry_digest(&app, at(9)).unwrap().is_none(), "no channel, and the day is not spent");
        with_channel(&app);
        let note = expiry_digest(&app, at(9)).unwrap().unwrap();
        assert_eq!(note.title, "⏳ 3 台节点即将到期");
        assert_eq!(
            note.message,
            "oneoff-dated · 2026-09-15 今天到期\ntoday · 2026-09-15 今天到期\nsoon · 2026-09-20 还剩 5 天"
        );
        assert!(expiry_digest(&app, at(10)).unwrap().is_none(), "once per day");

        let id = node(&app, "added", false, 0);
        app.db.set_expiry(id, "2026-09-15", None).unwrap();
        assert!(expiry_digest(&app, at(11)).unwrap().unwrap().title.contains("added"));
        assert!(expiry_digest(&app, at(11)).unwrap().is_none());

        // UTF-8 byte budget keeps multi-byte CJK messages strictly within MESSAGE_BYTES.
        let long_cjk = "测".repeat(1200);
        let cut = truncate_bytes(&long_cjk, MESSAGE_BYTES);
        assert!(cut.len() <= MESSAGE_BYTES && cut.ends_with('…'));
        let single =
            batch("expiry", "⏳", "即将到期", vec![("a", long_cjk.clone()), ("b", "x".into())]).unwrap();
        assert!(
            !single.message.starts_with("……另外"),
            "oversized first line is truncated rather than dropped"
        );
    }
}
