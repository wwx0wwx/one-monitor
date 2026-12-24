//! The agent side of the hub: one WebSocket per node carrying JSON-RPC 2.0
//! notifications. A single long-lived connection on which either end may speak
//! first, with self-describing frames readable via curl or a browser console.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use anyhow::Result;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{ConnectInfo, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use chrono::Utc;
use serde::Deserialize;
use serde_json::json;
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

use crate::auth::{client_ip, trust_cf_ip};
use crate::{App, Shared};

/// How often a quiet agent is probed, and how long the hub waits for any frame
/// before abandoning the connection.
const HEARTBEAT: Duration = Duration::from_secs(30);
const SILENCE: Duration = Duration::from_secs(120);

/// Distinguishes one agent session on a node from the next. A connection can
/// remain nominally open for up to SILENCE, long enough for the agent to have
/// given up and reconnected; without this tag a late teardown would remove the
/// live session that replaced it.
static SESSION: AtomicU64 = AtomicU64::new(0);

/// One connected agent. Held in memory only, and rebuilt within one report
/// interval of a hub restart.
///
/// A single map, because "the node is online" and "the node has current figures"
/// are the same fact. Split across two, they required manual synchronisation at
/// every call site and diverged: the connection was recorded at the handshake
/// and the metrics at the first report, so a node that had connected but not yet
/// reported appeared offline for a whole `--interval`.
#[derive(Debug)]
pub struct Agent {
    /// Distinguishes one session on a node from the next; see [`release`].
    pub session: u64,
    /// Outbound channel, used to push probe assignments.
    pub tx: mpsc::Sender<String>,
    /// The latest report, or `Null` between connecting and the first one.
    pub metrics: serde_json::Value,
    pub last_seen: i64,
}

impl Agent {
    pub fn new(session: u64, tx: mpsc::Sender<String>) -> Self {
        Self { session, tx, metrics: serde_json::Value::Null, last_seen: 0 }
    }
}

/// Maximum silent gap across which a reconnecting agent seamlessly continues
/// accumulating into its current minute window rather than flushing the old
/// bucket and resetting its rate mark.
const CONTINUOUS_GAP: Duration = Duration::from_secs(90);

/// Per-node minute aggregation state kept across transient disconnects.
///
/// Decoupling this from [`Agent`] ensures a brief reconnect neither discards
/// pre-disconnect samples collected during the current minute nor skips writing
/// a history row when the disconnect straddles a minute boundary.
#[derive(Debug)]
pub struct MinuteState {
    /// Wall-clock minute (`ts / 60`) already written to `metric`, or the
    /// minute in which the node first started reporting since hub startup.
    pub last_minute: i64,
    /// Wall-clock minute (`ts / 60`) of the samples currently buffered in
    /// `minute`, or `None` when no samples are buffered yet.
    bucket_minute: Option<i64>,
    /// Start of this sampling interval and the actual bytes observed since
    /// then. Corrections to the billing totals never enter these counters.
    /// An `Instant` rather than the wall clock the stamp comes from, because this
    /// is a duration. NTP stepping the clock backwards -- a fresh boot correcting
    /// itself, a restored snapshot -- makes a wall-clock difference negative, and
    /// the `.max(1)` guarding the division would then divide a whole minute of
    /// bytes by one second. The agent computes the same quantity against
    /// `std::time::Instant` for the same reason.
    pub mark: Option<(Instant, i64, i64)>,
    /// Monotonic instant of the last sample folded into `minute`.
    last_tick: Option<Instant>,
    /// Last valid metrics payload folded into `minute`, used as the template
    /// when flushing a completed bucket after a disconnect.
    last_metrics: serde_json::Value,
    /// Running mean of the minute in progress.
    minute: Minute,
}

impl MinuteState {
    fn new(minute: i64) -> Self {
        Self {
            last_minute: minute,
            bucket_minute: None,
            mark: None,
            last_tick: None,
            last_metrics: serde_json::Value::Null,
            minute: Minute::default(),
        }
    }

    fn build_row(&self, mut template: serde_json::Value, end_tick: Instant) -> serde_json::Value {
        self.minute.write_into(&mut template);
        if let (Some((since, rx, tx)), Some(obj)) = (self.mark, template.as_object_mut()) {
            let elapsed = end_tick.saturating_duration_since(since).as_secs().max(1) as i64;
            obj.insert("net_rx".into(), json!(rx / elapsed));
            obj.insert("net_tx".into(), json!(tx / elapsed));
        }
        template
    }
}

/// Fields a history row carries as the mean of its minute rather than the single
/// reading that landed on the boundary. A 30-second spike between two samples is
/// real load that a point sample would report as idle.
///
/// `load` is absent because no history row carries it: it is a live figure read
/// from the report. `net_rx` and `net_tx` are absent because [`report`] fills
/// them from the accumulator, which is exact.
const MEAN_FLOAT: [&str; 1] = ["cpu"];
const MEAN_INT: [&str; 6] = ["mem_used", "swap_used", "disk_used", "tcp", "udp", "procs"];

/// Running sums for the minute in progress, one slot per averaged field.
#[derive(Debug, Default)]
struct Minute {
    sums: [f64; MEAN_FLOAT.len() + MEAN_INT.len()],
    reports: f64,
}

impl Minute {
    fn add(&mut self, metrics: &serde_json::Value) {
        for (slot, key) in MEAN_FLOAT.iter().chain(&MEAN_INT).enumerate() {
            self.sums[slot] += metrics.get(key).and_then(|v| v.as_f64()).unwrap_or(0.0);
        }
        self.reports += 1.0;
    }

    /// Replaces each averaged field with the mean of the reports folded in so
    /// far, keeping integers integral: `insert_metric` reads them with `as_i64`,
    /// which returns nothing for a value carrying a fraction.
    fn write_into(&self, row: &mut serde_json::Value) {
        let Some(obj) = row.as_object_mut() else { return };
        if self.reports == 0.0 {
            return;
        }
        for (slot, key) in MEAN_FLOAT.iter().chain(&MEAN_INT).enumerate() {
            if !obj.contains_key(*key) {
                continue;
            }
            let mean = self.sums[slot] / self.reports;
            let mean = if slot < MEAN_FLOAT.len() { json!(mean) } else { json!(mean.round() as i64) };
            obj.insert((*key).to_owned(), mean);
        }
    }
}

#[derive(Deserialize)]
struct Rpc {
    method: String,
    #[serde(default)]
    params: serde_json::Value,
}

pub async fn handler(
    State(app): State<Shared>,
    ConnectInfo(peer): ConnectInfo<std::net::SocketAddr>,
    headers: HeaderMap,
    upgrade: WebSocketUpgrade,
) -> Response {
    let Some(token) = bearer(&headers) else {
        return (StatusCode::UNAUTHORIZED, "missing token").into_response();
    };
    let Ok(Some(node_id)) = app.db.node_by_token(token) else {
        // The same response whether the token is malformed or merely unknown.
        return (StatusCode::UNAUTHORIZED, "invalid token").into_response();
    };
    let ip = client_ip(
        trust_cf_ip(&app),
        crate::auth::trust_private_xff(&app),
        &crate::auth::trusted_proxies(&app),
        &headers,
        peer.ip(),
    )
    .to_string();

    upgrade.read_buffer_size(crate::api::SOCKET_BUFFER).max_message_size(crate::api::MAX_FRAME).on_upgrade(
        move |socket| async move {
            if let Err(e) = serve(app, node_id, ip, socket).await {
                debug!("node {node_id} disconnected: {e:#}");
            }
        },
    )
}

/// Extracts the node token from `Authorization: Bearer <token>`.
pub(crate) fn bearer(headers: &HeaderMap) -> Option<&str> {
    headers.get("authorization")?.to_str().ok()?.strip_prefix("Bearer ").filter(|t| !t.is_empty())
}

struct OnlineSession<'a> {
    app: &'a App,
    node_id: i64,
    session: u64,
}

