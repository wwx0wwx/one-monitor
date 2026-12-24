//! Shared live snapshot cache, pre-compressed gzip representation, and
//! versioned WebSocket broadcaster (`v1` full JSON, `v1 + ?gzip`, `v2 + delta`).
//!
//! Replaces per-connection timers with one hub-wide broadcaster per active
//! audience (`public`, `admin`) that sleeps completely when zero viewers are
//! connected. Every tick builds and compresses each frame at most once
//! regardless of viewer count, and `GET /api/nodes` reuses the same cached
//! gzip bytes directly to absorb polling storms.

use std::collections::HashMap;
use std::io::Write;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::ws::Utf8Bytes;
use chrono::{Local, Utc};
use flate2::write::GzEncoder;
use flate2::Compression;
use serde_json::{json, Value};
use tokio::sync::{broadcast, Notify};

use crate::api::visible_nodes_with_state;
use crate::{App, Shared};

/// How long an on-demand `/api/nodes` snapshot is reused when no WebSocket
/// broadcaster tick has just refreshed it.
const SNAPSHOT_TTL_MS: i64 = 1_900;

/// Broadcast channel depth per audience. A slow viewer that lags by more than
/// this many ticks receives a fresh `full` snapshot (or disconnects on timeout)
/// rather than backing up memory.
const BROADCAST_CAP: usize = 8;

/// Adaptive push cadence based on fleet size so large fleets stay smooth and
/// bandwidth-efficient without altering small-fleet responsiveness.
pub fn adaptive_interval(node_count: usize) -> Duration {
    if node_count <= 30 {
        Duration::from_secs(2)
    } else if node_count <= 100 {
        Duration::from_secs(3)
    } else {
        Duration::from_secs(4)
    }
}

/// Compact per-node live state kept from the previous tick so `v=2` delta
/// frames emit only changed nodes and incremental byte counters.
#[derive(Clone, Debug, PartialEq)]
pub struct NodeLiveState {
    pub id: i64,
    pub online: bool,
    pub has_metrics: bool,
    pub last_seen: i64,
    pub mem_total: i64,
    pub swap_total: i64,
    pub disk_total: i64,
    pub cpu_x10: i64,
    pub mem_used: i64,
    pub swap_used: i64,
    pub disk_used: i64,
    pub net_rx: i64,
    pub net_tx: i64,
    pub uptime: i64,
    pub load_x100: [i64; 3],
    pub tcp: i64,
    pub udp: i64,
    pub procs: i64,
    pub total_rx: i64,
    pub total_tx: i64,
    pub month_rx: i64,
    pub month_tx: i64,
    pub day_rx: i64,
    pub day_tx: i64,
}

/// One full snapshot for one audience (`public` or `admin`), pre-encoded in
/// both plain text and gzip so neither `/api/nodes` nor `/api/ws?gzip` ever
/// re-compresses per caller.
pub struct LiveSnapshot {
    pub built_ms: i64,
    pub ts: i64,
    pub rev: u64,
    pub seq: u64,
    pub node_count: usize,
    pub raw: Utf8Bytes,
    pub gzip: Bytes,
    pub v2_full_raw: Utf8Bytes,
    pub v2_full_gzip: Bytes,
}

/// One tick emitted by the shared broadcaster.
pub struct TickFrame {
    pub full: Arc<LiveSnapshot>,
    pub base_seq: u64,
    pub is_full: bool,
    pub v2_delta_raw: Option<Utf8Bytes>,
    pub v2_delta_gzip: Option<Bytes>,
}

struct AudienceState {
    last_snap: Option<Arc<LiveSnapshot>>,
    last_states: HashMap<i64, NodeLiveState>,
    last_ts: i64,
    last_rev: u64,
    last_seq: u64,
    last_day: String,
    tx: broadcast::Sender<Arc<TickFrame>>,
}

impl AudienceState {
    fn new() -> Self {
        let (tx, _) = broadcast::channel(BROADCAST_CAP);
        Self {
            last_snap: None,
            last_states: HashMap::new(),
            last_ts: 0,
            last_rev: 0,
            last_seq: 0,
            last_day: String::new(),
            tx,
        }
    }
}

