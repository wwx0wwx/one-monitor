//! The panel and public-status HTTP surface.

use axum::extract::rejection::JsonRejection;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{ConnectInfo, FromRequestParts, Path, Query, State};
use axum::http::request::Parts;
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use chrono::{Local, Utc};
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tracing::debug;

use crate::agent_ws::Agent;
use crate::auth::{
    authed, client_ip, current_session, issue_session, issued_at, random_token, trust_cf_ip,
    trust_private_xff, trusted_proxies, with_cookies,
};
use crate::db::{
    ChecksumMismatch, DuplicateNodeName, MissingPingTask, Node, NodePatch, PingTask, Traffic, TrafficPatch,
};
use crate::{agent_ws, App, Shared};

/// Present only on requests carrying a valid session. Handlers taking it cannot
/// be reached unauthenticated, so the check cannot be omitted.
pub struct Admin;

impl FromRequestParts<Shared> for Admin {
    type Rejection = StatusCode;

    async fn from_request_parts(parts: &mut Parts, app: &Shared) -> Result<Self, Self::Rejection> {
        if authed(app, &parts.headers) {
            Ok(Admin)
        } else {
            Err(StatusCode::UNAUTHORIZED)
        }
    }
}

fn fail(e: impl std::fmt::Display) -> Response {
    (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response()
}

/// `fail` for a handler an anonymous caller can reach. The anyhow chain often
/// names filesystem paths and SQLite details; behind `Admin` that is the
/// operator's own hub, on a public route it is a free look inside. The detail
/// goes to the log, where the operator reads it, and the caller gets the same
/// sentence whatever went wrong.
fn fail_public(e: impl std::fmt::Display) -> Response {
    tracing::warn!("public route failed: {e:#}");
    (StatusCode::INTERNAL_SERVER_ERROR, "internal error; see the hub's log").into_response()
}

fn bad(message: &str) -> Response {
    (StatusCode::BAD_REQUEST, message.to_owned()).into_response()
}

fn no_such_node() -> Response {
    (StatusCode::NOT_FOUND, "no such node").into_response()
}

// ---- read paths, shared between the panel and the public page ----

/// Everything a report may expose under `metrics` on the public page: the agent
/// contract minus the raw kernel counters, which are a wire-protocol detail
/// disclosing a machine's entire lifetime traffic, plus the four figures the hub
/// folds in itself. The panel sees the report as it arrived.
pub(crate) const PUBLIC_METRICS: [&str; 18] = [
    "uptime",
    "cpu",
    "load",
    "mem_total",
    "mem_used",
    "swap_total",
    "swap_used",
    "disk_total",
    "disk_used",
    "net_rx",
    "net_tx",
    "tcp",
    "udp",
    "procs",
    "total_rx",
    "total_tx",
    "month_rx",
    "month_tx",
];

/// Returns true for non-globally-routable IPv4/IPv6 addresses (RFC1918, CGNAT
/// 100.64/10, link-local, loopback, unspecified, and IPv6 ULA fc00::/7).
pub(crate) fn is_private_ip(raw: &str) -> bool {
    let Ok(addr) = raw.trim().parse::<std::net::IpAddr>() else {
        return false;
    };
    match addr {
        std::net::IpAddr::V4(v4) => {
            let [a, b, ..] = v4.octets();
            v4.is_private()
                || v4.is_loopback()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || v4.is_multicast()
                || (a == 100 && (64..=127).contains(&b))
        }
        std::net::IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                let [a, b, ..] = v4.octets();
                return v4.is_private()
                    || v4.is_loopback()
                    || v4.is_link_local()
                    || v4.is_unspecified()
                    || (a == 100 && (64..=127).contains(&b));
            }
            let seg0 = v6.segments()[0];
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (seg0 & 0xfe00) == 0xfc00
                || (seg0 & 0xffc0) == 0xfe80
        }
    }
}

/// True when the agent's reported interface address is behind NAT (private or
/// CGNAT IPv4, or private/ULA IPv6 when no IPv4 is reported).
fn is_nat_node(node: &Node) -> bool {
    if !node.ipv4.is_empty() {
        is_private_ip(&node.ipv4)
    } else if !node.ipv6.is_empty() {
        is_private_ip(&node.ipv6)
    } else {
        false
    }
}

/// One node as the UI consumes it: stored config, live metrics and the hub's
/// accumulated traffic in a single object.
fn node_view(node: &Node, current: Option<&Agent>, traffic: &Traffic, full: bool) -> Value {
    // The three capacities arrive twice: once in `Facts`, sent at the handshake
    // and stored, and again in every `Metrics`. A machine that gains a disk while
    // the agent is running -- the agent re-reads its mount table every sample so
    // that it appears -- then has a stored figure that is stale until the next
    // reconnect, possibly days away. Using the report while a node is connected
    // keeps every consumer of this view on one number: the card reads the live
    // metrics and the detail page reads these, and they previously showed the
    // same machine two different capacities. Offline, the stored figure is all
    // there is. No floor is applied: a host whose swap has just been disabled
    // reports zero and means it. A node connected but not yet reporting holds
    // `Null`, where `get` returns nothing and the stored figure stands.
    let live = |key: &str, stored: i64| {
        current.and_then(|a| a.metrics.get(key).and_then(serde_json::Value::as_i64)).unwrap_or(stored)
    };
    let last_seen = current.map(|a| a.last_seen).filter(|t| *t > 0).unwrap_or(node.last_seen);
    let now_ts = Utc::now().timestamp();
    let today_local = Local::now().date_naive();
    let mut view = json!({
        "id": node.id,
        "name": node.name,
        // A country rather than an address: it indicates which region a node sits
        // in, which is what a status page conveys, without locating it. The
        // address it was derived from remains behind the panel.
        "country": node.country,
        // Semicolon-separated badges and the filter group, both shown on the
        // public card on purpose. `public_remark` mirrors `tag` for upstream themes.
        "tag": node.tag,
        "public_remark": node.tag,
        "group": node.node_group,
        "sort": node.sort,
        "public": node.public,
        "online": current.is_some(),
        "nat": is_nat_node(node),
        // The live entry while connected, the stored one afterwards. Zero means
        // connected but not yet reporting, which is not a timestamp, so it falls
        // back to the stored value and "offline since" survives the gap.
        "last_seen": last_seen,
        // Relative age on the hub's clock (null for a node never seen) so visitor
        // clock skew cannot distort offline durations in upstream themes.
        "last_seen_ago": (last_seen > 0).then(|| (now_ts - last_seen).max(0)),
        "metrics": current.map(|a| a.metrics.clone()).unwrap_or(Value::Null),
        "os": node.os,
        "kernel": node.kernel,
        "arch": node.arch,
        "virt": node.virt,
        "cpu_name": node.cpu_name,
        "cpu_cores": node.cpu_cores,
        "mem_total": live("mem_total", node.mem_total),
        "swap_total": live("swap_total", node.swap_total),
        "disk_total": live("disk_total", node.disk_total),
        "agent_version": node.agent_version,
        "price": node.price,
        "currency": node.currency,
        "billing_cycle": node.billing_cycle,
        "expires_at": node.expires_at,
        // Whole days until expiry on the hub's local calendar, matching renewal
        // and daily expiry notifications; stripped alongside `expires_at` when
        // public billing is disabled.
        "expires_in": node
            .expires_at
            .as_deref()
            .and_then(|d| d.parse::<chrono::NaiveDate>().ok())
            .map(|d| (d - today_local).num_days()),
        "traffic_limit": node.traffic_limit,
        "traffic_base": 1024,
        "traffic_mode": node.traffic_mode,
        "traffic_reset_day": node.traffic_reset_day,
        "total_rx": traffic.total_rx,
        "total_tx": traffic.total_tx,
        "month_rx": traffic.month_rx,
        "month_tx": traffic.month_tx,
        "month_used": traffic.month_used(&node.traffic_mode),
        "month_start": traffic.month_start,
        // Of the same nature as the month and lifetime figures beside it, which
        // the public page already shows, so this one is public as well.
        "day_rx": traffic.day_rx,
        "day_tx": traffic.day_tx,
    });
    // An allowlist rather than a denylist: the agent ships from its own
    // repository, so a field added there would otherwise reach anonymous visitors
    // the day it is released. No address, hostname or note may ever do so.
    if !full {
        if let Some(m) = view["metrics"].as_object_mut() {
            m.retain(|k, _| PUBLIC_METRICS.contains(&k.as_str()));
        }
    }
    // Address and private notes never leave the panel. The token is no longer
    // among them either: it left the list and the admin stream for a read of its
    // own (`GET /nodes/{id}/token`), so a credential that installs software as
    // root is handed to an open dialog rather than living in every frame and
    // every list response, however short the panel's own session.
    if full {
        // For NAT nodes whose interface holds only a private address (RFC1918,
        // CGNAT, or IPv6 ULA), fall back the same-family display field to the
        // public peer address observed on the agent connection.
        let peer_ip = node.ip.trim().parse::<std::net::IpAddr>().ok().filter(|_| !is_private_ip(&node.ip));
        let display_v4 = match peer_ip {
            Some(std::net::IpAddr::V4(_)) if node.ipv4.is_empty() || is_private_ip(&node.ipv4) => &node.ip,
            _ => &node.ipv4,
        };
        let display_v6 = match peer_ip {
            Some(std::net::IpAddr::V6(_)) if node.ipv6.is_empty() || is_private_ip(&node.ipv6) => &node.ip,
            _ => &node.ipv6,
        };
        view["hostname"] = json!(node.hostname);
        view["ip"] = json!(node.ip);
        view["ipv4"] = json!(display_v4);
        view["ipv6"] = json!(display_v6);
        view["remark"] = json!(node.remark);
        view["notify"] = json!(node.notify);
        view["auto_renew"] = json!(node.auto_renew);
    }
    view
}

#[cfg(test)]
fn visible_nodes(app: &App, full: bool) -> Result<Vec<Value>, anyhow::Error> {
    visible_nodes_with_state(app, full).map(|(views, _)| views)
}

pub(crate) fn visible_nodes_with_state(
    app: &App,
    full: bool,
) -> Result<(Vec<Value>, Vec<crate::stream::NodeLiveState>), anyhow::Error> {
    let nodes = app.db.nodes()?;
    let billing = full || app.db.checked_setting("billing_public")?.as_deref() == Some("on");
    let traffic = app.db.all_traffic();
    let agents = app.agents.read().unwrap_or_else(|e| e.into_inner());
    let none = Traffic::default();
    let mut views = Vec::with_capacity(nodes.len());
    let mut states = Vec::with_capacity(nodes.len());
    for n in nodes.iter().filter(|n| full || n.public) {
        let current = agents.get(&n.id);
        let tr = traffic.get(&n.id).unwrap_or(&none);
        let mut view = node_view(n, current, tr, full);
        if !billing {
            if let Some(object) = view.as_object_mut() {
                for key in ["price", "currency", "billing_cycle", "expires_at", "expires_in"] {
                    object.remove(key);
                }
                object.insert("billing_hidden".into(), json!(true));
            }
        }
        let m = current.and_then(|a| a.metrics.as_object());
        let f_num = |k: &str| m.and_then(|o| o.get(k)).and_then(Value::as_f64).unwrap_or(0.0);
        let i_num = |k: &str| m.and_then(|o| o.get(k)).and_then(Value::as_i64).unwrap_or(0);
        let load = m
            .and_then(|o| o.get("load"))
            .and_then(Value::as_array)
            .filter(|a| a.len() == 3)
            .map(|a| {
                [
                    (a[0].as_f64().unwrap_or(0.0) * 100.0).round() as i64,
                    (a[1].as_f64().unwrap_or(0.0) * 100.0).round() as i64,
                    (a[2].as_f64().unwrap_or(0.0) * 100.0).round() as i64,
                ]
            })
            .unwrap_or([0, 0, 0]);
        let live_or = |k: &str, stored: i64| m.and_then(|o| o.get(k)).and_then(Value::as_i64).unwrap_or(stored);
        let last_seen = current.map(|a| a.last_seen).filter(|t| *t > 0).unwrap_or(n.last_seen);
        states.push(crate::stream::NodeLiveState {
            id: n.id,
            online: current.is_some(),
            has_metrics: m.is_some(),
            last_seen,
            mem_total: live_or("mem_total", n.mem_total),
            swap_total: live_or("swap_total", n.swap_total),
            disk_total: live_or("disk_total", n.disk_total),
            cpu_x10: (f_num("cpu") * 10.0).round() as i64,
            mem_used: i_num("mem_used"),
            swap_used: i_num("swap_used"),
            disk_used: i_num("disk_used"),
            net_rx: i_num("net_rx"),
            net_tx: i_num("net_tx"),
            uptime: i_num("uptime"),
            load_x100: load,
            tcp: i_num("tcp"),
            udp: i_num("udp"),
            procs: i_num("procs"),
            total_rx: tr.total_rx,
            total_tx: tr.total_tx,
            month_rx: tr.month_rx,
            month_tx: tr.month_tx,
            day_rx: tr.day_rx,
            day_tx: tr.day_tx,
        });
        views.push(view);
    }
    Ok((views, states))
}

pub async fn nodes(State(app): State<Shared>, headers: HeaderMap) -> Response {
    let full = authed(&app, &headers);
    if !full && !app.public_page() {
        return (StatusCode::UNAUTHORIZED, "sign-in required").into_response();
    }
    let snap = app.live.snapshot(&app, full);
    let accepts_gzip = headers
        .get(header::ACCEPT_ENCODING)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.split(',').any(|p| p.split(';').next().map(str::trim) == Some("gzip")));
    if accepts_gzip {
        return (
            [
                (header::CONTENT_TYPE, "application/json"),
                (header::CONTENT_ENCODING, "gzip"),
                (header::VARY, "accept-encoding"),
            ],
            snap.gzip.clone(),
        )
            .into_response();
    }
    (
        [(header::CONTENT_TYPE, "application/json"), (header::VARY, "accept-encoding")],
        snap.raw.as_str().to_owned(),
    )
        .into_response()
}

#[derive(Deserialize)]
pub struct Window {
    #[serde(default = "default_hours")]
    hours: i64,
    /// How many points the caller can draw. Absent means the full budget.
    points: Option<i64>,
    /// Which half the caller will draw, `metrics` or `ping`. Each tab draws one,
    /// and the other accounted for a third to two thirds of every response. Absent
    /// means both.
    series: Option<String>,
}

fn default_hours() -> i64 {
    6
}

/// How many history windows are built concurrently.
///
/// `PUBLIC_HOURS` bounds what one request costs; this bounds how many may run,
/// closing the same gap `main::RELAY_GATE` and `auth::PASSWORD_GATE` close on
/// the other two paths an anonymous caller can make expensive. This is the most
/// expensive of the three: every request holds one of the pooled read
/// connections (`READERS` in `db.rs`) for its entire scan, measured at 118 ms
/// for a week of four probes and growing with `retention_days`. Without a gate,
/// 120 requests from one machine took the panel's own node list from 1 ms to
/// 2.8 s.
///
/// Four, the size of that pool: a reader a history scan holds is one another
/// read -- the public page's own list among them -- can be assigned and wait
/// on, and a fifth in flight buys no throughput, only a queue. What the number
/// actually sets is how long that wait can become -- one scan's worth, since
/// they run side by side -- while leaving room for several people opening
/// charts simultaneously.
///
/// Refused rather than queued, as in `auth`: a queue admits the same flood,
/// merely later.
///
/// **This gate is ineffective without the `spawn_blocking` below.** The body of
/// this handler never awaits, so a permit taken and dropped within it is held
/// only while a worker thread is actually running the handler -- at most one per
/// worker, three on this hub. Measured at eight: 120 concurrent requests, zero
/// refusals, the panel still at 14 s. This is the same constraint
/// `PASSWORD_CHECKS` is sized against, approached from the other side: not a
/// value too high for the machine, but a handler that cannot hold more permits
/// than the machine has threads. Moving the scan off the runtime is what makes
/// "in flight" meaningful, and is what every other heavy query here already
/// does.
const HISTORY_SLOTS: usize = 4;
static HISTORY_GATE: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(HISTORY_SLOTS);

pub async fn metrics(
    State(app): State<Shared>,
    headers: HeaderMap,
    Path(id): Path<i64>,
    Query(w): Query<Window>,
) -> Response {
    let full = authed(&app, &headers);
    if !readable(&app, full, id) {
        return (StatusCode::UNAUTHORIZED, "sign-in required").into_response();
    }
    // After the two point lookups above, so an unauthorised caller is told so
    // rather than asked to retry later.
    let Ok(_permit) = HISTORY_GATE.try_acquire() else {
        return (StatusCode::SERVICE_UNAVAILABLE, "too many history queries in flight, try again")
            .into_response();
    };
    let hours = w.hours.clamp(1, if full { ADMIN_HOURS } else { PUBLIC_HOURS });
    let since = Utc::now().timestamp() - hours * 3_600;
    let step = sample_step(hours, w.points);
    let wants = |name: &str| w.series.as_deref().is_none_or(|s| s == name);
    let (want_metrics, want_ping) = (wants("metrics"), wants("ping"));
    // Off the runtime, for the reason given in `db_stats` below: this reads every
    // probe result the node has retained within the window and holds a pooled
    // read connection throughout. That route is behind `Admin` and cheaper than
    // this one, which anyone can reach.
    //
    // It is also what makes the gate above effective: the permit is held across
    // an await, so exactly four callers are inside it at once rather than however
    // many worker threads happen to exist.
    let built = tokio::task::spawn_blocking(move || {
        // Probe names accompany the samples they label, so the page needs no
        // second request. Names only: targets and assignments remain behind
        // `Admin`. Skipped when probes were not requested, since the resources tab
        // has nothing to label and this costs a turn at the write connection.
        let probes =
            if want_ping { app.db.ping_task_names(id).unwrap_or_else(|_| json!({})) } else { json!({}) };
        let metrics = if want_metrics { app.db.metrics(id, since, step)? } else { vec![] };
        // `loss` is per probe across the whole window, alongside the per-bucket
        // `loss` on the rows. Both are required and neither replaces the other:
        // the row figure is what a tooltip reads, while the window figure is the
        // only one that can be accurate, since the denominators it divides by are
        // gone by the time the rows are built. Additive, so a theme unaware of it
        // continues to work.
        let (ping, loss, stats) =
            if want_ping { app.db.ping_records(id, since, step)? } else { (vec![], json!({}), Default::default()) };
        anyhow::Ok(json!({"metrics": metrics, "ping": ping, "probes": probes, "loss": loss, "stats":stats,"step":step}))
    })
    .await;
    match built.map_err(|e| anyhow::anyhow!(e)).and_then(|r| r) {
        Ok(body) => Json(body).into_response(),
        Err(e) => fail_public(e),
    }
}

/// Widest history window each audience may request.
///
/// The thinning below bounds the response, not the scan behind it: `hours=2160`
/// returns 320 rows after reading every probe result the node has retained. At a
/// month of retention that is 224 ms holding a pooled read connection, growing
/// with `retention_days`.
///
/// The public ceiling is a week because that is the widest chart the themes
/// draw, so nothing in use is lost. The panel retains the quarter year, being
/// one signed-in operator rather than an anonymous caller.
const PUBLIC_HOURS: i64 = 24 * 7;
const ADMIN_HOURS: i64 = 24 * 90;

/// Seconds between the samples a window is drawn from.
///
/// Thinning exists for what the screen cannot draw rather than as a convention:
/// where the samples fit, every one is sent. A chart of a hundred points reads
/// as a hundred samples taken, which for a probe is a claim about the network.
/// Whole minutes, matching the grid the metric rows sit on.
///
/// `points` is what the caller reports it can draw, and can only lower the
/// budget: `SAMPLES` is the hub's ceiling rather than the caller's, set at a day
/// of minutes so the widest charted probe window returns intact.
// ponytail: the budget is per series, so a response is SAMPLES × (1 + probes) --
// bounded by how many probes the admin created, not by the caller. Four probes
// at a day is ~90 kB gzipped; if that list ever grows long, scale SAMPLES by
// the probe count.
fn sample_step(hours: i64, points: Option<i64>) -> i64 {
    const SAMPLES: i64 = 1_440;
    let budget = points.unwrap_or(SAMPLES).clamp(60, SAMPLES);
    // Rounded up, or the budget would not be one: a window that does not divide
    // evenly would keep the finer step and exceed it. `i64::div_ceil` is still
    // unstable, and both operands are positive here.
    60 * ((hours * 60 + budget - 1) / budget).max(1)
}

/// Guards a per-node read: the panel sees everything, while the public page sees
/// only nodes explicitly published. `full` is the caller's own `authed`, passed
/// in because the handler also needs it for the window ceiling.
fn readable(app: &App, full: bool, id: i64) -> bool {
    full || (app.public_page() && app.db.node(id).ok().flatten().is_some_and(|n| n.public))
}

/// Per-connection read buffer for both WebSocket surfaces. The 128 KiB default
/// would be tens of megabytes across a few hundred agents, for frames a few
/// hundred bytes long.
pub const SOCKET_BUFFER: usize = 4 * 1024;

/// Largest frame either socket accepts, matching the 64 KiB cap on the HTTP
/// body. That limit is a tower layer and never applies here, where the library's
/// default ceiling is 64 MiB -- reachable with a node's own token, for content
/// that is then held in the hub's memory and sent in every frame the panel
/// streams.
pub const MAX_FRAME: usize = 64 * 1024;

#[cfg(test)]
fn live_snapshot(app: &App, full: bool) -> axum::extract::ws::Utf8Bytes {
    app.live.snapshot(app, full).raw.clone()
}