impl Drop for OnlineSession<'_> {
    fn drop(&mut self) {
        if release(self.app, self.node_id, self.session).is_some() {
            info!("node {} went offline", self.node_id);
        }
    }
}

async fn write(socket: &mut WebSocket, message: Message) -> Result<()> {
    tokio::time::timeout(HEARTBEAT, socket.send(message)).await??;
    Ok(())
}

async fn install_session(
    app: &App,
    node_id: i64,
    session: u64,
    tx: mpsc::Sender<String>,
    gate: &tokio::sync::Mutex<()>,
) {
    let _node = gate.lock().await;
    app.agents.write().unwrap_or_else(|e| e.into_inner()).insert(node_id, Agent::new(session, tx));
}

async fn handle_text(
    app: &Shared,
    node_id: i64,
    session: u64,
    ip: &str,
    text: String,
    gate: &tokio::sync::Mutex<()>,
) -> Result<bool> {
    let _node = gate.lock().await;
    if !current(app, node_id, session) {
        debug!("node {node_id}: dropped a frame from a replaced connection");
        return Ok(false);
    }
    let rpc: Rpc = serde_json::from_str(&text)?;
    match rpc.method.as_str() {
        // `hello` writes static node metadata into SQLite -> keep off runtime threads.
        "hello" => {
            let _slot = app.agent_db_gate.acquire().await.expect("agent db gate open");
            let (app2, ip2, params) = (app.clone(), ip.to_owned(), rpc.params);
            let need_geo = tokio::task::spawn_blocking(move || {
                let res = app2.db.save_facts(node_id, &params, &ip2)?;
                crate::api::invalidate_snapshot(&app2);
                anyhow::Ok(res)
            })
            .await??;
            Ok(need_geo)
        }
        // `report` and `ping.result` update in-memory telemetry buffers only
        // (zero SQLite disk I/O or blocking pool contention on the hot path).
        "report" => {
            report(app, node_id, session, rpc.params)?;
            Ok(false)
        }
        "ping.result" => {
            record_ping_result(app, node_id, &rpc.params)?;
            Ok(false)
        }
        other => {
            debug!("node {node_id} sent unknown method {other}");
            Ok(false)
        }
    }
}

async fn serve(app: Shared, node_id: i64, ip: String, mut socket: WebSocket) -> Result<()> {
    let (tx, mut rx) = mpsc::channel::<String>(16);
    let session = SESSION.fetch_add(1, Ordering::Relaxed);
    let gate = app.node_gate(node_id);
    // Online from the handshake rather than the first report: a panel reporting
    // otherwise for a whole interval would describe the hub's bookkeeping rather
    // than the machine. Serialized under `gate` so any in-flight report from a
    // previous connection finishes before this session takes over.
    install_session(&app, node_id, session, tx, &gate).await;
    let _online = OnlineSession { app: &app, node_id, session };
    info!("node {node_id} connected from {ip}");

    let outcome = run_session(&app, node_id, session, &ip, &gate, &mut socket, &mut rx).await;
    let _node = gate.lock().await;
    if let Some(seen) = release(&app, node_id, session) {
        info!("node {node_id} went offline");
        if seen > 0 {
            if let Err(e) = app.db.touch_seen(node_id, seen) {
                warn!("node {node_id}: recording last_seen on disconnect failed: {e:#}");
            }
        }
    }
    outcome
}

async fn run_session(
    app: &Shared,
    node_id: i64,
    session: u64,
    ip: &str,
    gate: &tokio::sync::Mutex<()>,
    socket: &mut WebSocket,
    rx: &mut mpsc::Receiver<String>,
) -> Result<()> {
    // Send the probe list before the first report arrives.
    write(socket, Message::Text(ping_tasks_message(app, node_id).into())).await?;

    let mut heartbeat = tokio::time::interval(HEARTBEAT);
    heartbeat.tick().await; // The first tick completes immediately.
    let mut last_frame = Instant::now();
    let shutdown = app.shutdown.clone();

    loop {
        tokio::select! {
            biased;
            _ = crate::wait_shutdown(shutdown.clone()) => break Ok(()),
            outbound = rx.recv() => match outbound {
                Some(text) => write(socket, Message::Text(text.into())).await?,
                None => break Ok(()),
            },
            // A machine that leaves the network without closing its socket would
            // leave this receive pending until the kernel abandons the TCP session
            // hours later, with the node reading online and its metrics frozen. A
            // ping every HEARTBEAT proves the path in both directions; any frame
            // in return, the pong included, counts as a sign of life.
            _ = heartbeat.tick() => {
                let quiet = last_frame.elapsed();
                if quiet > SILENCE {
                    break Err(anyhow::anyhow!("silent for {}s", quiet.as_secs()));
                }
                write(socket, Message::Ping(Vec::new().into())).await?;
            }
            inbound = socket.recv() => {
                last_frame = Instant::now();
                match inbound {
                // Every report contends for the single database connection, which
                // a restore or vacuum can hold for seconds. Running under
                // `handle_text` serializes per-node handovers and bounds the
                // blocking pool so bursts of hundreds of nodes never starve the
                // runtime or explode thread counts.
                Some(Ok(Message::Text(text))) =>
                    match handle_text(app, node_id, session, ip, text.to_string(), gate).await {
                    Ok(true) => locate(app.clone(), node_id, ip.to_owned()),
                    Ok(false) => {}
                    Err(e) => warn!("node {node_id} sent an unusable message: {e:#}"),
                },
                Some(Ok(Message::Close(_))) | None => break Ok(()),
                Some(Ok(_)) => {}
                Some(Err(e)) => break Err(e.into()),
                }
            }
        }
    }
}

/// Drops a node's connection state, but only while `session` is still the one
/// holding it. Returns its last live `last_seen` timestamp when released.
///
/// A teardown can arrive up to SILENCE after the agent gave up, by which time a
/// reconnect may have installed a newer session under the same node id; clearing
/// that one would mark a node offline while it is reporting normally.
fn release(app: &App, node_id: i64, session: u64) -> Option<i64> {
    let mut agents = app.agents.write().unwrap_or_else(|e| e.into_inner());
    if !agents.get(&node_id).is_some_and(|a| a.session == session) {
        return None;
    }
    agents.remove(&node_id).map(|a| a.last_seen)
}

/// Flushes completed minute buckets for nodes that went offline and stayed
/// disconnected past the minute boundary, so their final partial minute is not
/// lost when they stay offline.
pub fn flush_idle_minutes(app: &App, now: i64) {
    let current_minute = now / 60;
    let online: std::collections::HashSet<i64> =
        app.agents.read().unwrap_or_else(|e| e.into_inner()).keys().copied().collect();
    let mut to_write: Vec<(i64, i64, serde_json::Value)> = Vec::new();
    {
        let mut minutes = app.minutes.lock().unwrap_or_else(|e| e.into_inner());
        for (&node_id, state) in minutes.iter_mut() {
            if online.contains(&node_id) || state.minute.reports == 0.0 {
                continue;
            }
            let Some(bucket) = state.bucket_minute else { continue };
            if bucket >= current_minute {
                continue;
            }
            // Wait briefly after the last sample so a fast reconnect owns its
            // own minute rollover without racing this background sweep.
            if state.last_tick.is_some_and(|t| t.elapsed() < Duration::from_secs(15)) {
                continue;
            }
            let stamp_minute = (bucket + 1).max(state.last_minute + 1);
            let end_tick = state.last_tick.unwrap_or_else(Instant::now);
            let row = state.build_row(state.last_metrics.clone(), end_tick);
            state.last_minute = stamp_minute;
            state.bucket_minute = None;
            state.minute = Minute::default();
            state.mark = None;
            state.last_tick = None;
            to_write.push((node_id, stamp_minute * 60, row));
        }
    }
    for (node_id, ts, row) in to_write {
        if let Err(e) = app.db.insert_metric(node_id, ts, &row) {
            warn!("node {node_id}: flushing idle minute metric failed: {e:#}");
        }
    }
}