pub struct LiveHub {
    catalog_rev: AtomicU64,
    seq: AtomicU64,
    viewers: [AtomicUsize; 2],
    audiences: [Mutex<AudienceState>; 2],
    wake: Notify,
}

impl LiveHub {
    pub fn new() -> Self {
        Self {
            catalog_rev: AtomicU64::new(1),
            seq: AtomicU64::new(0),
            viewers: [AtomicUsize::new(0), AtomicUsize::new(0)],
            audiences: [Mutex::new(AudienceState::new()), Mutex::new(AudienceState::new())],
            wake: Notify::new(),
        }
    }

    /// Bumps the static catalog revision and invalidates cached snapshots so
    /// the next tick (and any `/api/nodes` request) rebuilds immediately and
    /// `v=2` clients receive a fresh `full` frame.
    pub fn invalidate(&self) {
        self.catalog_rev.fetch_add(1, Ordering::AcqRel);
        for slot in &self.audiences {
            let mut st = slot.lock().unwrap_or_else(|e| e.into_inner());
            st.last_snap = None;
        }
        self.wake.notify_one();
    }

    pub fn catalog_rev(&self) -> u64 {
        self.catalog_rev.load(Ordering::Acquire)
    }

    #[cfg(test)]
    pub fn set_built_ms_for_test(&self, full: bool, ms: i64) {
        let mut st = self.audiences[usize::from(full)].lock().unwrap_or_else(|e| e.into_inner());
        if let Some(prev) = &st.last_snap {
            let mut cloned = LiveSnapshot {
                built_ms: ms,
                ts: prev.ts,
                rev: prev.rev,
                seq: prev.seq,
                node_count: prev.node_count,
                raw: prev.raw.clone(),
                gzip: prev.gzip.clone(),
                v2_full_raw: prev.v2_full_raw.clone(),
                v2_full_gzip: prev.v2_full_gzip.clone(),
            };
            cloned.built_ms = ms;
            st.last_snap = Some(Arc::new(cloned));
        }
    }

    /// Registers one active WebSocket viewer for audience `full`, returning a
    /// broadcast receiver and an RAII guard that decrements the count on drop.
    pub fn subscribe(&self, full: bool) -> (broadcast::Receiver<Arc<TickFrame>>, ViewerGuard<'_>) {
        let slot = usize::from(full);
        let prev = self.viewers[slot].fetch_add(1, Ordering::AcqRel);
        let rx = self.audiences[slot].lock().unwrap_or_else(|e| e.into_inner()).tx.subscribe();
        if prev == 0 {
            self.wake.notify_one();
        }
        (rx, ViewerGuard { hub: self, slot })
    }

    pub fn active_viewers(&self, full: bool) -> usize {
        self.viewers[usize::from(full)].load(Ordering::Acquire)
    }

    fn any_viewers(&self) -> bool {
        self.viewers[0].load(Ordering::Acquire) > 0 || self.viewers[1].load(Ordering::Acquire) > 0
    }

    /// Returns a fresh (or TTL-cached) full snapshot for HTTP `/api/nodes` and
    /// initial WebSocket handshakes.
    pub fn snapshot(&self, app: &App, full: bool) -> Arc<LiveSnapshot> {
        let slot = usize::from(full);
        let now_ms = Utc::now().timestamp_millis();
        let cur_rev = self.catalog_rev.load(Ordering::Acquire);
        let today = Local::now().date_naive().to_string();
        {
            let st = self.audiences[slot].lock().unwrap_or_else(|e| e.into_inner());
            if let Some(snap) = &st.last_snap {
                if snap.rev == cur_rev
                    && st.last_day == today
                    && (0..SNAPSHOT_TTL_MS).contains(&now_ms.saturating_sub(snap.built_ms))
                {
                    return snap.clone();
                }
            }
        }
        self.publish_tick(app, full, false).full.clone()
    }