/// Drops the cached frames and bumps the catalog revision so the next push
/// rebuilds immediately and `v=2` clients receive a fresh `full` frame.
pub(crate) fn invalidate_snapshot(app: &App) {
    app.live.invalidate();
    // The site's facts with them: a setting just saved is on the page now, not
    // up to a second from now.
    app.facts.lock().unwrap_or_else(|e| e.into_inner()).0 = 0;
}

fn stream_audience(app: &App, session: Option<&str>) -> Option<bool> {
    match session {
        Some(hash) => app.db.session_valid(hash).then_some(true),
        None => app.public_page().then_some(false),
    }
}

fn query_flag(query: Option<&str>, name: &str) -> bool {
    let Some(q) = query else { return false };
    q.split('&').any(|pair| {
        if pair == name {
            return true;
        }
        match pair.split_once('=') {
            Some((k, v)) if k == name => !matches!(v, "0" | "false" | "off"),
            _ => false,
        }
    })
}

fn query_u8(query: Option<&str>, name: &str) -> Option<u8> {
    let q = query?;
    q.split('&').find_map(|pair| {
        let (k, v) = pair.split_once('=')?;
        (k == name).then(|| v.parse().ok()).flatten()
    })
}

/// Live stream for the browser, driven by a single shared broadcaster per
/// audience (`stream::LiveHub`).
///
/// Protocol options (all backward-compatible):
/// - `/api/ws`: v1 uncompressed full JSON text frames (upstream default)
/// - `/api/ws?gzip`: v1 gzip-compressed full JSON binary frames
/// - `/api/ws?v=2` / `/api/ws?v=2&gzip`: v2 static/dynamic separation with
///   incremental delta frames after the initial `full` snapshot
pub async fn live_ws(
    State(app): State<Shared>,
    headers: HeaderMap,
    uri: axum::http::Uri,
    upgrade: WebSocketUpgrade,
) -> Response {
    if !crate::origin_matches_request(&app, &headers) {
        return (StatusCode::FORBIDDEN, "cross-origin WebSocket refused").into_response();
    }
    let session = current_session(&headers).filter(|hash| app.db.session_valid(hash));
    if session.is_none() && !app.public_page() {
        return (StatusCode::UNAUTHORIZED, "sign-in required").into_response();
    }
    let slot = session.is_none().then(|| VIEWER_GATE.try_acquire().ok()).flatten();
    if session.is_none() && slot.is_none() {
        return (StatusCode::SERVICE_UNAVAILABLE, "too many viewers, retry or poll /api/nodes")
            .into_response();
    }
    let gzip = query_flag(uri.query(), "gzip");
    let v2 = query_u8(uri.query(), "v") == Some(2);
    upgrade
        .read_buffer_size(SOCKET_BUFFER)
        .max_message_size(MAX_FRAME)
        .on_upgrade(move |socket| stream_live(app, socket, session, slot, v2, gzip))
}

/// How many anonymous live streams may run at once. Sized for a 256 MiB VPS so
/// even slow clients cannot push write buffers toward OOM; past the cap the
/// browser smoothly falls back to pre-compressed `/api/nodes` polling.
const VIEWER_SLOTS: usize = 256;
static VIEWER_GATE: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(VIEWER_SLOTS);

const VIEWER_HEARTBEAT: std::time::Duration = std::time::Duration::from_secs(30);
const VIEWER_SILENCE: std::time::Duration = std::time::Duration::from_secs(120);
const VIEWER_SEND_DEADLINE: std::time::Duration = std::time::Duration::from_secs(10);

fn encode_full(snap: &crate::stream::LiveSnapshot, v2: bool, gzip: bool) -> Message {
    match (v2, gzip) {
        (true, true) => Message::Binary(snap.v2_full_gzip.clone()),
        (true, false) => Message::Text(snap.v2_full_raw.clone()),
        (false, true) => Message::Binary(snap.gzip.clone()),
        (false, false) => Message::Text(snap.raw.clone()),
    }
}

async fn send_bounded(socket: &mut WebSocket, msg: Message) -> bool {
    tokio::time::timeout(VIEWER_SEND_DEADLINE, socket.send(msg))
        .await
        .map(|r| r.is_ok())
        .unwrap_or(false)
}