/// Whether `session` is still the connection the map holds for `node`.
fn current(app: &App, node_id: i64, session: u64) -> bool {
    app.agents.read().unwrap_or_else(|e| e.into_inner()).get(&node_id).is_some_and(|a| a.session == session)
}

/// Handles one inbound frame and reports whether the node is now owed a country
/// lookup. The lookup itself is an outbound request and happens off this path;
/// see `locate`.
///
/// The session fence is the read-side twin of `release`: a connection the map
/// has replaced may run on for as long as its socket lasts -- up to SILENCE --
/// and a frame it delivers late carries counters older than the ones its
/// successor has already booked. `accumulate` cannot tell that shrinking
/// reading from a genuinely vanished interface, and realigns its baseline to
/// the stale figure, so the successor's next report bills the overlap twice.
/// Nothing a replaced connection says is worth more than what the live one
/// reports a second later, so none of it is parsed at all.
fn record_ping_result(app: &App, node_id: i64, params: &serde_json::Value) -> Result<()> {
    let task_id = params.get("task_id").and_then(|v| v.as_i64()).unwrap_or(0);
    let latency = if params.get("skipped").and_then(|v| v.as_bool()) == Some(true) {
        Some(crate::db::SKIPPED_PROBE)
    } else {
        params.get("latency_ms").and_then(|v| v.as_i64()).map(|ms| ms.max(-1))
    };
    if let (true, Some(latency)) = (task_id > 0, latency) {
        app.db.insert_ping(node_id, task_id, Utc::now().timestamp(), latency)?;
    }
    Ok(())
}

#[cfg(test)]
fn dispatch(app: &App, node_id: i64, session: u64, ip: &str, text: &str) -> Result<bool> {
    if !current(app, node_id, session) {
        debug!("node {node_id}: dropped a frame from a replaced connection");
        return Ok(false);
    }
    let rpc: Rpc = serde_json::from_str(text)?;
    match rpc.method.as_str() {
        "hello" => {
            let need = app.db.save_facts(node_id, &rpc.params, ip)?;
            crate::api::invalidate_snapshot(app);
            return Ok(need);
        }
        "report" => report(app, node_id, session, rpc.params)?,
        "ping.result" => record_ping_result(app, node_id, &rpc.params)?,
        other => debug!("node {node_id} sent unknown method {other}"),
    }
    Ok(false)
}

/// Minimum interval between GeoIP lookups for the same node.
///
/// A failed lookup leaves the country column empty, so `save_facts` continues to
/// report the node as owed one; without this gate an agent reconnecting every few
/// seconds -- a poor link, or two machines sharing a token -- would issue one
/// outbound request per reconnect indefinitely. Keying on the address cannot
/// cover the second case: the two machines connect from different addresses, so
/// every reconnect reads as a new question and the gate never closes. Only the
/// time is recorded. The cost is that a node genuinely changing address within
/// the hour waits for its next hello to acquire a badge, and an empty column is
/// already a permitted state.
/// Minimum interval between GeoIP lookups for the same node.
///
/// Slightly shorter than the 60-minute housekeeping pass so any node whose
/// initial lookup failed (e.g. HTTP 429 during a mass reconnect) is eligible to
/// self-heal on the very next hourly sweep even while its WebSocket stays up.
const LOCATE_RETRY: Duration = Duration::from_secs(3_000);

/// Retries country resolution for any node that has a public connection IP but
/// still lacks a country badge (e.g. after a transient rate limit or outage),
/// so persistently connected agents self-heal without needing to reconnect.
pub fn retry_missing_countries(app: &Shared) {
    let Ok(nodes) = app.db.nodes() else { return };
    for node in nodes {
        if node.country.is_empty() && !node.ip.is_empty() && !crate::api::is_private_ip(&node.ip) {
            locate(app.clone(), node.id, node.ip);
        }
    }
}

/// Resolves the address a node connects from to a country.
///
/// The answer comes from a third party (or a local .mmdb) and appears on the
/// public page, so only two ASCII letters are ever stored. Online `ipinfo.io`
/// calls are cached per IP, paced globally to avoid 429 storms on mass
/// reconnects, and backed off exponentially when rate-limited.
fn locate(app: Shared, node_id: i64, ip: String) {
    if ip.is_empty() || crate::api::is_private_ip(&ip) {
        return;
    }
    let mut asked = app.geo_asked.lock().unwrap_or_else(|e| e.into_inner());
    if asked.get(&node_id).is_some_and(|at| at.elapsed() < LOCATE_RETRY) {
        return;
    }
    asked.insert(node_id, Instant::now());
    drop(asked);

    tokio::spawn(async move {
        // A local provider answers without a request; ipinfo stays online. A
        // local provider without its database or with an unmapped address stops
        // here (`Miss`) and never falls back to ipinfo.io.
        let source = crate::geo::provider(&app);
        let cc = match crate::geo::lookup(&app, &ip) {
            crate::geo::Lookup::Found(cc) => cc,
            crate::geo::Lookup::Miss => return debug!("node {node_id}: local GeoIP missed {ip}"),
            crate::geo::Lookup::Online => {
                if let Some(hit) = app.geo_online.cached(&ip) {
                    hit
                } else {
                    if !app.geo_online.acquire_slot(&app.shutdown).await {
                        return debug!(
                            "node {node_id}: deferred GeoIP lookup for {ip} (cooldown or shutdown)"
                        );
                    }
                    // Another queued lookup for the same egress IP may have populated the cache while waiting.
                    if let Some(hit) = app.geo_online.cached(&ip) {
                        hit
                    } else {
                        let url = format!("https://ipinfo.io/{ip}/country");
                        match app.http.get(&url).send().await {
                            Ok(res) if res.status() == StatusCode::TOO_MANY_REQUESTS => {
                                app.geo_online.record_rate_limited(&ip).await;
                                return;
                            }
                            Ok(res) => match res.error_for_status() {
                                Ok(ok) => match ok.text().await {
                                    Ok(body) => {
                                        app.geo_online.record_success().await;
                                        let code = body.trim().to_ascii_uppercase();
                                        if code.len() == 2 && code.bytes().all(|b| b.is_ascii_uppercase()) {
                                            app.geo_online.remember(&ip, &code);
                                        }
                                        code
                                    }
                                    Err(e) => {
                                        warn!("node {node_id}: reading GeoIP ipinfo response for {ip} failed: {e:#}");
                                        return;
                                    }
                                },
                                Err(e) => {
                                    warn!("node {node_id}: GeoIP ipinfo lookup for {ip} failed: {e:#}");
                                    return;
                                }
                            },
                            Err(e) => {
                                warn!("node {node_id}: GeoIP ipinfo request for {ip} failed: {e:#}");
                                return;
                            }
                        }
                    }
                }
            }
        };
        if source != crate::geo::provider(&app) {
            return;
        }
        if cc.len() != 2 || !cc.bytes().all(|b| b.is_ascii_uppercase()) {
            return debug!("node {node_id}: {ip} resolved to no country");
        }
        if let Err(e) = app.db.set_country(node_id, &cc, &ip) {
            warn!("node {node_id}: storing country {cc} failed: {e:#}");
        } else {
            crate::api::invalidate_snapshot(&app);
        }
    });
}

/// Figures the hub folds into a report on the way out. They never arrive from an
/// agent and are therefore not part of the contract one must meet.
const INJECTED: [&str; 4] = ["total_rx", "total_tx", "month_rx", "month_tx"];