    /// Builds a new snapshot + optional `v=2` delta against the audience's
    /// previous tick. When `broadcast` is true, sends the resulting frame to
    /// all subscribed WebSocket viewers.
    pub fn publish_tick(&self, app: &App, full: bool, broadcast_out: bool) -> Arc<TickFrame> {
        let slot = usize::from(full);
        let now_ms = Utc::now().timestamp_millis();
        let now_ts = now_ms / 1_000;
        let today = Local::now().date_naive().to_string();

        // Build nodes & live state outside the audience mutex.
        let (nodes, live_states) = match visible_nodes_with_state(app, full) {
            Ok(res) => res,
            Err(e) => {
                tracing::warn!("building live snapshot failed: {e:#}");
                let st = self.audiences[slot].lock().unwrap_or_else(|e| e.into_inner());
                if let Some(prev) = &st.last_snap {
                    return Arc::new(TickFrame {
                        full: prev.clone(),
                        base_seq: prev.seq,
                        is_full: false,
                        v2_delta_raw: None,
                        v2_delta_gzip: None,
                    });
                }
                (Vec::new(), Vec::new())
            }
        };

        let mut st = self.audiences[slot].lock().unwrap_or_else(|e| e.into_inner());
        let day_changed = !st.last_day.is_empty() && st.last_day != today;
        if day_changed {
            self.catalog_rev.fetch_add(1, Ordering::AcqRel);
        }
        let rev = self.catalog_rev.load(Ordering::Acquire);
        let seq = self.seq.fetch_add(1, Ordering::AcqRel) + 1;

        let raw_str = json!({"nodes": nodes, "admin": full}).to_string();
        let v2_full_str = json!({
            "type": "full",
            "v": 2,
            "rev": rev,
            "seq": seq,
            "ts": now_ts,
            "admin": full,
            "nodes": nodes,
        })
        .to_string();
        let full_gzip = gzip_bytes(raw_str.as_bytes());
        let v2_full_gzip = gzip_bytes(v2_full_str.as_bytes());

        let snap = Arc::new(LiveSnapshot {
            built_ms: now_ms,
            ts: now_ts,
            rev,
            seq,
            node_count: live_states.len(),
            raw: Utf8Bytes::from(raw_str),
            gzip: full_gzip,
            v2_full_raw: Utf8Bytes::from(v2_full_str),
            v2_full_gzip,
        });

        let can_delta = !day_changed
            && st.last_seq > 0
            && st.last_rev == rev
            && st.last_states.len() == live_states.len();

        let (is_full, v2_delta_raw, v2_delta_gzip) = if can_delta {
            let dt = (now_ts - st.last_ts).max(0);
            match build_delta(&st.last_states, &live_states, dt) {
                None => (true, None, None), // counter stepped backwards / set changed -> full
                Some(updates) => {
                    // Always emit even an empty delta (`"u":[]`, ~72 bytes) so
                    // `base -> seq` stays strictly contiguous, offline ages tick
                    // smoothly, and client watchdogs stay alive on idle fleets.
                    let delta_str = json!({
                        "type": "delta",
                        "v": 2,
                        "rev": rev,
                        "base": st.last_seq,
                        "seq": seq,
                        "ts": now_ts,
                        "u": updates,
                    })
                    .to_string();
                    let gz = gzip_bytes(delta_str.as_bytes());
                    (false, Some(Utf8Bytes::from(delta_str)), Some(gz))
                }
            }
        } else {
            (true, None, None)
        };

        let base_seq = if is_full { 0 } else { st.last_seq };
        let frame = Arc::new(TickFrame {
            full: snap.clone(),
            base_seq,
            is_full,
            v2_delta_raw,
            v2_delta_gzip,
        });

        st.last_snap = Some(snap);
        st.last_states.clear();
        for s in live_states {
            st.last_states.insert(s.id, s);
        }
        st.last_ts = now_ts;
        st.last_rev = rev;
        st.last_seq = seq;
        st.last_day = today;

        if broadcast_out {
            let _ = st.tx.send(frame.clone());
        }
        frame
    }
}

pub struct ViewerGuard<'a> {
    hub: &'a LiveHub,
    slot: usize,
}

impl Drop for ViewerGuard<'_> {
    fn drop(&mut self) {
        self.hub.viewers[self.slot].fetch_sub(1, Ordering::AcqRel);
    }
}