async fn stream_live(
    app: Shared,
    mut socket: WebSocket,
    session: Option<String>,
    _slot: Option<tokio::sync::SemaphorePermit<'static>>,
    v2: bool,
    gzip: bool,
) {
    let Some(initial_full) = stream_audience(&app, session.as_deref()) else { return };
    // Subscribe BEFORE snapshotting so no tick can be missed between initial
    // send and the first broadcast receive.
    let (mut rx, _viewer) = app.live.subscribe(initial_full);
    let initial = {
        let app2 = app.clone();
        match tokio::task::spawn_blocking(move || app2.live.snapshot(&app2, initial_full)).await {
            Ok(snap) => snap,
            Err(_) => return,
        }
    };
    let mut last_seq = initial.seq;
    if !send_bounded(&mut socket, encode_full(&initial, v2, gzip)).await {
        return;
    }

    let mut heartbeat = tokio::time::interval(VIEWER_HEARTBEAT);
    heartbeat.tick().await;
    let mut last_pong = std::time::Instant::now();
    let shutdown = app.shutdown.clone();
    loop {
        tokio::select! {
            biased;
            _ = crate::wait_shutdown(shutdown.clone()) => break,
            recv = rx.recv() => {
                if stream_audience(&app, session.as_deref()) != Some(initial_full) {
                    break;
                }
                match recv {
                    Ok(frame) => {
                        if frame.full.seq <= last_seq {
                            continue;
                        }
                        let msg = if v2 {
                            if frame.is_full || frame.base_seq != last_seq {
                                Some(encode_full(&frame.full, true, gzip))
                            } else if gzip {
                                frame.v2_delta_gzip.clone().map(Message::Binary)
                            } else {
                                frame.v2_delta_raw.clone().map(Message::Text)
                            }
                        } else {
                            Some(encode_full(&frame.full, false, gzip))
                        };
                        if let Some(msg) = msg {
                            if !send_bounded(&mut socket, msg).await {
                                break;
                            }
                            last_seq = frame.full.seq;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        let app2 = app.clone();
                        let Ok(snap) = tokio::task::spawn_blocking(move || app2.live.snapshot(&app2, initial_full)).await else {
                            break;
                        };
                        last_seq = snap.seq;
                        if !send_bounded(&mut socket, encode_full(&snap, v2, gzip)).await {
                            break;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
            _ = heartbeat.tick() => {
                if stream_audience(&app, session.as_deref()) != Some(initial_full) {
                    break;
                }
                if last_pong.elapsed() > VIEWER_SILENCE {
                    break;
                }
                if !send_bounded(&mut socket, Message::Ping(Default::default())).await {
                    break;
                }
            }
            inbound = socket.recv() => match inbound {
                Some(Ok(_)) => last_pong = std::time::Instant::now(),
                Some(Err(_)) | None => break,
            },
        }
    }
}

// ---- panel write paths ----

/// Names all three causes. A reverse proxy that does not preserve Host forwards
/// its own upstream address, which is an IP and therefore never an https domain
/// entry, while the admin reading this is already on the domain -- so the first
/// clause alone would point them in the wrong direction. The third is `--site`,
/// the one input to this decision that nothing about the request reveals: a hub
/// started with `--site https://198.51.100.7` refuses every provisioning call
/// from an otherwise valid https domain entry. `main` warns about that at
/// startup; this is for whoever reads the panel rather than the journal.
const PROVISIONING_DENIED: &str = "请通过 HTTPS 域名访问面板后添加或安装节点；\
     如果已经是域名访问，检查反向代理是否透传了 Host 与 X-Forwarded-Proto（见 README 的反代配置）；\
     两者都没问题就检查 hub 的启动参数 --site，它必须是 https:// 加域名，不能是 IP、不能带路径";

pub(crate) fn https_domain(site: &str) -> Option<reqwest::Url> {
    let url = reqwest::Url::parse(site).ok()?;
    (url.scheme() == "https"
        && url.domain().is_some_and(|d| d != "localhost" && !d.ends_with(".localhost"))
        && url.username().is_empty()
        && url.password().is_none()
        && url.path() == "/"
        && url.query().is_none()
        && url.fragment().is_none())
    .then_some(url)
}

/// Host and the proxy's scheme describe this request; --site must not turn an IP
/// entry point into a domain entry point. The listener remains behind the trusted
/// reverse proxy, which must preserve Host and set X-Forwarded-Proto.
///
/// Every refusal names which half failed. Without that, a proxy configured with a
/// bare `proxy_pass` -- nginx then forwards `Host: 127.0.0.1:28080`, as does
/// Apache under its default `ProxyPreserveHost Off` -- is indistinguishable from
/// a genuine IP entry point: provisioning stops working across an upgrade, the
/// message implicates the address bar, and nothing records the header actually
/// responsible.
fn provisioning_allowed(app: &App, headers: &HeaderMap) -> bool {
    let Some(host) = headers.get(header::HOST).and_then(|v| v.to_str().ok()) else {
        debug!("provisioning refused: the request carries no readable Host header");
        return false;
    };
    let forwarded = crate::forwarded_proto(headers);
    let https = forwarded.map_or_else(|| app.site.starts_with("https://"), |scheme| scheme == "https");
    if !https || (!app.site.is_empty() && https_domain(&app.site).is_none()) {
        debug!(
            "provisioning refused: not an https domain entry (X-Forwarded-Proto={forwarded:?}, --site={:?}); \
             a TLS-terminating proxy has to send X-Forwarded-Proto: https",
            app.site
        );
        return false;
    }
    let Some(url) = https_domain(&format!("https://{host}")) else {
        debug!(
            "provisioning refused: Host {host:?} is not an https domain entry; a reverse proxy that does \
             not preserve Host sends its own upstream address here -- nginx needs \
             `proxy_set_header Host $http_host`, Apache `ProxyPreserveHost On`"
        );
        return false;
    };
    let expected = url.origin().ascii_serialization();
    let allowed =
        headers.get(header::ORIGIN).is_none_or(|origin| origin.to_str().ok() == Some(expected.as_str()));
    if !allowed {
        debug!("provisioning refused: Origin {:?} is not {expected}", headers.get(header::ORIGIN));
    }
    allowed
}

/// Range and sign limits every stored node must satisfy, or the reason it does
/// not. Shared because both writers must enforce them: the create path formerly
/// accepted a whole `Node` unchecked, leaving the values the update path refuses
/// reachable by another route, and an out-of-range reset day remained harmless
/// only because `period_start` clamps what it reads.
fn node_limits(reset_day: Option<u32>, price: Option<f64>, limit: Option<i64>) -> Option<&'static str> {
    if reset_day.is_some_and(|d| !(1..=31).contains(&d)) {
        return Some("reset day must be from 1 to 31");
    }
    if price.is_some_and(|v| !v.is_finite() || v < 0.0) || limit.is_some_and(|v| v < 0) {
        return Some("price and traffic limit must be non-negative");
    }
    None
}

/// An expiry date as the panel's date field sends it -- a calendar day,
/// `YYYY-MM-DD` -- or nothing at all for a machine that does not expire. The
/// readers all parse the day; anything else they skip, which left a node
/// looking permanent, with no reminder and no roll-forward, because of a slip
/// in one field sent by hand.
fn expiry_error(expires: Option<&str>) -> Option<&'static str> {
    (expires.is_some_and(|date| date.parse::<chrono::NaiveDate>().is_err()))
        .then_some("expiry date must be a day, YYYY-MM-DD, or empty for none")
}

/// How long the site's facts are read once for.
const FACTS_TTL_MS: i64 = 1_000;

/// The part of `/api/me` that is the same for whoever asks: what the site is
/// called, and how its status page is to look.
///
/// Read from the database at most this often, however many visitors arrive. The
/// public page asks for it on every load, anonymous and unthrottled, and at one
/// query per setting it was the dearest thing a caller who was nobody could ask
/// for -- a run of refreshes held a pooled connection for most of its time. A
/// second is short enough that a setting saved in the panel is on the page by
/// the time the operator looks, and `invalidate_snapshot` drops it at once
/// where that is not soon enough. The lock is held through the read on purpose:
/// a burst then costs one read, and the rest wait the few milliseconds it takes.
fn node_fields_error(
    currency: Option<&str>,
    billing_cycle: Option<&str>,
    traffic_mode: Option<&str>,
    tag: Option<&str>,
    group: Option<&str>,
    remark: Option<&str>,
) -> Option<&'static str> {
    if currency.is_some_and(|c| c.is_empty() || c.len() > 8 || !c.bytes().all(|b| b.is_ascii_uppercase())) {
        return Some("currency must be 1 to 8 uppercase ASCII letters (e.g. USD, CNY)");
    }
    if billing_cycle.is_some_and(|c| {
        !matches!(
            c,
            "monthly"
                | "quarterly"
                | "semiannual"
                | "yearly"
                | "biennial"
                | "triennial"
                | "quadrennial"
                | "quinquennial"
                | "once"
        )
    }) {
        return Some("unknown billing_cycle");
    }
    if traffic_mode.is_some_and(|m| !matches!(m, "sum" | "up" | "down" | "max")) {
        return Some("traffic_mode must be sum, up, down or max");
    }
    if tag.is_some_and(|t| t.chars().count() > 256) {
        return Some("tag must fit in 256 characters");
    }
    if group.is_some_and(|g| g.chars().count() > 64) {
        return Some("group must fit in 64 characters");
    }
    if remark.is_some_and(|r| r.chars().count() > 2_000) {
        return Some("remark must fit in 2000 characters");
    }
    None
}

fn site_facts(app: &App) -> Value {
    let now = Utc::now().timestamp_millis();
    let mut cache = app.facts.lock().unwrap_or_else(|e| e.into_inner());
    if !(0..FACTS_TTL_MS).contains(&(now.saturating_sub(cache.0))) {
        let settings = match app.db.all_settings() {
            Ok(settings) => settings,
            Err(e) => {
                tracing::warn!("reading site settings failed: {e:#}");
                if !cache.1.is_null() {
                    return cache.1.clone();
                }
                return json!({
                    "site_name": "Monitor",
                    "site_description": "",
                    "retention_metrics_days": 7,
                });
            }
        };
        let retention = settings
            .get("retention_metrics_days")
            .and_then(|v| v.parse::<i64>().ok())
            .unwrap_or(7)
            .clamp(1, 3_650);
        *cache = (
            now,
            json!({
                "site_name": settings.get("site_name").cloned().unwrap_or_else(|| "Monitor".into()),
                "site_description": settings.get("site_description").cloned().unwrap_or_default(),
                "retention_metrics_days": retention,
            }),
        );
    }
    cache.1.clone()
}

pub async fn me(State(app): State<Shared>, headers: HeaderMap) -> Json<Value> {
    let authed = authed(&app, &headers);
    let public_page = app.public_page();
    let mut me = json!({
        "authed": authed,
        // The sign-in page asks for an authenticator code only when one is bound.
        "totp": crate::auth::totp_bound(&app),
        "public_page": public_page,
        "can_provision": provisioning_allowed(&app, &headers),
    });
    // With the status page closed, the site is closed too: its name, its
    // description, its history window and its public address are the operator's,
    // and a caller who is nobody gets none of them. The sign-in page needs no
    // more than it is closed and whether a code is asked for.
    if authed {
        me["initial_password_active"] = json!(app.db.get("initial_password_active").as_deref() == Some("on"));
    }
    if authed || public_page {
        let facts = site_facts(&app);
        me["site_name"] = facts["site_name"].clone();
        me["site_description"] = facts["site_description"].clone();
        // How far back a chart may reach for this caller, clamped to the exact
        // ceiling `metrics()` enforces so themes offer only windows the hub
        // answers in full.
        let max_days = if authed { ADMIN_HOURS / 24 } else { PUBLIC_HOURS / 24 };
        let retention = facts["retention_metrics_days"].as_i64().unwrap_or(7);
        me["history_days"] = json!(retention.min(max_days));
        // The hub's own public URL when one was given, which is what belongs in an
        // install command -- not whichever address this browser used, which
        // behind a proxy may be a loopback port. Empty by default, in which case
        // the browser's address is the only one available and the panel falls
        // back to its own origin.
        me["site"] = json!(app.site);
        me["hub_offset"] = json!(Local::now().format("%:z").to_string());
    } else {
        me["site_name"] = json!("");
        me["site_description"] = json!("");
        me["site"] = json!("");
    }
    Json(me)
}

pub async fn create_node(
    _: Admin,
    State(app): State<Shared>,
    headers: HeaderMap,
    body: Result<Json<Node>, JsonRejection>,
) -> Response {
    if !provisioning_allowed(&app, &headers) {
        return (StatusCode::FORBIDDEN, PROVISIONING_DENIED).into_response();
    }
    let Ok(Json(mut node)) = body else { return bad("invalid node") };
    // The same filter a machine registering itself passes: a theme that renders
    // names as HTML would otherwise run the operator's own markup in the hub's
    // origin, beside the administrator's session.
    if node.name.trim().chars().count() > 64 {
        return bad("服务器名称最多 64 个字符");
    }
    if node.billing_cycle == "once" {
        node.auto_renew = false;
    }
    node.name = crate::db::reported_text(node.name.trim(), 64).trim().to_owned();
    if node.name.is_empty() {
        return bad("name is required");
    }
    if let Some(message) =
        node_limits(Some(node.traffic_reset_day), Some(node.price), Some(node.traffic_limit))
    {
        return bad(message);
    }
    if let Some(message) = node_fields_error(
        Some(&node.currency),
        Some(&node.billing_cycle),
        Some(&node.traffic_mode),
        Some(&node.tag),
        Some(&node.node_group),
        Some(&node.remark),
    ) {
        return bad(message);
    }
    if let Some(message) = expiry_error(node.expires_at.as_deref()) {
        return bad(message);
    }
    let token = random_token();
    match app.db.create_node(&node, &token) {
        // Usable immediately: the install command is readable from the node list,
        // so adding and deploying require no reissue in between.
        Ok(id) => {
            join_ping_queue(&app, id);
            invalidate_snapshot(&app);
            Json(json!({"id": id})).into_response()
        }
        Err(e) if e.downcast_ref::<DuplicateNodeName>().is_some() => bad(&e.to_string()),
        Err(e) => fail(e),
    }
}

/// Adds a freshly created server to every existing probe when the setting asks
/// for it, and pushes the new assignments out. Failure to join is logged rather
/// than fatal: the server exists either way and can be assigned by hand.
fn join_ping_queue(app: &App, id: i64) {
    if app.db.get("auto_join_ping").as_deref() != Some("on") {
        return;
    }
    match app.db.assign_node_to_all_ping_tasks(id) {
        Ok(()) => agent_ws::push_ping_tasks(app),
        Err(e) => tracing::warn!("server {id} was not added to the latency queue: {e:#}"),
    }
}

// ---- automatic registration ----

/// How long a registration window stays open.
///
/// Provisioning a batch of machines takes minutes, and the window expires on its
/// own rather than depending on someone returning to close it.
const REGISTER_WINDOW: i64 = 3600;

/// How many nodes one window may register.
///
/// Without it, whoever holds the key for the hour could fill the node table. A
/// hundred is well beyond a plausible batch and well short of a problem.
const REGISTER_LIMIT: i64 = 100;

/// Exchanges a registration key for a node token, so a batch of machines can be
/// installed with one command rather than one panel visit each.
///
/// No session stands behind this route: the caller is `install.sh` on a machine
/// that has never contacted the hub. A key issued by the panel, valid only within
/// [`REGISTER_WINDOW`], serves in place of a session.
///
/// One request costs two setting reads, a `COUNT` and an `INSERT`. It makes no
/// outbound request, and the router's 64 KiB body limit bounds the name.
pub async fn agent_register(
    State(app): State<Shared>,
    ConnectInfo(peer): ConnectInfo<std::net::SocketAddr>,
    headers: HeaderMap,
    // Plain text in, plain text out. The caller is a shell script, as with this
    // route's neighbours: `/install.sh` and `/agent/{arch}` return a script and a
    // binary. A bare token is one `$(curl ...)` away, requiring no JSON parser in
    // a POSIX `sh`.
    name: String,
) -> Response {
    if !provisioning_allowed(&app, &headers) {
        return (StatusCode::FORBIDDEN, PROVISIONING_DENIED).into_response();
    }
    let ip = client_ip(
        trust_cf_ip(&app),
        crate::auth::trust_private_xff(&app),
        &crate::auth::trusted_proxies(&app),
        &headers,
        peer.ip(),
    );
    // Counted separately from the sign-in page: a batch install started with a
    // stale key is a misconfigured deploy rather than an attack on the panel, and
    // a shared counter would lock the operator out of their own hub for LOCKOUT.
    if app.registrations.locked(ip) {
        return (StatusCode::TOO_MANY_REQUESTS, "too many attempts, try again later").into_response();
    }
    // One answer for both "no window is open" and "that key is wrong": the
    // difference is only useful to someone who has neither.
    let closed = || (StatusCode::FORBIDDEN, "registration is closed").into_response();
    let until = app.db.get("register_until").and_then(|v| v.parse::<i64>().ok()).unwrap_or(0);
    let Some(key) = app.db.get("register_key").filter(|k| !k.is_empty() && Utc::now().timestamp() < until)
    else {
        return closed();
    };
    if agent_ws::bearer(&headers) != Some(key.as_str()) {
        // Only an incorrect key counts against the address. With the window
        // closed there is no secret to guess, and counting then would let anyone
        // lock an address they name in `X-Forwarded-For` out of the sign-in page.
        app.registrations.record_failure(ip);
        return closed();
    }
    match app.db.nodes_created_since(until - REGISTER_WINDOW) {
        Ok(n) if n >= REGISTER_LIMIT => {
            return (StatusCode::FORBIDDEN, "this window has registered enough nodes").into_response()
        }
        Err(e) => return fail_public(e),
        Ok(_) => {}
    }

    // The name comes from a machine not yet vouched for, and is shown to every
    // visitor until the operator renames the node: control characters break the
    // panel's rows and markup characters reach themes that render them as HTML,
    // so `reported_text` drops both. Trimmed after: a name made only of what it
    // drops must come out empty, not as a blank.
    let name: String = crate::db::reported_text(name.trim(), 64).trim().to_owned();
    let name = if name.is_empty() { "unnamed".to_owned() } else { name };
    let token = random_token();
    match app.db.register_node(&name, &token, &random_token()[..8]) {
        Ok(id) => {
            app.registrations.clear(ip);
            join_ping_queue(&app, id);
            invalidate_snapshot(&app);
            token.into_response()
        }
        Err(e) => fail_public(e),
    }
}

/// Opens a registration window with a fresh key. Any previous key stops working
/// the moment this returns.
pub async fn open_register(_: Admin, State(app): State<Shared>, headers: HeaderMap) -> Response {
    if !provisioning_allowed(&app, &headers) {
        return (StatusCode::FORBIDDEN, PROVISIONING_DENIED).into_response();
    }
    let key = random_token();
    let until = (Utc::now().timestamp() + REGISTER_WINDOW).to_string();
    match app.db.set("register_key", &key).and_then(|()| app.db.set("register_until", &until)) {
        Ok(()) => Json(json!({"register_key": key, "register_until": until})).into_response(),
        Err(e) => fail(e),
    }
}

/// Closes the window early, before the hour elapses.
pub async fn close_register(_: Admin, State(app): State<Shared>) -> Response {
    match app.db.set("register_key", "").and_then(|()| app.db.set("register_until", "0")) {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => fail(e),
    }
}

pub async fn update_node(
    _: Admin,
    State(app): State<Shared>,
    Path(id): Path<i64>,
    body: Result<Json<NodePatch>, JsonRejection>,
) -> Response {
    let Ok(Json(mut node)) = body else { return bad("invalid node") };
    if let Some(name) = &mut node.name {
        // As in `create_node`: the panel's own input gets the filter a
        // registering machine's does, and may not take a name already in use.
        if name.trim().chars().count() > 64 {
            return bad("服务器名称最多 64 个字符");
        }
        *name = crate::db::reported_text(name.trim(), 64).trim().to_owned();
        if name.is_empty() {
            return bad("name is required");
        }
    }
    if let Some(message) = node_limits(node.traffic_reset_day, node.price, node.traffic_limit) {
        return bad(message);
    }
    if let Some(message) = node_fields_error(
        node.currency.as_deref(),
        node.billing_cycle.as_deref(),
        node.traffic_mode.as_deref(),
        node.tag.as_deref(),
        node.node_group.as_deref(),
        node.remark.as_deref(),
    ) {
        return bad(message);
    }
    if let Some(message) = expiry_error(node.expires_at.as_ref().and_then(|v| v.as_deref())) {
        return bad(message);
    }
    if node.traffic.as_ref().is_some_and(|p| {
        [p.total_rx, p.total_tx, p.month_rx, p.month_tx].into_iter().flatten().any(|v| v < 0)
    }) {
        return bad("流量不能为负数");
    }
    match app.db.update_node(id, &node) {
        Ok(true) => {
            // A renewal switched on for a machine already up past its plan
            // should not wait for the hourly pass: the toggle save is the
            // moment the operator asked for it. The pass itself re-checks the
            // gate, so it is a no-op when the toggle was switched off.
            if node.auto_renew.is_some() {
                if let Err(e) = crate::renew_online_nodes(&app) {
                    tracing::warn!("rolling expiry dates failed: {e:#}");
                }
            }
            invalidate_snapshot(&app);
            Json(json!({"ok": true})).into_response()
        }
        Ok(false) => no_such_node(),
        Err(e) if e.downcast_ref::<DuplicateNodeName>().is_some() => bad(&e.to_string()),
        Err(e) => fail(e),
    }
}

#[derive(Deserialize)]
pub struct NodeOrder {
    expected: Option<Vec<i64>>,
    ids: Vec<i64>,
}

/// The list must name every node exactly once, checked inside the transaction
/// that renumbers rather than here: re-reading the node list first would only
/// race the write it guards.
pub async fn reorder_nodes(_: Admin, State(app): State<Shared>, Json(order): Json<NodeOrder>) -> Response {
    match app.db.reorder_nodes(&order.ids, order.expected.as_deref()) {
        Ok(()) => {
            invalidate_snapshot(&app);
            Json(json!({"ok": true})).into_response()
        }
        // Every failure here indicates a malformed list from the caller.
        Err(e) => bad(&e.to_string()),
    }
}

pub async fn delete_node(_: Admin, State(app): State<Shared>, Path(id): Path<i64>) -> Response {
    let gate = app.node_gate(id);
    let _node = gate.lock().await;
    match app.db.delete_node(id) {
        Ok(true) => {}
        Ok(false) => {
            drop(_node);
            app.node_gates.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
            return no_such_node();
        }
        Err(e) => return fail(e),
    }
    // The token is checked only at the handshake, so deleting the row does not
    // end a connection already open on it; dropping the sender does. Without
    // this the agent would keep reporting under an id SQLite reassigns to the
    // next node created, which would then appear online on another node's
    // metrics. Dropped after the delete under the node's gate, so no in-flight
    // report can land after deletion and the reconnect that follows finds no
    // token to accept. The same reasoning applies in `reset_token` below.
    app.agents.write().unwrap_or_else(|e| e.into_inner()).remove(&id);
    app.minutes.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
    app.geo_asked.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
    drop(_node);
    app.node_gates.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
    invalidate_snapshot(&app);
    Json(json!({"ok": true})).into_response()
}

/// The node's existing install token, for the dialog that assembles the
/// command. A read, not a reissue: opening the install dialog must not retire
/// the credential a running agent is using. This is the only place the token
/// leaves the database now -- the list and the admin stream carry none -- so
/// what an open panel exposes to a shoulder-surfer or a stray screenshot is
/// chosen, not ambient.
pub async fn reveal_token(_: Admin, State(app): State<Shared>, Path(id): Path<i64>) -> Response {
    match app.db.node(id) {
        Ok(Some(node)) => (
            // A live credential, cached by nothing: not the browser (which would
            // keep it on disk past a sign-out) and not a shared proxy cache.
            [(header::CACHE_CONTROL, "no-store")],
            Json(json!({"token": node.token})),
        )
            .into_response(),
        Ok(None) => no_such_node(),
        Err(e) => fail(e),
    }
}

/// Retires the token and returns the replacement, with the running agent
/// dropped so it reconnects against the new one. The command the panel built
/// with the old one is dead from here on; the operator must
/// reinstall the agent. Reading the install command does not pass through here.
pub async fn reset_token(_: Admin, State(app): State<Shared>, Path(id): Path<i64>) -> Response {
    let gate = app.node_gate(id);
    let _node = gate.lock().await;
    let token = random_token();
    match app.db.reset_token(id, &token) {
        Ok(true) => {}
        Ok(false) => {
            drop(_node);
            app.node_gates.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
            return no_such_node();
        }
        Err(e) => return fail(e),
    }
    // The token is checked only at the handshake, so a session opened with the
    // old one would continue reporting. Dropping the sender ends that loop; the
    // agent reconnects and is refused. Its own teardown leaves the entry
    // untouched, because the session tag no longer matches.
    app.agents.write().unwrap_or_else(|e| e.into_inner()).remove(&id);
    drop(_node);
    // Frames no longer carry the token, but a dialog that already read it
    // displays a working install command for the credential just retired; the
    // snapshot changes so the panel re-renders from fresh state.
    invalidate_snapshot(&app);
    // The token alone: the panel builds the command, and one place needs to know
    // its form.
    Json(json!({"token": token})).into_response()
}

pub async fn patch_traffic(
    _: Admin,
    State(app): State<Shared>,
    Path(id): Path<i64>,
    Json(p): Json<TrafficPatch>,
) -> Response {
    if [p.total_rx, p.total_tx, p.month_rx, p.month_tx].into_iter().flatten().any(|v| v < 0) {
        return bad("traffic must be non-negative");
    }
    match app.db.set_traffic(id, &p) {
        Ok(true) => {
            invalidate_snapshot(&app);
            Json(json!({"ok": true})).into_response()
        }
        Ok(false) => no_such_node(),
        Err(e) => fail(e),
    }
}

pub async fn ping_tasks(_: Admin, State(app): State<Shared>) -> Response {
    match app.db.ping_tasks() {
        Ok(tasks) => Json(json!({"tasks": tasks})).into_response(),
        Err(e) => fail(e),
    }
}

/// A probe target the agent can resolve: `host:port`, with an IPv6 literal
/// bracketed as a URL writes one.
///
/// A bare `contains(':')` admitted three forms that never connect: a bare IPv6
/// address, which is all colons; `:443` with no host; and `host:` with no port.
/// The agent's `lookup_host` errors on each, `tcp_ping` returns -1, and the chart
/// draws a probe at 100% loss indefinitely with nothing in any log identifying
/// the target as the cause.
fn valid_target(target: &str) -> bool {
    let (host, port) = match target.strip_prefix('[') {
        Some(rest) => match rest.split_once("]:") {
            Some(pair) => pair,
            None => return false,
        },
        // Unbracketed, so the last colon is the port separator; anything still
        // containing a colon is an IPv6 address that required brackets.
        None => match target.rsplit_once(':') {
            Some((host, port)) if !host.contains(':') => (host, port),
            _ => return false,
        },
    };
    !host.is_empty() && port.parse::<u16>().is_ok_and(|p| p > 0)
}

pub async fn save_ping_task(_: Admin, State(app): State<Shared>, Json(mut task): Json<PingTask>) -> Response {
    // Trimmed into the stored value rather than a discarded copy: what reaches
    // the agent is `task.target`, and a trailing space from a paste passes
    // `valid_target` while `lookup_host` rejects the stored string outright,
    // leaving the probe reporting -1 indefinitely. The name is trimmed for the
    // same reason, as it travels to the public page as a chart label.
    task.name = task.name.trim().to_owned();
    task.target = task.target.trim().to_owned();
    if task.name.is_empty() || task.target.is_empty() {
        return bad("name and target are required");
    }
    if task.name.chars().count() > 64 {
        return bad("name must fit in 64 characters");
    }
    // A TCP probe requires an explicit port; a bare host would silently never
    // connect.
    if !valid_target(&task.target) {
        return bad("target must be host:port, for example 1.1.1.1:443 or [2606:4700:4700::1111]:443");
    }
    if !(5..=3_600).contains(&task.interval) {
        return bad("interval must be from 5 to 3600 seconds");
    }
    match app.db.save_ping_task(&task) {
        Ok(id) => {
            agent_ws::push_ping_tasks(&app);
            Json(json!({"id": id})).into_response()
        }
        Err(e) if e.downcast_ref::<MissingPingTask>().is_some() => {
            (StatusCode::NOT_FOUND, e.to_string()).into_response()
        }
        Err(e) => bad(&e.to_string()),
    }
}

pub async fn delete_ping_task(_: Admin, State(app): State<Shared>, Path(id): Path<i64>) -> Response {
    match app.db.delete_ping_task(id) {
        Ok(()) => {
            agent_ws::push_ping_tasks(&app);
            Json(json!({"ok": true})).into_response()
        }
        Err(e) => fail(e),
    }
}

mod preferences;
#[cfg(test)]
use preferences::setting_error;
pub use preferences::{save_settings, settings};

// ---- the database itself ----

/// The largest single request the two upload routes accept, and the reason they
/// sit outside the router's 64 KiB body limit. It is twice the 4 MiB the panel
/// sends, so the chunk size remains the panel's concern alone and requires no
/// negotiated handshake.
///
/// **This, not the two ceilings below, is what a reverse proxy must pass.** A
/// backup of any size arrives 4 MiB at a time, so `client_max_body_size` no
/// longer tracks the size of the database.
pub const MAX_CHUNK: usize = 8 * 1024 * 1024;

#[cfg(test)]
use crate::upload::receive_inner;
use crate::upload::{receive, upload_path, Chunk, MAX_RESTORE, MAX_THEME, RESTORE_UPLOAD, THEME_UPLOAD};

/// A scratch file beside the database, so the copy lands on the same filesystem
/// the database has room on. The random component keeps two concurrent calls
/// apart, since `VACUUM INTO` refuses an existing file.
fn scratch_path(app: &App, kind: &str) -> String {
    format!("{}.{kind}-{}.tmp", app.db.file(), &random_token()[..16])
}

/// The data page's figures.
///
/// Off the runtime, like the three routes below: `stats` counts every row of
/// `metric` and `ping_record` -- both WITHOUT ROWID, so each count is a full
/// index scan -- holding a pooled read connection throughout. At 2.2M rows that
/// is 127 ms during which whatever is assigned that connection waits, growing
/// with `retention_days`.
pub async fn db_stats(_: Admin, State(app): State<Shared>) -> Response {
    match tokio::task::spawn_blocking(move || app.db.stats()).await {
        Ok(Ok(mut stats)) => {
            stats["max_restore"] = json!(MAX_RESTORE);
            Json(stats).into_response()
        }
        Ok(Err(e)) => fail(e),
        Err(e) => fail(anyhow::anyhow!(e)),
    }
}

/// Returns a compact copy of the whole database.
///
/// The copy is written beside the live file, opened and unlinked while still
/// open, all of it before this handler gets anything back: on disk it exists
/// only while it is being written, and afterwards only through the handle this
/// response streams. A client that disconnects partway -- while the copy is
/// being made as much as during the download -- leaves nothing behind, and
/// nothing on disk outlives the request.
pub async fn db_backup(_: Admin, State(app): State<Shared>, headers: HeaderMap) -> Response {
    if let Some(resp) = crate::confirmation::require(&app, &headers, "backup", true).await {
        return resp;
    }
    let path = scratch_path(&app, "backup");
    // Off the runtime: this reads the entire database while holding the
    // connection the agents write through.
    let copied = {
        let app = app.clone();
        let path = path.clone();
        tokio::task::spawn_blocking(move || export(&app, &path)).await
    };
    let (file, size) = match copied.map_err(|e| anyhow::anyhow!(e)).and_then(|r| r) {
        Ok(opened) => opened,
        Err(e) => return fail(e),
    };
    (
        [
            (header::CONTENT_TYPE, "application/octet-stream".to_owned()),
            (header::CONTENT_LENGTH, size.to_string()),
            // The entire credential store: no shared cache may retain a copy.
            (header::CACHE_CONTROL, "no-store".to_owned()),
            (
                header::CONTENT_DISPOSITION,
                format!("attachment; filename=\"monitor-{}.db\"", Local::now().format("%Y%m%d-%H%M%S")),
            ),
        ],
        axum::body::Body::from_stream(tokio_util::io::ReaderStream::new(tokio::fs::File::from_std(file))),
    )
        .into_response()
}

/// Writes the copy at `path`, opens it and unlinks it: by the time this returns
/// the file is gone from its directory, and lives on through the handle.
///
/// All of it inside the blocking closure, because the unlink cannot wait for
/// the caller. A handler dropped while the copy is being made -- the panel's
/// five minutes up, the tab closed, the proxy giving up -- never runs what
/// follows its await. With the unlink there, as it used to be, that left a
/// complete copy of the credential store in the data directory for good. The
/// guard takes the ways out that are errors.
fn export(app: &App, path: &str) -> anyhow::Result<(std::fs::File, u64)> {
    let _scratch = crate::Scratch::new(path);
    app.db.backup_into(path)?;
    let file = std::fs::File::open(path)?;
    let size = file.metadata()?.len();
    std::fs::remove_file(path)?;
    Ok((file, size))
}

/// Replaces the live database with an uploaded backup, one chunk per request.
///
/// The upload streams to a file beside the database and is validated in full
/// before a single page is copied; see `Db::check_backup`. Afterwards every
/// session in the restored file is dropped and the caller is issued a new one: a
/// backup carries the session rows it held when taken, and restoring it must not
/// revive logged-out sessions.
pub async fn db_restore(
    _: Admin,
    State(app): State<Shared>,
    ConnectInfo(peer): ConnectInfo<std::net::SocketAddr>,
    Query(chunk): Query<Chunk>,
    headers: HeaderMap,
    body: axum::body::Body,
) -> Response {
    let _upload = RESTORE_UPLOAD.get_or_init(|| tokio::sync::Mutex::new(())).lock().await;
    let path = match upload_path(&app, &headers, &chunk, false) {
        Ok(p) => p,
        Err(e) => return bad(&e.to_string()),
    };
    let received = match receive(&path, &chunk, MAX_RESTORE, body, &headers).await {
        Ok(received) => received,
        Err(e) => return bad(&format!("{e:#}")),
    };
    if received < chunk.total {
        return Json(json!({"received": received})).into_response();
    }

    // Freeze this upload under a private name for detached work.
    let source = scratch_path(&app, "restoring");
    if let Err(e) = std::fs::rename(&path, &source) {
        let _ = std::fs::remove_file(&path);
        return bad(&format!("上传收齐了却取不到文件：{e}"));
    }

    // Restore and its cleanup run in a detached task, and the handler only
    // observes the result. A client that walks away mid-restore -- the dialog
    // closed, the tab navigated, the proxy timed the request out -- drops this
    // handler at an await point; a plain `.await` would take the post-restore
    // cleanup with it, leaving a restored database whose old session rows are
    // still valid and whose agents still hold tokens that now name other nodes.
    // The spawned task cannot be dropped, so whatever restore did, the cleanup
    // that must follow it happens; the cookie below is the only part that needs
    // a live caller, and a caller that left has no use for a cookie.
    let restoring = {
        let (app, source, force) = (app.clone(), source.clone(), chunk.force);
        tokio::spawn(async move {
            let outcome = restore(&app, &source, force).await;
            // SQLite writes a -wal and a -shm beside any file it opens in WAL
            // mode, and a plain copy of a running hub's database is exactly
            // that. They are removed when the connection closes cleanly; these
            // three lines cover the case where it does not.
            for leftover in [
                source.clone(),
                format!("{source}-wal"),
                format!("{source}-shm"),
                format!("{source}-journal"),
            ] {
                let _ = std::fs::remove_file(leftover);
            }
            if outcome.is_ok() {
                app.agents.write().unwrap_or_else(|e| e.into_inner()).clear();
                app.minutes.lock().unwrap_or_else(|e| e.into_inner()).clear();
                app.geo_asked.lock().unwrap_or_else(|e| e.into_inner()).clear();
                app.geo_online.clear_cache();
                app.node_gates.lock().unwrap_or_else(|e| e.into_inner()).clear();
                crate::geo::forget();
                invalidate_snapshot(&app);
                if let Err(e) = app.db.drop_all_sessions() {
                    tracing::warn!("dropping the restored sessions failed: {e:#}");
                }
            }
            outcome
        })
    };
    match restoring.await.unwrap_or_else(|e| Err(anyhow::anyhow!(e))) {
        Ok(()) => {
            // The replacement session records where it was issued, like every
            // other, so the session list still answers for a restored hub.
            let ip = client_ip(
                trust_cf_ip(&app),
                trust_private_xff(&app),
                &trusted_proxies(&app),
                &headers,
                peer.ip(),
            );
            let cookie = match issue_session(&app, &headers, ip) {
                Ok(cookie) => cookie,
                Err(e) => return fail(e),
            };
            with_cookies(Json(json!({"ok": true})), [cookie])
        }
        // The one refusal the operator may overrule. Answered as its own
        // status with its own name, so that the panel can tell it from a
        // damaged or foreign file and ask rather than report: nothing has been
        // copied, the upload is gone, and the same file uploaded again with
        // `force` is restored. The confirmation is a second full upload on
        // purpose -- the operator sees the warning before anything replaces
        // the database, not after.
        Err(e) if !chunk.force && e.root_cause().downcast_ref::<ChecksumMismatch>().is_some() => (
            StatusCode::CONFLICT,
            Json(json!({
                "error": "checksum_mismatch",
                "message": format!("{e:#}"),
            })),
        )
            .into_response(),
        Err(e) => bad(&format!("{e:#}")),
    }
}

/// `insist` is the operator's answer to a backup that fails the checksum it
/// was taken with, once the panel has shown it; see `Chunk::force`.
async fn restore(app: &Shared, path: &str, insist: bool) -> Result<(), anyhow::Error> {
    // Both halves read the whole file, off the runtime: `PRAGMA integrity_check`
    // on a large upload is not runtime work, and the copy that follows holds
    // the connection the agents write through.
    let (app, source) = (app.clone(), path.to_owned());
    tokio::task::spawn_blocking(move || {
        if insist {
            app.db.check_backup_insisting(&source)?;
        } else {
            app.db.check_backup(&source)?;
        }
        // Strip stale credentials on the verified staging file, before
        // any reader can observe the replacement database.
        rusqlite::Connection::open(&source)?.execute_batch(
            "BEGIN; DELETE FROM session; DELETE FROM setting WHERE key IN ('register_key','register_until'); COMMIT;"
        )?;
        app.db.restore_from(&source)?;
        // Immediately invalidate pre-restore live sessions before returning so
        // no already-connected agent writes against the restored database.
        app.agents.write().unwrap_or_else(|e| e.into_inner()).clear();
        app.minutes.lock().unwrap_or_else(|e| e.into_inner()).clear();
        Ok(())
    })
    .await?
}

/// Drops history beyond the retention window and rebuilds the file around what
/// remains, which is the only way SQLite returns the space to the filesystem.
pub async fn db_vacuum(_: Admin, State(app): State<Shared>) -> Response {
    let keep = (app.db.retention_metrics_days(), app.db.retention_ping_days());
    let app = app.clone();
    // A rebuild of the whole file, holding the connection the agents write
    // through, so it belongs on a blocking thread.
    let done = tokio::task::spawn_blocking(move || {
        let pruned = app.db.prune(keep.0, keep.1)?;
        app.db.vacuum().map(|freed| json!({"pruned": pruned, "freed": freed}))
    })
    .await;
    match done.map_err(|e| anyhow::anyhow!(e)).and_then(|r| r) {
        Ok(result) => Json(result).into_response(),
        Err(e) => fail(e),
    }
}

/// Installs an uploaded theme archive, one chunk per request.
///
/// The archive lands in the themes directory under a name `valid_short` rejects,
/// so a partial upload is invisible to both the theme list and the public page.
/// Installation is performed by `frontend::install`, which unpacks to a staging
/// directory and publishes with a rename: the switch is atomic, and the page is
/// never served from a partially written directory.
pub async fn upload_theme(
    _: Admin,
    State(app): State<Shared>,
    headers: HeaderMap,
    Query(chunk): Query<Chunk>,
    body: axum::body::Body,
) -> Response {
    // Re-authenticate at the start of an upload (fail fast) and on the final
    // piece (unless it was already checked as a single-chunk upload at offset 0).
    let checked_start = chunk.offset == 0;
    if checked_start {
        if let Some(resp) = crate::confirmation::require(&app, &headers, "theme", false).await {
            return resp;
        }
    }
    // Serialize writes, with a separate staging path for each transfer.
    let _upload = THEME_UPLOAD.get_or_init(|| tokio::sync::Mutex::new(())).lock().await;
    let path = match upload_path(&app, &headers, &chunk, true) {
        Ok(p) => p,
        Err(e) => return bad(&e.to_string()),
    };
    let received = match receive(&path, &chunk, MAX_THEME, body, &headers).await {
        Ok(received) => received,
        Err(e) => return bad(&format!("{e:#}")),
    };
    if received < chunk.total {
        return Json(json!({"received": received})).into_response();
    }
    if !checked_start || headers.contains_key("x-confirmation") {
        if let Some(resp) = crate::confirmation::require(&app, &headers, "theme", true).await {
            return resp;
        }
    }

    // Moved off the shared upload name for the same reason as the restore path: a
    // second upload landing on it could continue writing while this archive is
    // read, leaving the unpacker reading a file changed beneath it. Named so
    // `valid_short` still rejects it, keeping a partial archive out of the theme
    // list.
    let source = app.themes.join(format!(".installing-{}.tar.gz", &random_token()[..16]));
    if let Err(e) = std::fs::rename(&path, &source) {
        let _ = std::fs::remove_file(&path);
        return bad(&format!("上传收齐了却取不到文件：{e}"));
    }

    // Off the runtime: gunzip plus a few thousand small writes.
    let installed = {
        let (app, path) = (app.clone(), source.clone());
        tokio::task::spawn_blocking(move || {
            // Removed in here, for the reason `export` gives: a client that
            // leaves during the unpacking takes the handler with it, and with
            // the handler any cleanup that waited on this await.
            let _scratch = crate::Scratch::new(&path);
            crate::frontend::install(&app.themes, std::fs::File::open(&path)?, None)
        })
        .await
    };
    match installed.map_err(|e| anyhow::anyhow!(e)).and_then(|r| r) {
        Ok(theme) => Json(json!({"theme": theme})).into_response(),
        Err(e) => bad(&format!("{e:#}")),
    }
}

/// The asset a theme repository publishes, and the only name the hub fetches: the
/// same `theme.tar.gz` the upload button accepts.
const ARCHIVE: &str = "theme.tar.gz";

#[derive(Deserialize)]
struct Release {
    tag_name: String,
    #[serde(default)]
    assets: Vec<Asset>,
}

#[derive(Deserialize)]
struct Asset {
    name: String,
    /// `sha256:<hex>` over the file GitHub holds, on assets uploaded since it
    /// began recording them; `null` on older ones.
    #[serde(default)]
    digest: Option<String>,
}

/// Whether the archive that came back is the one GitHub published.
///
/// `digest` is what the API recorded for the asset. It was read from
/// api.github.com directly -- the proxy in the panel's settings fronts release
/// downloads only -- so it is as trustworthy as the tag it came with, and the
/// bytes need not be: through a proxy they pass through a third party that the
/// tag says nothing about, on their way to becoming code that runs in the
/// administrator's own origin. A proxy that substituted the archive could
/// update any installed theme to anything, and the panel would report the
/// version the archive claimed. Mismatching bytes are refused.
///
/// Without a digest the two paths part. A direct download came from github.com
/// over TLS and stands on its own; a proxied one has nothing to stand on and
/// is refused by name.
fn hold_to_digest(digest: Option<&str>, archive: &[u8], proxied: bool) -> anyhow::Result<()> {
    let recorded = digest
        .and_then(|d| d.strip_prefix("sha256:"))
        .filter(|hex| hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit()));
    let Some(recorded) = recorded else {
        return if proxied {
            anyhow::bail!("主题包是经 GitHub 代理下载的，而 GitHub 没有记录这个包的摘要，无法确认下载到的就是发布的那个；请留空代理直连 GitHub 再试，或手动上传主题包")
        } else {
            Ok(())
        };
    };
    if hex::encode(Sha256::digest(archive)).eq_ignore_ascii_case(recorded) {
        return Ok(());
    }
    anyhow::bail!("下载到的主题包与 GitHub 记录的摘要对不上，它可能在途中被改动过；没有安装任何东西。请留空代理直连 GitHub 再试，或手动上传主题包")
}

/// The `<owner>/<repo>` a theme's `url` names, where it names a GitHub repository
/// at all.
///
/// An allowlist rather than a filter. Every address the update path fetches is
/// constructed from these two strings, so nothing in a manifest can direct the
/// hub at a host it did not choose, which is why no private-address check is
/// needed here. The only host that is not github.com is the GitHub proxy in the
/// panel's settings, configured by the operator and already used by the agent
/// relay.
fn github_repo(url: &str) -> Option<(&str, &str)> {
    let (owner, rest) = url.strip_prefix("https://github.com/")?.split_once('/')?;
    // A link to a branch or a file is still a link to the repository.
    let repo = rest.split('/').next()?;
    let repo = repo.strip_suffix(".git").unwrap_or(repo);
    (path_segment(owner) && path_segment(repo)).then_some((owner, repo))
}

/// One URL path segment the hub will build a github.com address from: nothing
/// that opens a new segment, and nothing that escapes the current one.
fn path_segment(segment: &str) -> bool {
    !segment.is_empty()
        && segment != "."
        && segment != ".."
        && segment.bytes().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_' | b'.'))
}

/// The next page of a GitHub listing, read from the response's `Link` header:
/// `<https://api.github.com/...?page=2>; rel="next", <...>; rel="first"`.
/// None when the header is absent or names no next page, which is how the
/// last page says so. Only the exact `next` relation matches: the hub walks a
/// list forward and never back, and a URL the header did not name is never
/// followed.
fn next_page(link: &str) -> Option<String> {
    link.split(',').find_map(|entry| {
        let (url, relation) = entry.split_once(';')?;
        (relation.trim() == r#"rel="next""#)
            .then(|| url.trim().trim_start_matches('<').trim_end_matches('>').to_owned())
    })
}

/// Whether version `a` is newer than `b`, both read after a tag's prefix:
/// `1.3.0` against `1.2.4`. Segments are compared numerically from the left,
/// the first difference deciding; a side that runs out of segments reads the
/// missing ones as zero, so `1.2` ties `1.2.0` and loses to `1.2.1`. Within a
/// tied numeral an empty remainder -- the release itself -- orders above any
/// suffix, so a prerelease loses to the release it precedes, and two
/// prereleases order as text.
fn newer(a: &str, b: &str) -> bool {
    // One dot-separated segment as its leading numeral plus what follows it:
    // "3-rc1" reads as 3 with "-rc1" behind it.
    fn segment(s: &str) -> (u64, bool, &str) {
        let digits = s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len());
        let rest = &s[digits..];
        (s[..digits].parse().unwrap_or(0), rest.is_empty(), rest)
    }

    let missing = (0, true, "");
    let mut a = a.split('.').map(segment);
    let mut b = b.split('.').map(segment);
    loop {
        match (a.next(), b.next()) {
            (None, None) => return false,
            (Some(x), None) => return x > missing,
            (None, Some(y)) => return missing > y,
            (Some(x), Some(y)) if x != y => return x > y,
            _ => continue,
        }
    }
}

/// Reinstalls one theme from the newest release of the repository its manifest
/// names that is tagged as a release of this theme.
///
/// The manifest supplies `<owner>/<repo>` and nothing more: releases are read
/// from api.github.com and the archive from github.com, both at addresses the
/// hub constructs itself, so no URL from the theme is ever followed. A theme's
/// releases are tagged `theme-<short>-<version>`, and the prefix is what routes
/// a tag to the theme it belongs to: the same repository also publishes the hub
/// and the agent, so `releases/latest` names whichever component tagged last
/// rather than this theme. The installed version is compared against the newest
/// matching tag first, which is all most invocations do, making this also the
/// check-for-updates action.
///
/// The version after the prefix is the manifest's `version` with an optional
/// `v` in front: `theme-default-v1.2.3` against `1.2.3`. See [`newer`] for how
/// two of them order.
#[derive(Deserialize)]
pub struct Upgrade {
    from: Option<String>,
    to: Option<String>,
}
pub async fn update_theme(
    _: Admin,
    State(app): State<Shared>,
    Path(short): Path<String>,
    Query(request): Query<Upgrade>,
) -> Response {
    match update(&app, &short, request).await {
        Ok(response) => Json(response).into_response(),
        Err(e) => bad(&format!("{e:#}")),
    }
}

async fn update(app: &App, short: &str, request: Upgrade) -> anyhow::Result<Value> {
    use anyhow::{bail, Context};

    let installed = crate::frontend::themes(app)?
        .into_iter()
        .find(|theme| theme.short == short)
        .context("没有这个主题")?;
    let (owner, repo) = github_repo(&installed.url)
        .context("这个主题的 url 不是 https://github.com/<owner>/<repo>，只能手动上传新包")?;
    let prefix = format!("theme-{short}-");

    // Unauthenticated: 60 requests per hour from this address, ample for a
    // manual action. GitHub returns 403 without a User-Agent. The hub's and
    // the agent's releases share this list with the theme's, so pages are
    // followed while GitHub offers a next one, bounded at three: releases
    // arrive newest first, and a theme whose newest release is older than
    // three hundred releases of everything combined has stopped shipping.
    let mut next = Some(format!("https://api.github.com/repos/{owner}/{repo}/releases?per_page=100"));
    // Tag, version and what GitHub says the archive's bytes hash to.
    let mut newest: Option<(String, String, Option<String>)> = None;
    for _ in 0..3 {
        let Some(url) = next.take() else { break };
        let response = app
            .http
            .get(url)
            .header(header::USER_AGENT, "monitor-hub")
            .send()
            .await?
            .error_for_status()
            .with_context(|| format!("读不到 {owner}/{repo} 的 releases"))?;
        next = response.headers().get(header::LINK).and_then(|link| link.to_str().ok()).and_then(next_page);
        for release in response.json::<Vec<Release>>().await? {
            // This theme's tags only; a release without the archive is not
            // installable, so it is not this theme's either. Both checks come
            // before the tag reaches a URL or a version comparison.
            let Some(tail) = release.tag_name.strip_prefix(&prefix) else { continue };
            let Some(archive) = release.assets.iter().find(|asset| asset.name == ARCHIVE) else { continue };
            let digest = archive.digest.clone();
            if !path_segment(&release.tag_name) {
                bail!("release 的 tag {:?} 不能出现在下载地址里", release.tag_name);
            }
            // Owned before the tag itself is moved into the pair below: the
            // tail and its v-less form both borrow release.tag_name.
            let version = tail.strip_prefix('v').unwrap_or(tail).to_owned();
            if newest.as_ref().is_none_or(|(_, best, _)| newer(&version, best)) {
                newest = Some((release.tag_name, version, digest));
            }
        }
    }

    let Some((tag, version, digest)) = newest else {
        bail!("{owner}/{repo} 的 releases 里没有 {prefix} 开头、带 {ARCHIVE} 的版本");
    };
    if request.to.is_none() || version == installed.version {
        return Ok(
            json!({"updated":false,"current":installed.version,"version":version,"downgrade":newer(&installed.version,&version)}),
        );
    }
    if request.from.as_ref() != Some(&installed.version) || request.to.as_ref() != Some(&version) {
        bail!("版本已经变化，请重新确认");
    }

    // Through the panel's GitHub proxy when one is configured, the archive being
    // the part a blocked network cannot reach. The API call above is not proxied:
    // most proxies front only releases, and a hub that cannot read the tag still
    // has the upload path.
    //
    // Which of the two brought the bytes back decides how far they can be
    // trusted on their own; see `hold_to_digest`.
    let direct = format!("https://github.com/{owner}/{repo}/releases/download/{tag}/{ARCHIVE}");
    let url = crate::proxied(app, direct.clone());
    let proxied = url != direct;
    let mut response =
        app.http.get(url).timeout(std::time::Duration::from_secs(120)).send().await?.error_for_status()?;
    if let Some(size) = response.content_length() {
        if size > MAX_THEME {
            bail!("主题包 {} MiB，超过 {} MiB 的上限", size / 1024 / 1024, MAX_THEME / 1024 / 1024);
        }
    }
    let archive = crate::read_capped(&mut response, MAX_THEME).await?;
    hold_to_digest(digest.as_deref(), &archive, proxied)?;

    // The same unpacking, validation and atomic replace an upload undergoes,
    // constrained to the theme it may replace. The built-in theme has no
    // directory until this runs: updating it writes one, which then serves in
    // place of the embedded copy until it is deleted.
    let _upload = THEME_UPLOAD.get_or_init(|| tokio::sync::Mutex::new(())).lock().await;
    if !crate::frontend::themes(app)?
        .iter()
        .any(|t| t.short == short && t.version == installed.version && t.url == installed.url)
    {
        bail!("主题已变更，请重新确认");
    }
    let (themes, short) = (app.themes.clone(), short.to_owned());
    let theme = tokio::task::spawn_blocking(move || {
        crate::frontend::install(&themes, std::io::Cursor::new(archive), Some((&short, &version)))
    })
    .await??;
    Ok(json!({"updated":true,"version":theme.version}))
}

/// The thumbnail the theme list displays, where the theme provides one. A theme
/// without one returns 404, on which the panel hides the image, so nothing need
/// report whether a preview exists.
pub async fn theme_preview(_: Admin, State(app): State<Shared>, Path(short): Path<String>) -> Response {
    match crate::frontend::preview(&app.themes, &short) {
        // Not cached: reinstalling a theme under the same name also replaces the
        // image, and this is a panel-only request for a local file.
        Some(png) => {
            ([(header::CONTENT_TYPE, "image/png"), (header::CACHE_CONTROL, "no-cache")], png).into_response()
        }
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

/// Deletes an installed theme. Deleting the one in use is permitted: the public
/// page falls back to the built-in theme from the next request, the same path a
/// broken theme already takes, and leaving the setting intact means reinstalling
/// the theme restores it.
pub async fn delete_theme(_: Admin, State(app): State<Shared>, Path(short): Path<String>) -> Response {
    match crate::frontend::remove(&app.themes, &short) {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => bad(&format!("{e:#}")),
    }
}

// ---- theme configuration: standard Monitor theme ecosystem contract ----

/// Custom revision header carried alongside standard `ETag` / `If-Match` so
/// compression layers and reverse proxies that rewrite or strip `ETag` cannot
/// silently disable optimistic concurrency control.
const THEME_CONFIG_REV: &str = "x-theme-config-revision";

/// Stored in `setting` rather than beside the theme directory so reinstalls,
/// upgrades, delete-and-reinstall cycles and database backups preserve it.
fn theme_config_key(short: &str) -> String {
    format!("theme_config:{short}")
}

/// Extracts an optimistic-concurrency revision from either
/// `X-Theme-Config-Revision` (returns `(rev, CONFLICT)`) or `If-Match` (returns
/// `(rev, PRECONDITION_FAILED)`). Returns `None` when neither header is sent,
/// preserving unconditional PUT compatibility for upstream themes and `curl`.
fn expected_theme_config_rev(headers: &HeaderMap) -> Option<(String, StatusCode)> {
    if let Some(raw) = headers.get(THEME_CONFIG_REV) {
        let rev = raw.to_str().unwrap_or("").trim().to_owned();
        return Some((rev, StatusCode::CONFLICT));
    }
    if let Some(raw) = headers.get(header::IF_MATCH) {
        let trimmed = raw.to_str().unwrap_or("").trim();
        let cleaned = trimmed.strip_prefix("W/").unwrap_or(trimmed).trim().trim_matches('"').to_owned();
        return Some((cleaned, StatusCode::PRECONDITION_FAILED));
    }
    None
}

/// Returns a theme's saved configuration JSON object (or `{}` when unset),
/// stamped with both `ETag` and `X-Theme-Config-Revision`.
/// Anonymous access follows the exact same gate as `/api/nodes`.
pub async fn theme_config(
    State(app): State<Shared>,
    headers: HeaderMap,
    Path(short): Path<String>,
) -> Response {
    if !authed(&app, &headers) && !app.public_page() {
        return (StatusCode::UNAUTHORIZED, "sign-in required").into_response();
    }
    if !crate::frontend::valid_short(&short) {
        return StatusCode::NOT_FOUND.into_response();
    }
    match app.db.checked_setting(&theme_config_key(&short)) {
        Ok(saved) => {
            let body = saved.unwrap_or_else(|| "{}".into());
            let rev = crate::auth::sha256(&body);
            let etag = format!("\"{rev}\"");
            (
                [
                    (header::CONTENT_TYPE, "application/json".to_owned()),
                    (header::ETAG, etag),
                    (header::HeaderName::from_static(THEME_CONFIG_REV), rev),
                ],
                body,
            )
                .into_response()
        }
        Err(e) => fail_public(e),
    }
}

/// Replaces a theme's saved configuration. Values are not schema-validated by
/// the hub: each theme validates what it reads so old/new versions stay decoupled.
/// When `X-Theme-Config-Revision` or `If-Match` is supplied, the write is
/// performed as an atomic compare-and-swap so concurrent tabs cannot clobber
/// each other.
pub async fn save_theme_config(
    _: Admin,
    State(app): State<Shared>,
    headers: HeaderMap,
    Path(short): Path<String>,
    Json(values): Json<serde_json::Map<String, Value>>,
) -> Response {
    if !crate::frontend::valid_short(&short) || !crate::frontend::selectable(&app, &short) {
        return bad("主题没有安装");
    }
    let expected = expected_theme_config_rev(&headers);
    let body = Value::Object(values).to_string();
    match app.db.set_theme_config(
        &theme_config_key(&short),
        &body,
        expected.as_ref().map(|(rev, _)| rev.as_str()),
    ) {
        Ok(Some(new_rev)) => (
            StatusCode::NO_CONTENT,
            [
                (header::ETAG, format!("\"{new_rev}\"")),
                (header::HeaderName::from_static(THEME_CONFIG_REV), new_rev),
            ],
        )
            .into_response(),
        Ok(None) => {
            let status = expected.map(|(_, s)| s).unwrap_or(StatusCode::CONFLICT);
            (status, "主题设置已在其他页面更新，请重新加载后再编辑").into_response()
        }
        Err(e) => fail_public(e),
    }
}

pub async fn themes(_: Admin, State(app): State<Shared>) -> Response {
    match crate::frontend::themes(&app) {
        Ok(themes) => Json(json!({"themes": themes})).into_response(),
        Err(e) => fail(e),
    }
}

/// Every live session, with the caller's own marked.
///
/// `id` is the stored SHA-256 of the session token rather than the token itself:
/// it identifies a row without being presentable as a cookie. `ip` is the
/// address the sign-in came from, empty where it was not recorded.
pub async fn sessions(_: Admin, State(app): State<Shared>, headers: HeaderMap) -> Response {
    let mine = current_session(&headers);
    match app.db.sessions() {
        Ok(rows) => Json(
            rows.into_iter()
                .map(|(hash, expires_at, ip)| {
                    json!({
                        "current": mine.as_deref() == Some(hash.as_str()),
                        "created_at": issued_at(expires_at),
                        "id": hash,
                        "ip": ip,
                    })
                })
                .collect::<Vec<_>>(),
        )
        .into_response(),
        Err(e) => fail(e),
    }
}

/// Deleting a row that no longer exists is not an error: two panels open on the
/// same list both achieve the requested sign-out.
pub async fn delete_session(_: Admin, State(app): State<Shared>, Path(id): Path<String>) -> Response {
    match app.db.drop_session(&id) {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => fail(e),
    }
}

/// Recompute existing addresses using only the selected local file.
pub async fn geoip_recalculate(_: Admin, State(app): State<Shared>) -> Response {
    let app_bg = app.clone();
    match tokio::task::spawn_blocking(move || crate::geo::recalculate(&app_bg))
        .await
        .map_err(|e| anyhow::anyhow!(e))
        .and_then(|r| r)
    {
        Ok((found, missed)) => {
            invalidate_snapshot(&app);
            Json(json!({"found":found,"missed":missed})).into_response()
        }
        Err(e) => bad(&e.to_string()),
    }
}

pub async fn geoip_update(_: Admin, State(app): State<Shared>) -> Response {
    match crate::geo::download(&app).await {
        Ok((provider, size)) => Json(json!({
            "provider": provider,
            "size": size,
            "updated": crate::geo::database_state(&app).map(|s| s.0),
        }))
        .into_response(),
        Err(e) => fail(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    // Sessions remain hashed; only node tokens are stored in the clear.
    use crate::auth::sha256;
    use crate::db::Db;

    fn domain_headers() -> HeaderMap {
        HeaderMap::from_iter([
            (header::HOST, "monitor.example.com".parse().unwrap()),
            (header::HeaderName::from_static("x-forwarded-proto"), "https".parse().unwrap()),
        ])
    }

    /// The local peer every write test signs in from, as the reverse proxy the
    /// installer puts beside the hub would present it.
    fn test_peer() -> ConnectInfo<std::net::SocketAddr> {
        ConnectInfo("127.0.0.1:40000".parse().unwrap())
    }

    fn app() -> App {
        App::for_test(Db::open(":memory:").unwrap())
    }

    /// The one-time password file exists for exactly one purpose -- the first
    /// sign-in -- and that sign-in retires it. A wrong password leaves it in
    /// place: the credential has not been spent, and the operator who typed a
    /// typo still needs somewhere to read it.
    #[tokio::test]
    async fn the_first_successful_sign_in_removes_the_one_time_password_file() {
        let app = std::sync::Arc::new(app());
        crate::first_run(&app, "https://hub.example.com").unwrap();
        let file = app.secrets.join("initial-password");
        let password = std::fs::read_to_string(&file).unwrap().trim().to_owned();
        let headers = HeaderMap::new();
        let peer: ConnectInfo<std::net::SocketAddr> = ConnectInfo("127.0.0.1:40000".parse().unwrap());
        let body = |password: &str| {
            Json(serde_json::from_value::<crate::auth::LoginBody>(json!({ "password": password })).unwrap())
        };

        let wrong = crate::auth::login(State(app.clone()), peer, headers.clone(), body("not-it")).await;
        assert_eq!(wrong.status(), StatusCode::UNAUTHORIZED);
        assert!(file.exists(), "a wrong password spends nothing");

        let right = crate::auth::login(State(app.clone()), peer, headers, body(&password)).await;
        assert_eq!(right.status(), StatusCode::OK);
        assert!(!file.exists(), "the sign-in that spends the password removes its copy");
        let _ = std::fs::remove_dir_all(&app.secrets);
    }

    #[tokio::test]
    async fn provisioning_requires_the_current_https_domain_entry() {
        let no_site = app();
        let mut state = app();
        state.site = "https://monitor.example.com".into();
        let app = std::sync::Arc::new(state);
        let good = domain_headers();
        assert!(provisioning_allowed(&app, &good));
        let mut plain = good.clone();
        plain.insert("x-forwarded-proto", "http".parse().unwrap());
        assert!(
            !provisioning_allowed(&app, &plain),
            "--site cannot override an explicitly plaintext request"
        );
        for host in ["127.0.0.1:9911", "[::1]:9911", "198.51.100.1", "2130706433", "localhost"] {
            let mut headers = good.clone();
            headers.insert(header::HOST, host.parse().unwrap());
            let node = serde_json::from_value(json!({"name":"blocked"})).unwrap();
            assert_eq!(
                create_node(Admin, State(app.clone()), headers.clone(), Ok(Json(node))).await.status(),
                StatusCode::FORBIDDEN
            );
            assert_eq!(
                open_register(Admin, State(app.clone()), headers.clone()).await.status(),
                StatusCode::FORBIDDEN
            );
            assert_eq!(
                agent_register(
                    State(app.clone()),
                    ConnectInfo("127.0.0.1:1".parse().unwrap()),
                    headers,
                    "blocked".into()
                )
                .await
                .status(),
                StatusCode::FORBIDDEN
            );
        }
        let mut headers = good.clone();
        headers.insert(header::ORIGIN, "http://127.0.0.1:9911".parse().unwrap());
        assert!(!provisioning_allowed(&app, &headers));
        assert!(app.db.nodes().unwrap().is_empty());
        assert!(app.db.get("register_key").is_none());
        headers = good;
        headers.remove("x-forwarded-proto");
        assert!(!provisioning_allowed(&no_site, &headers));
        for site in [
            "http://monitor.example.com",
            "https://198.51.100.1",
            "https://user@monitor.example.com",
            "https://monitor.example.com/path",
        ] {
            assert!(https_domain(site).is_none());
        }
    }

    /// Whatever this accepts is pushed to every assigned agent and passed directly
    /// to `lookup_host`. Forms it cannot resolve return -1 indefinitely, which the
    /// chart draws as a probe losing every packet, so the check must match what
    /// the error message claims.
    #[test]
    fn a_probe_target_must_be_something_the_agent_can_resolve() {
        // Each of these causes `lookup_host` to return an error, verified against
        // it: a bare IPv6 address is all colons, and the other two omit the half
        // the message requires.
        for bad in
            ["2606:4700:4700::1111", ":443", "example.com:", "1.1.1.1", "1.1.1.1:0", "[::1]:x", "[::1]"]
        {
            assert!(!valid_target(bad), "{bad}");
        }
        for good in ["1.1.1.1:443", "[2606:4700:4700::1111]:443", "example.com:80", "[::1]:1"] {
            assert!(valid_target(good), "{good}");
        }
    }

    /// The check above is meaningful only if it runs on the stored string: what
    /// reaches the agent is the stored value, and `lookup_host` rejects
    /// `"1.1.1.1:443 "` outright -- the permanent -1 `valid_target` exists to
    /// prevent, reachable through a check that passed.
    #[tokio::test]
    async fn a_probe_target_is_stored_as_the_string_that_was_checked() {
        let app = std::sync::Arc::new(app());
        let save = |name: &str, target: &str| {
            let task = PingTask {
                id: 0,
                name: name.to_owned(),
                target: target.to_owned(),
                interval: 60,
                nodes: vec![],
            };
            save_ping_task(Admin, State(app.clone()), Json(task))
        };
        assert_eq!(save(" 探测 ", "1.1.1.1:443 ").await.status(), StatusCode::OK);
        let stored = &app.db.ping_tasks().unwrap()[0];
        assert_eq!(stored.target, "1.1.1.1:443", "the agent gets this string, not the one that was checked");
        assert_eq!(stored.name, "探测", "and it labels an anonymous chart");
        // Trimming must not turn a blank entry into a saved row.
        assert_eq!(save("   ", "   ").await.status(), StatusCode::BAD_REQUEST);
        assert_eq!(app.db.ping_tasks().unwrap().len(), 1);
    }

    /// The same rule as `retention_days`, applied to the other value this hub
    /// clamps downstream: an out-of-range value must fail, or it silently becomes
    /// a different one. Below the floor that value is 5 seconds, the fastest probe
    /// available, and the panel reaches 0 simply by clearing its interval field,
    /// since `Number("")` is 0.
    #[tokio::test]
    async fn a_probe_interval_out_of_range_is_refused_rather_than_clamped() {
        let app = std::sync::Arc::new(app());
        let save = |interval| {
            let task = PingTask {
                id: 0,
                name: "probe".into(),
                target: "1.1.1.1:443".into(),
                interval,
                nodes: vec![],
            };
            save_ping_task(Admin, State(app.clone()), Json(task))
        };
        for refused in [0, -1, 4, 3_601, i64::MAX] {
            assert_eq!(save(refused).await.status(), StatusCode::BAD_REQUEST, "{refused}");
        }
        assert!(app.db.ping_tasks().unwrap().is_empty(), "a refused interval must not store a probe");

        // Both ends of the range still save, storing exactly what was sent.
        for ok in [5, 60, 3_600] {
            assert_eq!(save(ok).await.status(), StatusCode::OK, "{ok}");
        }
        let stored: Vec<i64> = app.db.ping_tasks().unwrap().iter().map(|t| t.interval).collect();
        assert_eq!(stored, vec![5, 60, 3_600]);
    }

    /// The update path follows a manifest's `url` to build a download address, so
    /// what counts as a GitHub repository constitutes the entire trust boundary:
    /// whatever this accepts, the hub will fetch.
    #[test]
    fn only_a_github_repository_url_can_name_a_release_to_download() {
        assert_eq!(github_repo("https://github.com/wwx0wwx/one-monitor"), Some(("wwx0wwx", "one-monitor")));
        // A link to the repository, in whatever form the author wrote it.
        assert_eq!(github_repo("https://github.com/a/b.git"), Some(("a", "b")));
        assert_eq!(github_repo("https://github.com/a/b/tree/main"), Some(("a", "b")));
        assert_eq!(github_repo("https://github.com/a/b/"), Some(("a", "b")));

        for hostile in [
            "",
            // Not github.com, however much of it appears in the string.
            "http://github.com/a/b",
            "https://github.com.evil.test/a/b",
            "https://github.com@evil.test/a/b",
            "https://evil.test/https://github.com/a/b",
            // On github.com, but naming no repository to fetch from.
            "https://github.com/a",
            "https://github.com//b",
            "https://github.com/../../etc/passwd",
            "https://github.com/a/..",
            // Anything that could open a segment of its own in the URL built from
            // it, whether encoded, queried or fragmented.
            "https://github.com/a/b%2f..%2fc",
            "https://github.com/a/b?x=1",
            "https://github.com/a b",
        ] {
            assert_eq!(github_repo(hostile), None, "{hostile} must not name a download");
        }

        // The release tag also lands in that URL, arriving from the API rather
        // than the manifest. A theme's tag carries the prefix the update path
        // filters on, and the prefix grammar keeps it a single segment.
        assert!(path_segment("v0.1.15") && path_segment("2024.1") && path_segment("theme-default-v1.2.3"));
        assert!(!path_segment("release/1.0") && !path_segment("..") && !path_segment(""));
    }

    /// The newest of the releases carrying one theme's prefix is the one the
    /// update path installs, so ordering the versions behind those prefixes is
    /// what decides whether it offers an update at all.
    #[test]
    fn theme_versions_order_numerically_segment_by_segment() {
        assert!(newer("1.3.0", "1.2.4"));
        assert!(newer("0.10.0", "0.9.9"));
        assert!(!newer("1.2.4", "1.3.0") && !newer("1.2.3", "1.2.3"));
        // A missing segment reads as zero: longer wins only by what the extra
        // segment says.
        assert!(!newer("1.2", "1.2.0") && !newer("1.2.0", "1.2"));
        assert!(newer("1.2.1", "1.2") && !newer("1.2", "1.2.1"));
        // The release outranks the prereleases of itself, and they order as
        // text behind the same numeral.
        assert!(newer("1.3.0", "1.3.0-rc2") && newer("1.3.0-rc2", "1.3.0-rc1"));
        assert!(!newer("1.3.0-rc1", "1.3.0"));
    }

    /// A theme's releases share the repository's list with the hub's and the
    /// agent's, so the update path walks pages of it: the next page is read
    /// from the Link header and only from its `next` relation.
    #[test]
    fn a_listing_names_its_next_page_by_the_next_relation_alone() {
        let header = r#"<https://api.github.com/repos/a/b/releases?per_page=100&page=2>; rel="next", <https://api.github.com/repos/a/b/releases?per_page=100&page=1>; rel="prev""#;
        assert_eq!(
            next_page(header).as_deref(),
            Some("https://api.github.com/repos/a/b/releases?per_page=100&page=2")
        );
        // The last page offers no next relation, and a header the hub did not
        // expect offers nothing to follow.
        assert_eq!(next_page(r#"<...?page=1>; rel="prev""#), None);
        assert_eq!(next_page(""), None);
    }

    /// The entire chunked-upload protocol: an upload is only ever as long as what
    /// has landed, so a piece continues it, restarts it, or is refused.
    #[tokio::test]
    async fn a_chunk_continues_an_upload_only_where_the_last_one_ended() {
        let path = std::env::temp_dir().join(format!("monitor-chunk-{}", std::process::id()));
        let path = path.to_str().unwrap();
        let piece = |offset, total| Chunk { offset, total, force: false };
        let body = |bytes: &'static [u8]| axum::body::Body::from(bytes);

        // Two pieces in order, with the length indicating where the next begins.
        assert_eq!(receive_inner(path, &piece(0, 6), 1024, None, body(b"abc")).await.unwrap(), 3);
        assert_eq!(receive_inner(path, &piece(3, 6), 1024, None, body(b"def")).await.unwrap(), 6);
        assert_eq!(std::fs::read(path).unwrap(), b"abcdef");

        // A gap, a rewind and an overshoot all produce the same refusal.
        assert!(receive_inner(path, &piece(9, 12), 1024, None, body(b"xyz")).await.is_err());
        assert!(receive_inner(path, &piece(3, 12), 1024, None, body(b"xyz")).await.is_err());
        assert!(receive_inner(path, &piece(6, 7), 1024, None, body(b"toolong")).await.is_err());
        // None of them modified the file, so the upload can continue.
        assert_eq!(std::fs::metadata(path).unwrap().len(), 6);

        // The ceiling is checked against the declared total, before any bytes
        // arrive.
        assert!(receive_inner(path, &piece(0, 4096), 1024, None, body(b"a")).await.is_err());
        assert!(receive_inner(path, &piece(0, 0), 1024, None, body(b"")).await.is_err());

        // Starting over truncates whatever an interrupted attempt left behind.
        assert_eq!(receive_inner(path, &piece(0, 2), 1024, None, body(b"hi")).await.unwrap(), 2);
        assert_eq!(std::fs::read(path).unwrap(), b"hi");
        std::fs::remove_file(path).unwrap();

        // How the query string spells the one flag: absent is false, and the
        // panel's answer is the word `true`. Pinned because a query string is
        // stricter than a struct literal -- `force=1`, the natural shorthand,
        // is refused before any handler runs, which nothing that builds the
        // struct directly would show.
        assert!(!serde_urlencoded::from_str::<Chunk>("offset=0&total=6").unwrap().force);
        assert!(serde_urlencoded::from_str::<Chunk>("offset=0&total=6&force=true").unwrap().force);
    }

    /// Both scratch names a restore uses sit beside the live database, and one left
    /// behind is what the next upload fails on: `receive` refuses a first chunk
    /// that does not align with an existing file.
    ///
    /// This does not cover the rename in `db_restore`, which changes which path is
    /// open during the copy and would require a second upload landing inside it.
    /// It covers the part that outlives the request, which is what a later edit
    /// could silently drop.
    #[tokio::test]
    async fn a_finished_restore_leaves_no_scratch_file_behind() {
        let dir = std::env::temp_dir().join(format!("monitor-restore-{}", &random_token()[..16]));
        std::fs::create_dir_all(&dir).unwrap();
        let live = dir.join("live.db").to_string_lossy().into_owned();
        let app = std::sync::Arc::new(App::for_test(Db::open(&live).unwrap()));
        node(&app, "kept", true);

        // What a restore actually receives: a backup of a hub database.
        let copy = format!("{live}.copy");
        app.db.backup_into(&copy).unwrap();
        let bytes = std::fs::read(&copy).unwrap();
        std::fs::remove_file(&copy).unwrap();

        let done = db_restore(
            Admin,
            State(app.clone()),
            test_peer(),
            Query(Chunk { offset: 0, total: bytes.len() as u64, force: false }),
            HeaderMap::new(),
            axum::body::Body::from(bytes),
        )
        .await;
        assert_eq!(done.status(), StatusCode::OK);
        assert_eq!(app.db.nodes().unwrap().len(), 1, "the backup went in");

        // The database and its journal are the only files that may remain.
        let left: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok().map(|e| e.file_name().to_string_lossy().into_owned()))
            .filter(|name| !matches!(name.as_str(), "live.db" | "live.db-wal" | "live.db-shm"))
            .collect();
        assert!(left.is_empty(), "left beside the database: {left:?}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A backup that fails the checksum it was taken with is not restored on
    /// the strength of the upload alone: the request has to come back saying
    /// the operator has seen the warning. Until then the live database is left
    /// exactly as it was, sessions included.
    #[tokio::test]
    async fn a_changed_backup_is_restored_only_once_the_operator_insists() {
        let dir = std::env::temp_dir().join(format!("monitor-restore-changed-{}", &random_token()[..16]));
        std::fs::create_dir_all(&dir).unwrap();
        let live = dir.join("live.db").to_string_lossy().into_owned();
        let app = std::sync::Arc::new(App::for_test(Db::open(&live).unwrap()));
        node(&app, "backed-up", true);

        let copy = format!("{live}.copy");
        app.db.backup_into(&copy).unwrap();
        // A value changed in place after the copy was taken. Still a healthy
        // SQLite file, so nothing but the checksum can tell.
        let edited = rusqlite::Connection::open(&copy).unwrap();
        edited.execute("UPDATE node SET name = 'renamed since' WHERE id = 1", []).unwrap();
        drop(edited);
        let bytes = std::fs::read(&copy).unwrap();
        std::fs::remove_file(&copy).unwrap();

        // What a restore would take away, to see whether it did.
        node(&app, "added-after", true);
        let session = random_token();
        app.db.create_session(&sha256(&session), Utc::now().timestamp() + 3_600, "").unwrap();

        let upload = |force, bytes: Vec<u8>| {
            let app = app.clone();
            async move {
                db_restore(
                    Admin,
                    State(app),
                    test_peer(),
                    Query(Chunk { offset: 0, total: bytes.len() as u64, force }),
                    HeaderMap::new(),
                    axum::body::Body::from(bytes),
                )
                .await
            }
        };

        let refused = upload(false, bytes.clone()).await;
        assert_eq!(refused.status(), StatusCode::CONFLICT);
        let body = axum::body::to_bytes(refused.into_body(), usize::MAX).await.unwrap();
        let answer: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(answer["error"], "checksum_mismatch", "{answer}");
        assert!(answer["message"].as_str().is_some_and(|m| !m.is_empty()), "{answer}");
        assert_eq!(
            app.db.nodes().unwrap().len(),
            2,
            "nothing was copied: the node added after the backup is still there"
        );
        assert!(app.db.session_valid(&sha256(&session)), "and no session was dropped");

        // The same file, with the operator's answer.
        let done = upload(true, bytes).await;
        assert_eq!(done.status(), StatusCode::OK);
        let names: Vec<String> = app.db.nodes().unwrap().into_iter().map(|n| n.name).collect();
        assert_eq!(names, ["renamed since"]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A connected agent holding one report. The receiver is returned because
    /// dropping it closes the channel, which is the signal `reset_token` is tested
    /// for.
    fn connect(app: &App, id: i64, metrics: Value) -> tokio::sync::mpsc::Receiver<String> {
        let (tx, rx) = tokio::sync::mpsc::channel(1);
        let mut agent = crate::agent_ws::Agent::new(7, tx);
        agent.metrics = metrics;
        agent.last_seen = Utc::now().timestamp();
        app.agents.write().unwrap().insert(id, agent);
        rx
    }

    /// A probe assigned to `nodes`. The window query draws only a node's current
    /// assignments, so a fixture holding ping records requires one.
    fn task(app: &App, nodes: Vec<i64>) -> i64 {
        app.db
            .save_ping_task(&PingTask {
                id: 0,
                name: "probe".into(),
                target: "1.1.1.1:443".into(),
                interval: 60,
                nodes,
            })
            .unwrap()
    }

    fn node(app: &App, name: &str, public: bool) -> i64 {
        app.db
            .create_node(
                &Node { name: name.into(), public, remark: "secret note".into(), ..Default::default() },
                &format!("token-of-{name}"),
            )
            .unwrap()
    }

    /// A chart request costs roughly the same whatever it spans. This path
    /// requires no session, so an unbounded window would be megabytes of JSON any
    /// caller could have the hub build on the connection the agents report
    /// through.
    #[test]
    fn a_history_window_costs_the_same_however_wide_it_is() {
        let app = app();
        let id = node(&app, "n", true);
        let now = Utc::now().timestamp();
        // A month of history at the rate the hub writes it. Two probes, because
        // the budget is per series and a single-probe fixture would conceal that.
        const PROBES: i64 = 2;
        for _ in 0..PROBES {
            task(&app, vec![id]);
        }
        for i in 0..30 * 1440 {
            app.db.insert_metric(id, now - i * 60, &json!({"cpu": 1.0})).unwrap();
            for task in 1..=PROBES {
                app.db.insert_ping(id, task, now - i * 20, 42).unwrap();
            }
        }

        // Including windows that do not divide evenly, which are where a step
        // rounded the wrong way overruns.
        for hours in [1, 6, 13, 23, 24, 168, 2_160] {
            let step = sample_step(hours, None);
            let since = now - hours * 3_600;
            let metrics = app.db.metrics(id, since, step).unwrap();
            let (ping, _, _) = app.db.ping_records(id, since, step).unwrap();
            // Against the budget itself rather than whatever the step produced:
            // derived from the step, this would only demonstrate that division
            // works. One bucket of slack, as the window rarely divides evenly.
            let cap = 1_441;
            assert!(metrics.len() <= cap, "{hours}h returned {} metric rows", metrics.len());
            assert!(
                ping.len() <= cap * PROBES as usize,
                "{hours}h returned {} ping rows for {PROBES} probes",
                ping.len()
            );
            // Thinned, but neither empty nor reaching outside the window.
            assert!(!metrics.is_empty() && !ping.is_empty(), "{hours}h returned nothing");
            // A bucket the window opens partway through begins before it.
            assert!(
                metrics.iter().all(|m| m["ts"].as_i64().unwrap() >= since - step),
                "{hours}h reached back too far"
            );
        }
        // The widest window costs no more than a narrow one: unthinned, a month of
        // history is 43,200 rows.
        assert!(app.db.metrics(id, now - 2_160 * 3_600, sample_step(2_160, None)).unwrap().len() <= 1_441);

        // A day returns every minute it holds: thinning exists only for what the
        // screen cannot draw.
        assert_eq!(sample_step(24, Some(2_000)), 60, "a day of minutes fits under the ceiling");
        assert_eq!(sample_step(6, Some(2_000)), 60, "and so does six hours");

        // A caller may request less than the budget, never more: the ceiling
        // belongs to the hub, since this path takes no credentials.
        assert!(sample_step(24, Some(390)) > sample_step(24, None));
        assert_eq!(sample_step(24, Some(100_000)), sample_step(24, None));
        assert_eq!(sample_step(24, Some(0)), sample_step(24, Some(60)));

        // Requesting one half leaves the other empty rather than sending it: on
        // the day window that half was two thirds of the response.
        let series = |q: &str| serde_urlencoded::from_str::<Window>(q).unwrap().series;
        assert_eq!(series("hours=24&series=ping").as_deref(), Some("ping"));
        assert!(series("hours=24").is_none(), "no series means both, which is what curl gets");
    }

    /// What a thinned bucket may return. Keeping one row and discarding the rest
    /// made the seven-day chart integrate to twice the traffic the minutes hold,
    /// and drew a probe losing half its packets as an unbroken line.
    #[test]
    fn a_thinned_bucket_answers_with_its_mean_and_says_what_it_lost() {
        let app = app();
        let id = node(&app, "n", true);
        // Anchored on a bucket boundary, one whole bucket in the past. Anchored on
        // `now`, the rows would straddle the boundary depending on the second the
        // suite runs at.
        let base = Utc::now().timestamp() / 120 * 120 - 120;
        // One bucket: a quiet minute and a busy one, then a probe that answered
        // once and timed out three times.
        app.db.insert_metric(id, base + 10, &json!({"cpu": 0.0, "net_rx": 0})).unwrap();
        app.db.insert_metric(id, base + 70, &json!({"cpu": 40.0, "net_rx": 1_000})).unwrap();
        for _ in 0..3 {
            task(&app, vec![id]);
        }
        for (i, latency) in [30, -1, -1, -1].into_iter().enumerate() {
            app.db.insert_ping(id, 1, base + 10 + i as i64 * 20, latency).unwrap();
        }
        // A second probe that never answered, and a third that answered cleanly.
        app.db.insert_ping(id, 2, base + 10, -1).unwrap();
        app.db.insert_ping(id, 3, base + 10, 12).unwrap();

        let m = &app.db.metrics(id, base, 120).unwrap()[0];
        assert_eq!(m["cpu"], 20.0, "the bucket is its mean, not one row of it");
        assert_eq!(m["net_rx"], 500);
        assert_eq!(m["ts"], base, "stamped with the bucket, so every series shares a grid");

        // Keyed by task rather than index: the rows share a timestamp, so
        // `ORDER BY ts` leaves their order to SQLite.
        let (rows, window_loss, _) = app.db.ping_records(id, base, 120).unwrap();
        let probe = |task: i64| {
            rows.iter().find(|r| r["task_id"] == task).unwrap_or_else(|| panic!("no probe {task}"))
        };
        assert_eq!(probe(1)["latency"], 30, "the median of what answered, not of the timeouts");
        assert_eq!(probe(1)["loss"], 75);
        assert_eq!(probe(2)["latency"], json!(null), "a bucket that was all timeout has no latency");
        assert_eq!(probe(2)["loss"], 100);
        // One answer, so there is nothing for a band to span.
        assert!(probe(1).get("band").is_none(), "{:?}", probe(1));
        // A clean bucket carries no loss key, which is why the percentage rounds
        // up: the key's absence denotes no loss, so no loss must be the only way
        // to produce it.
        assert!(probe(3).get("loss").is_none(), "{:?}", probe(3));
        // Each probe has one bucket here, so the window and bucket figures agree
        // -- precisely the fixture shape that concealed the difference between
        // them. The test below separates the two.
        assert_eq!(window_loss["2"], 100.0);
        assert!(window_loss.get("3").is_none(), "a probe that lost nothing is left out");

        // One timeout in a bucket too large for it to reach a whole percent:
        // truncating would report the same as a clean bucket.
        let wide = node(&app, "wide", true);
        let wide_probe = task(&app, vec![wide]);
        let wide_base = base / 180 * 180;
        for i in 0..180 {
            app.db.insert_ping(wide, wide_probe, wide_base + i, if i == 0 { -1 } else { 20 }).unwrap();
        }
        let (rows, _, _) = app.db.ping_records(wide, wide_base, 180).unwrap();
        assert_eq!(rows.len(), 1, "the fixture has to be one bucket for this to mean anything");
        let row = &rows[0];
        assert_eq!(row["loss"], 1, "a bucket that lost one of 180 has not lost none");

        // What the band conveys: the median reading and the two extremes the
        // bucket reached. Drawing 20 alone would render a 40 ms swing as a flat
        // point.
        let jitter = node(&app, "jitter", true);
        let jitter_probe = task(&app, vec![jitter]);
        for (i, latency) in [10, 20, 50, 20, 20].into_iter().enumerate() {
            app.db.insert_ping(jitter, jitter_probe, wide_base + i as i64, latency).unwrap();
        }
        let row = &app.db.ping_records(jitter, wide_base, 180).unwrap().0[0];
        assert_eq!(row["latency"], 20, "the middle answer, not the mean of 24");
        assert_eq!(row["band"], json!([10, 50]));

        // An even count has no single middle value, so it is the mean of the two
        // straddling it. Every neighbouring pair differs, so selecting one rank
        // either way would yield 20 or 30 rather than 25.
        let even = node(&app, "even", true);
        let even_probe = task(&app, vec![even]);
        for (i, latency) in [40, 10, 30, 20].into_iter().enumerate() {
            app.db.insert_ping(even, even_probe, wide_base + i as i64, latency).unwrap();
        }
        assert_eq!(app.db.ping_records(even, wide_base, 180).unwrap().0[0]["latency"], 25);
    }

    /// What a window lost is the proportion of its samples lost, and only the hub
    /// can determine it: `close_bucket` divides within each bucket and keeps the
    /// quotient, so the denominators are gone by the time a reader sees the rows.
    /// Averaging the bucket percentages would weight a bucket holding one sample
    /// equally with one holding twelve, and unequal buckets are the ordinary case
    /// rather than an edge one. The window's first and last are partial by
    /// construction, and a probe that starts, stops, loses its node or skips a
    /// round on a slow resolver produces more.
    #[test]
    fn a_probe_reports_the_share_of_the_window_it_lost_not_the_mean_of_its_buckets() {
        let app = app();
        let id = node(&app, "n", true);
        let probe = task(&app, vec![id]);
        let base = Utc::now().timestamp() / 60 * 60 - 120;
        // A full minute at five seconds per round with no loss, then a minute
        // holding one sample, which was lost, before the probe stopped.
        for i in 0..12 {
            app.db.insert_ping(id, probe, base + i * 5, 20).unwrap();
        }
        app.db.insert_ping(id, probe, base + 60, -1).unwrap();

        let (rows, loss, _) = app.db.ping_records(id, base, 60).unwrap();
        let per_bucket: Vec<i64> = rows.iter().map(|r| r["loss"].as_i64().unwrap_or(0)).collect();
        assert_eq!(per_bucket, vec![0, 100], "the buckets are right about themselves");

        // Their mean is 50%, while one round of thirteen did not answer.
        let window = loss.get(probe.to_string()).and_then(|v| v.as_f64()).expect("this probe lost one");
        assert!((window - 100.0 / 13.0).abs() < 1e-9, "{window}");
        assert!(window < 8.0, "the window lost {window}%, not the 50% its buckets average to");
    }

    #[test]
    fn the_public_view_hides_private_nodes_and_sensitive_fields() {
        let app = app();
        let open = node(&app, "open", true);
        node(&app, "hidden", false);
        app.db.save_facts(open, &json!({"hostname": "vps-1"}), "198.51.100.9").unwrap();

        // A live report, so the public view has metrics to strip. `hostname` is
        // what a node token in the wrong hands can insert, and what the agent
        // repository could add to the contract.
        let _held = connect(
            &app,
            open,
            json!({"boot_id": "abc", "net_rx_total": 134_000_000_000i64, "cpu": 1.0,
                   "hostname": "db-prod-01", "ip": "203.0.113.7"}),
        );

        let public = visible_nodes(&app, false).unwrap();
        assert_eq!(public.len(), 1, "a node marked private must not be listed");
        assert_eq!(public[0]["name"], "open");
        // Disclosing the token would let any visitor impersonate the node.
        for hidden in
            ["ip", "remark", "hostname", "token", "price", "currency", "billing_cycle", "expires_at"]
        {
            assert!(public[0].get(hidden).is_none(), "{hidden} must not be public");
        }
        assert!(
            !serde_json::to_string(&public).unwrap().contains("token-of-open"),
            "no node's token may appear anywhere in a public payload"
        );
        // Raw kernel counters would disclose the machine's lifetime traffic, and
        // anything the contract does not name is not published at all, the report
        // coming from a machine holding one node's token.
        for hidden in ["boot_id", "net_rx_total", "net_tx_total", "hostname", "ip"] {
            assert!(public[0]["metrics"].get(hidden).is_none(), "{hidden} must not be public");
        }
        assert_eq!(public[0]["metrics"]["cpu"], 1.0, "the rest of the report still goes out");

        let admin = visible_nodes(&app, true).unwrap();
        assert_eq!(admin.len(), 2);
        assert_eq!(admin[0]["ip"], "198.51.100.9");
        assert_eq!(admin[0]["remark"], "secret note");
        assert_eq!(public[0]["billing_hidden"], true);
        assert!(admin[0].get("price").is_some());
        app.db.set("billing_public", "on").unwrap();
        assert!(visible_nodes(&app, false).unwrap()[0].get("price").is_some());
    }

    #[tokio::test]
    async fn rotating_a_token_closes_the_session_the_old_one_opened() {
        let app = std::sync::Arc::new(app());
        let id = node(&app, "n", true);
        let mut rx = connect(&app, id, Value::Null);

        let response = reset_token(Admin, axum::extract::State(app.clone()), Path(id)).await;
        assert_eq!(response.status(), StatusCode::OK);
        // The agent loop selects on this receiver, so a closed channel is how it
        // learns to stop. `try_recv`, because `recv().await` on a channel
        // incorrectly left open would hang the suite rather than fail it.
        assert!(
            matches!(rx.try_recv(), Err(tokio::sync::mpsc::error::TryRecvError::Disconnected)),
            "the old agent's channel must be closed"
        );
        assert!(app.agents.read().unwrap().is_empty(), "the node must read as offline at once");
    }

    /// A write naming a node that no longer exists, such as one deleted from
    /// another tab, is refused rather than reported as saved.
    #[tokio::test]
    async fn writes_to_a_missing_node_are_not_found() {
        let app = std::sync::Arc::new(app());
        let state = || axum::extract::State(app.clone());
        let patch = Ok(Json(NodePatch { notify: Some(true), ..Default::default() }));
        assert_eq!(update_node(Admin, state(), Path(9), patch).await.status(), StatusCode::NOT_FOUND);
        assert_eq!(delete_node(Admin, state(), Path(9)).await.status(), StatusCode::NOT_FOUND);
        assert_eq!(reset_token(Admin, state(), Path(9)).await.status(), StatusCode::NOT_FOUND);
        let traffic = Json(TrafficPatch { total_rx: Some(1), ..Default::default() });
        assert_eq!(patch_traffic(Admin, state(), Path(9), traffic).await.status(), StatusCode::NOT_FOUND);
    }

    /// Deleting a node must reach the connection it opened, for the same reason
    /// rotating its token does: left connected, the old machine keeps
    /// reporting under an id the database no longer knows. Its teardown also
    /// costs nothing to the next node, which now receives a fresh id rather
    /// than the freed one.
    #[tokio::test]
    async fn deleting_a_node_closes_its_session_so_the_next_id_does_not_inherit_it() {
        let app = std::sync::Arc::new(app());
        let old = node(&app, "old", true);
        let mut rx = connect(&app, old, json!({"cpu": 42.0}));

        assert_eq!(
            delete_node(Admin, axum::extract::State(app.clone()), Path(old)).await.status(),
            StatusCode::OK
        );
        assert!(
            matches!(rx.try_recv(), Err(tokio::sync::mpsc::error::TryRecvError::Disconnected)),
            "the deleted node's agent must be told to go"
        );

        // The freed id is not handed out again; nothing of the old machine can
        // accompany the next one, whoever wears the id later.
        let fresh = node(&app, "fresh", true);
        assert_ne!(fresh, old, "a deleted node's id is not reused");
        let nodes = visible_nodes(&app, true).unwrap();
        assert_eq!(nodes.len(), 1);
        assert_eq!(nodes[0]["online"], json!(false), "a node nobody deployed is not online");
        assert_eq!(nodes[0]["metrics"], Value::Null, "and it has nobody else's metrics");
    }

    /// Both writers enforce the same limits. The create path formerly accepted a
    /// whole `Node` unchecked, leaving everything the update path refuses
    /// reachable by another route.
    #[tokio::test]
    async fn both_write_paths_refuse_the_same_out_of_range_values() {
        let app = std::sync::Arc::new(app());
        let id = node(&app, "n", true);
        for bad in [
            json!({"name": "x", "traffic_reset_day": 99}),
            json!({"name": "x", "price": -5.0}),
            json!({"name": "x", "traffic_limit": -1}),
            // An expiry date is a day or nothing: anything else would have read as a machine that never expires.
            json!({"name": "x", "expires_at": "soon"}),
            json!({"name": "x", "expires_at": "2030-02-30"}),
        ] {
            let created = create_node(
                Admin,
                axum::extract::State(app.clone()),
                domain_headers(),
                Ok(Json(serde_json::from_value(bad.clone()).unwrap())),
            )
            .await;
            assert_eq!(created.status(), StatusCode::BAD_REQUEST, "create accepted {bad}");
            let updated = update_node(
                Admin,
                axum::extract::State(app.clone()),
                Path(id),
                Ok(Json(serde_json::from_value(bad.clone()).unwrap())),
            )
            .await;
            assert_eq!(updated.status(), StatusCode::BAD_REQUEST, "update accepted {bad}");
        }
        assert_eq!(app.db.nodes().unwrap().len(), 1, "nothing was created");
    }

    /// A stream outlives the request that opened it, so everything the handshake
    /// tested must be re-read rather than captured -- both answers, not one. The
    /// public frame is what switching the status page off is meant to withdraw;
    /// a socket surviving either decision would continue sending what was
    /// withdrawn.
    #[test]
    fn a_stream_re_reads_both_answers_its_handshake_tested() {
        let app = app();
        let hash = sha256("live-token");
        app.db.create_session(&hash, Utc::now().timestamp() + 3_600, "").unwrap();

        assert_eq!(stream_audience(&app, Some(&hash)), Some(true), "a live session gets the admin frame");
        assert_eq!(stream_audience(&app, None), Some(false), "an anonymous stream gets the public one");

        // Signing out, another device revoking this one, a password change and a
        // restore all manifest as this row disappearing.
        app.db.drop_session(&hash).unwrap();
        assert_eq!(stream_audience(&app, Some(&hash)), None, "a revoked session must end its stream");

        // The other half. `live_ws` refuses a new anonymous connection from here
        // and `nodes` answers 401, so a stream that continued was the only
        // remaining route, for as long as the tab stayed open.
        app.db.create_session(&hash, Utc::now().timestamp() + 3_600, "").unwrap();
        app.db.set("public_page", "off").unwrap();
        assert_eq!(stream_audience(&app, None), None, "closing the status page must end anonymous streams");
        assert_eq!(stream_audience(&app, Some(&hash)), Some(true), "a signed-in operator still gets theirs");
    }

    #[test]
    fn the_shared_snapshot_keeps_the_two_audiences_apart() {
        let app = app();
        let open = node(&app, "open", true);
        node(&app, "private-test-node", false);
        app.db.save_facts(open, &json!({"hostname": "vps-1"}), "198.51.100.9").unwrap();

        let public = live_snapshot(&app, false);
        let admin = live_snapshot(&app, true);
        // Caching must never let one audience's payload reach the other.
        assert!(!public.as_str().contains("198.51.100.9"), "the public frame must carry no address");
        assert!(
            !public.as_str().contains("private-test-node"),
            "the public frame must carry no private node"
        );
        assert!(admin.as_str().contains("198.51.100.9") && admin.as_str().contains("private-test-node"));

        // Two reads over unchanged data prove nothing, since a rebuild returns the
        // same bytes, so the data is modified first.
        node(&app, "late", true);
        assert_eq!(live_snapshot(&app, false), public, "the frame is reused, not rebuilt per viewer");
    }

    /// The token left the list and both stream frames: a credential that
    /// installs software as root no longer sits in every response a signed-in
    /// panel makes. Reading it is a request of its own, which the next test
    /// covers; this one holds the withdrawal itself against regression.
    #[test]
    fn neither_frame_nor_list_carries_a_node_token_anymore() {
        let app = app();
        let id = node(&app, "open", true);
        let stored = app.db.node(id).unwrap().unwrap().token;

        let admin = live_snapshot(&app, true);
        assert!(!admin.as_str().contains(&stored), "the admin frame carries no token");
        let public = live_snapshot(&app, false);
        assert!(!public.as_str().contains(&stored), "and neither does the public one");
        for view in visible_nodes(&app, true).unwrap() {
            assert!(view.get("token").is_none(), "the admin list row carries no token");
        }
    }

    /// The token a dialog needs is read on demand and reissued on demand, and
    /// the two are separate: displaying the install command must not retire the
    /// credential the running agent holds.
    #[tokio::test]
    async fn the_token_is_revealed_by_reading_and_retired_only_by_reissuing() {
        let app = std::sync::Arc::new(app());
        let state = || axum::extract::State(app.clone());
        let id = node(&app, "n", true);
        let stored = app.db.node(id).unwrap().unwrap().token;

        let shown = reveal_token(Admin, state(), Path(id)).await;
        let body = axum::body::to_bytes(shown.into_body(), usize::MAX).await.unwrap().to_vec();
        let shown: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(shown["token"], json!(stored), "a read shows the token the node has");
        assert_eq!(
            app.db.node(id).unwrap().unwrap().token,
            stored,
            "and leaves it in place -- the agent keeps reporting"
        );

        let reissued = reset_token(Admin, state(), Path(id)).await;
        let body = axum::body::to_bytes(reissued.into_body(), usize::MAX).await.unwrap().to_vec();
        let reissued: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let fresh = reissued["token"].as_str().unwrap().to_owned();
        assert_ne!(fresh, stored, "a reissue mints a new one");
        assert_eq!(app.db.node(id).unwrap().unwrap().token, fresh, "which the node now holds");
    }

    #[test]
    fn a_clock_stepping_backwards_does_not_pin_a_stale_frame() {
        let app = app();
        node(&app, "first", true);
        live_snapshot(&app, false);

        // NTP correcting a fresh boot leaves the cached stamp in the future, which
        // does not constitute a young frame.
        app.live.set_built_ms_for_test(false, Utc::now().timestamp_millis() + 60_000);
        node(&app, "added-after", true);
        assert!(live_snapshot(&app, false).as_str().contains("added-after"));
    }

    /// The panel sends only a name, and expects the node just added to appear in
    /// the frame it is already streaming.
    #[tokio::test]
    async fn a_node_added_from_the_panel_needs_only_a_name_and_shows_up_at_once() {
        let app = std::sync::Arc::new(app());
        node(&app, "existing", true);
        assert!(!live_snapshot(&app, true).as_str().contains("added"));

        let added: Node = serde_json::from_value(json!({"name": "added"})).unwrap();
        // The defaults the panel relies on by omitting them, `public` above all:
        // the alternative would publish a node that was never published.
        assert!(!added.public);
        assert_eq!(added.billing_cycle, "monthly");
        assert_eq!(added.traffic_reset_day, 1);

        let created = create_node(Admin, State(app.clone()), domain_headers(), Ok(Json(added))).await;
        assert_eq!(created.status(), StatusCode::OK);
        // Frames are cached for nearly two seconds, so without dropping the cache
        // the node just added would disappear from the list.
        assert!(live_snapshot(&app, true).as_str().contains("added"));

        // A name consisting only of spaces is refused and leaves no node behind.
        let blank = Json(serde_json::from_value::<Node>(json!({"name": "   "})).unwrap());
        let refused = create_node(Admin, State(app.clone()), domain_headers(), Ok(blank)).await;
        assert_eq!(refused.status(), StatusCode::BAD_REQUEST);
        assert_eq!(app.db.nodes().unwrap().len(), 2);
    }

    /// Every gate on the anonymous route, in the order a batch install encounters
    /// them: closed, wrong key, open, expired, closed manually.
    #[tokio::test]
    async fn registration_only_works_inside_a_window_the_panel_opened() {
        let app = std::sync::Arc::new(app());
        let register = |key: Option<&str>, name: &str| {
            let mut headers = domain_headers();
            if let Some(key) = key {
                headers.insert("authorization", format!("Bearer {key}").parse().unwrap());
            }
            agent_register(
                State(app.clone()),
                ConnectInfo("198.51.100.7:40000".parse().unwrap()),
                headers,
                name.to_owned(),
            )
        };

        // Nothing was opened, so no key is correct.
        assert_eq!(register(Some("guess"), "a").await.status(), StatusCode::FORBIDDEN);
        assert!(app.db.nodes().unwrap().is_empty());

        assert_eq!(open_register(Admin, State(app.clone()), domain_headers()).await.status(), StatusCode::OK);
        let key = app.db.get("register_key").unwrap();
        assert_eq!(register(Some("guess"), "a").await.status(), StatusCode::FORBIDDEN);
        assert_eq!(register(None, "a").await.status(), StatusCode::FORBIDDEN);
        assert!(app.db.nodes().unwrap().is_empty());

        let issued = register(Some(&key), "  web-01\n").await;
        assert_eq!(issued.status(), StatusCode::OK);
        let token = axum::body::to_bytes(issued.into_body(), usize::MAX).await.unwrap().to_vec();
        let token = String::from_utf8(token).unwrap();
        // The purpose of the route: what returned is a token an agent can connect
        // with, not merely a 200.
        let id = app.db.node_by_token(&token).unwrap().expect("token opens a node");
        let node = app.db.nodes().unwrap().into_iter().find(|n| n.id == id).unwrap();
        assert_eq!(node.name, "web-01");
        // Registered nodes take the panel's defaults rather than `Node::default()`.
        assert!(!node.public);
        assert_eq!(node.traffic_reset_day, 1);

        // An hour later the same key is worthless, which is what makes leaving the
        // window open harmless.
        app.db.set("register_until", &(Utc::now().timestamp() - 1).to_string()).unwrap();
        assert_eq!(register(Some(&key), "b").await.status(), StatusCode::FORBIDDEN);

        // Reopened, then closed manually: the key from the open window stops
        // working.
        open_register(Admin, State(app.clone()), domain_headers()).await;
        let key = app.db.get("register_key").unwrap();
        assert_eq!(close_register(Admin, State(app.clone())).await.status(), StatusCode::NO_CONTENT);
        assert_eq!(register(Some(&key), "c").await.status(), StatusCode::FORBIDDEN);
        assert_eq!(app.db.nodes().unwrap().len(), 1);
    }

    /// The name comes from an unvouched machine: markup characters are dropped,
    /// and what that leaves is trimmed, so a name made only of them is
    /// `unnamed`. A theme that renders the name as HTML would otherwise run a
    /// node's script in the hub's origin, beside the administrator's session.
    #[tokio::test]
    async fn a_registered_name_loses_markup_and_is_never_blank() {
        let app = std::sync::Arc::new(app());
        open_register(Admin, State(app.clone()), domain_headers()).await;
        let key = app.db.get("register_key").unwrap();
        for (sent, stored) in [("< >", "unnamed"), ("<b>web</b>", "bweb/b"), ("Tom's \"VPS\"", "Toms VPS")] {
            let mut headers = domain_headers();
            headers.insert("authorization", format!("Bearer {key}").parse().unwrap());
            let reply = agent_register(
                State(app.clone()),
                ConnectInfo("198.51.100.7:40000".parse().unwrap()),
                headers,
                sent.to_owned(),
            )
            .await;
            let token = String::from_utf8(
                axum::body::to_bytes(reply.into_body(), usize::MAX).await.unwrap().to_vec(),
            )
            .unwrap();
            let id = app.db.node_by_token(&token).unwrap().expect("token opens a node");
            assert_eq!(app.db.node(id).unwrap().unwrap().name, stored, "sent {sent:?}");
        }
    }

    /// The ceiling on the anonymous route: a leaked key cannot fill the table.
    #[tokio::test]
    async fn one_window_stops_registering_at_the_limit() {
        let app = std::sync::Arc::new(app());
        open_register(Admin, State(app.clone()), domain_headers()).await;
        let key = app.db.get("register_key").unwrap();
        for i in 0..REGISTER_LIMIT {
            node(&app, &format!("n{i}"), true);
        }
        let mut headers = domain_headers();
        headers.insert("authorization", format!("Bearer {key}").parse().unwrap());
        let refused = agent_register(
            State(app.clone()),
            ConnectInfo("198.51.100.7:40000".parse().unwrap()),
            headers,
            "one-too-many".to_owned(),
        )
        .await;
        assert_eq!(refused.status(), StatusCode::FORBIDDEN);
        assert_eq!(app.db.nodes().unwrap().len() as i64, REGISTER_LIMIT);
    }

    #[test]
    fn a_node_view_carries_traffic_even_while_offline() {
        let app = app();
        let id = node(&app, "n", true);
        app.db.accumulate(id, "b", Some((100, 100))).unwrap();
        app.db.accumulate(id, "b", Some((900, 500))).unwrap();
        app.db.touch_seen(id, 1_700_000_000).unwrap();

        let view = &visible_nodes(&app, true).unwrap()[0];
        assert_eq!(view["online"], false);
        assert_eq!(view["metrics"], Value::Null);
        assert_eq!(view["total_rx"], 800, "traffic is stored, not derived from the live state");
        assert_eq!(view["total_tx"], 400);
        // The live entry went with the connection, so "offline since" must come
        // from the node row.
        assert_eq!(view["last_seen"], 1_700_000_000);
    }

    /// A capacity arrives twice -- once in the facts stored at the handshake, and
    /// again in every report -- and the two diverge as soon as a disk is mounted
    /// on a running machine, which the agent detects by re-reading its mount table
    /// every sample. Drawn from the stored copy, the card and the detail page
    /// showed the same host two different sizes until it reconnected.
    #[test]
    fn a_capacity_that_changed_since_the_handshake_is_the_reported_one() {
        let app = app();
        let id = node(&app, "n", true);
        // What the handshake stored: 30 GB of disk, 1 GB of swap.
        app.db
            .save_facts(
                id,
                &json!({"mem_total": 1_000, "swap_total": 1i64 << 30, "disk_total": 30i64 << 30}),
                "ip",
            )
            .unwrap();

        let offline = &visible_nodes(&app, true).unwrap()[0];
        assert_eq!(
            offline["disk_total"],
            30i64 << 30,
            "with nobody connected the stored facts are all there is"
        );

        // A 5 GB volume is mounted and swap is disabled. The same session, with no
        // second hello, so the stored facts do not change.
        let _held = connect(
            &app,
            id,
            json!({"mem_total": 1_000, "swap_total": 0, "disk_total": 35i64 << 30, "cpu": 1.0}),
        );
        let live = &visible_nodes(&app, true).unwrap()[0];
        assert_eq!(live["disk_total"], 35i64 << 30, "the report is the truth while the agent is connected");
        assert_eq!(live["swap_total"], 0, "swapoff means zero, not the gigabyte that was there at connect");
        assert_eq!(live["disk_total"], live["metrics"]["disk_total"], "one number, not two");
        assert_eq!(app.db.node(id).unwrap().unwrap().disk_total, 30i64 << 30, "and no extra write to get it");
    }

    /// `PUBLIC_HOURS` bounds one window; this bounds how many are built
    /// concurrently. Each holds a pooled read connection for its entire scan,
    /// and the path takes no credentials -- the same arrangement
    /// `RELAY_GATE` and `PASSWORD_GATE` enforce on the other two anonymous paths
    /// that make this process work hard.
    #[tokio::test]
    async fn history_queries_past_the_gate_are_refused_rather_than_queued() {
        let app = std::sync::Arc::new(app());
        let id = node(&app, "n", true);
        let ask = || {
            metrics(
                State(app.clone()),
                HeaderMap::new(),
                Path(id),
                Query(Window { hours: 1, points: None, series: None }),
            )
        };

        let held: Vec<_> =
            (0..HISTORY_SLOTS).map(|_| HISTORY_GATE.try_acquire().expect("up to the limit")).collect();
        assert_eq!(ask().await.status(), StatusCode::SERVICE_UNAVAILABLE);
        drop(held);
        assert_eq!(ask().await.status(), StatusCode::OK, "a finished query gives its slot back");

        // An unauthorised caller is told so rather than asked to retry later: the
        // gate sits behind the visibility check deliberately.
        app.db.set("public_page", "off").unwrap();
        let held: Vec<_> =
            (0..HISTORY_SLOTS).map(|_| HISTORY_GATE.try_acquire().expect("up to the limit")).collect();
        assert_eq!(ask().await.status(), StatusCode::UNAUTHORIZED);
        drop(held);
    }

    /// A settings write lands whole or not at all. Changing the password drops
    /// every session and places the replacement cookie on the response, so a 400
    /// raised afterwards -- on a later key, in whatever order the map iterates --
    /// would sign the admin out of every device without explanation.
    #[tokio::test]
    async fn a_settings_write_is_all_or_nothing() {
        let app = std::sync::Arc::new(app());
        app.db.set("admin_password_hash", "the-old-hash").unwrap();
        let save =
            |body: Value| save_settings(Admin, State(app.clone()), test_peer(), HeaderMap::new(), Json(body));

        // BTreeMap order places the password first, which is the failing case.
        let refused =
            save(json!({"admin_password": "a-long-enough-one", "retention_metrics_days": "abc"})).await;
        assert_eq!(refused.status(), StatusCode::BAD_REQUEST);
        assert_eq!(app.db.get("admin_password_hash").as_deref(), Some("the-old-hash"));

        // A correctly named key carrying the wrong type is refused rather than
        // discarded while the response reports success.
        let refused = save(json!({"public_page": false})).await;
        assert_eq!(refused.status(), StatusCode::BAD_REQUEST);
        assert_eq!(app.db.get("public_page"), None);

        // And a switch carrying a value that is neither of its two. The public
        // page reads as on for anything but "off", so "maybe" stored here would
        // answer "is the status page public" with yes while looking like a
        // setting that had been made.
        let refused = save(json!({"public_page": "maybe", "retention_metrics_days": "9"})).await;
        assert_eq!(refused.status(), StatusCode::BAD_REQUEST);
        assert_eq!(app.db.get("public_page"), None);
        assert_eq!(app.db.get("retention_metrics_days"), None, "nothing from the rejected write was stored");
        assert!(app.public_page(), "a hub that never stored the switch keeps its default");

        let saved = save(json!({"public_page": "off", "retention_metrics_days": "7"})).await;
        assert_eq!(saved.status(), StatusCode::OK);
        assert_eq!(app.db.get("retention_metrics_days").as_deref(), Some("7"));
    }

    /// The install script and the sign-in page keep separate counters: five
    /// machines started with a stale key is a misconfigured deploy, and a shared
    /// counter would lock the operator out of the panel for the lockout window.
    #[tokio::test]
    async fn a_wrong_registration_key_does_not_lock_the_sign_in_page() {
        let app = std::sync::Arc::new(app());
        app.db.set("register_key", "the-key").unwrap();
        app.db.set("register_until", &(Utc::now().timestamp() + 60).to_string()).unwrap();
        let mut headers = domain_headers();
        headers.insert("authorization", "Bearer wrong".parse().unwrap());
        let peer: std::net::SocketAddr = "198.51.100.7:9000".parse().unwrap();

        // The attempt after the last permitted one answers 429 rather than 403.
        for _ in 0..5 {
            let refused =
                agent_register(State(app.clone()), ConnectInfo(peer), headers.clone(), "n".into()).await;
            assert_eq!(refused.status(), StatusCode::FORBIDDEN);
        }
        assert!(app.registrations.locked(peer.ip()), "the register route counts its own failures");
        assert!(!app.throttle.locked(peer.ip()), "and the panel's sign-in page is not one of them");
    }

    #[test]
    fn per_node_reads_follow_the_public_flag_and_the_public_page_switch() {
        let app = app();
        let open = node(&app, "open", true);
        let hidden = node(&app, "hidden", false);

        assert!(readable(&app, false, open), "a published node is readable by anyone");
        assert!(!readable(&app, false, hidden), "a private node is not");
        assert!(!readable(&app, false, 9999), "an unknown id is not");
        assert!(readable(&app, true, hidden), "the panel sees a private node");

        // Switching the public page off closes even a published node.
        app.db.set("public_page", "off").unwrap();
        assert!(!readable(&app, false, open));
        assert!(readable(&app, true, open), "and never closes it for the panel");
    }

    /// The window ceiling is a scan bound rather than a response bound: the
    /// thinning already limits the row count, while a quarter-year still reads
    /// every row behind it holding the write connection.
    #[tokio::test]
    async fn an_anonymous_history_window_stops_at_a_week() {
        let app = std::sync::Arc::new(app());
        let id = node(&app, "n", true);
        let now = Utc::now().timestamp();
        // One sample per day for a month, so a row's presence identifies its
        // window. The minute of slack keeps day seven clear of the 168-hour cutoff:
        // exactly on the boundary, a second elapsing between these inserts and the
        // query below would drop it and leave the count one short.
        for day in 0..30 {
            app.db.insert_metric(id, now - day * 86_400 + 60, &json!({"cpu": 1.0})).unwrap();
        }
        let ask = |hours| {
            let query = format!("hours={hours}&series=metrics");
            metrics(
                State(app.clone()),
                HeaderMap::new(),
                Path(id),
                Query(serde_urlencoded::from_str::<Window>(&query).unwrap()),
            )
        };
        let rows =
            |body: &str| serde_json::from_str::<Value>(body).unwrap()["metrics"].as_array().unwrap().len();

        let week = axum::body::to_bytes(ask(168).await.into_body(), usize::MAX).await.unwrap();
        assert_eq!(rows(std::str::from_utf8(&week).unwrap()), 8, "a week reaches back seven days");

        // Requesting the quarter year formerly available to an anonymous caller
        // returns the week: the extra rows exist, and reading them is the cost.
        let quarter = axum::body::to_bytes(ask(2_160).await.into_body(), usize::MAX).await.unwrap();
        assert_eq!(quarter, week, "an anonymous window past a week is clamped to one");
    }

    #[tokio::test]
    async fn changing_the_password_kills_other_sessions_but_not_the_caller() {
        let app = std::sync::Arc::new(app());
        let old_pw = "initial-password-123";
        app.db.set("admin_password_hash", &crate::auth::hash_password(old_pw).unwrap()).unwrap();
        app.db
            .set("emergency_password_hash", &crate::auth::hash_password("old-recovery-pass!").unwrap())
            .unwrap();
        let stale = random_token();
        app.db.create_session(&sha256(&stale), Utc::now().timestamp() + 3_600, "").unwrap();

        // Missing or wrong current_password is refused.
        let denied = save_settings(
            Admin,
            axum::extract::State(app.clone()),
            test_peer(),
            HeaderMap::new(),
            Json(json!({"admin_password": "a-long-enough-password"})),
        )
        .await;
        assert_eq!(denied.status(), StatusCode::FORBIDDEN);
        assert!(app.db.session_valid(&sha256(&stale)), "denied change keeps sessions");

        let body = Json(json!({
            "current_password": old_pw,
            "admin_password": "a-long-enough-password"
        }));
        let response =
            save_settings(Admin, axum::extract::State(app.clone()), test_peer(), HeaderMap::new(), body)
                .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert!(!app.db.session_valid(&sha256(&stale)), "sessions must not outlive the old password");
        assert_eq!(
            app.db.get("emergency_password_hash").as_deref(),
            Some(""),
            "rotating the main password retires any old recovery password"
        );

        // The caller receives a replacement rather than being logged out by its
        // own password change.
        let cookie = response
            .headers()
            .get(axum::http::header::SET_COOKIE)
            .expect("a replacement session")
            .to_str()
            .unwrap();
        let token = cookie.split(';').next().unwrap().split('=').nth(1).unwrap();
        assert!(app.db.session_valid(&sha256(token)), "the replacement session must work");
    }

    /// The panel hides the delete button on the caller's own row, so the mark is
    /// all that prevents an admin from signing themselves out.
    #[tokio::test]
    async fn the_session_list_marks_the_caller_and_hides_expired_rows() {
        let app = std::sync::Arc::new(app());
        let (mine, theirs, stale) = (random_token(), random_token(), random_token());
        let now = Utc::now().timestamp();
        app.db.create_session(&sha256(&mine), now + 3_600, "").unwrap();
        app.db.create_session(&sha256(&theirs), now + 7_200, "").unwrap();
        app.db.create_session(&sha256(&stale), now - 1, "").unwrap();

        let mut headers = HeaderMap::new();
        headers.insert(header::COOKIE, format!("monitor_session={mine}").parse().unwrap());
        let body = axum::body::to_bytes(
            sessions(Admin, axum::extract::State(app.clone()), headers).await.into_body(),
            usize::MAX,
        )
        .await
        .unwrap();
        let rows: Vec<Value> = serde_json::from_slice(&body).unwrap();

        assert_eq!(rows.len(), 2, "an expired session is not a session");
        assert_eq!(rows[0]["id"], sha256(&theirs), "newest first");
        assert_eq!(rows[0]["current"], false);
        assert_eq!(rows[1]["id"], sha256(&mine));
        assert_eq!(rows[1]["current"], true, "the caller's own row must be marked");
        assert_eq!(rows[1]["created_at"].as_i64().unwrap(), now + 3_600 - 14 * 86_400);

        delete_session(Admin, axum::extract::State(app.clone()), Path(sha256(&theirs))).await;
        assert!(!app.db.session_valid(&sha256(&theirs)), "the deleted device is signed out");
        assert!(app.db.session_valid(&sha256(&mine)), "and nobody else is");
    }

    #[tokio::test]
    async fn a_short_password_is_refused_and_changes_nothing() {
        let app = std::sync::Arc::new(app());
        let live = random_token();
        app.db.create_session(&sha256(&live), Utc::now().timestamp() + 3_600, "").unwrap();

        let body = Json(json!({"admin_password": "short"}));
        let response =
            save_settings(Admin, axum::extract::State(app.clone()), test_peer(), HeaderMap::new(), body)
                .await;

        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert!(app.db.get("admin_password_hash").is_none(), "the password must not have changed");
        assert!(app.db.session_valid(&sha256(&live)), "a rejected change must not log anyone out");

        // Four CJK characters are 12 UTF-8 bytes but only 4 characters: refused.
        let cjk = save_settings(
            Admin,
            axum::extract::State(app.clone()),
            test_peer(),
            HeaderMap::new(),
            Json(json!({"emergency_password": "一二三四"})),
        )
        .await;
        assert_eq!(cjk.status(), StatusCode::BAD_REQUEST);

        assert!(setting_error(&app, "github_proxy", &json!("https://100.100.100.200/")).is_some());
        // Removed legacy per-theme display keys are no longer accepted by /api/settings.
        assert!(setting_error(&app, "bg_desktop", &json!("https://ok.example/a.png")).is_some());
    }

    /// Housekeeping clamps whatever it finds, so an unparsable value is not an
    /// error downstream: it silently means 7 days, in a field still displaying
    /// what was entered.
    #[tokio::test]
    async fn a_retention_window_that_would_never_apply_is_refused() {
        let app = std::sync::Arc::new(app());
        let put = |v: &str| {
            save_settings(
                Admin,
                State(app.clone()),
                test_peer(),
                HeaderMap::new(),
                Json(json!({"retention_metrics_days": v.to_owned()})),
            )
        };
        for junk in ["", "abc", "0", "-1", "9999"] {
            assert_eq!(put(junk).await.status(), StatusCode::BAD_REQUEST, "{junk:?}");
        }
        assert!(app.db.get("retention_metrics_days").is_none(), "a refused window must not be stored");
        assert_eq!(put("7").await.status(), StatusCode::OK);
        assert_eq!(app.db.get("retention_metrics_days").as_deref(), Some("7"));
    }

    /// What `settings` returns must be what `save_settings` accepts. The panel
    /// echoes the whole form back and the write is all-or-nothing, so one key
    /// returned in a form the write refuses fails the entire page, naming a field
    /// that was never edited.
    #[tokio::test]
    async fn a_fresh_hub_answers_settings_that_it_will_take_back() {
        let app = std::sync::Arc::new(app());
        let Json(read) = settings(Admin, State(app.clone())).await;
        assert_eq!(
            read["retention_metrics_days"], "7",
            "the default belongs in the answer, not in each caller"
        );
        assert_eq!(read["retention_ping_days"], "7");

        // Exactly what the panel sends, on a hub where nothing was ever set.
        let echoed = json!({
            "site_name": read["site_name"],
            "site_description": read["site_description"],
            "retention_metrics_days": read["retention_metrics_days"],
            "retention_ping_days": read["retention_ping_days"],
            "github_proxy": read["github_proxy"],
            "public_page": "on",
            "notify_grace": read["notify_grace"],
            "notify_traffic": read["notify_traffic"],
            "notify_expiry": read["notify_expiry"],
            "notify_login": read["notify_login"],
            "notify_telegram_chat": read["notify_telegram_chat"],
            "notify_telegram_text": read["notify_telegram_text"],
            "notify_webhook_body": read["notify_webhook_body"],
        });
        assert_eq!(
            save_settings(Admin, State(app.clone()), test_peer(), HeaderMap::new(), Json(echoed))
                .await
                .status(),
            StatusCode::OK,
            "a fresh hub's own settings must survive a round trip"
        );
        assert_eq!(app.db.retention_metrics_days(), 7, "and the stored window is the one that was shown");
        assert_eq!(app.db.retention_ping_days(), 7);
    }

    #[tokio::test]
    async fn settings_never_hand_back_a_secret() {
        let app = app();
        app.db.set("geoip_license_key", "license-secret").unwrap();
        app.db.set("totp_secret", "gezdgnbvgy3tqojq").unwrap();
        app.db.set("notify_telegram_token", "123:bot-secret").unwrap();
        app.db.set("notify_webhook_url", "https://hooks.example/url-secret").unwrap();
        app.db.set("notify_webhook_headers", "Authorization: header-secret").unwrap();
        let Json(body) = settings(Admin, axum::extract::State(std::sync::Arc::new(app))).await;
        assert_eq!(body["geoip_license_key_set"], true);
        assert_eq!(body["totp_set"], true);
        assert!(body.get("geoip_license_key").is_none());
        for secret in ["license-secret", "gezdgnbvgy3tqojq", "bot-secret", "url-secret", "header-secret"] {
            assert!(!body.to_string().contains(secret), "{secret}");
        }
    }

    /// The copy is unlinked before it is handed out, so a client that stops
    /// waiting while it is being written cannot strand it in the data directory.
    /// The unlink used to sit after the await that a dropped handler never
    /// returns to, and the whole credential store stayed on disk for good.
    #[test]
    fn an_export_is_gone_from_the_directory_before_it_is_handed_out() {
        let dir = std::env::temp_dir().join(format!("monitor-export-{}", &random_token()[..16]));
        std::fs::create_dir_all(&dir).unwrap();
        let live = dir.join("live.db").to_string_lossy().into_owned();
        let app = App::for_test(Db::open(&live).unwrap());
        node(&app, "kept", true);

        let path = scratch_path(&app, "backup");
        let (mut file, size) = export(&app, &path).unwrap();
        assert!(!std::path::Path::new(&path).exists(), "unlinked while still open: gone from the directory");
        let mut bytes = Vec::new();
        std::io::Read::read_to_end(&mut file, &mut bytes).unwrap();
        assert_eq!(bytes.len() as u64, size, "and the whole of it still reads through the handle");
        // A whole backup, by the check a restore makes of one.
        std::fs::write(format!("{live}.check"), &bytes).unwrap();
        app.db.check_backup(&format!("{live}.check")).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The handler itself, dropped while the copy is still being made, which is
    /// what the runtime does for a client that closed the tab or timed out. The
    /// blocking thread finishes regardless; what it must not do is leave the
    /// copy behind.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_client_that_leaves_while_the_copy_is_made_leaves_no_copy_behind() {
        let dir = std::env::temp_dir().join(format!("monitor-export-left-{}", &random_token()[..16]));
        std::fs::create_dir_all(&dir).unwrap();
        let live = dir.join("live.db").to_string_lossy().into_owned();
        let app = std::sync::Arc::new(App::for_test(Db::open(&live).unwrap()));
        let id = node(&app, "history", true);
        // Enough history for the copy to still be under way when the handler goes.
        let now = Utc::now().timestamp();
        for i in 1..=120_000 {
            app.db.insert_metric(id, now - i, &serde_json::json!({"cpu": 1.0})).unwrap();
        }
        let copies = || {
            std::fs::read_dir(&dir)
                .unwrap()
                .flatten()
                .filter(|entry| entry.file_name().to_string_lossy().contains(".backup-"))
                .count()
        };

        let pw = "backup-test-password";
        app.db.set("admin_password_hash", &crate::auth::hash_password(pw).unwrap()).unwrap();
        let mut hdrs = HeaderMap::new();
        hdrs.insert("x-current-password", pw.parse().unwrap());
        let handler = tokio::spawn({
            let app = app.clone();
            async move { db_backup(Admin, State(app), hdrs).await }
        });
        // The moment the copy exists on disk is the moment to walk out on it.
        for _ in 0..2000 {
            if copies() > 0 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        handler.abort();
        assert!(handler.await.unwrap_err().is_cancelled(), "the handler is the one dropped here");
        for _ in 0..6000 {
            if copies() == 0 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert_eq!(copies(), 0, "the copy the blocking thread was making is not left behind");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn an_archive_is_held_to_the_digest_github_recorded_and_a_proxied_one_to_nothing_less() {
        let archive = b"the published theme.tar.gz";
        let digest = format!("sha256:{}", hex::encode(Sha256::digest(archive)));
        for proxied in [false, true] {
            assert!(hold_to_digest(Some(&digest), archive, proxied).is_ok());
            // The hex in either case.
            assert!(hold_to_digest(
                Some(&digest.to_ascii_uppercase().replace("SHA256:", "sha256:")),
                archive,
                proxied
            )
            .is_ok());
            let swapped = hold_to_digest(Some(&digest), b"another archive entirely", proxied).unwrap_err();
            assert!(swapped.to_string().contains("摘要"), "{swapped:#}");
        }
        // Nothing recorded to hold the bytes to: from github.com they stand on
        // TLS, through a proxy on nothing at all.
        let not_hex = format!("sha256:{}", "z".repeat(64));
        for none in [None, Some("sha512:abcd"), Some("sha256:short"), Some(not_hex.as_str())] {
            assert!(hold_to_digest(none, archive, false).is_ok());
            let refused = hold_to_digest(none, archive, true).unwrap_err();
            assert!(refused.to_string().contains("代理"), "{refused:#}");
        }
    }

    #[test]
    fn github_may_or_may_not_have_recorded_an_assets_digest() {
        let with: Asset = serde_json::from_str(r#"{"name":"theme.tar.gz","digest":"sha256:ab"}"#).unwrap();
        assert_eq!(with.digest.as_deref(), Some("sha256:ab"));
        for without in [r#"{"name":"theme.tar.gz"}"#, r#"{"name":"theme.tar.gz","digest":null}"#] {
            assert_eq!(serde_json::from_str::<Asset>(without).unwrap().digest, None);
        }
    }

    /// With the status page closed, a caller who is nobody learns that it is
    /// closed and whether a code is asked for -- nothing else: not the site's
    /// name, its description, how its page is to look, or its public address.
    #[tokio::test]
    async fn a_visitor_who_is_nobody_learns_nothing_about_a_site_whose_page_is_closed() {
        let mut state = app();
        state.site = "https://monitor.example.com".into();
        let app = std::sync::Arc::new(state);
        app.db.set("site_name", "A Private Fleet").unwrap();
        app.db.set("site_description", "and where it lives").unwrap();
        app.db.set("public_page", "off").unwrap();

        let closed = me(State(app.clone()), HeaderMap::new()).await.0;
        assert_eq!(closed["authed"], false);
        assert_eq!(closed["public_page"], false);
        for key in ["site_name", "site_description", "site"] {
            assert_eq!(closed[key], "", "{key} is not told");
        }
        assert!(closed.get("history_days").is_none(), "closed site omits history_days");
        assert!(closed.get("theme").is_none(), "me no longer exposes legacy theme map");

        // Signed in, the same request is whole again.
        let token = random_token();
        app.db.create_session(&sha256(&token), Utc::now().timestamp() + 3_600, "").unwrap();
        let mut headers = HeaderMap::new();
        headers.insert(header::COOKIE, format!("monitor_session={token}").parse().unwrap());
        app.db.set("retention_metrics_days", "30").unwrap();
        invalidate_snapshot(&app);
        let signed = me(State(app.clone()), headers).await.0;
        assert_eq!(signed["authed"], true);
        assert_eq!(signed["site_name"], "A Private Fleet");
        assert_eq!(signed["site"], "https://monitor.example.com");
        assert_eq!(signed["history_days"], 30, "admin sees full retention up to ADMIN_HOURS");

        // And for everyone once the page is open, clamped to PUBLIC_HOURS (7 days).
        app.db.set("public_page", "on").unwrap();
        invalidate_snapshot(&app);
        let open = me(State(app), HeaderMap::new()).await.0;
        assert_eq!(open["site_name"], "A Private Fleet");
        assert_eq!(open["site_description"], "and where it lives");
        assert_eq!(open["site"], "https://monitor.example.com");
        assert_eq!(open["history_days"], 7, "anonymous history_days is clamped to PUBLIC_HOURS");
    }

    /// The facts of the site are read once a second, not once a request -- and
    /// a setting saved in the panel is not left behind by that second.
    #[tokio::test]
    async fn the_sites_facts_are_read_once_a_second_and_dropped_when_a_setting_is_saved() {
        let app = std::sync::Arc::new(app());
        app.db.set("site_name", "First").unwrap();
        assert_eq!(me(State(app.clone()), HeaderMap::new()).await.0["site_name"], "First");
        app.db.set("site_name", "Second").unwrap();
        assert_eq!(site_facts(&app)["site_name"], "First", "inside the second the read is reused");
        invalidate_snapshot(&app);
        assert_eq!(me(State(app), HeaderMap::new()).await.0["site_name"], "Second");
    }

    /// A day is taken, by either path, and null clears it.
    #[tokio::test]
    async fn an_expiry_date_that_is_a_day_is_taken_down_both_paths() {
        let app = std::sync::Arc::new(app());
        let made = create_node(
            Admin,
            State(app.clone()),
            domain_headers(),
            Ok(Json(serde_json::from_value(json!({"name": "x", "expires_at": "2030-01-02"})).unwrap())),
        )
        .await;
        assert_eq!(made.status(), StatusCode::OK);
        let found = app.db.nodes().unwrap().into_iter().find(|n| n.name == "x").unwrap();
        assert_eq!(found.expires_at.as_deref(), Some("2030-01-02"));
        let cleared = update_node(
            Admin,
            State(app.clone()),
            Path(found.id),
            Ok(Json(serde_json::from_value(json!({"expires_at": null})).unwrap())),
        )
        .await;
        assert_eq!(cleared.status(), StatusCode::OK);
        let after = app.db.nodes().unwrap().into_iter().find(|n| n.id == found.id).unwrap();
        assert_eq!(after.expires_at, None);
    }

    #[tokio::test]
    async fn theme_config_reads_writes_and_respects_public_page_gate() {
        let app = std::sync::Arc::new(app());
        // Unset default theme returns {}.
        let empty = theme_config(State(app.clone()), HeaderMap::new(), Path("default".into())).await;
        assert_eq!(empty.status(), StatusCode::OK);
        let initial_rev = empty.headers().get(THEME_CONFIG_REV).unwrap().to_str().unwrap().to_owned();
        assert_eq!(
            empty.headers().get(header::ETAG).unwrap().to_str().unwrap(),
            format!("\"{initial_rev}\"")
        );
        let body = axum::body::to_bytes(empty.into_body(), 4096).await.unwrap();
        assert_eq!(body.as_ref(), b"{}");

        // Invalid short is 404 on GET and 400 on PUT; uninstalled short is 400 on PUT.
        assert_eq!(
            theme_config(State(app.clone()), HeaderMap::new(), Path("../etc".into())).await.status(),
            StatusCode::NOT_FOUND
        );
        let mut vals = serde_json::Map::new();
        vals.insert("hub_country".into(), json!("JP"));
        assert_eq!(
            save_theme_config(
                Admin,
                State(app.clone()),
                HeaderMap::new(),
                Path("not-installed".into()),
                Json(vals.clone()),
            )
            .await
            .status(),
            StatusCode::BAD_REQUEST
        );

        // Save config for installed default theme using matching revision header.
        let mut h1 = HeaderMap::new();
        h1.insert(header::HeaderName::from_static(THEME_CONFIG_REV), initial_rev.parse().unwrap());
        let saved =
            save_theme_config(Admin, State(app.clone()), h1, Path("default".into()), Json(vals.clone()))
                .await;
        assert_eq!(saved.status(), StatusCode::NO_CONTENT);
        let rev1 = saved.headers().get(THEME_CONFIG_REV).unwrap().to_str().unwrap().to_owned();
        assert_ne!(rev1, initial_rev);

        // Second tab still holding `initial_rev` is rejected with 409 Conflict (and 412 for If-Match)
        // without clobbering the first tab's write.
        let mut stale_vals = serde_json::Map::new();
        stale_vals.insert("show_swap".into(), json!("off"));
        let mut h_stale = HeaderMap::new();
        h_stale.insert(header::HeaderName::from_static(THEME_CONFIG_REV), initial_rev.parse().unwrap());
        assert_eq!(
            save_theme_config(
                Admin,
                State(app.clone()),
                h_stale,
                Path("default".into()),
                Json(stale_vals.clone())
            )
            .await
            .status(),
            StatusCode::CONFLICT
        );
        let mut h_if_match_stale = HeaderMap::new();
        h_if_match_stale.insert(header::IF_MATCH, format!("W/\"{initial_rev}\"").parse().unwrap());
        assert_eq!(
            save_theme_config(
                Admin,
                State(app.clone()),
                h_if_match_stale,
                Path("default".into()),
                Json(stale_vals)
            )
            .await
            .status(),
            StatusCode::PRECONDITION_FAILED
        );

        // Matching weak ETag via If-Match succeeds, and unconditional PUT (no header) stays compatible.
        let mut h_if_match_ok = HeaderMap::new();
        h_if_match_ok.insert(header::IF_MATCH, format!("W/\"{rev1}\"").parse().unwrap());
        let mut merged = vals.clone();
        merged.insert("show_swap".into(), json!("off"));
        assert_eq!(
            save_theme_config(Admin, State(app.clone()), h_if_match_ok, Path("default".into()), Json(merged))
                .await
                .status(),
            StatusCode::NO_CONTENT
        );

        let read = theme_config(State(app.clone()), HeaderMap::new(), Path("default".into())).await;
        assert_eq!(read.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(read.into_body(), 4096).await.unwrap();
        let parsed: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(parsed["hub_country"], "JP");
        assert_eq!(parsed["show_swap"], "off");

        // Unconditional PUT (no revision header) remains allowed for curl / third-party themes.
        assert_eq!(
            save_theme_config(
                Admin,
                State(app.clone()),
                HeaderMap::new(),
                Path("default".into()),
                Json(vals)
            )
            .await
            .status(),
            StatusCode::NO_CONTENT
        );

        // Closed public page blocks anonymous reads but still serves signed-in admin.
        app.db.set("public_page", "off").unwrap();
        assert_eq!(
            theme_config(State(app.clone()), HeaderMap::new(), Path("default".into())).await.status(),
            StatusCode::UNAUTHORIZED
        );
        let token = random_token();
        app.db.create_session(&sha256(&token), Utc::now().timestamp() + 3_600, "").unwrap();
        let mut headers = HeaderMap::new();
        headers.insert(header::COOKIE, format!("monitor_session={token}").parse().unwrap());
        assert_eq!(
            theme_config(State(app.clone()), headers, Path("default".into())).await.status(),
            StatusCode::OK
        );
    }

    #[test]
    fn upstream_node_fields_and_billing_redaction_hold() {
        let app = app();
        let tomorrow = (Local::now().date_naive() + chrono::Duration::days(1)).format("%Y-%m-%d").to_string();
        let id = app
            .db
            .create_node(
                &Node {
                    name: "up".into(),
                    public: true,
                    tag: "edge;10G".into(),
                    traffic_mode: "max".into(),
                    expires_at: Some(tomorrow),
                    ..Default::default()
                },
                "tok-up",
            )
            .unwrap();
        app.db.accumulate(id, "b1", Some((0, 0))).unwrap();
        app.db.accumulate(id, "b1", Some((100, 400))).unwrap();

        // Public billing off by default: `expires_in` MUST be stripped with `expires_at`.
        let hidden = visible_nodes(&app, false).unwrap();
        assert_eq!(hidden[0]["public_remark"], "edge;10G");
        assert_eq!(hidden[0]["traffic_base"], 1024);
        assert_eq!(hidden[0]["month_used"], 400);
        assert!(hidden[0]["last_seen_ago"].is_null(), "never-seen node reports null last_seen_ago");
        assert!(hidden[0].get("expires_at").is_none());
        assert!(hidden[0].get("expires_in").is_none(), "expires_in must not leak when billing is hidden");

        // When billing is visible (admin or billing_public=on), `expires_in` matches local calendar.
        app.db.set("billing_public", "on").unwrap();
        let shown = visible_nodes(&app, false).unwrap();
        assert_eq!(shown[0]["expires_in"], 1);
    }

    #[test]
    fn nat_nodes_flag_private_interfaces_and_fallback_admin_ips_to_peer() {
        assert!(is_private_ip("10.10.20.23"));
        assert!(is_private_ip("172.22.104.5"));
        assert!(is_private_ip("100.64.0.9"));
        assert!(is_private_ip("fd10::1"));
        assert!(is_private_ip("fe80::1"));
        assert!(!is_private_ip("159.195.171.8"));
        assert!(!is_private_ip("2a0e:97c0::5"));

        let mut nat_node = Node {
            id: 1,
            name: "nceos".into(),
            ip: "159.195.171.8".into(),
            ipv4: "172.22.104.5".into(),
            ipv6: "fd10::1".into(),
            ..Default::default()
        };

        let admin_view = node_view(&nat_node, None, &Traffic::default(), true);
        assert_eq!(admin_view["nat"], json!(true));
        assert_eq!(admin_view["ipv4"], json!("159.195.171.8"));
        assert_eq!(admin_view["ip"], json!("159.195.171.8"));

        // Public view keeps `nat` without leaking any IP field.
        let pub_view = node_view(&nat_node, None, &Traffic::default(), false);
        assert_eq!(pub_view["nat"], json!(true));
        assert!(
            pub_view.get("ip").is_none() && pub_view.get("ipv4").is_none() && pub_view.get("ipv6").is_none()
        );

        // IPv6 peer fallback for ULA interface.
        nat_node.ip = "2a0e:97c0::9".into();
        let v6_view = node_view(&nat_node, None, &Traffic::default(), true);
        assert_eq!(v6_view["ipv6"], json!("2a0e:97c0::9"));
    }

    #[tokio::test]
    async fn once_preserves_optional_expiry_and_supports_four_and_five_year_cycles() {
        let app = std::sync::Arc::new(app());
        let made = create_node(
            Admin,
            State(app.clone()),
            domain_headers(),
            Ok(Json(
                serde_json::from_value(json!({
                    "name": "buyout",
                    "billing_cycle": "once",
                    "expires_at": "2031-07-27",
                    "auto_renew": true
                }))
                .unwrap(),
            )),
        )
        .await;
        assert_eq!(made.status(), StatusCode::OK);
        let found = app.db.nodes().unwrap().into_iter().find(|n| n.name == "buyout").unwrap();
        assert_eq!(found.billing_cycle, "once");
        assert_eq!(found.expires_at.as_deref(), Some("2031-07-27"));
        assert!(!found.auto_renew, "once never auto-renews");

        for cycle in ["quadrennial", "quinquennial"] {
            let res = update_node(
                Admin,
                State(app.clone()),
                Path(found.id),
                Ok(Json(serde_json::from_value(json!({ "billing_cycle": cycle })).unwrap())),
            )
            .await;
            assert_eq!(res.status(), StatusCode::OK, "cycle {cycle} must be accepted");
        }
    }

    #[tokio::test]
    async fn nodes_endpoint_serves_cached_gzip_and_matches_plain_json() {
        use std::io::Read;
        let app = std::sync::Arc::new(app());
        node(&app, "gz-node", true);
        invalidate_snapshot(&app);

        let plain_res = nodes(State(app.clone()), HeaderMap::new()).await;
        assert_eq!(plain_res.status(), StatusCode::OK);
        assert!(plain_res.headers().get(axum::http::header::CONTENT_ENCODING).is_none());
        let plain_body = axum::body::to_bytes(plain_res.into_body(), usize::MAX).await.unwrap();

        let mut hdrs = HeaderMap::new();
        hdrs.insert(axum::http::header::ACCEPT_ENCODING, "br, gzip, deflate".parse().unwrap());
        let gz_res = nodes(State(app.clone()), hdrs).await;
        assert_eq!(gz_res.status(), StatusCode::OK);
        assert_eq!(
            gz_res.headers().get(axum::http::header::CONTENT_ENCODING).and_then(|v| v.to_str().ok()),
            Some("gzip")
        );
        let gz_body = axum::body::to_bytes(gz_res.into_body(), usize::MAX).await.unwrap();
        let mut dec = flate2::read::GzDecoder::new(&gz_body[..]);
        let mut unpacked = Vec::new();
        dec.read_to_end(&mut unpacked).unwrap();
        assert_eq!(unpacked, plain_body.as_ref());
    }

    #[tokio::test]
    async fn live_hub_emits_v2_full_then_delta_and_resyncs_on_invalidate() {
        use std::io::Read;
        let app = std::sync::Arc::new(app());
        let id = node(&app, "delta-node", true);
        app.db.accumulate(id, "b1", Some((100, 200))).unwrap();
        app.agents.write().unwrap().insert(
            id,
            crate::agent_ws::Agent {
                tx: tokio::sync::mpsc::channel(1).0,
                metrics: json!({
                    "cpu": 12.5, "mem_total": 4096, "mem_used": 1024,
                    "swap_total": 0, "swap_used": 0, "disk_total": 8192, "disk_used": 2048,
                    "net_rx": 100, "net_tx": 50, "uptime": 60,
                    "load": [0.1, 0.2, 0.3], "tcp": 2, "udp": 1, "procs": 40
                }),
                last_seen: 1_700_000_000,
                session: 1,
            },
        );
        let f1 = app.live.publish_tick(&app, false, false);
        assert!(f1.v2_delta_raw.is_none(), "first tick has no prior state");
        let full_v2: Value = serde_json::from_slice(f1.full.v2_full_raw.as_bytes()).unwrap();
        assert_eq!(full_v2["type"], "full");
        assert_eq!(full_v2["v"], 2);

        // Next tick with updated report produces a compact delta frame + gzip matching raw.
        app.db.accumulate(id, "b1", Some((600, 450))).unwrap();
        app.agents.write().unwrap().get_mut(&id).unwrap().metrics["cpu"] = json!(33.4);
        let f2 = app.live.publish_tick(&app, false, false);
        let d_raw = f2.v2_delta_raw.as_ref().expect("second tick must emit delta");
        let d_gz = f2.v2_delta_gzip.as_ref().expect("second tick must emit gzip delta");
        let mut unpacked = Vec::new();
        flate2::read::GzDecoder::new(&d_gz[..]).read_to_end(&mut unpacked).unwrap();
        assert_eq!(unpacked, d_raw.as_bytes());
        let delta: Value = serde_json::from_slice(d_raw.as_bytes()).unwrap();
        assert_eq!(delta["type"], "delta");
        assert_eq!(delta["base"], f1.full.seq);
        assert_eq!(delta["seq"], f2.full.seq);
        assert_eq!(delta["u"][0][0], id);
        assert_eq!(delta["u"][0][3], 500);
        assert_eq!(delta["u"][0][4], 250);
        assert_eq!(delta["u"][0][5], 334);

        // An idle tick with no changes still emits a tiny `u: []` delta so
        // `base -> seq` stays strictly contiguous across quiet periods.
        let f_idle = app.live.publish_tick(&app, false, false);
        let idle_raw = f_idle.v2_delta_raw.as_ref().expect("idle tick emits empty delta");
        let idle: Value = serde_json::from_slice(idle_raw.as_bytes()).unwrap();
        assert_eq!(idle["base"], f2.full.seq);
        assert_eq!(idle["u"], json!([]));

        // Catalog invalidation forces the next tick to fall back to a full frame.
        invalidate_snapshot(&app);
        let f3 = app.live.publish_tick(&app, false, false);
        assert!(f3.v2_delta_raw.is_none(), "catalog change must force full resync");
        assert!(f3.full.rev > f_idle.full.rev);
    }
}