/// Everything an agent must send, derived from the public view rather than
/// restated a third time: this list, `api::PUBLIC_METRICS` and the check below
/// must agree, and only one of them is an independent fact.
///
/// The measure is what the hub depends on, not what it stores. `uptime`,
/// `mem_total`, `swap_total` and `disk_total` never reach the `metric` table but
/// go straight to the browser, and the default theme blanks a node's entire live
/// view when one is absent. Derived from the stored columns instead, this list
/// left those four uncovered, so an agent renaming one blanked every card on the
/// page with nothing in any log to explain it.
///
/// Hub and agent ship as two binaries from two repositories, and every reader
/// here ends in `unwrap_or(0)`: a field the agent renames does not fail, it
/// records zero until someone examines that chart.
fn report_fields() -> impl Iterator<Item = &'static str> {
    ["boot_id", "net_rx_total", "net_tx_total"]
        .into_iter()
        .chain(crate::api::PUBLIC_METRICS.iter().copied().filter(|k| !INJECTED.contains(k)))
}

/// Those carrying a plain number. `boot_id` is a string and `load` an array of
/// three; each is checked separately.
fn numeric_fields() -> impl Iterator<Item = &'static str> {
    report_fields().filter(|k| !matches!(*k, "boot_id" | "load"))
}

/// Reports, once per connection, when a report omits fields the hub depends on.
/// A version number cannot serve here: an agent that renames a field carries a
/// higher version, not a lower one.
fn check_contract(node_id: i64, metrics: &serde_json::Value) {
    let missing: Vec<&str> = report_fields().filter(|k| metrics.get(k).is_none()).collect();
    if !missing.is_empty() {
        warn!("node {node_id} reports without {missing:?}: those columns will read zero and the default theme will void this node's live view, so this agent and this hub are out of step");
    }
}

fn report(app: &App, node_id: i64, session: u64, mut metrics: serde_json::Value) -> Result<()> {
    // Missing fields remain compatible with older agents, while malformed values
    // must not become a live frame that can crash a browser. Counter validation
    // is separate: a missing or null kernel reading must not alter its
    // baseline.
    let number = |v: &serde_json::Value| v.as_f64().is_some_and(|n| n.is_finite() && n >= 0.0);
    anyhow::ensure!(metrics.is_object(), "report must be an object");
    for key in numeric_fields() {
        anyhow::ensure!(metrics.get(key).is_none_or(number), "invalid report field {key}");
    }
    if let Some(load) = metrics.get("load") {
        anyhow::ensure!(
            load.as_array().is_some_and(|v| v.len() == 3 && v.iter().all(number)),
            "invalid load"
        );
    }
    let now = Utc::now().timestamp();
    // Read once, alongside the wall clock: the stamp is a point in time taken
    // from `now`, while the rate below is a duration taken from this.
    let tick = Instant::now();
    // A placeholder rather than the empty string, which `accumulate` reads as
    // the absence of a baseline. An agent sending no boot_id -- an older build,
    // or a host without the file -- would otherwise realign on every report and
    // never book a byte.
    let boot_id = metrics.get("boot_id").and_then(|v| v.as_str()).filter(|b| !b.is_empty()).unwrap_or("-");
    // No reading is not a reading of zero; see `accumulate`. Anything that is
    // not a non-negative i64 is likewise no reading -- a u64 beyond the signed
    // range, a float, or a negative value. Negatives are rejected above and must
    // not survive here either: `accumulate` stores whatever it receives as the
    // next baseline, and a negative baseline would make the following report's
    // delta the counter plus its magnitude.
    let counter = |k: &str| metrics.get(k).and_then(|v| v.as_i64()).filter(|n| *n >= 0);
    let counters = counter("net_rx_total").zip(counter("net_tx_total"));
    let traffic = app.db.accumulate(node_id, boot_id, counters)?;

    // The UI displays the hub's accumulated figures, so they are folded into the
    // live payload while the raw kernel counters remain a wire-protocol detail.
    if let Some(obj) = metrics.as_object_mut() {
        obj.insert("total_rx".into(), json!(traffic.total_rx));
        obj.insert("total_tx".into(), json!(traffic.total_tx));
        obj.insert("month_rx".into(), json!(traffic.month_rx));
        obj.insert("month_tx".into(), json!(traffic.month_tx));
    }

    let minute = now / 60;
    let mut agents = app.agents.write().unwrap_or_else(|e| e.into_inner());
    // Absence means the session was retired mid-flight: the panel rotated the
    // token, or the socket is unwinding. The bytes above remain booked; there is
    // simply no longer a session to attribute them to.
    let Some(entry) = agents.get_mut(&node_id) else { return Ok(()) };
    // The second fence, and the airtight one for the live state below: the map
    // swap and this lookup answer to the same lock, so a mismatch here means a
    // replacement landed between the fence in `dispatch` and the accumulate
    // above -- a microsecond window, against the whole of SILENCE without the
    // first fence. The bytes are booked either way; what must not happen is the
    // stale frame overwriting the successor's metrics, minute accumulator and
    // history mark. Closing the window completely would mean holding this lock
    // across the database write, parking the snapshot readers behind a report
    // queued on the single write connection during a restore -- a frozen public
    // page costs far more than a reconnect landing in a microsecond.
    if entry.session != session {
        debug!("node {node_id}: a replaced connection's report arrived after its successor's");
        return Ok(());
    }
    let first = entry.last_seen == 0;
    if first {
        check_contract(node_id, &metrics);
    }
    entry.metrics = metrics.clone();
    entry.last_seen = now;
    drop(agents);

    // History holds one row per minute; the live view receives every report.
    // Minute state lives outside `Agent` so brief disconnects neither drop
    // mid-minute samples nor miss minute-boundary writes.
    let row = {
        let mut minutes = app.minutes.lock().unwrap_or_else(|e| e.into_inner());
        let state = minutes.entry(node_id).or_insert_with(|| MinuteState::new(minute));
        let long_gap =
            state.last_tick.is_some_and(|prev| tick.saturating_duration_since(prev) > CONTINUOUS_GAP)
                || minute > state.last_minute + 1;
        if long_gap {
            // Node returned after a long absence: flush any buffered pre-outage
            // bucket under its own minute stamp and start a clean rate mark so
            // traffic moved while offline is not plotted as an instant spike.
            let flushed = (state.minute.reports > 0.0).then(|| {
                let stamp_minute = state
                    .bucket_minute
                    .map(|b| (b + 1).max(state.last_minute + 1))
                    .unwrap_or(state.last_minute + 1);
                let end_tick = state.last_tick.unwrap_or(tick);
                (stamp_minute * 60, state.build_row(state.last_metrics.clone(), end_tick))
            });
            state.last_minute = minute;
            state.bucket_minute = Some(minute);
            state.minute = Minute::default();
            state.minute.add(&metrics);
            state.last_metrics = metrics.clone();
            state.mark = Some((tick, 0, 0));
            state.last_tick = Some(tick);
            flushed
        } else {
            let store = minute > state.last_minute;
            state.minute.add(&metrics);
            state.last_metrics = metrics.clone();
            state.last_tick = Some(tick);
            if state.bucket_minute.is_none() {
                state.bucket_minute = Some(minute);
            }
            if let Some((_, rx, tx)) = &mut state.mark {
                *rx = rx.saturating_add(traffic.observed.0);
                *tx = tx.saturating_add(traffic.observed.1);
            } else {
                // The first delta can include time spent disconnected.
                state.mark = Some((tick, 0, 0));
            }
            // The stored row summarises the interval since the previous row rather than
            // the instant it is stamped with: the network rate from the totals this hub
            // observed climb, every other averaged field from the mean of the reports in
            // between. This is what makes the chart integrate to the totals beside it.
            // The live view retains the report as it arrived.
            store.then(|| {
                let row = state.build_row(metrics.clone(), tick);
                state.last_minute = minute;
                state.bucket_minute = None;
                state.mark = Some((tick, 0, 0));
                state.minute = Minute::default();
                (minute * 60, row)
            })
        }
    };

    if let Some((ts, row)) = &row {
        app.db.insert_metric(node_id, *ts, row)?;
    }
    // "Offline since" is read from this column, so a session ending before its
    // first minute boundary must still leave a mark.
    if row.is_some() || first {
        app.db.touch_seen(node_id, now)?;
    }
    Ok(())
}