/// Computes compact delta rows for all nodes that changed since the previous
/// tick. Returns `None` if any node id is missing or any monotonic counter
/// moved backwards (signaling the caller to emit a `full` frame instead).
fn build_delta(
    prev_map: &HashMap<i64, NodeLiveState>,
    curr_list: &[NodeLiveState],
    dt: i64,
) -> Option<Vec<Value>> {
    if prev_map.len() != curr_list.len() {
        return None;
    }
    let mut out = Vec::new();
    for curr in curr_list {
        let prev = prev_map.get(&curr.id)?;
        if curr.mem_total != prev.mem_total
            || curr.swap_total != prev.swap_total
            || curr.disk_total != prev.disk_total
        {
            return None;
        }
        if curr.total_rx < prev.total_rx
            || curr.total_tx < prev.total_tx
            || curr.month_rx < prev.month_rx
            || curr.month_tx < prev.month_tx
            || curr.day_rx < prev.day_rx
            || curr.day_tx < prev.day_tx
        {
            return None;
        }
        let d_rx = curr.total_rx - prev.total_rx;
        let d_tx = curr.total_tx - prev.total_tx;
        if curr.month_rx - prev.month_rx != d_rx
            || curr.month_tx - prev.month_tx != d_tx
            || curr.day_rx - prev.day_rx != d_rx
            || curr.day_tx - prev.day_tx != d_tx
        {
            // Period rolled over or admin patched one counter independently.
            return None;
        }

        if !curr.online || !curr.has_metrics {
            let changed = curr.online != prev.online
                || curr.has_metrics != prev.has_metrics
                || curr.last_seen != prev.last_seen
                || d_rx > 0
                || d_tx > 0;
            if changed {
                out.push(json!([curr.id, i64::from(curr.online), curr.last_seen, d_rx, d_tx]));
            }
            continue;
        }

        let uptime_jumped = !prev.has_metrics || (curr.uptime - (prev.uptime + dt)).abs() > 3;
        let swap_changed = !prev.has_metrics || curr.swap_used != prev.swap_used;
        let disk_changed = !prev.has_metrics || curr.disk_used != prev.disk_used;
        let changed = !prev.online
            || !prev.has_metrics
            || d_rx > 0
            || d_tx > 0
            || curr.cpu_x10 != prev.cpu_x10
            || curr.mem_used != prev.mem_used
            || swap_changed
            || disk_changed
            || curr.net_rx != prev.net_rx
            || curr.net_tx != prev.net_tx
            || uptime_jumped
            || curr.load_x100 != prev.load_x100
            || curr.tcp != prev.tcp
            || curr.udp != prev.udp
            || curr.procs != prev.procs;
        if !changed {
            continue;
        }
        out.push(json!([
            curr.id,
            1,
            curr.last_seen,
            d_rx,
            d_tx,
            curr.cpu_x10,
            curr.mem_used,
            if swap_changed { json!(curr.swap_used) } else { Value::Null },
            if disk_changed { json!(curr.disk_used) } else { Value::Null },
            curr.net_rx,
            curr.net_tx,
            curr.uptime,
            curr.load_x100[0],
            curr.load_x100[1],
            curr.load_x100[2],
            curr.tcp,
            curr.udp,
            curr.procs,
        ]));
    }
    Some(out)
}

/// Compresses `data` with gzip level 4 (near level-6 ratio at ~3x the speed).
pub fn gzip_bytes(data: &[u8]) -> Bytes {
    let mut enc = GzEncoder::new(Vec::with_capacity(data.len() / 5 + 64), Compression::new(4));
    let _ = enc.write_all(data);
    Bytes::from(enc.finish().unwrap_or_default())
}