fn ping_tasks_message(app: &App, node_id: i64) -> String {
    let tasks = app.db.ping_tasks_for(node_id).unwrap_or_default();
    json!({"jsonrpc": "2.0", "method": "ping.tasks", "params": tasks}).to_string()
}

/// Pushes the current probe list to every connected agent, so a panel edit takes
/// effect without waiting for a reconnect.
pub fn push_ping_tasks(app: &App) {
    let connected: Vec<(i64, mpsc::Sender<String>)> = app
        .agents
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .map(|(id, agent)| (*id, agent.tx.clone()))
        .collect();
    for (node_id, sender) in connected {
        // The queue carries only these messages, so a full one indicates an agent
        // that has stopped reading its socket. It is dropped within SILENCE and
        // reconnects onto the current list; what must not happen is the panel
        // reporting a push that never occurred.
        if sender.try_send(ping_tasks_message(app, node_id)).is_err() {
            warn!("node {node_id} is not draining its queue; it gets the new probe list when it reconnects");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{Db, Node, PingTask};

    fn app() -> App {
        App::for_test(Db::open(":memory:").unwrap())
    }

    fn node(app: &App) -> i64 {
        app.db
            .create_node(&Node { name: "n".into(), traffic_reset_day: 1, ..Default::default() }, "tok")
            .unwrap()
    }

    /// A connected agent, the precondition for filing any report: the session
    /// holds the node's live state.
    fn connect(app: &App) -> (i64, mpsc::Receiver<String>) {
        let id = node(app);
        let (tx, rx) = mpsc::channel(4);
        app.agents.write().unwrap().insert(id, Agent::new(1, tx));
        (id, rx)
    }

    #[test]
    fn session_guard_cleans_up_errors_but_preserves_a_replacement() {
        let app = app();
        let (id, _held) = connect(&app);
        let fail = |session| -> Result<()> {
            let _guard = OnlineSession { app: &app, node_id: id, session };
            anyhow::bail!("simulated write failure")
        };
        assert!(fail(0).is_err());
        assert!(current(&app, id, 1));
        assert!(fail(1).is_err());
        assert!(!current(&app, id, 1));
    }

    #[test]
    fn history_ignores_manual_corrections_in_both_directions() {
        let app = app();
        let (id, _held) = connect(&app);
        let sample = |rx| dispatch(&app, id, 1, "ip", &report_json("b", rx, 0)).unwrap();
        sample(1000);
        for (i, amount) in [60i64 << 30, 0].into_iter().enumerate() {
            sample(1000 + 120 * i as i64 + 60);
            app.db
                .set_traffic(id, &crate::db::TrafficPatch { total_rx: Some(amount), ..Default::default() })
                .unwrap();
            {
                let mut minutes = app.minutes.lock().unwrap();
                let state = minutes.get_mut(&id).unwrap();
                state.last_minute -= 1;
                state.mark.as_mut().unwrap().0 = Instant::now() - Duration::from_secs(60);
            }
            sample(1000 + 120 * (i as i64 + 1));
            assert_eq!(app.db.metrics(id, 0, 60).unwrap().last().unwrap()["net_rx"], 2);
        }
    }

    fn report_json(boot: &str, rx: i64, tx: i64) -> String {
        json!({
            "jsonrpc": "2.0", "method": "report",
            "params": {"boot_id": boot, "cpu": 12.5, "load": [0.5, 0.4, 0.3],
                       "mem_used": 100, "net_rx_total": rx, "net_tx_total": tx}
        })
        .to_string()
    }

    #[test]
    fn malformed_reports_leave_the_last_good_frame_and_counters_untouched() {
        let app = app();
        let (id, _held) = connect(&app);
        dispatch(&app, id, 1, "ip", &report_json("boot", 1_000, 500)).unwrap();
        let good = app.agents.read().unwrap()[&id].metrics.clone();
        for bad in [json!({"load":null}), json!({"load":[1,"bad",3]}), json!({"cpu":"bad"}), json!([])] {
            assert!(report(&app, id, 1, bad).is_err());
            assert_eq!(app.agents.read().unwrap()[&id].metrics, good);
        }
        dispatch(&app, id, 1, "ip", &report_json("boot", 2_000, 600)).unwrap();
        assert_eq!(app.db.all_traffic()[&id].total_rx, 1_000);
    }

    /// The lifetime total must never decrease, and must never book bytes nobody
    /// moved. The two figures behind it arrive from another repository's binary
    /// and are the only report fields that mutate state outliving the
    /// connection.
    #[test]
    fn a_hostile_counter_can_neither_inflate_the_total_nor_wrap_it() {
        let app = app();
        let (id, _held) = connect(&app);
        let total = || app.db.all_traffic()[&id].total_rx;

        // Both counters, always: `report` pairs them, so omitting one makes the
        // pair unreadable and every assertion below pass for that reason rather
        // than the one under test.
        let send = |boot: &str, rx: serde_json::Value| {
            report(&app, id, 1, json!({"boot_id": boot, "net_rx_total": rx, "net_tx_total": 0}))
        };

        // A negative reading is rejected and, critically, does not survive as the
        // baseline the next report subtracts from, which would make that report's
        // delta its own value plus 5 GB.
        assert!(send("b", json!(-5_000_000_000i64)).is_err());
        send("b", json!(1_000)).unwrap();
        assert_eq!(total(), 0, "a node that moved nothing books nothing");

        // Nor does a u64 beyond the signed range, which `as_i64` cannot read: no
        // reading, so the baseline is unchanged.
        send("b", json!(u64::MAX)).unwrap();
        send("b", json!(2_000)).unwrap();
        assert_eq!(total(), 1_000, "only the 1 000 bytes this hub watched climb");

        // The total saturates rather than wrapping. A plain `+=` would wrap to
        // i64::MIN in release builds, where overflow checks are disabled,
        // producing a lifetime figure that has decreased.
        app.db
            .set_traffic(id, &crate::db::TrafficPatch { total_rx: Some(i64::MAX - 10), ..Default::default() })
            .unwrap();
        send("c", json!(0)).unwrap();
        send("c", json!(i64::MAX)).unwrap();
        assert_eq!(total(), i64::MAX, "the total clamps; it never goes backwards");
    }

    /// The contract check is what makes a cross-repository rename visible.
    /// Derived from the columns the hub stores, it missed four fields that never
    /// reach the `metric` table but do reach the browser; the default theme
    /// blanks a node's entire live view if one is absent, so the drift surfaced
    /// as empty cards and no log output.
    #[test]
    fn the_contract_covers_every_field_the_browser_needs_not_just_the_stored_ones() {
        let fields: Vec<&str> = report_fields().collect();
        for needed in ["uptime", "mem_total", "swap_total", "disk_total"] {
            assert!(fields.contains(&needed), "{needed} reaches the theme, so a rename has to warn");
        }
        // boot_id and the two kernel counters extend the contract beyond the
        // public view; the four the hub folds in are not the agent's
        // responsibility.
        for injected in INJECTED {
            assert!(!fields.contains(&injected), "{injected} is the hub's own, not part of the contract");
        }
        assert!(fields.contains(&"boot_id") && fields.contains(&"net_rx_total"));
        // The numeric list is the same list minus the two that are not plain
        // numbers, so neither can drift from the other.
        let numeric: Vec<&str> = numeric_fields().collect();
        assert_eq!(numeric.len(), fields.len() - 2);
        assert!(!numeric.contains(&"load") && !numeric.contains(&"boot_id"));
    }

    /// A burst of reports within one minute: each advances the live view and the
    /// running totals, while history takes one row on the minute boundary.
    #[test]
    fn a_burst_of_reports_moves_the_live_view_but_writes_one_history_row() {
        let app = app();
        let (id, _held) = connect(&app);
        let minute = Utc::now().timestamp() / 60 * 60;
        // A session already running when this minute opened: the first report of
        // a new one lands within a minute already accounted for, which is the
        // reconnect case below.
        app.minutes.lock().unwrap().insert(id, MinuteState::new(minute / 60 - 1));

        dispatch(&app, id, 1, "1.2.3.4", &report_json("boot-a", 1_000, 500)).unwrap();
        dispatch(&app, id, 1, "1.2.3.4", &report_json("boot-a", 3_000, 1_500)).unwrap();

        let live = app.agents.read().unwrap();
        let entry = live.get(&id).unwrap();
        assert_eq!(entry.metrics["cpu"], 12.5);
        // The first report establishes the baseline, so only the second counts.
        assert_eq!(entry.metrics["total_rx"], 2_000);
        assert_eq!(entry.metrics["total_tx"], 1_000);
        assert_eq!(entry.metrics["month_rx"], 2_000);
        drop(live);
        assert_eq!(
            app.minutes.lock().unwrap()[&id].last_minute,
            minute / 60,
            "the minute already written is remembered"
        );

        // History rows are keyed by (node, ts), so counting them proves nothing on
        // its own: reports a second apart collapse onto one row with or without
        // the minute gate. The stamp is what demonstrates it.
        let rows = app.db.metrics(id, 0, 60).unwrap();
        assert_eq!(rows.len(), 1, "a minute of reports is one row");
        assert_eq!(rows[0]["ts"], minute, "stamped on the minute, not on the report");
        // Written on the same branch, and the offline badge is measured from it.
        assert!(app.db.node(id).unwrap().unwrap().last_seen >= minute, "last_seen is written too");
    }

    /// A history row describes the minute preceding it rather than the instant it
    /// is stamped with: the network rate from the totals the hub observed climb,
    /// everything else from the mean of the reports in between.
    #[test]
    fn a_history_row_describes_its_whole_minute_not_one_instant() {
        let app = app();
        let (id, _held) = connect(&app);
        let burst = |rx: i64, instant: i64, cpu: f64, mem: i64| {
            json!({"jsonrpc": "2.0", "method": "report",
                   "params": {"boot_id": "boot-a", "net_rx_total": rx, "net_tx_total": 0,
                              // What the agent measured over its own last second.
                              "net_rx": instant, "net_tx": 0, "cpu": cpu, "mem_used": mem}})
            .to_string()
        };

        // Busy for half the minute, then idle. The first reading is also the
        // traffic baseline: nothing is booked until a second arrives.
        dispatch(&app, id, 1, "ip", &burst(1_000, 0, 100.0, 100)).unwrap();
        // Rewind the bookkeeping by a minute so the next report crosses the
        // boundary with a minute of elapsed time behind it. The mark is an
        // `Instant` precisely because a wall-clock difference can be negative when
        // NTP steps the clock; reverting the field to a timestamp fails to
        // compile.
        {
            let mut minutes = app.minutes.lock().unwrap();
            let state = minutes.get_mut(&id).unwrap();
            state.last_minute -= 1;
            state.mark = Some((Instant::now() - Duration::from_secs(60), 0, 0));
        }
        // 60 MB arrived and the machine was busy for half the minute; by the next
        // sample both have ended.
        dispatch(&app, id, 1, "ip", &burst(1_000 + 60_000_000, 0, 0.0, 201)).unwrap();

        let row = &app.db.metrics(id, 0, 60).unwrap()[0];
        assert_eq!(row["net_rx"], 1_000_000, "60 MB over 60 s is 1 MB/s, not the agent's 0");
        assert_eq!(row["cpu"], 50.0, "the mean of the minute, not the idle second it ended on");
        // Integers remain integral: the column is read with as_i64, which returns
        // nothing for the 150.5 the raw mean would produce.
        assert_eq!(row["mem_used"], 151);
        // The live view still shows the instantaneous reading, which is its
        // purpose.
        assert_eq!(app.agents.read().unwrap()[&id].metrics["net_rx"], 0);
    }

    /// A reconnect arrives mid-minute, and that minute's row already holds the
    /// mean of the preceding session. Replacing it with the single sample that
    /// opened the new session would stop the chart integrating to the totals
    /// printed beside it.
    #[test]
    fn a_reconnect_leaves_the_minute_it_lands_in_alone() {
        let app = app();
        let (id, _held) = connect(&app);
        let minute = Utc::now().timestamp() / 60;
        app.minutes.lock().unwrap().insert(id, MinuteState::new(minute - 1));
        dispatch(&app, id, 1, "ip", &report_json("boot-a", 1_000, 500)).unwrap();
        let before = app.db.metrics(id, 0, 60).unwrap();
        assert_eq!(before.len(), 1, "the running session wrote the row for this minute");

        // The socket drops and the agent returns within the same minute.
        let (tx, _rx) = mpsc::channel(4);
        app.agents.write().unwrap().insert(id, Agent::new(2, tx));
        let loud = json!({"jsonrpc": "2.0", "method": "report",
                          "params": {"boot_id": "boot-a", "cpu": 99.0, "net_rx_total": 9_000,
                                     "net_tx_total": 4_500}})
        .to_string();
        dispatch(&app, id, 2, "ip", &loud).unwrap();

        assert_eq!(app.db.metrics(id, 0, 60).unwrap(), before, "the row keeps the minute it described");
        // The bytes are still booked; only the history row is left untouched.
        assert_eq!(app.agents.read().unwrap()[&id].metrics["total_rx"], 8_000);
    }

    /// An agent sending no boot_id -- an older build, or a host without the file
    /// -- still has its traffic accumulated. Reading the empty string as the
    /// absence of a baseline would realign on every report and book nothing
    /// indefinitely, with no outward sign.
    #[test]
    fn traffic_accumulates_for_an_agent_that_sends_no_boot_id() {
        let app = app();
        let (id, _held) = connect(&app);
        let report = |rx: i64| {
            json!({"jsonrpc": "2.0", "method": "report",
                   "params": {"cpu": 1.0, "net_rx_total": rx, "net_tx_total": 0}})
            .to_string()
        };
        dispatch(&app, id, 1, "ip", &report(1_000)).unwrap();
        dispatch(&app, id, 1, "ip", &report(3_000)).unwrap();
        assert_eq!(app.agents.read().unwrap()[&id].metrics["total_rx"], 2_000);

        // A report with no counters books nothing and, crucially, leaves the
        // baseline unchanged so the next one is a delta.
        let blind = json!({"jsonrpc": "2.0", "method": "report", "params": {"cpu": 1.0}}).to_string();
        dispatch(&app, id, 1, "ip", &blind).unwrap();
        dispatch(&app, id, 1, "ip", &report(4_000)).unwrap();
        assert_eq!(
            app.agents.read().unwrap()[&id].metrics["total_rx"],
            3_000,
            "a missing reading must not re-baseline the counter to zero"
        );
    }

    #[test]
    fn hello_stores_the_facts_and_the_observed_address() {
        let app = app();
        let (id, _held) = connect(&app);
        let hello = json!({
            "jsonrpc": "2.0", "method": "hello",
            "params": {"hostname": "vps-1", "os": "Debian 12", "cpu_cores": 4, "mem_total": 2048}
        });
        dispatch(&app, id, 1, "198.51.100.4", &hello.to_string()).unwrap();

        let n = app.db.node(id).unwrap().unwrap();
        assert_eq!(n.hostname, "vps-1");
        assert_eq!(n.cpu_cores, 4);
        assert_eq!(n.ip, "198.51.100.4");
    }

    #[test]
    fn ping_results_are_recorded_and_bad_ones_ignored() {
        let app = app();
        let (id, _held) = connect(&app);
        // Assigned probes: a result is readable only through a node's current
        // assignments.
        let probe = |name: &str| {
            app.db
                .save_ping_task(&PingTask {
                    id: 0,
                    name: name.into(),
                    target: "1.1.1.1:443".into(),
                    interval: 60,
                    nodes: vec![id],
                })
                .unwrap()
        };
        let (one, two) = (probe("one"), probe("two"));
        let result = |task, latency| {
            json!({"jsonrpc": "2.0", "method": "ping.result",
                   "params": {"task_id": task, "latency_ms": latency}})
            .to_string()
        };
        dispatch(&app, id, 1, "ip", &result(one, 42)).unwrap();
        // The rejected results carry task ids of their own: a bare count would be
        // satisfied by the key collapsing them onto a valid row.
        dispatch(&app, id, 1, "ip", &result(two, 15)).unwrap();
        dispatch(&app, id, 1, "ip", &result(0, 42)).unwrap(); // no such task
        dispatch(&app, id, 1, "ip", &result(-1, 42)).unwrap(); // nor this one
                                                               // A frame carrying no reading. Defaulting to -1 would file it as a lost
                                                               // packet, rendering a malformed frame as an outage.
        dispatch(
            &app,
            id,
            1,
            "ip",
            &json!({"jsonrpc": "2.0", "method": "ping.result",
                                         "params": {"task_id": one}})
            .to_string(),
        )
        .unwrap();

        // Sorted rather than indexed: both rows land in the same second and the
        // query orders by timestamp.
        let mut seen: Vec<(i64, i64)> = app
            .db
            .ping_records(id, 0, 60)
            .unwrap()
            .0
            .iter()
            .map(|r| (r["task_id"].as_i64().unwrap(), r["latency"].as_i64().unwrap()))
            .collect();
        seen.sort();
        assert_eq!(seen, vec![(one, 42), (two, 15)], "each real task keeps its own result, and only those");
    }

    #[test]
    fn the_token_is_read_from_the_authorization_header_only() {
        let mut h = HeaderMap::new();
        assert_eq!(bearer(&h), None, "no header means no token");
        h.insert("authorization", "Bearer abc123".parse().unwrap());
        assert_eq!(bearer(&h), Some("abc123"));
        h.insert("authorization", "abc123".parse().unwrap());
        assert_eq!(bearer(&h), None, "a bare value is not a bearer token");
        h.insert("authorization", "Bearer ".parse().unwrap());
        assert_eq!(bearer(&h), None, "an empty token is not accepted");
    }

    /// The pollution this file's session fence exists for: a replaced
    /// connection's late report carries counters older than the ones its
    /// successor already booked. `accumulate` cannot tell that shrinking
    /// reading from a genuinely vanished interface, and would realign the
    /// baseline to the stale figure -- the successor's next report then bills
    /// the overlap twice (1000→1100→late 1050→1200 booked 250 where the
    /// machine moved 200). The fence drops the stale frame whole, so neither
    /// the baseline nor the live entry ever sees it, while a genuine counter
    /// shrink from the live connection still realigns as it always did.
    #[test]
    fn a_replaced_connections_late_report_neither_rebases_nor_overwrites() {
        let app = app();
        let (id, _held) = connect(&app);
        let frame = |rx: i64| {
            json!({"jsonrpc":"2.0","method":"report",
                   "params":{"boot_id":"boot-a","net_rx_total":rx,"net_tx_total":0,"cpu":1.0}})
            .to_string()
        };

        dispatch(&app, id, 1, "ip", &frame(1_000)).unwrap(); // 建立基线
        dispatch(&app, id, 1, "ip", &frame(1_100)).unwrap(); // 会话 1 记 100

        // 会话 2 上岗（重连），先于迟到的旧报告记账
        let (tx, _rx) = mpsc::channel(4);
        app.agents.write().unwrap().insert(id, Agent::new(2, tx));
        dispatch(&app, id, 2, "ip", &frame(1_150)).unwrap(); // 会话 2 记 50，基线 1150

        // 会话 1 的迟到报告：计数器 1050 落后会话 2 之前——整帧作废
        let live_before = app.agents.read().unwrap()[&id].metrics.clone();
        dispatch(&app, id, 1, "ip", &frame(1_050)).unwrap();
        let traffic = app.db.all_traffic()[&id].clone();
        assert_eq!(traffic.total_rx, 150, "1000→1150 的真实增量，重叠不双计");
        assert_eq!(app.agents.read().unwrap()[&id].metrics, live_before, "实时视图仍是会话 2 的");

        // 会话 2 的下一份报告：基线未被旧帧回退
        dispatch(&app, id, 2, "ip", &frame(1_200)).unwrap();
        assert_eq!(app.db.all_traffic()[&id].total_rx, 200, "1200−1000，全程无污染");
    }

    #[test]
    fn a_late_teardown_leaves_the_reconnected_session_alone() {
        let app = app();
        let id = node(&app);
        let live = || app.agents.read().unwrap().contains_key(&id);
        // release() reads the session tag rather than the channel, so a dropped
        // receiver changes nothing.
        let connect = |session| {
            let (tx, _) = mpsc::channel(1);
            app.agents.write().unwrap().insert(id, Agent::new(session, tx));
        };

        // The ordinary case: the session ending is the one on record.
        connect(1);
        assert!(release(&app, id, 1).is_some());
        assert!(!live(), "its own teardown clears the node");

        // The race: the agent gave up and reconnected while the old socket was
        // half-open, so session 2 is live when session 1 unwinds.
        connect(1);
        connect(2);
        assert!(release(&app, id, 1).is_none(), "a stale session must release nothing");
        assert!(live(), "the reconnected agent stays online");
        assert!(app.agents.read().unwrap().contains_key(&id), "and keeps receiving probe pushes");
    }

    #[test]
    fn junk_from_an_agent_is_rejected_without_taking_the_connection_down() {
        let app = app();
        let (id, _held) = connect(&app);
        assert!(dispatch(&app, id, 1, "ip", "not json").is_err());
        // Unknown methods are ignored.
        assert!(dispatch(&app, id, 1, "ip", r#"{"method":"whatever"}"#).is_ok());
    }

    /// A second connection for a node ends the first at once: its outbound
    /// channel goes with the entry it is replaced by, and `None` from that
    /// channel is the first connection's way out. Nothing lingers until the
    /// silence timeout, and a node holds one socket.
    #[tokio::test]
    async fn a_replaced_connection_ends_at_once() {
        let app = app();
        let id = node(&app);
        let (first, mut gone) = mpsc::channel(1);
        app.agents.write().unwrap().insert(id, Agent::new(1, first));
        let (second, _kept) = mpsc::channel(1);
        app.agents.write().unwrap().insert(id, Agent::new(2, second));
        assert!(gone.recv().await.is_none(), "the first connection is told it is over");
        assert!(current(&app, id, 2));
    }

    /// Reproduces the handover race: an old session's final frame (`offset + 50`)
    /// races a replacement session's install and first frame (`offset + 100`).
    /// Without per-node serialization around `current()` + `db.accumulate()`, the
    /// stale frame can run after `offset + 100`, pull `last_rx` backwards to
    /// `offset + 50`, and make `offset + 200` double-count 50 bytes permanently.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_handover_never_rebases_or_double_counts() {
        let app = std::sync::Arc::new(app());
        let id = node(&app);
        let gate = app.node_gate(id);
        let frame = |rx: i64| {
            json!({"jsonrpc":"2.0","method":"report",
                   "params":{"boot_id":"boot-a","net_rx_total":rx,"net_tx_total":rx * 2,"cpu":1.0}})
            .to_string()
        };

        let mut session = 1u64;
        let (tx, mut _rx) = mpsc::channel(4);
        install_session(&app, id, session, tx, &gate).await;
        handle_text(&app, id, session, "ip", frame(10_000), &gate).await.unwrap();

        let rounds = 200i64;
        for b in 0..rounds {
            let offset = 10_000 + 200 * b;
            let old_session = session;
            session += 1;
            let new_session = session;

            let (app_old, gate_old) = (app.clone(), gate.clone());
            let old_task = tokio::spawn(async move {
                handle_text(&app_old, id, old_session, "ip", frame(offset + 50), &gate_old).await.unwrap();
            });

            let (app_new, gate_new) = (app.clone(), gate.clone());
            let (tx_new, rx_new) = mpsc::channel(4);
            let new_task = tokio::spawn(async move {
                install_session(&app_new, id, new_session, tx_new, &gate_new).await;
                handle_text(&app_new, id, new_session, "ip", frame(offset + 100), &gate_new).await.unwrap();
            });

            let (r1, r2) = tokio::join!(old_task, new_task);
            r1.unwrap();
            r2.unwrap();
            _rx = rx_new;

            handle_text(&app, id, new_session, "ip", frame(offset + 200), &gate).await.unwrap();
            let t = app.db.all_traffic()[&id].clone();
            let expected = (b + 1) * 200;
            assert_eq!(t.total_rx, expected, "round {b}: total_rx drifted");
            assert_eq!(t.month_rx, expected, "round {b}: month_rx drifted");
            assert_eq!(t.day_rx, expected, "round {b}: day_rx drifted");
            assert_eq!(t.total_tx, expected * 2, "round {b}: total_tx drifted");
        }
    }

    /// Brief disconnect mid-minute must keep samples collected before the drop
    /// so the flushed history row averages the whole minute rather than only
    /// post-reconnect readings.
    #[test]
    fn brief_reconnect_mid_minute_preserves_prior_samples() {
        let app = app();
        let (id, _held) = connect(&app);
        let sample = |rx: i64, cpu: f64| {
            json!({"jsonrpc": "2.0", "method": "report",
                   "params": {"boot_id": "boot-a", "net_rx_total": rx, "net_tx_total": 0,
                              "cpu": cpu, "mem_used": 100}})
            .to_string()
        };

        // Two hot samples (90% CPU), then the agent disconnects mid-minute.
        dispatch(&app, id, 1, "ip", &sample(1_000, 90.0)).unwrap();
        dispatch(&app, id, 1, "ip", &sample(1_100, 90.0)).unwrap();
        let seen = release(&app, id, 1).unwrap();
        assert!(seen > 0);
        assert!(!app.agents.read().unwrap().contains_key(&id));

        // Reconnects within the same minute and sends two cool samples (10% CPU),
        // then crosses the minute boundary.
        let (tx, _rx) = mpsc::channel(4);
        app.agents.write().unwrap().insert(id, Agent::new(2, tx));
        dispatch(&app, id, 2, "ip", &sample(1_200, 10.0)).unwrap();
        {
            let mut minutes = app.minutes.lock().unwrap();
            let state = minutes.get_mut(&id).unwrap();
            state.last_minute -= 1;
            state.mark.as_mut().unwrap().0 = Instant::now() - Duration::from_secs(60);
        }
        dispatch(&app, id, 2, "ip", &sample(1_300, 10.0)).unwrap();

        let rows = app.db.metrics(id, 0, 60).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["cpu"], 50.0, "average of [90, 90, 10, 10], not just [10, 10]");
    }

    /// Reconnecting right across a minute boundary must still flush the minute
    /// accumulated before the disconnect rather than resetting `last_minute` to
    /// the new minute and dropping the whole bucket.
    #[test]
    fn reconnect_across_minute_boundary_flushes_completed_minute() {
        let app = app();
        let (id, _held) = connect(&app);
        let sample = |rx: i64, cpu: f64| {
            json!({"jsonrpc": "2.0", "method": "report",
                   "params": {"boot_id": "boot-a", "net_rx_total": rx, "net_tx_total": 0,
                              "cpu": cpu, "mem_used": 100}})
            .to_string()
        };

        dispatch(&app, id, 1, "ip", &sample(1_000, 80.0)).unwrap();
        dispatch(&app, id, 1, "ip", &sample(1_600, 80.0)).unwrap();
        let _ = release(&app, id, 1).unwrap();

        // Advance past the minute boundary while disconnected, then reconnect.
        {
            let mut minutes = app.minutes.lock().unwrap();
            let state = minutes.get_mut(&id).unwrap();
            state.last_minute -= 1;
            state.bucket_minute = Some(state.last_minute);
            state.mark.as_mut().unwrap().0 = Instant::now() - Duration::from_secs(60);
        }
        let (tx, _rx) = mpsc::channel(4);
        app.agents.write().unwrap().insert(id, Agent::new(2, tx));
        dispatch(&app, id, 2, "ip", &sample(2_200, 20.0)).unwrap();

        let rows = app.db.metrics(id, 0, 60).unwrap();
        assert_eq!(rows.len(), 1, "the completed minute must be written instead of skipped");
        assert_eq!(rows[0]["cpu"], 60.0, "mean of [80, 80, 20]");
        assert_eq!(rows[0]["net_rx"], 20, "1200 bytes over 60s");
    }

    /// Returning after a long outage flushes the pre-outage partial minute under
    /// its own timestamp and starts a fresh rate mark so offline traffic is not
    /// billed as an instantaneous spike.
    #[test]
    fn long_outage_flushes_old_minute_under_old_stamp_and_resets_mark() {
        let app = app();
        let (id, _held) = connect(&app);
        let now_min = Utc::now().timestamp() / 60;
        let sample = |rx: i64, cpu: f64| {
            json!({"jsonrpc": "2.0", "method": "report",
                   "params": {"boot_id": "boot-a", "net_rx_total": rx, "net_tx_total": 0,
                              "cpu": cpu, "mem_used": 100}})
            .to_string()
        };

        dispatch(&app, id, 1, "ip", &sample(1_000, 75.0)).unwrap();
        dispatch(&app, id, 1, "ip", &sample(1_600, 75.0)).unwrap();
        let _ = release(&app, id, 1).unwrap();

        // Simulate 10 minutes of outage.
        {
            let mut minutes = app.minutes.lock().unwrap();
            let state = minutes.get_mut(&id).unwrap();
            state.last_minute = now_min - 10;
            state.bucket_minute = Some(now_min - 10);
            state.mark = Some((Instant::now() - Duration::from_secs(600), 600, 0));
            state.last_tick = Some(Instant::now() - Duration::from_secs(540));
        }

        let (tx, _rx) = mpsc::channel(4);
        app.agents.write().unwrap().insert(id, Agent::new(2, tx));
        dispatch(&app, id, 2, "ip", &sample(999_999, 5.0)).unwrap();

        let rows = app.db.metrics(id, 0, 60).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["ts"], (now_min - 9) * 60, "stamped at the pre-outage minute boundary");
        assert_eq!(rows[0]["cpu"], 75.0, "post-outage sample must not pollute the old minute");
        assert_eq!(rows[0]["net_rx"], 10, "600 bytes over 60s before outage, not offline bytes");
    }

    /// An offline node with a completed buffered minute has that bucket flushed
    /// by `flush_idle_minutes` even if it never reconnects.
    #[test]
    fn idle_completed_minute_is_flushed_even_without_reconnect() {
        let app = app();
        let (id, _held) = connect(&app);
        let now = Utc::now().timestamp();
        let sample = |rx: i64, cpu: f64| {
            json!({"jsonrpc": "2.0", "method": "report",
                   "params": {"boot_id": "boot-a", "net_rx_total": rx, "net_tx_total": 0,
                              "cpu": cpu, "mem_used": 100}})
            .to_string()
        };

        dispatch(&app, id, 1, "ip", &sample(1_000, 40.0)).unwrap();
        let _ = release(&app, id, 1).unwrap();
        {
            let mut minutes = app.minutes.lock().unwrap();
            let state = minutes.get_mut(&id).unwrap();
            state.last_tick = Some(Instant::now() - Duration::from_secs(20));
        }
        flush_idle_minutes(&app, now + 60);
        let rows = app.db.metrics(id, 0, 60).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["cpu"], 40.0);
    }
}