/// Hub-wide background broadcaster. Sleeps with zero CPU whenever no browser
/// WebSockets are connected; when viewers are present, emits one shared frame
/// per adaptive interval for each active audience.
pub async fn run_broadcaster(app: Shared, shutdown: tokio::sync::watch::Receiver<bool>) {
    let mut node_count = 0usize;
    loop {
        if *shutdown.borrow() {
            break;
        }
        if !app.live.any_viewers() {
            tokio::select! {
                biased;
                _ = crate::wait_shutdown(shutdown.clone()) => break,
                _ = app.live.wake.notified() => continue,
            }
        }
        let interval = adaptive_interval(node_count);
        tokio::select! {
            biased;
            _ = crate::wait_shutdown(shutdown.clone()) => break,
            _ = tokio::time::sleep(interval) => {}
            _ = app.live.wake.notified() => {
                // Coalesce bursts of rapid admin mutations before broadcasting.
                tokio::time::sleep(Duration::from_millis(120)).await;
            }
        }
        if *shutdown.borrow() || !app.live.any_viewers() {
            continue;
        }
        for full in [false, true] {
            if app.live.active_viewers(full) == 0 {
                continue;
            }
            let app2 = app.clone();
            if let Ok(frame) = tokio::task::spawn_blocking(move || app2.live.publish_tick(&app2, full, true)).await {
                if !full || app.live.active_viewers(false) == 0 {
                    node_count = frame.full.node_count;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(id: i64, cpu_x10: i64, total_rx: i64, total_tx: i64) -> NodeLiveState {
        NodeLiveState {
            id,
            online: true,
            has_metrics: true,
            last_seen: 1_700_000_000,
            mem_total: 4096,
            swap_total: 1024,
            disk_total: 8192,
            cpu_x10,
            mem_used: 1024,
            swap_used: 128,
            disk_used: 2048,
            net_rx: 500,
            net_tx: 300,
            uptime: 1000,
            load_x100: [10, 20, 30],
            tcp: 5,
            udp: 2,
            procs: 80,
            total_rx,
            total_tx,
            month_rx: total_rx,
            month_tx: total_tx,
            day_rx: total_rx,
            day_tx: total_tx,
        }
    }

    #[test]
    fn adaptive_interval_scales_with_fleet_size() {
        assert_eq!(adaptive_interval(0), Duration::from_secs(2));
        assert_eq!(adaptive_interval(30), Duration::from_secs(2));
        assert_eq!(adaptive_interval(31), Duration::from_secs(3));
        assert_eq!(adaptive_interval(100), Duration::from_secs(3));
        assert_eq!(adaptive_interval(101), Duration::from_secs(4));
        assert_eq!(adaptive_interval(500), Duration::from_secs(4));
    }

    #[test]
    fn v2_delta_omits_unchanged_nodes_and_computes_exact_increments() {
        let prev_list = vec![state(1, 100, 1000, 2000), state(2, 200, 5000, 6000)];
        let prev: HashMap<i64, NodeLiveState> = prev_list.iter().cloned().map(|s| (s.id, s)).collect();
        // Node 1 unchanged (uptime advances by dt=4 automatically on client);
        // node 2 changes cpu & traffic (swap/disk unchanged -> null).
        let mut s1 = state(1, 100, 1000, 2000);
        s1.uptime = 1004;
        let mut s2 = state(2, 255, 5400, 6100);
        s2.uptime = 1004;
        let curr = vec![s1, s2.clone()];

        let rows = build_delta(&prev, &curr, 4).expect("delta should succeed");
        assert_eq!(rows.len(), 1, "unchanged node 1 must be omitted");
        let row = rows[0].as_array().unwrap();
        assert_eq!(row.len(), 18);
        assert_eq!(row[0], 2);
        assert_eq!(row[1], 1);
        assert_eq!(row[3], 400); // d_rx
        assert_eq!(row[4], 100); // d_tx
        assert_eq!(row[5], 255); // cpu_x10
        assert!(row[7].is_null(), "unchanged swap_used omitted as null");
        assert!(row[8].is_null(), "unchanged disk_used omitted as null");

        // Total capacity change forces full resync (None).
        let mut cap_changed = curr.clone();
        cap_changed[1].mem_total = 8192;
        assert!(build_delta(&prev, &cap_changed, 4).is_none());

        // Counter decrease (e.g. admin reset) forces full resync (None).
        let mut reset = curr.clone();
        reset[1].month_rx = 0;
        assert!(build_delta(&prev, &reset, 4).is_none());

        // Fleet membership change forces full resync (None).
        assert!(build_delta(&prev, &prev_list[..1], 4).is_none());
    }
}
